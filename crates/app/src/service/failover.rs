//! 自动换线：内核提供探测，应用只做“换到谁”的一次写入。
//!
//! 与旧实现的关键区别：
//! - 候选判定只用内核的 `GET /proxies/{name}/delay`（真实 URL 端到端），
//!   不再用 TCP 握手 / ICMP 作为决策依据。
//! - 换线只有一次 `PUT /proxies/PROXY`，不重启内核、不重建进程。
//! - 池内候选都不可用时，用 `PUT /configs` 热加载一份新池，PID 保持不变；
//!   旧实现这里会 `km.stop` 再启动，整机断流。
//! - 只有“当前节点连续失败”会调用本模块。节点恢复、别的节点更快都不触发。
//!
//! 锁纪律：探测、热加载等网络 I/O 一律在 `lifecycle` 之外进行；只有最后的
//! 提交进短暂临界区（见各函数注释）。换线之间的并发由 `failover_gate` 串行化。

use crate::state::{ActivePlan, AppState, PoolMember};
use crate::switch::{CandidateProbe, SwitchEvent};
use std::sync::{Arc, OnceLock};
#[cfg(not(test))]
use std::time::Duration;
use vane_config_ir::{ProxyNode, RoutingMode};
use vane_core_manager::{KernelDriver, PortPlan};
use vane_storage::models::NodeRecord;
use vane_storage::nodes::{GetNodeError, NodeRepository};

/// 候选探测目标。首选 cloudflare：国内网络下 gstatic 常在 2s 内打不通
/// （实测降级率是 cloudflare 的十倍），选错目标会把“探测目标被挡”误判成“节点全挂”。
///
/// 必须用 **https**：mihomo 官方警告「It is recommended to use HTTPS for
/// provider.health-check.url and group.url ... using HTTP may result in failed tests」——
/// 部分机场会劫持 HTTP 探测地址，且不兼容重复 HEAD 请求。12-08 的现场日志正是这条：
/// `failed to get the second response from http://www.gstatic.com/generate_204:
/// Head "...": context deadline exceeded`（探测走 HTTP 时第二个 HEAD 请求拿不到响应）。
pub(crate) const CANDIDATE_PROBE_URL: &str = "https://cp.cloudflare.com/generate_204";
/// 备用探测目标：与首选并行发一次。
///
/// 只有一个目标时，对端返回 403 或该域名在节点出口被挡都会让「可用节点」看起来全死——
/// 入口巡检已经踩过这个坑（0.8.1）：「拿到 HTTP 响应」不代表入口不可用，
/// 「单一目标不通」也不代表节点不可用。两个独立目标命其一即算可用。
pub(crate) const CANDIDATE_PROBE_FALLBACK_URL: &str = "https://www.gstatic.com/generate_204";
/// 第三探测目标：与前两个并行。
///
/// 为什么需要第三个：前两个目标同属「境外通用连通性探测」这一类，机场出口若同时
/// 屏蔽 cloudflare 与 google（同一批网络策略），两个目标会一起失败，节点被误判死。
/// apple 属独立运营商与独立网络，与前两者不共享屏蔽策略，任一探通即算可用。
///
/// 选 `www.apple.com` 而非 `detectportal.firefox.com`：后者在本机实测 0.55–1.05s，
/// 明显慢于 apple 的 0.05–0.18s，而探测总限时只有 2s，慢目标更容易在弱网上被截断。
pub(crate) const CANDIDATE_PROBE_THIRD_URL: &str =
    "https://www.apple.com/library/test/success.html";
/// 内核探测限时 2s：控制器读响应只有 3s，得留出余量。
pub(crate) const CANDIDATE_PROBE_TIMEOUT_MS: u32 = 2000;
/// 候选全部探测失败时的统一提示。
pub(crate) const NO_USABLE_CANDIDATE: &str = "所有有效候选延迟探测均失败，未切换";

#[derive(Clone, Debug)]
pub(crate) enum ProbeFailure {
    NodeUnreachable(String),
    ControllerUnavailable(String),
    ControllerRejected(String),
    InvalidResponse(String),
    /// 运行会话或内核配置已经变化，本次结果不再允许参与决策。
    Cancelled(String),
}

impl ProbeFailure {
    fn is_node_failure(&self) -> bool {
        matches!(self, Self::NodeUnreachable(_))
    }

    /// 写入换线记录/日志的稳定分类标签；不含目标 URL 或底层错误文本。
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::NodeUnreachable(_) => "node_unreachable",
            Self::ControllerUnavailable(_) => "controller_unavailable",
            Self::ControllerRejected(_) => "controller_rejected",
            Self::InvalidResponse(_) => "invalid_response",
            Self::Cancelled(_) => "cancelled",
        }
    }
}

/// 一次换线的触发来源与故障起点。
///
/// 由调用方在进入换线前构造：策略巡检知道第一次失败的时间与连续失败次数；
/// 订阅刷新/节点删除则以触发时刻为准（`failures = 0`）。
#[derive(Debug, Clone)]
pub(crate) struct FailoverTrigger {
    pub reason: &'static str,
    pub failure_started_at: Option<u64>,
    pub failures: u32,
}

impl FailoverTrigger {
    pub(crate) fn current_failed(failure_started_at: Option<u64>, failures: u32) -> Self {
        Self {
            reason: "failover",
            failure_started_at,
            failures,
        }
    }

    pub(crate) fn subscription_refresh() -> Self {
        Self {
            reason: "subscription-refresh",
            failure_started_at: None,
            failures: 0,
        }
    }
}

impl Default for FailoverTrigger {
    fn default() -> Self {
        Self {
            reason: "manual",
            failure_started_at: None,
            failures: 0,
        }
    }
}

/// 日志里的候选摘要；单条最多 [`crate::switch::CANDIDATE_LIMIT`] 个。
fn candidate_summary(candidates: &[CandidateProbe]) -> String {
    candidates
        .iter()
        .map(CandidateProbe::label)
        .collect::<Vec<_>>()
        .join("; ")
}

/// 换线成功后同时写缓存与结构化日志。
fn log_switch(trigger: &FailoverTrigger, from: &str, to: &str, candidates: &[CandidateProbe]) {
    tracing::info!(
        target: "connect",
        from = %from,
        to = %to,
        reason = %trigger.reason,
        failures = trigger.failures,
        failure_started_at = ?trigger.failure_started_at,
        candidates = %candidate_summary(candidates),
        "已从 {from} 换到 {to}（内核未重启）"
    );
}

impl std::fmt::Display for ProbeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NodeUnreachable(reason) => write!(f, "节点出口不可达: {reason}"),
            Self::ControllerUnavailable(reason) => write!(f, "控制器不可用: {reason}"),
            Self::ControllerRejected(reason) => write!(f, "控制器拒绝探测请求: {reason}"),
            Self::InvalidResponse(reason) => write!(f, "探测响应无效: {reason}"),
            Self::Cancelled(reason) => write!(f, "探测已取消: {reason}"),
        }
    }
}

static PROBE_GATE: OnceLock<crate::probe_gate::ProbeGate<u32, ProbeFailure>> = OnceLock::new();

fn probe_gate() -> &'static crate::probe_gate::ProbeGate<u32, ProbeFailure> {
    PROBE_GATE.get_or_init(|| {
        // 专用健康预算：批量测速占满共享预算时，出口探测仍能按时发出。
        crate::probe_gate::ProbeGate::with_budget(
            crate::probe_gate::health_budget(),
            std::time::Duration::from_millis(750),
        )
    })
}

pub(crate) fn invalidate_probes() {
    crate::probe_gate::invalidate_shared();
    if let Some(gate) = PROBE_GATE.get() {
        gate.invalidate();
    }
}

fn classify_probe_failure(errors: &[String]) -> ProbeFailure {
    let summary = errors.join("; ");
    if errors
        .iter()
        .all(|error| error.contains("node_unreachable:"))
    {
        ProbeFailure::NodeUnreachable(summary)
    } else if errors
        .iter()
        .any(|error| error.contains("controller_unavailable:"))
    {
        ProbeFailure::ControllerUnavailable(summary)
    } else if errors
        .iter()
        .any(|error| error.contains("controller_rejected:"))
    {
        ProbeFailure::ControllerRejected(summary)
    } else {
        ProbeFailure::InvalidResponse(summary)
    }
}

/// 探测单个节点：多个目标并发，任一成功立即返回并取消其它请求。
///
/// 全部失败时只返回分类结果，由调用方决定是否换线和记录何种级别的日志。
pub(crate) async fn probe_alive(name: &str, port: u16, secret: &str) -> Result<u32, ProbeFailure> {
    // api_secret 是每次连接随机生成的会话代次；同名节点跨会话不能复用旧结果。
    let key = format!("{port}:{secret}:{name}");
    let result = probe_gate()
        .run(&key, probe_alive_uncached(name, port, secret))
        .await
        .ok_or_else(|| ProbeFailure::Cancelled("运行会话或配置已变化".into()))?;
    result
}

async fn probe_alive_uncached(name: &str, port: u16, secret: &str) -> Result<u32, ProbeFailure> {
    let targets = [
        ("primary", CANDIDATE_PROBE_URL),
        ("fallback", CANDIDATE_PROBE_FALLBACK_URL),
        ("third", CANDIDATE_PROBE_THIRD_URL),
    ];
    let mut tasks = tokio::task::JoinSet::new();
    for (label, url) in targets {
        let name = name.to_owned();
        let url = url.to_owned();
        let secret = secret.to_owned();
        tasks.spawn(async move {
            let result = crate::connections::proxy_delay(
                &name,
                &url,
                CANDIDATE_PROBE_TIMEOUT_MS,
                port,
                &secret,
            )
            .await;
            (label, url, result)
        });
    }

    let mut errors = Vec::new();
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok((_, _, Ok(latency))) => {
                tasks.abort_all();
                return Ok(latency);
            }
            Ok((label, _, Err(error))) => errors.push(format!("{label}: {error}")),
            Err(error) => errors.push(format!("探测任务失败: {error}")),
        }
    }
    Err(classify_probe_failure(&errors))
}

/// 换线失败的三类结果。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FailoverError {
    /// 当前配置里的候选都试过了，需要重新选池。
    Exhausted,
    /// 候选结构上还在组里，但内核侧全部探测失败。
    ///
    /// 带上它们的 id：重新选池时要把这批节点排除，否则新池会原地选中同一批死节点，
    /// 热加载后仍然全军覆没（“已扩展仍无可用节点”的循环就是这么产生的）。
    CandidatesDead(Vec<i64>),
    Failed(String),
}

impl std::fmt::Display for FailoverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FailoverError::Exhausted => write!(f, "候选池已耗尽"),
            FailoverError::CandidatesDead(dead) => {
                write!(f, "{NO_USABLE_CANDIDATE}（已探测 {} 个候选）", dead.len())
            }
            FailoverError::Failed(error) => write!(f, "{error}"),
        }
    }
}

/// 一次换线尝试的结果。调用方据此决定“算不算一次切换”与“要不要慢重试”。
#[derive(Debug)]
pub(crate) enum FailoverOutcome {
    /// 出口已改变，且内核 PID 不变。
    Switched,
    /// 状态已变化（手动切换/代理停止/直连），本次没有写入。
    Unchanged,
    /// 候选都没探测通：可能是本机网络，稍后重试，不消耗切换预算。
    Unavailable(String),
    /// 候选池已经扩展过，仍然没有一条探测成功：节点侧不可用。
    ///
    /// 与 `Unavailable` 分开处理：这里不占切换预算但要进入慢重试，否则本机网络
    /// 一旦长期不可用，每 30 秒就会热加载一次内核配置。
    Exhausted(String),
}

/// 扩池（热加载新池）的失败分类。
///
/// 以前所有错误都是 `String`，调用方无法区分“运行状态变了（应该作废）”
/// “订阅里没别的线路了（应该慢重试）”和“技术性失败（应该报错）”。
#[derive(Debug)]
pub(crate) enum PoolRefreshError {
    /// 运行状态已变化（停止/重连/切手动/切直连）：本次换线作废，不算失败。
    Aborted(String),
    /// 选池后仍然没有任何成员可用：节点侧不可用。
    Exhausted(String),
    /// 选池/水合/生成配置/热加载失败。
    Failed(String),
}

/// 执行一次换线：池内候选优先，池耗尽时热加载新池。供后台任务与订阅刷新共用。
///
/// `failover_gate` 把并发到达的换线尝试（10s 策略巡检 vs 订阅刷新触发的降级换线）
/// 本机直连是否可用：候选全死时用它区分「本机断网」与「节点侧不可用」。
///
/// 为什么需要：候选探测走的是内核 `/proxies/{name}/delay`，请求本身要经过当前出口。
/// 本机断网/换网未恢复时，任何候选都必然探不通，此时热加载新池只是把同一批
/// 死节点换个顺序再试一遍（12-08 现场：每 6 分钟热加载一次，7 轮全部失败）。
/// 这里走**直连**（`no_proxy`）绕开内核，得到与节点无关的本机网络结论。
///
/// 任一目标通即算本机可用；全部不通才认定本机断网。两个目标并行，最坏耗时仍是一个超时。
#[cfg(not(test))]
async fn local_network_reachable() -> bool {
    const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
    // 直连探测目标：只用国内稳定可达的站点。本机断网时它们同样不通，
    // 因此能干净地区分「本机断网」与「节点被墙」。
    const TARGETS: [&str; 2] = [
        "https://www.baidu.com",
        "https://connectivitycheck.gstatic.com/generate_204",
    ];
    let client = match reqwest::Client::builder()
        .no_proxy()
        .timeout(LOCAL_PROBE_TIMEOUT)
        .build()
    {
        Ok(client) => client,
        // 客户端构造失败按「未知」处理：不能让兜底判据本身成为换线的阻塞点。
        Err(error) => {
            tracing::debug!(target: "connect", "本机网络探测客户端构造失败: {error}");
            return true;
        }
    };
    // 两个目标并行：最坏耗时仍是一个超时，不让兜底判据把换线等待翻倍。
    let primary = client.head(TARGETS[0]).send();
    let fallback = client.head(TARGETS[1]).send();
    let (primary, fallback) = tokio::join!(primary, fallback);
    primary.is_ok() || fallback.is_ok()
}

#[cfg(test)]
async fn local_network_reachable() -> bool {
    // 集成测试使用本地 fake controller，不应依赖测试机当前是否联网。
    true
}

/// 串行化——两个换线并发时，HTTP 调用与提交会交错，可能把内核配置与运行计划
/// 写成「一边一半」。gate 只在换线之间互斥，不阻塞用户的连接/断开（那是 lifecycle 的职责）。
pub(crate) async fn failover_once(
    state: &AppState,
    trigger: &FailoverTrigger,
) -> Result<FailoverOutcome, String> {
    let _gate = state.failover_gate.lock().await;
    // 候选扫描前先做一次直连预检。本机断网时不要逐个把候选打成“死节点”，
    // 也不要热加载一份注定再次失败的新池。
    if !local_network_reachable().await {
        tracing::info!(target: "connect", "本机网络不可达，跳过候选扫描与换池");
        return Ok(FailoverOutcome::Unavailable(
            "本机网络不可达，暂不换线（稍后自动重试）".to_string(),
        ));
    }
    match failover_to_candidate(state, trigger).await {
        Ok(Some(_)) => Ok(FailoverOutcome::Switched),
        Ok(None) => Ok(FailoverOutcome::Unchanged),
        // 池内根本没有候选（成员被删/停用/不在组里）：直接换池。
        Err(FailoverError::Exhausted) => escalate(state, &[], trigger).await,
        // 池内候选都被内核判死：这批节点不可用，换一份池并排除它们。
        // 旧实现把这一支当成 Unavailable（只是“稍后重试”），于是每 30 秒重试
        // 同样那 3 个死节点，永远碰不到订阅里其余健康节点。
        //
        Err(FailoverError::CandidatesDead(dead)) => escalate(state, &dead, trigger).await,
        Err(FailoverError::Failed(error)) => Ok(FailoverOutcome::Unavailable(error)),
    }
}

/// 扩展候选池：换一份池并热加载，再挑第一个探通的成员。
///
/// `dead` 是刚刚在这批候选上失败的节点 id——必须从新池里排除，否则新池会原地
/// 选中同一批（延迟缓存看起来最低的）死节点。
async fn escalate(
    state: &AppState,
    dead: &[i64],
    trigger: &FailoverTrigger,
) -> Result<FailoverOutcome, String> {
    match refresh_pool_for_failover(state, dead, trigger).await {
        Ok(_) => Ok(FailoverOutcome::Switched),
        Err(PoolRefreshError::Aborted(reason)) => {
            tracing::debug!(target: "connect", "扩展候选池前状态已变化，本次换线作废: {reason}");
            Ok(FailoverOutcome::Unchanged)
        }
        Err(PoolRefreshError::Exhausted(error)) => Ok(FailoverOutcome::Exhausted(error)),
        Err(PoolRefreshError::Failed(error)) => Err(error),
    }
}

/// 读取节点摘要（只读元数据，不碰钥匙串）。
async fn load_summaries(state: &AppState) -> Result<Vec<vane_storage::nodes::NodeSummary>, String> {
    let db = state.db.clone();
    let secrets = state.secrets.clone();
    tokio::task::spawn_blocking(move || {
        NodeRepository::new(&db, &*secrets).list_node_summaries(None, true)
    })
    .await
    .map_err(|e| format!("读取节点列表失败: {e}"))?
    .map_err(|e| e.to_string())
}

/// 并行水合一批节点：每个节点一个阻塞任务并发读（Keyring/DPAPI 读在阻塞池上
/// 并行执行），返回顺序与 `ids` 一致；单节点失败不拖垮整批（错误原样返回，
/// 由调用方按各自策略处理：跳过 / 重选池 / 立即失败）。
pub(crate) async fn hydrate_records(
    state: &AppState,
    ids: &[i64],
) -> Vec<Result<NodeRecord, GetNodeError>> {
    let mut tasks = Vec::with_capacity(ids.len());
    for &id in ids {
        let db = state.db.clone();
        let secrets = state.secrets.clone();
        // spawn_blocking 的任务一入队就开始执行：先全部派发、再按序收结果，
        // 阻塞池上的凭据读取是并行的。
        tasks.push(tokio::task::spawn_blocking(move || {
            NodeRepository::new(&db, &*secrets).get_node(id)
        }));
    }
    let mut results: Vec<Result<NodeRecord, GetNodeError>> = Vec::with_capacity(tasks.len());
    for task in tasks {
        results.push(
            task.await.unwrap_or_else(|e| {
                Err(GetNodeError::Db(anyhow::anyhow!("读取节点任务失败: {e}")))
            }),
        );
    }
    results
}

/// 按池内顺序水合节点。`require_first = true` 时第一个（当前节点）必须成功；
/// 其余候选失败只跳过。换线重新选池时传 `false`：任何一个成功都可以当出口。
///
/// 返回与 `pool` 对齐的 `(成员, ProxyNode)`；成员名在 `uniquify_tags` 之后回填，
/// 保证 `ActivePlan.pool` 与内核里实际节点名一致。
pub(crate) async fn hydrate_pool(
    state: &AppState,
    pool: &[&vane_storage::nodes::NodeSummary],
    require_first: bool,
) -> Result<Vec<(PoolMember, ProxyNode)>, String> {
    let ids: Vec<i64> = pool.iter().map(|summary| summary.id).collect();
    let loaded = hydrate_records(state, &ids).await;

    let mut hydrated: Vec<(PoolMember, ProxyNode)> = Vec::new();
    for (index, (summary, result)) in pool.iter().zip(loaded).enumerate() {
        match result {
            Ok(record) => hydrated.push((
                PoolMember {
                    id: record.id,
                    fingerprint: record.fingerprint.clone(),
                    name: record.node.name.clone(),
                },
                record.node,
            )),
            Err(_) if index == 0 && require_first => {
                return Err("当前节点凭据缺失或已删除，请重新连接后再试".to_string())
            }
            Err(_) => {
                tracing::warn!(target: "connect", "候选节点 {} 读取失败，跳过", summary.name);
            }
        }
    }
    if hydrated.is_empty() {
        return Err("候选池水合后为空".into());
    }
    // 重名节点会加后缀；成员名必须跟着改，否则 PUT 的 name 不存在。
    let mut nodes: Vec<ProxyNode> = hydrated.iter().map(|(_, node)| node.clone()).collect();
    vane_config_ir::mihomo::uniquify_tags(&mut nodes);
    for ((member, _), node) in hydrated.iter_mut().zip(&nodes) {
        member.name.clone_from(&node.name);
    }
    Ok(hydrated
        .into_iter()
        .zip(nodes)
        .map(|((member, _), node)| (member, node))
        .collect())
}

/// 读取当前运行计划，组装生成配置所需的端口/规则/增强参数。
pub(crate) async fn build_port_plan(
    state: &AppState,
    plan: &ActivePlan,
) -> Result<PortPlan, String> {
    let geo_available = crate::state::locate_kernel("mihomo")
        .map(|bin| vane_core_manager::kernel::geo_files_available(&bin))
        .unwrap_or(true);
    let enhancements = super::enhance::build_enhancements(state, plan.subscription_id);
    Ok(PortPlan {
        mixed_in_port: plan.port,
        clash_api_port: Some(plan.api_port),
        clash_api_secret: Some(plan.api_secret.clone()),
        tun: plan.tun,
        mode: plan.routing_mode,
        geo_available,
        rules: super::rules::load_custom_rules(&state.db),
        strict_route: super::prefs::strict_route_enabled(&state.db),
        doh: super::proxy::current_doh(state).await,
        passthrough: enhancements.passthrough,
        merge: None,
        ipv6: enhancements.ipv6,
        ai_non_hk: enhancements.ai_non_hk,
        dns_compat: enhancements.dns_compat,
    })
}

/// PROXY 换线后同步 AI 组。
///
/// AI 组是普通 `select`（内核不自行选路），不跟着 PROXY 走就会停在一个已经失效的
/// 节点上。规则：
/// - 目标节点非香港 → AI 与 PROXY 同出口（一次决策，两个组一致）；
/// - 目标节点是香港 → 不动 AI，让它继续留在原来的非香港出口（AI 分流的意义所在）。
///
/// 失败只记日志：未开启 AI 分流（或池内全是香港节点）时配置里根本没有 AI 组，
/// 内核返回 404 属正常情况，不能因此让换线整体失败。
async fn sync_ai_selection(node: &str, api_port: u16, api_secret: &str) {
    if vane_config_ir::mihomo::name_is_hk(node) {
        return;
    }
    if let Err(error) = crate::connections::switch_ai(node, api_port, api_secret).await {
        tracing::debug!(target: "connect", "同步 AI 组失败（可能未启用 AI 分流）: {error}");
    }
}

/// 在当前配置的候选池里换到第一个探测成功的节点。
///
/// 返回 `Ok(None)` 表示状态已变化（别人先换了、切手动、代理停止），本次不写出口。
///
/// 锁纪律：探测全部在 lifecycle 之外进行；只有「重验 + 一次切换写入」进
/// `try_lock` 临界区——绝不排队等锁（排队意味着自动换线会拖住用户的连接/断开）。
pub(crate) async fn failover_to_candidate(
    state: &AppState,
    trigger: &FailoverTrigger,
) -> Result<Option<String>, FailoverError> {
    let Some(plan) = state.active_plan.lock().await.clone() else {
        return Err(FailoverError::Failed("代理已停止".into()));
    };
    if plan.routing_mode == RoutingMode::Direct {
        return Ok(None);
    }
    let mode = crate::selection::load(&state.db).map_err(FailoverError::Failed)?;
    if mode.mode != "auto" {
        return Ok(None);
    }

    // 控制器是唯一事实源：以它回报的 now 为准，而不是本地缓存的 node_name。
    let group = crate::connections::proxy_group(plan.api_port, &plan.api_secret)
        .await
        .map_err(FailoverError::Failed)?;
    let current = group.now.clone();
    let summaries = load_summaries(state).await.map_err(FailoverError::Failed)?;

    let mut candidates: Vec<(i64, String, Option<u32>, String)> = plan
        .pool
        .iter()
        .filter(|member| {
            member.name != current && group.all.iter().any(|name| name == &member.name)
        })
        .filter_map(|member| {
            let summary = summaries.iter().find(|summary| {
                summary.alive
                    && summary.fingerprint == member.fingerprint
                    && !crate::selection::recently_failed(summary)
            })?;
            Some((
                member.id,
                member.name.clone(),
                summary.latency_ms,
                member.fingerprint.clone(),
            ))
        })
        .collect();
    if candidates.is_empty() {
        return Err(FailoverError::Exhausted);
    }
    // 节点级熔断：窗口内的候选一律不试。窗口现在是 30 分钟，过期后自动半开；
    // 若当前池全在窗口内，直接交给扩池——扩池同样排除这些节点，避免
    // 「刚判定失败 → 立刻从延迟缓存里选回来」的循环。
    candidates.retain(|(_, _, _, fingerprint)| !state.node_health.is_open(fingerprint));
    if candidates.is_empty() {
        return Err(FailoverError::Exhausted);
    }
    // 延迟已知的优先，未知的排最后；同延迟按 id 保证确定性。
    candidates.sort_by_key(|(id, _, latency, _)| (latency.is_none(), latency.unwrap_or(0), *id));

    // 探测在锁外逐个进行：任一目标成功立即返回，不阻塞连接/断开。
    let mut dead: Vec<i64> = Vec::new();
    let mut probes: Vec<CandidateProbe> = Vec::new();
    for (member_id, name, _, fingerprint) in &candidates {
        match probe_alive(name, plan.api_port, &plan.api_secret).await {
            Ok(latency) => {
                state.node_health.record_success(fingerprint);
                probes.push(CandidateProbe::alive(*member_id, name.clone(), latency));
            }
            Err(error) if error.is_node_failure() => {
                tracing::debug!(target: "connect", "候选 {name} 探测失败，跳过: {error}");
                probes.push(CandidateProbe::failed(
                    *member_id,
                    name.clone(),
                    error.label(),
                ));
                if state.node_health.record_failure(fingerprint) {
                    tracing::info!(
                        target: "connect",
                        "候选 {name} 连续探测失败，{}s 内不再进入候选池",
                        crate::node_health::OPEN_FOR.as_secs()
                    );
                }
                dead.push(*member_id);
                continue;
            }
            Err(error) => {
                probes.push(CandidateProbe::failed(
                    *member_id,
                    name.clone(),
                    error.label(),
                ));
                tracing::warn!(
                    target: "connect",
                    reason = %trigger.reason,
                    failures = trigger.failures,
                    candidates = %candidate_summary(&probes),
                    "候选探测中止（{}）", error.label()
                );
                return Err(FailoverError::Failed(error.to_string()));
            }
        }

        // 探测成功。先在锁外确认出口仍然是我们出发时的那个，再进短临界区写入。
        // 有人先动了出口（手动切换 / 订阅刷新 / 另一路换线）就不覆盖。
        let now = crate::connections::proxy_now(plan.api_port, &plan.api_secret)
            .await
            .map_err(FailoverError::Failed)?;
        if now != current {
            return Ok(None);
        }

        let Ok(_lifecycle) = state.lifecycle.try_lock() else {
            // 有连接/断开正在进行：本轮放弃，10s 后策略巡检会再试。
            return Ok(None);
        };
        // 临界区内二次校验：运行实例必须还是出发时的那个（api_secret 每次连接
        // 随机生成，等价于会话代次），模式与选路也必须没变。
        let Some(latest) = state.active_plan.lock().await.clone() else {
            return Ok(None);
        };
        if latest.api_port != plan.api_port
            || latest.api_secret != plan.api_secret
            || latest.routing_mode == RoutingMode::Direct
            || crate::selection::load(&state.db)
                .map(|selection| selection.mode != "auto")
                .unwrap_or(false)
        {
            return Ok(None);
        }
        crate::connections::switch_proxy_confirmed(name, latest.api_port, &latest.api_secret)
            .await
            .map_err(FailoverError::Failed)?;
        sync_ai_selection(name, latest.api_port, &latest.api_secret).await;

        let old_latency = plan
            .pool
            .iter()
            .find(|member| member.name == current)
            .and_then(|member| {
                summaries
                    .iter()
                    .find(|summary| summary.fingerprint == member.fingerprint)
            })
            .and_then(|summary| summary.latency_ms);
        let winner_latency = probes.iter().rev().find_map(|probe| probe.latency_ms);
        let latency_delta = match (old_latency, winner_latency) {
            (Some(old), Some(new)) => Some(i64::from(new) - i64::from(old)),
            _ => None,
        };

        let mut next: ActivePlan = latest;
        next.node_id = Some(*member_id);
        next.node_name = Some(name.clone());
        *state.active_plan.lock().await = Some(next);
        let event = SwitchEvent::new(trigger.reason, Some(current.clone()), name.clone())
            .cause(trigger.failure_started_at, trigger.failures)
            .latency_delta(latency_delta)
            .candidates(probes);
        log_switch(trigger, &current, name, &event.candidates);
        state.proxy_state.record_switch(event);
        return Ok(Some(name.clone()));
    }

    // 候选都在内核侧探测失败：交给调用方扩展候选池（并排除这批节点）。
    tracing::info!(
        target: "connect",
        reason = %trigger.reason,
        failures = trigger.failures,
        candidates = %candidate_summary(&probes),
        "候选全部探测失败，准备扩展候选池"
    );
    Err(FailoverError::CandidatesDead(dead))
}

/// 池内候选全部不可用：重新选池并热加载配置，内核 PID 保持不变。
///
/// `dead` 是刚刚探测失败的候选 id：选池时连同当前节点一起排除，避免新池
/// 原地选中同一批节点（延迟缓存里它们看起来仍是最“优”的）。
///
/// 这里必须用 `PUT /configs`，不能走 `super::session::replace_locked`——后者会停掉内核，
/// 用户感知是整机断网，而换线本应只是换一条出口。
///
/// 锁纪律（三段式）：摘要/选池/水合/生成配置/写盘这些本地工作与热加载、逐候选探测
/// 这些网络 I/O 全部在 lifecycle 之外进行——旧实现整函数持锁十几秒，会把用户的
/// 连接/断开全部堵住。只有最后的提交进短暂临界区；期间运行实例变了就放弃
/// （内核已被替换，本次换线的目标已经不存在）。
pub(crate) async fn refresh_pool_for_failover(
    state: &AppState,
    dead: &[i64],
    trigger: &FailoverTrigger,
) -> Result<String, PoolRefreshError> {
    // 阶段 0（短锁）：快照运行计划并校验模式。
    let Some(plan) = state.active_plan.lock().await.clone() else {
        return Err(PoolRefreshError::Aborted("代理已停止".into()));
    };
    if plan.routing_mode == RoutingMode::Direct {
        return Err(PoolRefreshError::Aborted("直连模式不换线".into()));
    }
    if crate::selection::load(&state.db)
        .map_err(PoolRefreshError::Failed)?
        .mode
        != "auto"
    {
        return Err(PoolRefreshError::Aborted("手动模式不换线".into()));
    }

    let driver: Arc<dyn KernelDriver> = state
        .km
        .driver("mihomo")
        .map_err(|e| PoolRefreshError::Failed(e.to_string()))?;
    let summaries = load_summaries(state)
        .await
        .map_err(PoolRefreshError::Failed)?;
    let selection = crate::selection::Selection {
        mode: "auto".into(),
        node_id: None,
    };
    let mut exclude: Vec<i64> = plan.node_id.into_iter().collect();
    exclude.extend(dead.iter().copied());
    // 节点级熔断：dead 已包含刚失败的节点；再排除仍在窗口内的其它节点。
    // 与旧实现的差别：即使排除后没有候选，也不再「保留原样」把坏节点选回来；
    // 宁可返回 Exhausted 让策略慢重试，等窗口过期后半开。
    let open = state.node_health.open_fingerprints();
    if !open.is_empty() {
        exclude.extend(
            summaries
                .iter()
                .filter(|summary| open.contains(&summary.fingerprint))
                .map(|summary| summary.id),
        );
    }
    // 订阅刷新后的主动探测失败也在这里排除（数据库 probed_at 跨重启有效）。
    exclude.extend(
        summaries
            .iter()
            .filter(|summary| crate::selection::recently_failed(summary))
            .map(|summary| summary.id),
    );
    let pool = crate::selection::choose_pool(
        &selection,
        &summaries,
        |protocol| driver.capabilities().supports(protocol),
        None,
        &exclude,
    )
    .map_err(PoolRefreshError::Exhausted)?;
    if pool.is_empty() {
        return Err(PoolRefreshError::Exhausted("没有其它可用线路".into()));
    }
    let hydrated = hydrate_pool(state, &pool, false)
        .await
        .map_err(PoolRefreshError::Failed)?;
    let nodes: Vec<ProxyNode> = hydrated.iter().map(|(_, node)| node.clone()).collect();
    let members: Vec<PoolMember> = hydrated.into_iter().map(|(member, _)| member).collect();
    if members.is_empty() {
        return Err(PoolRefreshError::Failed(
            "没有可用线路：候选配置均不合法".into(),
        ));
    }

    // 阶段 1（锁外）：生成配置、写盘、热加载。
    let ports = build_port_plan(state, &plan)
        .await
        .map_err(PoolRefreshError::Failed)?;
    let outcome = driver
        .generate_config(&nodes, &ports)
        .await
        .map_err(|e| PoolRefreshError::Failed(format!("{e:#}")))?;
    let payload = serde_yaml::to_string(&outcome.config)
        .map_err(|e| PoolRefreshError::Failed(e.to_string()))?;
    crate::connections::hot_reload(&payload, plan.api_port, &plan.api_secret)
        .await
        .map_err(PoolRefreshError::Failed)?;
    invalidate_probes();
    // 热加载成功才计代次：紧接着的提交会用它确认「内核里最后一份配置确实是本轮的」。
    let epoch_after = state
        .config_epoch
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        + 1;

    // 阶段 2（锁外）：热加载会把 `PROXY.now` 重置为组内第一个成员（实测）。
    // 新池可能也全是坏的：逐个用内核探测，第一个通的才写出口。
    let mut selected = None;
    let mut selected_latency: Option<u32> = None;
    let mut probes: Vec<CandidateProbe> = Vec::new();
    for member in &members {
        let alive = match probe_alive(&member.name, plan.api_port, &plan.api_secret).await {
            Ok(latency) => {
                state.node_health.record_success(&member.fingerprint);
                probes.push(CandidateProbe::alive(
                    member.id,
                    member.name.clone(),
                    latency,
                ));
                selected_latency = Some(latency);
                true
            }
            Err(error) if error.is_node_failure() => {
                probes.push(CandidateProbe::failed(
                    member.id,
                    member.name.clone(),
                    error.label(),
                ));
                tracing::debug!(target: "connect", "新池成员 {} 探测失败: {error}", member.name);
                if state.node_health.record_failure(&member.fingerprint) {
                    tracing::info!(
                        target: "connect",
                        "新池成员 {} 连续探测失败，{}s 内不再进入候选池",
                        member.name,
                        crate::node_health::OPEN_FOR.as_secs()
                    );
                }
                false
            }
            Err(error) => {
                probes.push(CandidateProbe::failed(
                    member.id,
                    member.name.clone(),
                    error.label(),
                ));
                tracing::warn!(
                    target: "connect",
                    reason = "pool-exhausted",
                    failures = trigger.failures,
                    candidates = %candidate_summary(&probes),
                    "新池探测中止（{}）", error.label()
                );
                return Err(PoolRefreshError::Failed(error.to_string()));
            }
        };
        if !alive {
            continue;
        }
        if crate::connections::proxy_now(plan.api_port, &plan.api_secret)
            .await
            .map_err(PoolRefreshError::Failed)?
            != member.name
        {
            crate::connections::switch_proxy_confirmed(
                &member.name,
                plan.api_port,
                &plan.api_secret,
            )
            .await
            .map_err(PoolRefreshError::Failed)?;
        }
        sync_ai_selection(&member.name, plan.api_port, &plan.api_secret).await;
        selected = Some(member.clone());
        break;
    }

    // 阶段 3（短临界区）：提交。期间运行实例变化（重连/停止）就放弃——
    // 内核已被替换，本次换线的目标已经不存在。
    let _lifecycle = state.lifecycle.lock().await;
    let Some(latest) = state.active_plan.lock().await.clone() else {
        return Err(PoolRefreshError::Aborted("代理已停止，本次换线作废".into()));
    };
    if latest.api_port != plan.api_port || latest.api_secret != plan.api_secret {
        return Err(PoolRefreshError::Aborted("代理已重连，本次换线作废".into()));
    }
    // 代次不是本轮刚写的那份：期间有一次别的热加载落地（设置/规则/DoH），
    // 内核当前运行的配置与本轮计划已不对应，写入计划只会制造「内核 A、计划 B」。
    if state.config_epoch.load(std::sync::atomic::Ordering::SeqCst) != epoch_after {
        return Err(PoolRefreshError::Aborted(
            "配置在换线期间被重新加载，本次换线作废".into(),
        ));
    }
    // 确认内核确实加载了本轮配置后，才写「当前生效配置」。
    super::enhance::write_runtime_config(state, &outcome.config);
    // 全部候选探测失败时也要把 plan 同步成内核刚加载的新池（出口停留在组内
    // 第一个成员），否则留下「旧池 + 新配置」组合，下次拿旧池去匹配 group.all
    // 永远匹配不上、反复触发热加载。
    let fallback = members
        .first()
        .cloned()
        .ok_or_else(|| PoolRefreshError::Failed("没有可用线路：候选配置均不合法".into()))?;
    let chosen = selected.clone().unwrap_or(fallback);
    let mut next = latest;
    next.node_id = Some(chosen.id);
    next.node_name = Some(chosen.name.clone());
    next.pool = members.clone();
    next.subscription_id = summaries
        .iter()
        .find(|summary| summary.id == chosen.id)
        .and_then(|summary| summary.subscription_id);
    *state.active_plan.lock().await = Some(next);
    let old_latency = plan
        .node_id
        .and_then(|id| summaries.iter().find(|summary| summary.id == id))
        .and_then(|summary| summary.latency_ms);
    let latency_delta = match (old_latency, selected_latency) {
        (Some(old), Some(new)) => Some(i64::from(new) - i64::from(old)),
        _ => None,
    };
    let summary = candidate_summary(&probes);
    let event = SwitchEvent::new(
        "pool-exhausted",
        plan.node_name.clone(),
        chosen.name.clone(),
    )
    .cause(trigger.failure_started_at, trigger.failures)
    .latency_delta(latency_delta)
    .candidates(probes);
    state.proxy_state.record_switch(event);
    if let Some(selected) = selected {
        tracing::warn!(
            target: "connect",
            from = ?plan.node_name,
            to = %selected.name,
            failures = trigger.failures,
            failure_started_at = ?trigger.failure_started_at,
            candidates = %summary,
            "候选池已耗尽，已热加载新池并换到 {}（内核未重启）",
            selected.name
        );
        Ok(selected.name)
    } else {
        tracing::warn!(
            target: "connect",
            from = ?plan.node_name,
            to = %chosen.name,
            failures = trigger.failures,
            failure_started_at = ?trigger.failure_started_at,
            candidates = %summary,
            "热加载的新池（{} 个成员）全部探测失败，出口停留在组内第一个成员",
            members.len()
        );
        // 已经把内核与计划都换成新池，但一条可用线路都没有：这是节点侧不可用，
        // 交给策略慢重试。用“本机网络”口径（Unavailable）会让本机长期离线时
        // 每 30 秒热加载一次配置。
        Err(PoolRefreshError::Exhausted(format!(
            "{NO_USABLE_CANDIDATE}（已扩展到 {} 条其它线路）",
            members.len()
        )))
    }
}

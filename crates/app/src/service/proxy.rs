//! 内核启停编排（设计文档 §4.3）。
//!
//! 单活模式：一次只运行一个 mihomo 实例，一个本地 mixed 入站端口。
//! [`start_single_locked`] 是启动事务的核心：选节点 → 水合 → 生成配置 →
//! 校验 → `replace_locked` 换实例 → 接管系统代理；任何一步失败都把状态
//! 恢复到启动前。命令层、托盘菜单、自动连接共用这里。

use crate::connect_timing::ConnectTiming;
use crate::error::CommandResult;
use crate::state::{ActivePlan, AppState, PoolMember, StartIntent, StartStamp};
use crate::switch::SwitchEvent;
use std::sync::Arc;
use vane_config_ir::{ProxyNode, RoutingMode};
use vane_core_manager::{KernelDriver, PortPlan};
use vane_storage::nodes::{GetNodeError, NodeLoadErrorKind, NodeRepository, NodeSummary};

use super::kernel::validate_start;
use super::rules::load_custom_rules;
use super::session;

// 自动模式最多尝试 4 个当前节点候选；候选池本身仍只水合少量节点，
// 避免凭据缺失时过早放弃，也避免遍历整份订阅的凭据。
const HYDRATE_ATTEMPTS: usize = 4;

/// 启动参数（自动模式现场测速 / 优先节点 / 排除节点）。
pub struct NodePick {
    /// 自动模式是否现场测 TCP 延迟。切换路由时跳过，避免为了换规则把全部节点再测一遍。
    pub probe: bool,
    /// 仍然有效时优先使用该节点。
    pub preferred: Option<i64>,
    /// 自动模式跳过这些节点（刚刚入口失败的节点）。
    pub exclude: Vec<i64>,
}

impl Default for NodePick {
    fn default() -> Self {
        Self {
            probe: true,
            preferred: None,
            exclude: Vec::new(),
        }
    }
}

/// 启动失败后的统一回滚：停掉半启动状态并恢复系统代理原值。
pub(crate) async fn rollback_start(state: &AppState, error: String) -> String {
    tracing::warn!("启动回滚: {}", crate::diagnostics::redact(&error));
    let message = format!("{error}；代理当前未运行，请重新点击连接");
    match session::stop_locked(state).await {
        Ok(()) => message,
        Err(cleanup) => format!("{message}；恢复系统代理失败: {}", cleanup.message),
    }
}

/// 读取 DoH 优选当前主备，转成配置生成器需要的形态（未探测过则为空，沿用默认）。
pub(crate) async fn current_doh(state: &AppState) -> vane_config_ir::mihomo::DohNameservers {
    let endpoints = state.doh.lock().await.endpoints();
    vane_config_ir::mihomo::DohNameservers {
        foreign: endpoints.foreign,
        cn: endpoints.cn,
    }
}

/// 热加载当前运行配置（SM-4，不重启内核）：按 active_plan 重新水合候选池、以最新
/// 设置生成配置、`PUT /configs`，再恢复当前节点。用于 strict-route / DoH 这类只改
/// 配置项的变更。当前节点水合失败则中止——配置变更不应悄悄改出口 IP；候选失败只剔除。
/// 热加载失败保留旧配置。调用方须持 `lifecycle` 锁串行化。
pub(crate) async fn reload_config(state: &AppState) -> Result<(), String> {
    let plan = state
        .active_plan
        .lock()
        .await
        .clone()
        .ok_or("代理未运行，无法热加载")?;
    let selected_id = plan.node_id.ok_or("运行计划缺少当前节点")?;

    // 当前节点排最前：热加载后 mihomo 把 PROXY.now 重置为组内第一个成员，
    // 排最前即保住出口 IP 不变。并行水合：当前必须成功，候选尽力而为。
    let ids: Vec<i64> = std::iter::once(selected_id)
        .chain(
            plan.pool
                .iter()
                .map(|m| m.id)
                .filter(|id| *id != selected_id),
        )
        .collect();
    let loaded = super::failover::hydrate_records(state, &ids).await;
    let mut nodes: Vec<ProxyNode> = Vec::new();
    for (idx, result) in loaded.into_iter().enumerate() {
        match result {
            Ok(record) => nodes.push(record.node),
            Err(_) if idx == 0 => {
                return Err("当前节点凭据缺失或已删除，请重新连接后再改设置".to_string());
            }
            Err(_) => {} // 候选尽力而为，失败只剔除
        }
    }

    // 配置增强：订阅原样模式 / IPv6。全局 Merge 不再叠加。
    let ports = super::failover::build_port_plan(state, &plan).await?;
    let driver = state.km.driver("mihomo").map_err(|e| e.to_string())?;
    let outcome = driver
        .generate_config(&nodes, &ports)
        .await
        .map_err(|e| format!("{e:#}"))?;
    let first_name = outcome.config["proxy-groups"][0]["proxies"][0]
        .as_str()
        .ok_or("生成配置缺少策略组")?
        .to_string();
    let payload = serde_yaml::to_string(&outcome.config).map_err(|e| e.to_string())?;
    crate::connections::hot_reload(&payload, plan.api_port, &plan.api_secret).await?;
    super::failover::invalidate_probes();
    // 配置已经换掉就先计代次：即使后面的选择确认失败，内核里的配置也不再是旧的，
    // 并发的换线提交必须能看见这次变化。
    state
        .config_epoch
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    // 热加载会重置选择：校验并恢复当前节点（与启动路径 confirm_selection 同口径）。
    if crate::connections::proxy_now(plan.api_port, &plan.api_secret).await? != first_name {
        crate::connections::switch_proxy_confirmed(&first_name, plan.api_port, &plan.api_secret)
            .await?;
    }
    // 确认内核真的用上了这份配置，再写「当前生效配置」：失败时诊断页不应展示
    // 一份内核并未加载的配置。
    super::enhance::write_runtime_config(state, &outcome.config);
    tracing::info!(
        target: "connect",
        "配置已热加载：strict_route={}, 节点={first_name}",
        ports.strict_route
    );
    Ok(())
}

/// 供 Tauri 命令与托盘菜单共用的单活启动逻辑。
pub async fn start_proxy_inner(
    state: &AppState,
    kernel_id: &str,
    tun: bool,
) -> CommandResult<String> {
    let routing = crate::routing::load(&state.db)?;
    start_proxy_with_mode(state, kernel_id, tun, routing).await
}

/// 带路由模式的启动入口（命令层与托盘共用）。
pub async fn start_proxy_with_mode(
    state: &AppState,
    kernel_id: &str,
    tun: bool,
    routing: RoutingMode,
) -> CommandResult<String> {
    const START_DEDUPE_WINDOW: std::time::Duration = std::time::Duration::from_secs(3);

    let _ = kernel_id;
    let pick = NodePick::default();
    let intent = StartIntent {
        tun,
        routing,
        probe: pick.probe,
        preferred: pick.preferred,
        exclude: pick.exclude.clone(),
    };
    // 连接请求在 gate 上串行化：重复点击/自动连接与手动连接撞车时，后到者
    // 等前一个完成，然后在短窗口内直接复用结果，不再停一次内核。
    let _gate = state.start_gate.lock().await;
    {
        let last = state.last_start.lock().await;
        if let Some(last) = last.as_ref() {
            if last.intent == intent
                && last.at.elapsed() < START_DEDUPE_WINDOW
                && state.active_plan.lock().await.is_some()
            {
                tracing::info!(
                    target: "connect",
                    "忽略重复启动请求（{}ms 内相同参数）",
                    last.at.elapsed().as_millis()
                );
                return Ok(last.message.clone());
            }
        }
    }
    let result = session::apply(state, tun, routing, pick).await;
    if let Ok(message) = &result {
        *state.last_start.lock().await = Some(StartStamp {
            intent,
            at: std::time::Instant::now(),
            message: message.clone(),
        });
    }
    result
}

pub async fn stop_proxy_inner(state: &AppState) -> CommandResult<()> {
    session::stop(state).await
}

/// 切换路由模式：保存偏好 → 连接中按新路由重启（尽量留在当前节点）→
/// 失败回滚路由偏好。运行实例由启动事务负责恢复。
pub(crate) async fn set_routing_mode_inner(state: &AppState, mode: &str) -> Result<String, String> {
    let routing = crate::routing::parse(mode)?;
    let _lifecycle = state.lifecycle.lock().await;
    let previous = crate::routing::load(&state.db)?;
    if previous == routing {
        return Ok(format!("当前已是{}", routing.label()));
    }
    crate::routing::save(&state.db, routing)?;
    let plan = state.active_plan.lock().await.clone();
    let Some(plan) = plan else {
        return Ok(format!("已切换为{}", routing.label()));
    };
    let apply = start_single_locked(
        state,
        &plan.kernel_ids[0],
        plan.tun,
        routing,
        NodePick {
            probe: false,
            preferred: plan.node_id,
            exclude: Vec::new(),
        },
    )
    .await;
    match apply {
        Ok(message) => Ok(message),
        Err(error) => match crate::routing::save(&state.db, previous) {
            Ok(()) => Err(error),
            Err(rollback) => Err(format!("{error}；恢复路由偏好失败: {rollback}")),
        },
    }
}

/// 「一批节点刚从库里消失（删除/禁用）」的统一处置。
///
/// 当前线路不在消失集合里时无事可做；命中时立即换线（尽力留在自动模式的可用节点上）：
/// 成功且原本接管着系统代理则重新接管，没有可用线路则回滚停止。
/// 调用方负责把结果翻译成各自的界面文案（删除订阅/禁用订阅/删除节点的措辞不同）。
pub(crate) enum FailoverAway {
    /// 当前线路不在消失集合里，无需换线。
    NotActive,
    /// 已换到新线路（携带新节点名）。
    Switched(String),
    /// 没有其它可用线路，代理已停止（携带回滚说明）。
    Stopped(String),
}

pub(crate) async fn failover_away_from_nodes(state: &AppState, hidden: &[i64]) -> FailoverAway {
    let plan = state.active_plan.lock().await.clone();
    let active_hidden = plan
        .as_ref()
        .is_some_and(|p| p.node_id.is_some_and(|id| hidden.contains(&id)));
    if !active_hidden {
        return FailoverAway::NotActive;
    }
    let plan = plan.expect("active_hidden 蕴含 plan 存在");
    let _lifecycle = state.lifecycle.lock().await;
    let proxy_was_owned = crate::proxy_settings::is_owned(&state.db).unwrap_or(false);
    match start_single_locked(
        state,
        "mihomo",
        plan.tun,
        plan.routing_mode,
        NodePick::default(),
    )
    .await
    {
        Ok(_) => {
            if proxy_was_owned {
                match crate::ports::load(&state.db) {
                    Ok(port) => {
                        if let Err(error) = crate::proxy_settings::enable(
                            &state.db,
                            &super::enhance::sysproxy_bypass(&state.db),
                            port,
                        ) {
                            tracing::warn!("换线后接管系统代理失败: {error}");
                        }
                    }
                    Err(error) => tracing::warn!("换线后读取代理端口失败: {error}"),
                }
            }
            let name = state
                .active_plan
                .lock()
                .await
                .as_ref()
                .and_then(|p| p.node_name.clone())
                .unwrap_or_else(|| "其他线路".to_string());
            // 节点删除/订阅停用也是“换线”：记录原因与旧出口，便于和自动故障切换区分。
            state.proxy_state.record_switch(SwitchEvent::new(
                "node-removed",
                plan.node_name.clone(),
                name.clone(),
            ));
            FailoverAway::Switched(name)
        }
        Err(error) => {
            let detail = rollback_start(state, error).await;
            FailoverAway::Stopped(detail)
        }
    }
}

pub(crate) async fn start_single_locked(
    state: &AppState,
    _kernel_id: &str,
    tun: bool,
    routing: RoutingMode,
    pick: NodePick,
) -> Result<String, String> {
    // 只使用 mihomo：智能分流、DNS 和测速都建在这一套配置上。
    let kernel_id = "mihomo";
    let mut timing = ConnectTiming::start();
    // 已持 lifecycle：若后台启动清理还没跑，由首次连接先做一次残留清理。
    session::finish_startup_cleanup_locked(state).await;
    if tun {
        // TUN 需要管理员权限：内核交给提权助手托管。助手没起来时顺手弹一次 UAC，
        // 用户授权后直接继续连接，不需要先回设置页再点一次「连接」。
        state.tun_host.ensure_ready().await?;
    }
    let port = crate::ports::load(&state.db)?;
    let replacing = state.active_plan.lock().await.is_some();
    let takeover = if replacing {
        crate::proxy_settings::is_owned(&state.db)?
    } else {
        crate::proxy_settings::auto_on_connect(&state.db)
    };

    tracing::info!("启动代理：正在读取节点，内核={kernel_id}, tun={tun}");
    // 只读元数据（不碰钥匙串）：2000 条订阅也只是一次 SQL + 反序列化。
    let db = state.db.clone();
    let secrets = state.secrets.clone();
    let loading = tokio::task::spawn_blocking(move || {
        NodeRepository::new(&db, &*secrets).list_node_summaries(None, true)
    });
    let mut summaries = tokio::time::timeout(std::time::Duration::from_secs(15), loading)
        .await
        .map_err(|_| "读取节点列表超时，请检查数据库是否可用".to_string())?
        .map_err(|e| format!("读取节点任务失败: {e}"))?
        .map_err(|e| format!("读取节点失败: {e:#}"))?;
    timing.mark_read_meta();
    let selection = crate::selection::load(&state.db)?;
    // 自动模式才现场测速；切换路由/回滚路径跳过，避免为了换规则把候选再测一遍。
    if pick.probe && selection.mode != "manual" {
        let before: Vec<Option<u32>> = summaries.iter().map(|summary| summary.latency_ms).collect();
        let probed = crate::selection::warm_candidates(&mut summaries, pick.preferred).await?;
        remember_probe_results(state, &before, &summaries, &probed).await;
    }
    timing.mark_select();
    let driver = state.km.driver(kernel_id).map_err(|e| e.to_string())?;

    // 只水合选中的节点。凭据缺失时自动模式换下一个，手动模式直接报错。
    let picked = pick_selected_record(
        state,
        &selection,
        &summaries,
        &driver,
        pick.preferred,
        &pick.exclude,
        HydrationRetry {
            attempts_left: HYDRATE_ATTEMPTS,
            attempted: 0,
            credential_missing: 0,
        },
    )
    .await;
    let (selected_id, selected_name, pool_nodes, _skipped, pool) = match picked {
        Ok(picked) => {
            timing.mark_hydrate();
            // picked.3 = 自动模式因凭据缺失跳过的线路数
            timing.skipped_credential(picked.3);
            picked
        }
        Err(error) => {
            timing.log_failure("select", &error);
            return Err(error);
        }
    };
    let nodes = pool_nodes;
    let pool_names: Vec<&str> = nodes.iter().map(|n| n.name.as_str()).collect();
    tracing::info!(
        "启动代理：选择节点 {selected_name}（候选池 {} 个：{}），模式={}",
        nodes.len(),
        pool_names.join(" / "),
        selection.mode
    );
    let api_port = crate::connections::controller_port(port);
    let api_secret = crate::connections::controller_secret();
    // 当前节点所属订阅：订阅原样模式要用它的策略组与规则。
    let subscription_id = summaries
        .iter()
        .find(|summary| summary.id == selected_id)
        .and_then(|summary| summary.subscription_id);
    // 配置增强：订阅原样模式 / IPv6。全局 Merge 不再叠加。
    let enhancements = super::enhance::build_enhancements(state, subscription_id);
    let ports = PortPlan {
        mixed_in_port: port,
        clash_api_port: Some(api_port),
        clash_api_secret: Some(api_secret.clone()),
        tun,
        mode: routing,
        geo_available: true,
        rules: load_custom_rules(&state.db),
        strict_route: super::prefs::strict_route_enabled(&state.db),
        doh: current_doh(state).await,
        passthrough: enhancements.passthrough,
        merge: None,
        ipv6: enhancements.ipv6,
        ai_non_hk: enhancements.ai_non_hk,
        dns_compat: enhancements.dns_compat,
    };
    let generated = validate_start(state, kernel_id, &nodes, &ports).await?;
    let pool: Vec<_> = pool
        .into_iter()
        .filter(|member| !generated.skipped.contains(&member.name))
        .collect();
    let selected = pool.first().ok_or("没有可用线路：候选配置均不合法")?;
    if selection.mode == "manual" && selected.id != selected_id {
        return Err("手动节点配置不合法，请更新该线路后重试".into());
    }
    let selected_id = selected.id;
    let selected_name = selected.name.clone();
    timing.mark_config();
    let plan = ActivePlan {
        kernel_ids: vec![kernel_id.to_owned()],
        tun,
        port,
        api_port,
        api_secret: api_secret.clone(),
        routing_mode: routing,
        node_id: Some(selected_id),
        node_name: Some(selected_name.clone()),
        subscription_id,
        pool,
    };
    let report = match session::replace_locked(state, &nodes, &ports, plan).await {
        Ok(report) => {
            timing.apply_start_report(&report);
            // 连接成功后才写「当前生效配置」：失败前写会让诊断页展示一份没有生效的配置。
            super::enhance::write_runtime_config(state, &generated.config);
            state
                .config_epoch
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            report
        }
        Err(error) => {
            timing.log_failure("spawn", &error);
            return Err(error);
        }
    };
    let proxy_note = if takeover {
        match crate::proxy_settings::enable(
            &state.db,
            &super::enhance::sysproxy_bypass(&state.db),
            port,
        ) {
            Ok(()) => format!("；系统代理已接管 127.0.0.1:{port}"),
            Err(e) => {
                tracing::warn!("接管系统代理失败: {e}");
                format!("；系统代理未接管：{e}")
            }
        }
    } else {
        String::new()
    };
    let mut message = format!("已连接 {selected_name}");
    if report.skipped > 0 {
        message.push_str(&format!("，{} 条线路暂不支持", report.skipped));
    }
    match proxy_note.as_str() {
        "" => {}
        note if note.contains("未接管") => {
            message.push_str("。系统代理没有打开，可在首页「接管」或「设置」里开启")
        }
        _ => message.push_str("。系统代理已开启"),
    }
    timing.log_success(&selected_name);
    Ok(message)
}

/// 在摘要列表上选出候选池（当前节点 + 3 个候选），并水合整个池。
///
/// 凭据缺失时：自动模式跳过该节点、换下一个（最多 [`HYDRATE_ATTEMPTS`] 次）；
/// 手动模式不悄悄换线，直接返回含「凭据缺失」的错误，由 `classify_start` 归到
/// `CREDENTIAL_MISSING`。
///
/// 返回 (当前节点 id, 当前节点名, 池内全部 ProxyNode（当前排最前）, 凭据跳过数)。
fn hydration_failure_message(
    summaries: &[NodeSummary],
    driver: &Arc<dyn KernelDriver>,
    tried: &[i64],
    attempted: usize,
    credential_missing: usize,
) -> String {
    let remaining = summaries
        .iter()
        .filter(|summary| {
            summary.alive
                && !tried.contains(&summary.id)
                && summary
                    .protocol_kind
                    .is_some_and(|protocol| driver.capabilities().supports(protocol))
        })
        .count();
    let other_failures = attempted.saturating_sub(credential_missing);
    let reason = if other_failures == 0 {
        format!("{credential_missing} 条线路凭据缺失")
    } else {
        format!("{credential_missing} 条凭据缺失、{other_failures} 条读取失败")
    };
    format!(
        "没有可用线路：已尝试 {attempted} 条（{reason}），仍有 {remaining} 条符合条件的线路未尝试；请在订阅页更新线路后重试"
    )
}

#[derive(Clone, Copy)]
struct HydrationRetry {
    attempts_left: usize,
    attempted: usize,
    credential_missing: usize,
}

async fn pick_selected_record(
    state: &AppState,
    selection: &crate::selection::Selection,
    summaries: &[NodeSummary],
    driver: &Arc<dyn KernelDriver>,
    preferred: Option<i64>,
    exclude: &[i64],
    retry: HydrationRetry,
) -> Result<(i64, String, Vec<ProxyNode>, usize, Vec<PoolMember>), String> {
    let manual = selection.mode == "manual";
    let mut tried = exclude.to_vec();
    let mut skipped = 0usize;

    // 节点级熔断：窗口内的节点不进候选池。手动模式尊重用户指定；若排除后
    // 没有任何可用候选，则放弃排除——宁可半开试一次，也不能无池可用。
    if !manual {
        let open = state.node_health.open_fingerprints();
        if !open.is_empty() {
            let supports =
                |kind: vane_config_ir::ProtocolKind| driver.capabilities().supports(kind);
            let has_candidate = summaries.iter().any(|summary| {
                summary.alive
                    && !tried.contains(&summary.id)
                    && summary.protocol_kind.is_some_and(supports)
                    && !open.contains(&summary.fingerprint)
            });
            if has_candidate {
                tried.extend(
                    summaries
                        .iter()
                        .filter(|summary| open.contains(&summary.fingerprint))
                        .map(|summary| summary.id),
                );
            }
        }
    }

    // 先用 choose_pool 选好整池（当前 + 候选），再逐个水合
    let pool = crate::selection::choose_pool(
        selection,
        summaries,
        |protocol| driver.capabilities().supports(protocol),
        preferred,
        &tried,
    )?;

    // 水合池内所有节点（并行）：当前必须成功，候选尽力而为。
    // 语义保持不变：NotFound / 凭据缺失 / 其它错误三类按位置与模式分别处理。
    let ids: Vec<i64> = pool.iter().map(|summary| summary.id).collect();
    let loaded = super::failover::hydrate_records(state, &ids).await;

    let mut hydrated: Vec<ProxyNode> = Vec::new();
    let mut members = Vec::new();
    let mut current_id = 0i64;
    let mut current_name = String::new();

    for (idx, (summary, loaded)) in pool.iter().zip(loaded).enumerate() {
        let id = summary.id;
        let name = summary.name.clone();

        match loaded {
            Ok(record) => {
                if idx == 0 {
                    current_id = record.id;
                    current_name = record.node.name.clone();
                }
                members.push(PoolMember {
                    id: record.id,
                    fingerprint: record.fingerprint,
                    name: record.node.name.clone(),
                });
                hydrated.push(record.node);
            }
            Err(GetNodeError::NotFound) => {
                if manual && idx == 0 {
                    return Err("手动节点已删除或不再有效，请重新选择节点".into());
                }
                if idx == 0 {
                    let attempted = retry.attempted + 1;
                    tried.push(id);
                    if retry.attempts_left <= 1 {
                        return Err(hydration_failure_message(
                            summaries,
                            driver,
                            &tried,
                            attempted,
                            retry.credential_missing,
                        ));
                    }
                    // 当前节点失败，重新选池
                    let mut result = Box::pin(pick_selected_record(
                        state,
                        selection,
                        summaries,
                        driver,
                        preferred,
                        &tried,
                        HydrationRetry {
                            attempts_left: retry.attempts_left - 1,
                            attempted,
                            credential_missing: retry.credential_missing,
                        },
                    ))
                    .await?;
                    result.3 += skipped;
                    return Ok(result);
                }
                // 候选节点失败，跳过即可
                tracing::warn!(target: "connect", "候选节点 {name} 已删除，跳过");
            }
            Err(GetNodeError::Db(error)) => return Err(format!("读取节点失败: {error:#}")),
            Err(GetNodeError::Load { kind, detail, .. }) => {
                let missing = matches!(kind, NodeLoadErrorKind::CredentialMissing);
                if manual && idx == 0 {
                    return Err(if missing {
                        format!("凭据缺失：{name}（{detail}）；请在订阅页更新该线路后重试")
                    } else {
                        format!("读取节点失败: {detail}")
                    });
                }
                if idx == 0 {
                    let attempted = retry.attempted + 1;
                    let next_credential_missing = retry.credential_missing + usize::from(missing);
                    tried.push(id);
                    if missing {
                        skipped += 1;
                        tracing::warn!(target: "connect", "节点 {name} 凭据缺失，自动模式跳过：{detail}");
                    } else {
                        tracing::warn!(target: "connect", "节点 {name} 加载失败，自动模式跳过：{detail}");
                    }
                    if retry.attempts_left <= 1 {
                        return Err(hydration_failure_message(
                            summaries,
                            driver,
                            &tried,
                            attempted,
                            next_credential_missing,
                        ));
                    }
                    let mut result = Box::pin(pick_selected_record(
                        state,
                        selection,
                        summaries,
                        driver,
                        preferred,
                        &tried,
                        HydrationRetry {
                            attempts_left: retry.attempts_left - 1,
                            attempted,
                            credential_missing: next_credential_missing,
                        },
                    ))
                    .await?;
                    result.3 += skipped;
                    return Ok(result);
                }
                // 候选节点凭据缺失，跳过
                if missing {
                    skipped += 1;
                }
                tracing::warn!(target: "connect", "候选节点 {name} 加载失败，跳过：{detail}");
            }
        }
    }

    if hydrated.is_empty() {
        return Err("没有可用线路：候选池水合后为空".into());
    }
    vane_config_ir::mihomo::uniquify_tags(&mut hydrated);
    for (member, node) in members.iter_mut().zip(&hydrated) {
        member.name.clone_from(&node.name);
    }
    current_name.clone_from(&hydrated[0].name);
    Ok((current_id, current_name, hydrated, skipped, members))
}

/// 只把测通且延迟有变化的结果落库。失败保留原缓存，不把延迟清成空。
async fn remember_probe_results(
    state: &AppState,
    before: &[Option<u32>],
    summaries: &[NodeSummary],
    probed: &[usize],
) {
    let updates: Vec<(String, Option<u32>)> =
        crate::selection::fresh_probe_results(before, summaries, probed)
            .into_iter()
            .map(|(index, latency)| (summaries[index].fingerprint.clone(), Some(latency)))
            .collect();
    if updates.is_empty() {
        return;
    }
    let db = state.db.clone();
    let secrets = state.secrets.clone();
    match tokio::task::spawn_blocking(move || {
        NodeRepository::new(&db, &*secrets).set_latencies(&updates)
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!("保存现场测速失败: {error:#}"),
        Err(error) => tracing::warn!("保存现场测速任务失败: {error}"),
    }
}

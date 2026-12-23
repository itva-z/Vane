//! 订阅管理（设计文档 §6.1：拉取 → 嗅探 → 解析 → 入库 → 流量信息）。

use anyhow::{anyhow, Context, Result};
use futures_util::StreamExt;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vane_config_ir::subscription;
use vane_storage::models::SubscriptionRecord;
use vane_storage::nodes::{NodeRepository, UpsertReport};
use vane_storage::subscriptions::{RefreshCommit, SubscriptionRepository};
use vane_storage::{Database, SecretBackend};

/// 订阅解析器：解析结果必须全部是公网地址。
///
/// `is_public_host` 只能拦住 `localhost` 这类字面量；攻击者控制的公网域名可以在
/// DNS 里返回 `127.0.0.1` / `169.254.169.254`（DNS rebinding），而订阅会被后台
/// 定时任务反复拉取。这里在真正建连之前复核每一个解析结果，内网/保留地址会被
/// 剔除；若一个可用地址都不剩则拒绝连接。对所有请求（含重定向后的每一跳）生效。
///
/// `allow_loopback` 只给「经本地代理下载」的客户端开：那是本程序自己填的
/// `127.0.0.1:<port>`，且订阅 URL 本身已先过 `validate_subscription_url`。
struct PublicOnlyResolver {
    allow_loopback: bool,
}

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        let allow_loopback = self.allow_loopback;
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|error| {
                    std::io::Error::other(format!("解析订阅主机 {host} 失败: {error}"))
                })?;
            let mut allowed = Vec::new();
            let mut blocked = Vec::new();
            for addr in addrs {
                let ip = addr.ip();
                let ok = vane_storage::subscriptions::is_public_ip(ip)
                    || (allow_loopback && ip.is_loopback());
                if ok {
                    allowed.push(addr);
                } else {
                    blocked.push(ip);
                }
            }
            if !blocked.is_empty() {
                // 只剔掉被拦的地址：域名同时解析出公网与内网时，仍允许连公网那个，
                // 但内网/保留地址永远不会进入候选列表。
                tracing::debug!(
                    target: "subscription",
                    "订阅主机 {host} 的部分解析结果被拦下: {blocked:?}"
                );
            }
            if allowed.is_empty() {
                return Err(std::io::Error::other(format!(
                    "订阅主机 {host} 只解析到内网/保留地址 {blocked:?}，已拒绝连接"
                ))
                .into());
            }
            Ok(Box::new(allowed.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// 订阅拉取器（reqwest + rustls，设计文档 §2.2/§8）。
pub struct SubscriptionManager {
    /// 直连客户端（默认路线）。
    http: reqwest::Client,
    /// 经本地代理下载用的客户端，按端口缓存（换端口后自然重建，最多留几个）。
    proxy_clients: std::sync::Mutex<std::collections::HashMap<u16, reqwest::Client>>,
    /// 每个订阅 URL 一把「进行中」的互斥量：手动刷新与 60s 定时刷新同时
    /// 瞄上同一订阅时在这里串行化，避免重复拉取与并发写库。
    /// 条目按订阅数增长（几十个量级），不需要回收。
    inflight: std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// 每个 URL 最近一次**成功**完成的刷新时刻：等待同一把锁的重复请求
    /// 据此跳过重复拉取（失败不记录，下次照常重试）。
    last_success: std::sync::Mutex<std::collections::HashMap<String, Instant>>,
}

/// 同一 URL 的刷新去重窗口：后到的请求在窗口内直接复用刚才的成功结果。
/// 覆盖「用户点立即更新时定时刷新正在下载」的窗口，又不影响真正的手动重拉。
const REFRESH_DEDUPE_WINDOW: Duration = Duration::from_secs(15);

/// 一次订阅拉取走哪条路。
#[derive(Debug, Clone, Copy)]
pub struct FetchRoute {
    /// 订阅是否要求经本地代理下载。
    pub via_proxy: bool,
    /// 当前可用的本地代理端口（None = 代理未运行）。
    pub proxy_port: Option<u16>,
}

impl FetchRoute {
    pub fn direct() -> Self {
        Self {
            via_proxy: false,
            proxy_port: None,
        }
    }

    pub fn new(via_proxy: bool, proxy_port: Option<u16>) -> Self {
        Self {
            via_proxy,
            proxy_port,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TrafficInfo {
    pub upload: u64,
    pub download: u64,
    pub total: u64,
    /// Unix 秒。
    pub expire: Option<i64>,
}

pub struct FetchResult {
    pub text: String,
    pub traffic: Option<TrafficInfo>,
    /// 本次实际是否经代理（回退直连时为 false）。
    pub via_proxy: bool,
    /// 回退说明：代理不可用改直连时给出，供界面/日志提示。
    pub note: Option<String>,
}

/// 拉取到的原始内容（路线由 `fetch` 决定并补充）。
struct Fetched {
    text: String,
    traffic: Option<TrafficInfo>,
}

/// 默认 User-Agent 使用主流客户端标识：多数机场按 UA 决定返回格式，
/// 未知 UA 会被直接超时或拒绝（实测某订阅未知 UA 30 秒 0 字节，换成
/// Clash 客户端标识后 200 且返回 Clash YAML）。每订阅仍可覆盖。
pub const DEFAULT_USER_AGENT: &str = "clash-verge/v2.0.3";

/// 订阅响应体上限（解压后）。超过即中断，避免内存/磁盘被单个响应耗尽。
const MAX_SUBSCRIPTION_BYTES: usize = 32 * 1024 * 1024;

/// 判断本地代理是否真的在监听；连不上就别把请求发进黑洞。
async fn proxy_reachable(port: u16) -> bool {
    tokio::time::timeout(
        Duration::from_millis(400),
        tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)),
    )
    .await
    .map(|result| result.is_ok())
    .unwrap_or(false)
}

/// 构造订阅 HTTP 客户端。`proxy_port` 有值时所有请求经该本地代理（mixed 入站）。
fn build_client(proxy_port: Option<u16>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .dns_resolver(Arc::new(PublicOnlyResolver {
            allow_loopback: proxy_port.is_some(),
        }))
        // 机场订阅服务器普遍偏慢：实测单个订阅 21 KB 需 18.8 s。
        // 注意：reqwest 的 `timeout` 是**整个响应体读完**的总截止时间，
        // 用它兜底会把「慢速下载的大订阅」直接掐断（32 MB 订阅几乎必然超时）。
        // 因此改成：连接超时 + 单次读取超时，另在读取处加总时长上限。
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .user_agent(DEFAULT_USER_AGENT)
        // 重定向也可能把请求带到内网：每一跳都重新校验主机与协议。
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 3 {
                return attempt.error("订阅重定向次数过多");
            }
            let url = attempt.url();
            if !matches!(url.scheme(), "http" | "https") {
                return attempt.error("订阅重定向到不支持的协议");
            }
            match url.host_str() {
                Some(host) if vane_storage::subscriptions::is_public_host(host) => attempt.follow(),
                _ => attempt.error("订阅重定向到本机或内网地址"),
            }
        }));
    if let Some(port) = proxy_port {
        // mixed 入站同时说 HTTP 与 SOCKS5；这里用 HTTP 代理（https 走 CONNECT）。
        builder = builder.proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{port}"))?);
    }
    builder.build().context("初始化订阅 HTTP 客户端失败")
}

impl SubscriptionManager {
    pub fn new() -> Result<Self> {
        Ok(Self {
            http: build_client(None)?,
            proxy_clients: std::sync::Mutex::new(std::collections::HashMap::new()),
            inflight: std::sync::Mutex::new(std::collections::HashMap::new()),
            last_success: std::sync::Mutex::new(std::collections::HashMap::new()),
        })
    }

    /// 共享的 HTTP 客户端（内核更新检查等复用同一连接池与超时设置）。
    pub fn client(&self) -> &reqwest::Client {
        &self.http
    }

    /// 取（或按需创建）某个本地代理端口对应的客户端。
    pub fn proxied_client(&self, port: u16) -> Result<reqwest::Client> {
        if let Ok(cache) = self.proxy_clients.lock() {
            if let Some(client) = cache.get(&port) {
                return Ok(client.clone());
            }
        }
        let client = build_client(Some(port))?;
        if let Ok(mut cache) = self.proxy_clients.lock() {
            if cache.len() >= 4 {
                cache.clear();
            }
            cache.insert(port, client.clone());
        }
        Ok(client)
    }

    /// 取该订阅 URL 的「进行中」互斥量条目。调用方持有返回的 Arc 并
    /// `lock().await`：持有 guard 期间同 URL 的其他刷新会等待（Arc 保活，
    /// 生命周期安全）。手动刷新与定时刷新撞车时，后到者在这里等前一个完成。
    fn refresh_slot_entry(&self, url: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(url.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    /// 该 URL 是否在 `window` 内刚成功刷新过。
    fn recently_refreshed(&self, url: &str, window: Duration) -> bool {
        let map = self.last_success.lock().unwrap_or_else(|e| e.into_inner());
        map.get(url).is_some_and(|at| at.elapsed() < window)
    }

    /// 记录一次成功刷新的完成时刻（供去重窗口判断）。
    fn mark_refreshed(&self, url: &str) {
        self.last_success
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(url.to_string(), Instant::now());
    }

    async fn fetch_once(
        client: &reqwest::Client,
        url: &str,
        user_agent: Option<&str>,
    ) -> Result<Fetched> {
        // 二次校验：数据库里可能存有旧版本写入的内网地址。
        let url = vane_storage::subscriptions::validate_subscription_url(url)?;
        let mut req = client.get(&url);
        if let Some(ua) = user_agent {
            req = req.header(reqwest::header::USER_AGENT, ua);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("订阅请求失败: {}", display_url(&url)))?
            .error_for_status()
            .with_context(|| format!("订阅响应异常: {}", display_url(&url)))?;
        let traffic = resp
            .headers()
            .get("subscription-userinfo")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_userinfo);
        // 订阅大小上限 32MB：必须在读取过程中累计，否则 `text()` 会先把
        // 整个响应（含 gzip 解压结果）读进内存，超限检查形同虚设。
        if let Some(len) = resp.content_length() {
            if len > MAX_SUBSCRIPTION_BYTES as u64 {
                anyhow::bail!("订阅内容超过 32MB 上限（声明 {len} 字节），已拒绝");
            }
        }
        let mut stream = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        // 读取阶段的总时长上限（慢速下载不再被单次 60s 读取超时误伤，
        // 但整体不会无限挂着）。
        let read_all = async {
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.context("读取订阅内容失败")?;
                if buf.len() + chunk.len() > MAX_SUBSCRIPTION_BYTES {
                    anyhow::bail!("订阅内容超过 32MB 上限，已中断下载");
                }
                buf.extend_from_slice(&chunk);
            }
            Ok::<(), anyhow::Error>(())
        };
        match tokio::time::timeout(Duration::from_secs(180), read_all).await {
            Ok(result) => result?,
            Err(_) => anyhow::bail!("订阅下载超过 180 秒仍未完成，已中断"),
        }
        // UTF-8 合法时直接复用同一块内存：lossy 路径会再复制一份同等大小缓冲。
        let text = match String::from_utf8(buf) {
            Ok(text) => text,
            Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
        };
        Ok(Fetched { text, traffic })
    }

    /// 拉取订阅；连接被重置时重试一次。超时不再重试，避免把一次 45 秒等待变成 90 秒。
    ///
    /// 路线规则（`route`）：
    /// - 未要求代理 → 直连，行为与旧版一致；
    /// - 要求代理但代理未运行 / 端口连不上 → **回退直连**，并在 `note` 里说明原因；
    /// - 要求代理且代理可达 → 只走代理，失败直接报错（不悄悄改直连，避免把
    ///   用户明确想藏起来的地址漏给直连链路）。
    pub async fn fetch(
        &self,
        url: &str,
        user_agent: Option<&str>,
        route: FetchRoute,
    ) -> Result<FetchResult> {
        let (via_proxy, note) = match plan_route(route) {
            RoutePlan::Proxy(port) if proxy_reachable(port).await => (true, None),
            RoutePlan::Proxy(port) => (
                false,
                Some(format!("本地代理端口 {port} 不可用，已改为直连下载")),
            ),
            RoutePlan::Direct(note) => (false, note),
        };
        let proxied: Option<reqwest::Client> = if via_proxy {
            route
                .proxy_port
                .map(|port| self.proxied_client(port))
                .transpose()?
        } else {
            None
        };
        let client = proxied.as_ref().unwrap_or(&self.http);
        let fetched = match Self::fetch_with_retry(client, url, user_agent).await {
            Ok(fetched) => fetched,
            Err(error) if via_proxy => {
                anyhow::bail!("经代理下载失败：{error:#}；可在订阅上关闭「经代理下载」后重试")
            }
            Err(error) => {
                // 直连失败后的兜底：本地代理正在运行时改走代理再试一次。
                // 反向（勾了代理但代理不可用）已在 plan_route 里回退直连；
                // 这里补上对称路径，解决「订阅直连被墙、代理明明可用」的情况。
                let Some(port) = route.proxy_port else {
                    return Err(error);
                };
                if !proxy_reachable(port).await {
                    return Err(error);
                }
                let proxied = self.proxied_client(port)?;
                match Self::fetch_with_retry(&proxied, url, user_agent).await {
                    Ok(fetched) => {
                        return Ok(FetchResult {
                            text: fetched.text,
                            traffic: fetched.traffic,
                            via_proxy: true,
                            note: Some("直连下载失败，已改为经代理下载".into()),
                        });
                    }
                    Err(proxy_error) => {
                        return Err(anyhow!(
                            "直连下载失败：{error:#}；经代理重试也失败：{proxy_error:#}"
                        ));
                    }
                }
            }
        };
        Ok(FetchResult {
            text: fetched.text,
            traffic: fetched.traffic,
            via_proxy,
            note,
        })
    }

    async fn fetch_with_retry(
        client: &reqwest::Client,
        url: &str,
        user_agent: Option<&str>,
    ) -> Result<Fetched> {
        match Self::fetch_once(client, url, user_agent).await {
            Ok(result) => Ok(result),
            Err(error) if should_retry(&error) => {
                // reqwest 的错误信息里带完整 URL（含订阅 token），
                // 写日志前必须抹掉 query，否则账号明文躺在磁盘上。
                tracing::warn!(
                    target: "subscription",
                    "订阅请求失败，重试一次: {}",
                    vane_storage::redact::redact_url_query(&format!("{error:#}"))
                );
                Self::fetch_once(client, url, user_agent).await
            }
            Err(error) => Err(error),
        }
    }
}

/// 路线决策结果（纯数据，便于单测回退规则）。
#[derive(Debug, PartialEq, Eq)]
enum RoutePlan {
    /// 走本地代理（调用方仍需确认端口真的在监听）。
    Proxy(u16),
    /// 直连；`Some` 表示「本来要代理但代理不可用」的解释。
    Direct(Option<String>),
}

/// 订阅下载路线决策：没勾选代理 → 直连；勾了但代理没运行 → 直连并解释原因。
fn plan_route(route: FetchRoute) -> RoutePlan {
    if !route.via_proxy {
        return RoutePlan::Direct(None);
    }
    match route.proxy_port {
        Some(port) => RoutePlan::Proxy(port),
        None => RoutePlan::Direct(Some("代理未运行，已改为直连下载".into())),
    }
}

fn should_retry(error: &anyhow::Error) -> bool {
    for cause in error.chain() {
        if let Some(req) = cause.downcast_ref::<reqwest::Error>() {
            if req.is_timeout() || req.is_status() {
                return false;
            }
            if req.is_connect() || req.is_request() {
                return true;
            }
        }
    }
    false
}

/// 日志/错误里展示订阅地址：去掉 query 与 userinfo。
/// 机场订阅 token 通常就在 query 里，原样落盘等于把账号写进日志。
fn display_url(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut parsed) => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.to_string()
        }
        Err(_) => "<无效订阅地址>".to_string(),
    }
}

/// 解析 `subscription-userinfo` 响应头（§6.1 步骤 4）。
pub fn parse_userinfo(header: &str) -> Option<TrafficInfo> {
    let mut info = TrafficInfo::default();
    let mut seen = false;
    for part in header.split(';') {
        let Some((k, v)) = part.trim().split_once('=') else {
            continue;
        };
        match k.trim() {
            "upload" => info.upload = v.parse().unwrap_or(0),
            "download" => info.download = v.parse().unwrap_or(0),
            "total" => info.total = v.parse().unwrap_or(0),
            // expire=0 约定为永久有效；解析失败给 None 而不是 1970 年
            "expire" => info.expire = v.parse::<i64>().ok().filter(|x| *x > 0),
            _ => continue,
        }
        seen = true;
    }
    seen.then_some(info)
}

#[derive(Debug, Default)]
pub struct RefreshReport {
    pub added: usize,
    pub updated: usize,
    /// 本次刷新被标记失效的节点数（§6.1 步骤 6）。
    pub removed: usize,
    pub parse_errors: Vec<String>,
    /// 本次实际是否经代理下载（回退直连时为 false）。
    pub via_proxy: bool,
    /// 回退说明（代理不可用时改直连），供界面提示。
    pub note: Option<String>,
    /// 订阅自带的策略组数量（0 = 该订阅没有 Clash 策略组）。
    pub clash_groups: usize,
    /// 订阅自带的规则条数。
    pub clash_rules: usize,
    /// 订阅声明的规则集数量（内容需另行下载，本应用只透传数量）。
    pub clash_providers: usize,
    /// 本次结果是否真正提交到数据库；去重或过期结果为 false。
    pub applied: bool,
}

/// 完整刷新流程（§6.1 步骤 1–6）。
///
/// 成功与失败都会写回订阅状态：成功清零连续失败计数，失败累加计数。
/// 计数决定自动更新的退避节奏（见 `scheduler::failure_backoff_min`）：
/// 连续失败几次后就不再每分钟重试，而是逐级拉长间隔。
pub async fn refresh_subscription(
    db: &Arc<Database>,
    secrets: Arc<dyn SecretBackend>,
    http: &SubscriptionManager,
    sub: &SubscriptionRecord,
    route: FetchRoute,
) -> Result<RefreshReport> {
    // 手动「立即更新」与 60s 定时刷新可能同时落到同一个订阅：按 URL 串行化。
    // 若另一路刚在去重窗口内成功完成，直接复用结果——避免重复下载同一份内容
    // 以及并发写库；失败不计入窗口，后到者照常重试。
    let slot = http.refresh_slot_entry(&sub.url);
    let _gate = slot.lock().await;
    if http.recently_refreshed(&sub.url, REFRESH_DEDUPE_WINDOW) {
        tracing::info!(
            target: "subscription",
            "订阅 [{}] 刚完成过一次更新，跳过重复拉取",
            sub.name
        );
        return Ok(RefreshReport {
            note: Some("该订阅刚完成过一次更新，已跳过重复拉取".into()),
            applied: false,
            ..Default::default()
        });
    }
    match refresh_inner(db, secrets, http, sub, route).await {
        Ok(report) => {
            // 只有原子提交真正落库后才记入成功去重窗口。
            if report.applied {
                http.mark_refreshed(&sub.url);
            }
            Ok(report)
        }
        Err(error) => {
            let message = format!("{error:#}");
            let db = db.clone();
            let sub_id = sub.id;
            let text = message.clone();
            let recorded = tokio::task::spawn_blocking(move || {
                SubscriptionRepository::new(&db).record_failure(sub_id, &text)
            })
            .await;
            match recorded {
                Ok(Ok(0)) => {
                    // 订阅在刷新期间被删了：没有可记的失败状态。
                    tracing::debug!(
                        target: "subscription",
                        "订阅 [{}] 已不存在，不再记录失败次数",
                        sub.name
                    );
                }
                Ok(Ok(failures)) => {
                    let backoff = crate::scheduler::failure_backoff_min(failures);
                    if backoff > 0 {
                        tracing::warn!(
                            target: "subscription",
                            "订阅 [{}] 连续失败 {} 次，{} 分钟内不再自动更新（可手动更新重试）",
                            sub.name,
                            failures,
                            backoff
                        );
                    } else {
                        tracing::warn!(
                            target: "subscription",
                            "订阅 [{}] 更新失败（连续第 {} 次）",
                            sub.name,
                            failures
                        );
                    }
                }
                Ok(Err(write_error)) => {
                    tracing::warn!(
                        target: "subscription",
                        "记录订阅 [{}] 失败次数出错: {write_error}",
                        sub.name
                    );
                }
                Err(join_error) => {
                    tracing::warn!(
                        target: "subscription",
                        "记录订阅 [{}] 失败次数的任务失败: {join_error}",
                        sub.name
                    );
                }
            }
            Err(error)
        }
    }
}

async fn refresh_inner(
    db: &Arc<Database>,
    secrets: Arc<dyn SecretBackend>,
    http: &SubscriptionManager,
    sub: &SubscriptionRecord,
    route: FetchRoute,
) -> Result<RefreshReport> {
    // 提交后要探测刷新出来的节点：数据库写库任务会移走这两个 Arc，先留副本。
    let probe_db = db.clone();
    let probe_secrets = secrets.clone();
    let fetched = http
        .fetch(&sub.url, sub.user_agent.as_deref(), route)
        .await?;
    if let Some(note) = fetched.note.as_deref() {
        tracing::warn!(target: "subscription", "订阅 [{}] {note}", sub.name);
    }

    let outcome = subscription::parse(&fetched.text)
        .context("订阅内容解析失败（格式嗅探未能识别或结构损坏）")?;
    if outcome.nodes.is_empty() && !outcome.errors.is_empty() {
        anyhow::bail!("订阅解析得到 0 个节点，{} 条错误", outcome.errors.len());
    }

    // 解析 + 写库都是重活（大订阅解析要几百毫秒，写库要 fsync）：
    // 放到阻塞线程池，别占着 async worker。
    let db = db.clone();
    let nodes = outcome.nodes;
    let sub_id = sub.id;
    let expected_revision = sub.config_revision;
    let traffic = fetched.traffic;
    // 订阅自带的策略组与规则：存下来供「原样模式」透传，也供界面明确告知
    // 用户「这份订阅含 N 个策略组、M 条规则，当前模式不生效」。
    let clash = outcome.clash.clone();
    let groups = clash
        .as_ref()
        .map(|extras| serde_json::to_string(&extras.groups))
        .transpose()?;
    let rules = clash.as_ref().and_then(|extras| {
        let rules = extras.rules.join("\n");
        (!rules.is_empty()).then_some(rules)
    });
    let providers = clash
        .as_ref()
        .map(|extras| extras.providers as i64)
        .unwrap_or(0);
    let traffic_for_commit = traffic
        .as_ref()
        .map(|t| (t.upload, t.download, t.total, t.expire));
    let commit = tokio::task::spawn_blocking(move || {
        SubscriptionRepository::new(&db).commit_refresh(
            &*secrets,
            sub_id,
            expected_revision,
            &nodes,
            traffic_for_commit,
            groups.as_deref(),
            rules.as_deref(),
            providers,
        )
    })
    .await
    .map_err(|e| anyhow!("写入订阅结果的任务失败: {e}"))??;

    let report = match commit {
        RefreshCommit::Applied(UpsertReport {
            added,
            updated,
            removed,
            ..
        }) => RefreshReport {
            added,
            updated,
            removed,
            parse_errors: outcome.errors,
            via_proxy: fetched.via_proxy,
            note: fetched.note,
            clash_groups: clash
                .as_ref()
                .map(|extras| extras.groups.len())
                .unwrap_or(0),
            clash_rules: clash.as_ref().map(|extras| extras.rules.len()).unwrap_or(0),
            clash_providers: clash.as_ref().map(|extras| extras.providers).unwrap_or(0),
            applied: true,
        },
        RefreshCommit::Stale => {
            tracing::info!(
                target: "subscription",
                "订阅 [{}] 刷新结果已丢弃：用户配置在下载期间发生变化",
                sub.name
            );
            RefreshReport {
                note: Some("订阅配置在刷新期间发生变化，已丢弃旧刷新结果".into()),
                applied: false,
                ..Default::default()
            }
        }
    };
    if report.applied {
        probe_refreshed_nodes(&probe_db, probe_secrets, sub.id).await;
    }
    let (added, updated, removed) = (report.added, report.updated, report.removed);
    tracing::info!(
        target: "subscription",
        "订阅 [{}] 刷新完成：+{} ~{} -{}（解析错误 {} 条，路线={}）",
        sub.name,
        added,
        updated,
        removed,
        report.parse_errors.len(),
        if fetched.via_proxy { "proxy" } else { "direct" }
    );
    Ok(report)
}

/// 每次刷新最多主动探测多少个节点。
///
/// 只探最久没测过的（新节点 `probed_at = NULL` 排最前），避免 2000 条订阅
/// 每次刷新都全量探测；32 个足够让 8 个候选池成员有可用样本。
const REFRESH_PROBE_LIMIT: usize = 32;
const REFRESH_PROBE_CONCURRENCY: usize = 8;
const REFRESH_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// 订阅刷新后的主动探测：把结果写回 `latency_ms/probed_at`。
///
/// 失败写成 `None`：`set_latencies` 会同时刷新 `probed_at`，选路侧据此把
/// 近期失败节点排在候选末尾或直接排除。探测失败不阻塞刷新结果，只记日志。
async fn probe_refreshed_nodes(
    db: &Arc<Database>,
    secrets: Arc<dyn SecretBackend>,
    subscription_id: i64,
) {
    let list_db = db.clone();
    let list_secrets = secrets.clone();
    let summaries = tokio::task::spawn_blocking(move || {
        NodeRepository::new(list_db.as_ref(), &*list_secrets)
            .list_node_summaries(Some(subscription_id), true)
    })
    .await;
    let mut targets = match summaries {
        Ok(Ok(list)) => list,
        Ok(Err(error)) => {
            tracing::warn!(target: "subscription", "读取刷新后的节点失败，跳过探测: {error:#}");
            return;
        }
        Err(error) => {
            tracing::warn!(target: "subscription", "读取刷新后的节点任务失败: {error}");
            return;
        }
    };
    targets.retain(|summary| {
        summary.protocol_kind.is_some() && !summary.server.trim().is_empty() && summary.port != 0
    });
    // 越久没测过的越先测：新节点（NULL）排最前。
    targets.sort_by_key(|summary| summary.probed_at.unwrap_or(0));
    targets.truncate(REFRESH_PROBE_LIMIT);
    if targets.is_empty() {
        return;
    }

    let sem = Arc::new(tokio::sync::Semaphore::new(REFRESH_PROBE_CONCURRENCY));
    let mut set = tokio::task::JoinSet::new();
    for summary in targets {
        let sem = sem.clone();
        set.spawn(async move {
            let _permit = sem.acquire_owned().await.ok()?;
            let kind = summary.protocol_kind?;
            let latency = tokio::time::timeout(
                REFRESH_PROBE_TIMEOUT,
                crate::latency::probe_endpoint_latency(&summary.server, summary.port, kind),
            )
            .await
            .ok()
            .flatten();
            Some((summary.fingerprint, latency))
        });
    }
    let mut results = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok(Some(result)) = joined {
            results.push(result);
        }
    }
    if results.is_empty() {
        return;
    }
    let available = results
        .iter()
        .filter(|(_, latency)| latency.is_some())
        .count();
    let failed = results.len() - available;

    let write_db = db.clone();
    let write = tokio::task::spawn_blocking(move || {
        NodeRepository::new(write_db.as_ref(), &*secrets).set_latencies(&results)
    })
    .await;
    match write {
        Ok(Ok(())) => tracing::info!(
            target: "subscription",
            "订阅刷新后探测 {} 个节点：{} 可用，{} 不可用",
            available + failed,
            available,
            failed
        ),
        Ok(Err(error)) => {
            tracing::warn!(target: "subscription", "写入刷新探测结果失败: {error:#}")
        }
        Err(error) => tracing::warn!(target: "subscription", "写入刷新探测结果任务失败: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn userinfo_header() {
        let t = parse_userinfo(
            "upload=455038; download=61748723; total=200000000000; expire=1750000000",
        )
        .unwrap();
        assert_eq!(t.upload, 455038);
        assert_eq!(t.download, 61748723);
        assert_eq!(t.total, 200000000000);
        assert_eq!(t.expire, Some(1750000000));

        assert!(parse_userinfo("nonsense").is_none());
    }

    #[test]
    fn route_plan_covers_fallback_rules() {
        // 没勾代理：直连，不解释
        assert_eq!(plan_route(FetchRoute::direct()), RoutePlan::Direct(None));
        // 勾了但没连接：直连 + 解释
        assert_eq!(
            plan_route(FetchRoute::new(true, None)),
            RoutePlan::Direct(Some("代理未运行，已改为直连下载".to_string()))
        );
        // 勾了且端口存在：走代理（端口是否真的在听由调用方再探）
        assert_eq!(
            plan_route(FetchRoute::new(true, Some(7890))),
            RoutePlan::Proxy(7890)
        );
        // 没勾代理时即使端口存在也不走代理
        assert_eq!(
            plan_route(FetchRoute::new(false, Some(7890))),
            RoutePlan::Direct(None)
        );
    }

    #[test]
    fn unrelated_errors_are_not_retried() {
        assert!(!should_retry(&anyhow::anyhow!("订阅内容解析失败")));
    }

    #[test]
    fn refresh_dedupe_window_skips_only_recent_success() {
        let manager = SubscriptionManager::new().expect("manager");
        let url = "https://sub.example.com/api";

        // 没成功过：不去重
        assert!(!manager.recently_refreshed(url, REFRESH_DEDUPE_WINDOW));

        // 窗口内成功过：去重
        manager.mark_refreshed(url);
        assert!(manager.recently_refreshed(url, REFRESH_DEDUPE_WINDOW));

        // 窗口外（用 0 时长模拟过期）：不去重
        assert!(!manager.recently_refreshed(url, Duration::ZERO));

        // 失败不标记：另一个 URL 不受影响
        assert!(!manager.recently_refreshed("https://other.example.com/sub", REFRESH_DEDUPE_WINDOW));
    }

    #[tokio::test]
    async fn refresh_slot_serializes_same_url_but_not_others() {
        let manager = SubscriptionManager::new().expect("manager");
        let a = manager.refresh_slot_entry("https://a.example.com/sub");
        let gate_a = a.lock().await;
        // 同一 URL：锁被占住，try_lock 失败
        assert!(
            a.try_lock().is_err(),
            "同一 URL 的第二个刷新必须等待进行中的那个"
        );
        // 另一个 URL：互不影响
        let b = manager.refresh_slot_entry("https://b.example.com/sub");
        assert!(b.try_lock().is_ok(), "不同 URL 的刷新互不阻塞");
        drop((gate_a, b));
    }
}

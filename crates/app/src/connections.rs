//! 本次运行中经过本机代理的网站连接。只保留最近若干条，不写磁盘。

use serde::Serialize;
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinHandle;

const LIMIT: usize = 300;

#[derive(Clone, Debug, Serialize)]
pub struct SiteHit {
    pub id: String,
    pub at: u64,
    pub host: String,
    pub port: u16,
    /// 直连、代理或拦截。
    pub via: String,
    pub outbound: String,
    /// 这条连接是否仍然建立中（出现在最近一次 `/connections` 快照里）。
    ///
    /// 记录本身是历史累积，只有这个字段能区分「正在连」与「已经关了」，
    /// 界面据此在域名/IP 后打一个状态点。
    pub active: bool,
}

/// 实时速率（字节/秒）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TrafficRate {
    pub down_bps: u64,
    pub up_bps: u64,
}

/// 本次连接累计流量（字节）。内核重启即归零，正好对应"一次连接"。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TrafficTotals {
    pub down_bytes: u64,
    pub up_bytes: u64,
}

struct Runtime {
    port: Option<u16>,
    secret: String,
    items: VecDeque<SiteHit>,
    seen: HashSet<String>,
    task: Option<JoinHandle<()>>,
    /// 上一次采样到的累计字节数与采样时刻。
    totals: Option<(u64, u64, Instant)>,
    rate: TrafficRate,
}

#[derive(Clone)]
pub struct SiteLog {
    runtime: Arc<Mutex<Runtime>>,
}

impl SiteLog {
    pub fn new() -> Self {
        Self {
            runtime: Arc::new(Mutex::new(Runtime {
                port: None,
                secret: String::new(),
                items: VecDeque::new(),
                seen: HashSet::new(),
                task: None,
                totals: None,
                rate: TrafficRate::default(),
            })),
        }
    }

    pub fn watch(&self, port: u16, secret: String) {
        self.pause();
        {
            let mut runtime = self.runtime.lock().unwrap();
            runtime.port = Some(port);
            runtime.secret = secret.clone();
        }
        let runtime = Arc::clone(&self.runtime);
        let task = tokio::spawn(async move {
            loop {
                match fetch_connections(port, &secret).await {
                    Ok(body) => {
                        // 只反序列化需要的字段：整份响应解析成 Value 树等于
                        // 每秒建一棵完整 JSON 树（连接多时是几 MB 级别的分配）。
                        let text = String::from_utf8_lossy(&body);
                        match serde_json::from_str::<ConnectionsResponse>(&text) {
                            Ok(response) => ingest(&runtime, &response),
                            Err(error) => {
                                // 头部预览截断到字符边界：直接按字节切会切穿 UTF-8
                                // 在轮询任务里 panic，导致站点记录与实时速率静默永久失效。
                                let mut end = text.len().min(120);
                                while !text.is_char_boundary(end) {
                                    end -= 1;
                                }
                                tracing::warn!(
                                    "连接记录解析失败：{error}，响应开头：{}",
                                    &text[..end]
                                );
                            }
                        }
                    }
                    Err(error) => tracing::warn!("连接记录读取失败：{error}"),
                }
                // 轮询间隔：1 秒一次的全量解析太频繁（每秒一棵 JSON 树）。
                // 2 秒足以支撑「实时速率」展示，站点记录本来也不需要亚秒精度。
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
        self.runtime.lock().unwrap().task = Some(task);
    }

    pub fn pause(&self) {
        if let Some(task) = self.runtime.lock().unwrap().task.take() {
            task.abort();
        }
        let mut runtime = self.runtime.lock().unwrap();
        runtime.port = None;
        runtime.totals = None;
        runtime.rate = TrafficRate::default();
        // 断开后没有任何连接还在：历史记录全部转为已结束。
        for hit in runtime.items.iter_mut() {
            hit.active = false;
        }
    }

    pub fn list(&self) -> Vec<SiteHit> {
        self.runtime.lock().unwrap().items.iter().cloned().collect()
    }

    /// 当前实时速率。内核未运行时为 0。
    pub fn traffic(&self) -> TrafficRate {
        self.runtime.lock().unwrap_or_else(|e| e.into_inner()).rate
    }

    /// 本次连接累计流量（内核上报的 downloadTotal / uploadTotal）。
    /// 尚未采样或已断开时返回 0。
    pub fn totals(&self) -> TrafficTotals {
        let guard = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .totals
            .map(|(down, up, _)| TrafficTotals {
                down_bytes: down,
                up_bytes: up,
            })
            .unwrap_or_default()
    }

    #[cfg(test)]
    fn ingest(&self, value: &serde_json::Value) {
        let parsed: ConnectionsResponse =
            serde_json::from_value(value.clone()).expect("测试数据必须能解析成连接响应");
        ingest(&self.runtime, &parsed);
    }
}

/// `/connections` 响应：只反序列化需要的字段。
///
/// 整份响应先解析成 `serde_json::Value` 树再挑字段，等于每秒建一棵
/// 完整 JSON 树（连接多时是几 MB 级别的分配）。直接反序列化目标结构，
/// 未知字段由 serde 跳过。
#[derive(Debug, Default, serde::Deserialize)]
struct ConnectionsResponse {
    #[serde(rename = "downloadTotal", default, deserialize_with = "de_u64_lossy")]
    download_total: u64,
    #[serde(rename = "uploadTotal", default, deserialize_with = "de_u64_lossy")]
    upload_total: u64,
    #[serde(default, deserialize_with = "de_vec_lossy")]
    connections: Vec<ConnectionItem>,
}

/// 一条连接记录。
#[derive(Debug, Default, serde::Deserialize)]
struct ConnectionItem {
    #[serde(default)]
    id: String,
    #[serde(default)]
    metadata: ConnectionMeta,
    #[serde(default)]
    chains: Vec<String>,
    #[serde(default)]
    rule: String,
    #[serde(default)]
    start: Option<String>,
}

/// 连接的目标信息。
#[derive(Debug, Default, serde::Deserialize)]
struct ConnectionMeta {
    #[serde(default)]
    host: String,
    #[serde(default, rename = "destinationIP")]
    destination_ip: String,
    #[serde(default, rename = "destinationPort", deserialize_with = "de_u64_lossy")]
    destination_port: u64,
}

/// 计数器既可能是数字也可能是字符串（mihomo 两个版本都出现过）。
fn de_u64_lossy<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum NumOrStr {
        Num(u64),
        Str(String),
    }
    match <NumOrStr as serde::Deserialize>::deserialize(deserializer)? {
        NumOrStr::Num(n) => Ok(n),
        NumOrStr::Str(s) => Ok(s.parse().unwrap_or(0)),
    }
}

/// 列表字段允许内核返回 null：按空列表处理。
///
/// mihomo 在没有活动连接时把 `connections` 返回成 null 而不是空数组，
/// 直接按数组解析会每 2 秒刷一条 WARN（实测占全天日志近两成），
/// 真正的故障信息会被淹没。
fn de_vec_lossy<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    Ok(<Option<Vec<T>> as serde::Deserialize>::deserialize(deserializer)?.unwrap_or_default())
}

fn ingest(runtime: &Mutex<Runtime>, value: &ConnectionsResponse) {
    let mut guard = runtime.lock().unwrap();
    sample_rate(&mut guard, value);
    // 先把已知记录全部当作已结束，再用这一帧快照把仍在的连接标回活跃。
    // 记录是历史累积（已关闭的连接也会留着），只有当前快照能回答
    // 「这条现在还开着吗」——状态点必须建立在这个事实之上。
    let live: HashSet<&str> = value
        .connections
        .iter()
        .map(|item| item.id.as_str())
        .collect();
    for hit in guard.items.iter_mut() {
        hit.active = live.contains(hit.id.as_str());
    }
    for item in &value.connections {
        let Some(hit) = parse_hit(item) else { continue };
        if !guard.seen.insert(hit.id.clone()) {
            continue;
        }
        guard.items.push_front(hit);
        while guard.items.len() > LIMIT {
            if let Some(old) = guard.items.pop_back() {
                guard.seen.remove(&old.id);
            }
        }
    }
}

/// 用两次累计字节数的差值算速率。内核重启后累计值会归零，此时按 0 处理。
fn sample_rate(runtime: &mut Runtime, value: &ConnectionsResponse) {
    let down = value.download_total;
    let up = value.upload_total;
    let now = Instant::now();
    if let Some((prev_down, prev_up, at)) = runtime.totals {
        let elapsed = now.duration_since(at).as_secs_f64();
        // 采样间隔太短说明控制器刚响应，差值不可信，先不更新速率。
        if elapsed >= 0.2 {
            runtime.rate = rate_from_delta(prev_down, prev_up, down, up, elapsed);
        }
    }
    runtime.totals = Some((down, up, now));
}

/// 累计字节数的差值 → 字节/秒。
fn rate_from_delta(
    prev_down: u64,
    prev_up: u64,
    down: u64,
    up: u64,
    elapsed_secs: f64,
) -> TrafficRate {
    TrafficRate {
        down_bps: ((down.saturating_sub(prev_down)) as f64 / elapsed_secs) as u64,
        up_bps: ((up.saturating_sub(prev_up)) as f64 / elapsed_secs) as u64,
    }
}

fn parse_hit(item: &ConnectionItem) -> Option<SiteHit> {
    if item.id.is_empty() {
        return None;
    }
    let meta = &item.metadata;
    let host = meta.host.as_str().trim().to_string();
    let host = if host.is_empty() {
        meta.destination_ip.trim().to_string()
    } else {
        host
    };
    if host.is_empty() {
        return None;
    }
    if host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let port = meta.destination_port as u16;
    let rule = item.rule.as_str();
    let (via, outbound) = classify(&item.chains, rule);
    let at = item
        .start
        .as_deref()
        .and_then(parse_rfc3339_secs)
        .unwrap_or_else(now_secs);
    Some(SiteHit {
        id: item.id.clone(),
        at,
        host,
        port,
        via,
        outbound,
        // 能解析出来就说明它出现在当前快照里，即仍建立中。
        active: true,
    })
}

fn classify(chains: &[String], rule: &str) -> (String, String) {
    if rule.eq_ignore_ascii_case("REJECT")
        || chains.iter().any(|c| c.eq_ignore_ascii_case("REJECT"))
    {
        return ("拦截".into(), "—".into());
    }
    let direct = chains.iter().any(|c| c == "DIRECT")
        && chains.iter().all(|c| c == "DIRECT" || c == "PROXY");
    if direct {
        return ("直连".into(), "直连".into());
    }
    let name = chains
        .iter()
        .find(|c| c.as_str() != "PROXY" && c.as_str() != "DIRECT" && c.as_str() != "REJECT")
        .cloned()
        .unwrap_or_else(|| "代理".into());
    ("代理".into(), name)
}

fn parse_rfc3339_secs(value: &str) -> Option<u64> {
    // 2026-11-03T08:00:00.123Z 或带 ±HH:MM 偏移。必须按偏移折算到 UTC，
    // 否则 mihomo 的本地时区时间会被当 UTC，展示差一个时区。
    let date = value.get(0..10)?;
    let time = value.get(11..19)?;
    let (y, m, d) = (
        date.get(0..4)?.parse::<i32>().ok()?,
        date.get(5..7)?.parse::<u32>().ok()?,
        date.get(8..10)?.parse::<u32>().ok()?,
    );
    let (hh, mm, ss) = (
        time.get(0..2)?.parse::<u32>().ok()?,
        time.get(3..5)?.parse::<u32>().ok()?,
        time.get(6..8)?.parse::<u32>().ok()?,
    );
    let days = days_from_civil(y, m, d)?;
    let base = days as i64 * 86400 + hh as i64 * 3600 + mm as i64 * 60 + ss as i64;
    // 尾部可能形如："" / "Z" / "+08:00" / ".123Z" / ".123+08:00"
    // 先剥掉小数秒段，再判断时区——否则 ".123Z" 会被 starts_with('Z') 漏掉。
    let tail = value.get(19..)?;
    let tail = match tail.strip_prefix('.') {
        Some(frac) => {
            let keep = frac
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(frac.len());
            &frac[keep..]
        }
        None => tail,
    };
    let offset = if tail.is_empty() || tail.starts_with('Z') {
        0
    } else {
        let idx = tail.find(['+', '-'])?;
        let sign = if tail.as_bytes()[idx] == b'-' { -1 } else { 1 };
        let oh = tail.get(idx + 1..idx + 3)?.parse::<i64>().ok()?;
        let om = tail.get(idx + 4..idx + 6)?.parse::<i64>().ok()?;
        sign * (oh * 3600 + om * 60)
    };
    u64::try_from(base - offset).ok()
}

fn days_from_civil(year: i32, month: u32, day: u32) -> Option<u64> {
    if !(1..=12).contains(&month) || day == 0 || day > 31 || year < 1970 {
        // 1970 之前 u64 会下溢 panic；mihomo 不会输出这类时间，直接判非法
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year } as i64;
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp as u64 + 2) / 5 + day as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era as u64 * 146097 + doe - 719468)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

async fn fetch_connections(port: u16, secret: &str) -> Result<Vec<u8>, String> {
    // 控制器端口可能被同机其他进程抢占：没有超时会永久卡住站点记录与速率任务。
    const IO_TIMEOUT: Duration = Duration::from_secs(3);
    let mut stream = tokio::time::timeout(
        IO_TIMEOUT,
        tokio::net::TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .map_err(|_| "连接控制器超时".to_string())?
    .map_err(|e| e.to_string())?;
    let req = format!(
        "GET /connections HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {secret}\r\nConnection: close\r\n\r\n"
    );
    tokio::time::timeout(IO_TIMEOUT, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| "写入控制器请求超时".to_string())?
        .map_err(|e| e.to_string())?;
    // 控制器端口可被同机任意进程抢占（见 ports/controller_port 的 TOCTOU），
    // 因此必须限流读取，不能先 read_to_end 再截断。
    const MAX_CONTROLLER_RESPONSE: u64 = 2_000_000;
    let mut buf = Vec::new();
    tokio::time::timeout(
        IO_TIMEOUT,
        (&mut stream)
            .take(MAX_CONTROLLER_RESPONSE + 1)
            .read_to_end(&mut buf),
    )
    .await
    .map_err(|_| "读取连接记录超时".to_string())?
    .map_err(|e| e.to_string())?;
    if buf.len() as u64 > MAX_CONTROLLER_RESPONSE {
        // 截断后去解析只会得到坏 JSON，且会每 2 秒刷一条无效采样：
        // 明确报“过大”，保留上一次成功的快照。
        return Err(format!(
            "连接记录超过 {} KB 上限，本次采样已跳过",
            MAX_CONTROLLER_RESPONSE / 1024
        ));
    }
    let text = String::from_utf8_lossy(&buf);
    if !text.starts_with("HTTP/1.1 200") && !text.starts_with("HTTP/1.0 200") {
        return Err(format!(
            "连接记录读取失败: {}",
            text.lines().next().unwrap_or("")
        ));
    }
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or(("", ""));
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked(body.as_bytes())
    } else {
        body.as_bytes().to_vec()
    };
    Ok(body)
}

/// 解 chunked 响应体。
///
/// 控制器返回的连接数一多，Go 就会改用 chunked 传输；按分隔符直接切出来的
/// 是带块长度前缀的文本，JSON 解析必然失败，连接记录和速率都会一直是空的。
fn decode_chunked(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    let mut rest = body;
    while let Some(pos) = rest.windows(2).position(|w| w == b"\r\n") {
        let header = String::from_utf8_lossy(&rest[..pos]).to_string();
        let size_text = header.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_text, 16) else {
            break;
        };
        rest = &rest[pos + 2..];
        if size == 0 {
            break;
        }
        if rest.len() < size {
            // 残块是损坏数据，拼进去只会产生坏 JSON；丢弃并保留已完整部分
            tracing::warn!("chunked 响应截断：期望 {size} 字节仅剩 {}", rest.len());
            break;
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size..];
        if rest.starts_with(b"\r\n") {
            rest = &rest[2..];
        }
    }
    out
}

pub fn controller_port(mixed: u16) -> u16 {
    for port in [19090u16, 19091, 19092, 19093] {
        if port == mixed {
            continue;
        }
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    19090
}

/// 外部控制器密钥：必须是密码学随机。
///
/// 旧实现用「纳秒时间 + PID」，可被本地进程预测；控制器虽只绑定 127.0.0.1，
/// 但同机进程能猜出密钥后即可读取全部连接与节点信息。
pub fn controller_secret() -> String {
    let mut bytes = [0u8; 16];
    if let Err(error) = getrandom::getrandom(&mut bytes) {
        // 系统 CSPRNG 不可用属于异常环境；退回时间+PID 保证功能可用，但要留痕。
        tracing::warn!("系统随机数不可用，控制器密钥降级为时间戳: {error}");
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        return format!("{nanos:x}{:x}", std::process::id());
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ─── 控制器 API 客户端（§4.1） ──────────────────────────────────────────

#[derive(Debug)]
enum ControllerError {
    Transport(String),
    HttpStatus { status: String, body: String },
}

impl std::fmt::Display for ControllerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(reason) => f.write_str(reason),
            Self::HttpStatus { status, body } if body.is_empty() => {
                write!(f, "控制器请求失败: {status}")
            }
            Self::HttpStatus { status, body } => {
                write!(f, "控制器请求失败: {status}: {body}")
            }
        }
    }
}

/// 通用控制器请求：统一 3s 超时、2MB 上限、Bearer 鉴权。
async fn controller_request(
    method: &str,
    path: &str,
    body: Option<&str>,
    port: u16,
    secret: &str,
) -> Result<String, ControllerError> {
    const IO_TIMEOUT: Duration = Duration::from_secs(3);
    let mut stream = tokio::time::timeout(
        IO_TIMEOUT,
        tokio::net::TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .map_err(|_| ControllerError::Transport("连接控制器超时".to_string()))?
    .map_err(|e| ControllerError::Transport(e.to_string()))?;
    let body_str = body.unwrap_or("");
    let content_len = if body.is_some() {
        format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body_str.len()
        )
    } else {
        String::new()
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {secret}\r\n{content_len}Connection: close\r\n\r\n{body_str}"
    );
    tokio::time::timeout(IO_TIMEOUT, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| ControllerError::Transport("写入控制器请求超时".to_string()))?
        .map_err(|e| ControllerError::Transport(e.to_string()))?;
    const MAX_RESPONSE: u64 = 2_000_000;
    let mut buf = Vec::new();
    tokio::time::timeout(
        IO_TIMEOUT,
        (&mut stream).take(MAX_RESPONSE + 1).read_to_end(&mut buf),
    )
    .await
    .map_err(|_| ControllerError::Transport("读取控制器响应超时".to_string()))?
    .map_err(|e| ControllerError::Transport(e.to_string()))?;
    if buf.len() as u64 > MAX_RESPONSE {
        return Err(ControllerError::Transport(
            "控制器响应超过 2MB 上限".to_string(),
        ));
    }
    let text = String::from_utf8_lossy(&buf);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| ControllerError::Transport("控制器响应头不完整".to_string()))?;
    let status = head.lines().next().unwrap_or("");
    let mut parts = status.split(' ');
    let version = parts.next().unwrap_or("");
    let code = parts.next().unwrap_or("");
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0")
        || code.len() != 3
        || !code.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(ControllerError::Transport(format!(
            "控制器响应状态无效: {status}"
        )));
    }
    let code = code
        .parse::<u16>()
        .map_err(|e| ControllerError::Transport(e.to_string()))?;
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked(body.as_bytes())
    } else {
        body.as_bytes().to_vec()
    };
    let body = String::from_utf8_lossy(&body).to_string();
    if !(200..300).contains(&code) {
        return Err(ControllerError::HttpStatus {
            status: status.to_string(),
            body: bounded_response_summary(&body),
        });
    }
    Ok(body)
}

/// 控制器实际 PROXY 组状态；成员名保留生成配置后的去重后缀、顺序等原值。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct ProxyGroup {
    pub now: String,
    pub all: Vec<String>,
}

/// 读取 PROXY 组当前节点和完整成员列表，缺失字段或字段类型错误均报错。
pub async fn proxy_group(port: u16, secret: &str) -> Result<ProxyGroup, String> {
    let body = controller_request("GET", "/proxies/PROXY", None, port, secret)
        .await
        .map_err(|error| error.to_string())?;
    serde_json::from_str(&body).map_err(|e| format!("解析代理组响应失败: {e}"))
}

/// 读当前出口节点名：`GET /proxies/PROXY` → `{"now": "节点名", "all": [...]}`。
pub async fn proxy_now(port: u16, secret: &str) -> Result<String, String> {
    Ok(proxy_group(port, secret).await?.now)
}

/// 切换 PROXY 组选中的节点：`PUT /proxies/PROXY` body `{"name":"..."}`。
pub async fn switch_proxy(name: &str, port: u16, secret: &str) -> Result<(), String> {
    let body = serde_json::to_string(&serde_json::json!({ "name": name }))
        .map_err(|e| format!("序列化切换请求失败: {e}"))?;
    controller_request("PUT", "/proxies/PROXY", Some(&body), port, secret)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// 切换 AI 组选中的节点：`PUT /proxies/AI` body `{"name":"..."}`。
///
/// AI 组是普通 `select`（内核不自行选路），PROXY 换线后必须显式同步，
/// 否则 AI 流量会停在一个已经失效的节点上。配置里没有 AI 组时内核返回 404，
/// 由调用方按「可忽略」处理。
pub async fn switch_ai(name: &str, port: u16, secret: &str) -> Result<(), String> {
    let body = serde_json::to_string(&serde_json::json!({ "name": name }))
        .map_err(|e| format!("序列化切换请求失败: {e}"))?;
    controller_request("PUT", "/proxies/AI", Some(&body), port, secret)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// PUT 后 GET 确认实际选中节点；仅确认一致才成功，不修改业务状态或回退到 DIRECT。
/// 调用方应串行化切换，成功后再提交本地状态；确认失败不代表远端 PUT 未生效。
pub async fn switch_proxy_confirmed(name: &str, port: u16, secret: &str) -> Result<(), String> {
    switch_proxy(name, port, secret).await?;
    let now = proxy_now(port, secret).await?;
    if now != name {
        return Err(format!("切换确认失败: 期望 {name:?}，实际 {now:?}"));
    }
    Ok(())
}

/// 测单节点 URL 延迟：`GET /proxies/{name}/delay?url=...&timeout=...`。
/// 返回毫秒延迟；失败返回错误。
pub async fn proxy_delay(
    name: &str,
    url: &str,
    timeout_ms: u32,
    port: u16,
    secret: &str,
) -> Result<u32, String> {
    let path = format!(
        "/proxies/{}/delay?url={}&timeout={}",
        urlencode(name),
        urlencode(url),
        timeout_ms
    );
    let body = match controller_request("GET", &path, None, port, secret).await {
        Ok(body) => body,
        Err(ControllerError::Transport(reason)) => {
            return Err(format!("controller_unavailable: {reason}"));
        }
        Err(ControllerError::HttpStatus { status, body }) => {
            if status.contains(" 503 ") || status.contains(" 504 ") {
                return Err(format!("node_unreachable: {status}: {body}"));
            }
            return Err(format!("controller_rejected: {status}: {body}"));
        }
    };
    let v: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("invalid_response: JSON 解析失败: {e}"))?;
    v.get("delay")
        .and_then(|d| d.as_u64())
        .and_then(|d| u32::try_from(d).ok())
        .ok_or_else(|| {
            format!(
                "invalid_response: 延迟探测失败: {}",
                bounded_response_summary(&body)
            )
        })
}

#[allow(dead_code)]
/// 热加载配置：`PUT /configs?force=true` body `{"payload": "<yaml>"}`。
pub async fn hot_reload(payload: &str, port: u16, secret: &str) -> Result<(), String> {
    let body = format!(
        r#"{{"payload":{}}}"#,
        serde_json::Value::String(payload.to_string())
    );
    controller_request("PUT", "/configs?force=true", Some(&body), port, secret)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn bounded_response_summary(body: &str) -> String {
    const MAX_SUMMARY_BYTES: usize = 256;
    static PATTERNS: OnceLock<Vec<regex::Regex>> = OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        vec![
            regex::Regex::new(r#"(?i)\b(?:authorization|proxy-authorization|cookie|set-cookie)[\s\"']*[:=]\s*[^\r\n]+"#).unwrap(),
            regex::Regex::new(r#"(?i)[a-z][a-z0-9+.-]*://[^\s<>\"']+"#).unwrap(),
            regex::Regex::new(r#"(?i)\b(?:password|passwd|pwd|secret|token|access[_-]?token|refresh[_-]?token|api[_-]?key|private[_-]?key|uuid)[\s\"']*[:=]\s*(?:\"[^\"]*\"|'[^']*'|[^\s,;}]+)"#).unwrap(),
            regex::Regex::new(r"(?i)\b[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}\b").unwrap(),
        ]
    });
    let mut safe = body.to_string();
    for pattern in patterns {
        safe = pattern.replace_all(&safe, "[redacted]").into_owned();
    }
    safe = safe
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let mut end = safe.len().min(MAX_SUMMARY_BYTES);
    while !safe.is_char_boundary(end) {
        end -= 1;
    }
    safe[..end].to_string()
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

// ─── 代理运行状态模型（§4.1 状态模型） ─────────────────────────────────

pub use crate::switch::{SwitchEvent, SwitchRecord};

/// 代理运行状态（由后台任务每 5s 刷新并缓存）。
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ProxyRunState {
    /// 实际出口节点（来自 `GET /proxies/PROXY.now`）。
    pub active_node: Option<String>,
    /// 手动目标节点；自动模式为空。
    pub desired_node: Option<String>,
    /// 最近切换记录。
    pub last_switch: Option<SwitchRecord>,
    /// 切换时间线（新的在前，最多 20 条）。
    ///
    /// `last_switch` 只够回答「刚才为什么换了」；排障时还要看「这一小时里换了
    /// 几次、都换到哪」。环形缓冲足够，不必入库。
    #[serde(default)]
    pub history: Vec<SwitchRecord>,
}

/// 线程安全的状态缓存。
#[derive(Clone, Default)]
pub struct ProxyStateCache(std::sync::Arc<std::sync::RwLock<ProxyRunState>>);

impl ProxyStateCache {
    pub fn get(&self) -> ProxyRunState {
        self.0.read().unwrap().clone()
    }

    pub fn set_active_node(&self, name: Option<String>) {
        self.0.write().unwrap().active_node = name;
    }

    pub fn set_desired_node(&self, name: Option<String>) {
        self.0.write().unwrap().desired_node = name;
    }

    /// 写入一次换线记录：同时更新实际出口、最近一条与时间线。
    ///
    /// 调用方负责在“内核已确认切换”之后调用；过期/作废的尝试不应写入。
    pub fn record_switch(&self, event: SwitchEvent) {
        let mut guard = self.0.write().unwrap();
        let record = event.into_record(crate::switch::unix_now());
        guard.active_node = record.to.clone();
        guard.last_switch = Some(record.clone());
        guard.history.insert(0, record);
        guard.history.truncate(crate::switch::SWITCH_HISTORY_LIMIT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_history_is_capped_and_newest_first() {
        let cache = ProxyStateCache::default();
        for index in 0..25 {
            cache.record_switch(SwitchEvent::new("failover", None, format!("n{index}")));
        }
        let state = cache.get();
        assert_eq!(
            state.history.len(),
            crate::switch::SWITCH_HISTORY_LIMIT,
            "环形缓冲要有上限"
        );
        assert_eq!(
            state.history[0].to.as_deref(),
            Some("n24"),
            "最新的排在最前"
        );
        assert_eq!(state.history[0].reason, "failover");
        assert_eq!(
            state.last_switch.and_then(|record| record.to).as_deref(),
            Some("n24"),
            "last_switch 与时间线保持一致"
        );
    }

    #[test]
    fn decodes_chunked_body() {
        let raw = b"4\r\n{\"a\"\r\n3\r\n:1}\r\n0\r\n\r\n";
        let out = String::from_utf8(decode_chunked(raw)).unwrap();
        assert_eq!(out, "{\"a\":1}");
    }

    #[test]
    fn null_connection_list_is_treated_as_empty() {
        // 内核无活动连接时返回 null：必须按空列表处理，
        // 否则每 2 秒一条 WARN，把真正的故障日志淹掉。
        let parsed: ConnectionsResponse =
            serde_json::from_str(r#"{"downloadTotal":0,"uploadTotal":0,"connections":null}"#)
                .expect("null 连接列表必须能解析");
        assert!(parsed.connections.is_empty());
        assert_eq!(parsed.download_total, 0);

        // 字段整个缺失时同样按空列表处理
        let parsed: ConnectionsResponse =
            serde_json::from_str(r#"{"downloadTotal":1,"uploadTotal":2}"#)
                .expect("缺失字段必须能解析");
        assert!(parsed.connections.is_empty());
        assert_eq!(parsed.upload_total, 2);
    }

    #[test]
    fn decodes_chunked_body_with_extensions_and_trailers() {
        let raw = b"5;foo=bar\r\nhello\r\n0\r\nX-Trailer: 1\r\n\r\n";
        let out = String::from_utf8(decode_chunked(raw)).unwrap();
        assert_eq!(out, "hello");
    }

    #[test]
    fn parses_proxy_and_direct_connections() {
        let value = serde_json::json!({
            "connections": [
                {
                    "id": "a",
                    "start": "2026-11-03T08:00:01.000Z",
                    "rule": "Match",
                    "chains": ["香港 01", "PROXY"],
                    "metadata": {"host": "example.com", "destinationPort": "443", "destinationIP": "1.1.1.1"}
                },
                {
                    "id": "b",
                    "start": "2026-11-03T08:00:02.000Z",
                    "rule": "GeoSite",
                    "chains": ["DIRECT"],
                    "metadata": {"host": "www.baidu.com", "destinationPort": "443"}
                },
                {
                    "id": "c",
                    "metadata": {"host": "127.0.0.1", "destinationPort": "7890"}
                }
            ]
        });
        let log = SiteLog::new();
        log.ingest(&value);
        let items = log.list();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].host, "www.baidu.com");
        assert_eq!(items[0].via, "直连");
        assert!(items[0].active, "刚解析出来的连接应仍为建立中");
        assert_eq!(items[1].host, "example.com");
        assert_eq!(items[1].via, "代理");
        assert_eq!(items[1].outbound, "香港 01");
        log.ingest(&value);
        assert_eq!(log.list().len(), 2, "同一连接不重复记录");
    }

    /// 连接关闭后必须转为「已结束」：否则界面会把历史记录成片显示成绿点。
    #[test]
    fn closed_connection_is_no_longer_active() {
        let log = SiteLog::new();
        log.ingest(&serde_json::json!({
            "connections": [
                {"id": "a", "metadata": {"host": "example.com", "destinationPort": "443"}},
                {"id": "b", "metadata": {"host": "github.com", "destinationPort": "443"}}
            ]
        }));
        assert!(log.list().iter().all(|hit| hit.active), "两条都开着");

        // 下一帧只剩 b：a 已关闭，但记录不能被删（历史仍然有价值）。
        log.ingest(&serde_json::json!({
            "connections": [
                {"id": "b", "metadata": {"host": "github.com", "destinationPort": "443"}}
            ]
        }));
        let items = log.list();
        assert_eq!(items.len(), 2, "已关闭的连接仍保留在历史里");
        let closed = items.iter().find(|hit| hit.id == "a").expect("a 应保留");
        assert!(!closed.active, "a 已关闭");
        let open = items.iter().find(|hit| hit.id == "b").expect("b 应存在");
        assert!(open.active, "b 仍建立中");
    }

    /// 断开代理后没有任何连接还在：记录全部标为已结束。
    #[test]
    fn pause_marks_everything_closed() {
        let log = SiteLog::new();
        log.ingest(&serde_json::json!({
            "connections": [
                {"id": "a", "metadata": {"host": "example.com", "destinationPort": "443"}}
            ]
        }));
        assert!(log.list()[0].active);
        log.pause();
        assert!(!log.list()[0].active);
    }

    #[test]
    fn parses_rfc3339_with_fraction_and_offsets() {
        let utc = parse_rfc3339_secs("2026-11-03T08:00:00Z").unwrap();
        // 小数秒不影响秒级结果（回归：".123Z" 曾被当成无时区直接判非法）
        assert_eq!(parse_rfc3339_secs("2026-11-03T08:00:00.123Z"), Some(utc));
        assert_eq!(
            parse_rfc3339_secs("2026-11-03T08:00:00.123456789Z"),
            Some(utc)
        );
        // 带小数秒的偏移
        assert_eq!(
            parse_rfc3339_secs("2026-11-03T16:00:00.123+08:00"),
            Some(utc)
        );
        assert_eq!(
            parse_rfc3339_secs("2026-11-03T03:00:00.500-05:00"),
            Some(utc)
        );
        // 无小数秒的偏移（原有能力）
        assert_eq!(parse_rfc3339_secs("2026-11-03T16:00:00+08:00"), Some(utc));
        assert_eq!(parse_rfc3339_secs("2026-11-03T08:00:00"), Some(utc));
        // 非法输入
        assert_eq!(parse_rfc3339_secs("garbage"), None);
        assert_eq!(parse_rfc3339_secs("2026-11-03T08:00:00.123X"), None);
    }

    #[test]
    fn traffic_rate_is_the_delta_between_samples() {
        let rate = rate_from_delta(1000, 500, 3000, 500, 1.0);
        assert_eq!(rate.down_bps, 2000);
        assert_eq!(rate.up_bps, 0);
    }

    #[test]
    fn traffic_rate_survives_counter_reset() {
        let rate = rate_from_delta(9000, 0, 100, 0, 1.0);
        assert_eq!(rate.down_bps, 0, "内核重启后累计值归零不产生负速率");
    }

    #[test]
    fn first_sample_has_no_baseline() {
        let log = SiteLog::new();
        log.ingest(
            &serde_json::json!({"downloadTotal": 1000, "uploadTotal": 500, "connections": []}),
        );
        assert_eq!(log.traffic(), TrafficRate::default());
    }
}

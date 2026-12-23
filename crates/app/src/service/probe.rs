//! 分流解释编排（设计文档 §7）：「这个域名会走哪条规则」。
//!
//! 解释器与配置生成共用同一套规则顺序（config-ir 的 rule_plan），
//! 自建规则从 [`super::rules::load_custom_rules`] 读取，保证「解释」与「执行」同源。

use crate::state::AppState;
use serde::Serialize;
use std::time::{Duration, Instant};
use tauri::Emitter;

use super::rules::{load_custom_rules, RuleDto};

#[derive(Serialize)]
pub struct RouteExplanationDto {
    pub host: String,
    pub port: u16,
    pub resolved_ips: Vec<String>,
    pub dns_attempted: bool,
    pub dns_succeeded: bool,
    pub rule_index: Option<usize>,
    pub rule: Option<RuleDto>,
    pub decision: String,
    pub target: String,
    /// 一句话说明（给人看），如"国内域名，不走代理"。
    pub note: String,
}

/// 解释 host:port 的分流走向（连接中按运行模式的模板，未连接按存储的偏好）。
pub(crate) async fn explain_route_inner(
    state: &AppState,
    host: String,
    port: u16,
) -> Result<RouteExplanationDto, String> {
    let host = host.trim().to_owned();
    if host.is_empty() || port == 0 {
        return Err("目标主机不能为空，端口必须为 1 到 65535".into());
    }

    // 分流写在内核配置里（自建规则 + 智能/全局/直连模板），
    // 解释器遍历 config-ir 的 rule_plan()（与 generate_config 同一顺序）。
    let mode = {
        let plan = state.active_plan.lock().await;
        match plan.as_ref() {
            Some(plan) => plan.routing_mode,
            None => crate::routing::load(&state.db)?,
        }
    };
    let custom = load_custom_rules(&state.db);
    // 解释器与配置生成同口径：AI 分流只由开关决定（全香港池的守卫差异属于边缘情况，
    // 解释结果仅供参考）。
    let ai_non_hk = super::enhance::ai_non_hk_enabled(&state.db);
    let explanation = crate::smart::explain(mode, &custom, &host, port, ai_non_hk).await;
    let rule = if let Some(ci) = explanation.custom_rule_index {
        custom.get(ci).map(|cr| RuleDto {
            id: 0,
            kind: match cr.kind {
                vane_config_ir::CustomRuleKind::DomainSuffix => "domain_suffix".into(),
                vane_config_ir::CustomRuleKind::DomainKeyword => "domain_keyword".into(),
                vane_config_ir::CustomRuleKind::IpCidr => "ip_cidr".into(),
                vane_config_ir::CustomRuleKind::GeoSite => "geosite".into(),
                vane_config_ir::CustomRuleKind::GeoIp => "geoip".into(),
                vane_config_ir::CustomRuleKind::ProcessName => "process_name".into(),
                vane_config_ir::CustomRuleKind::Final => "final".into(),
            },
            value: cr.value.clone(),
            target: cr.target.as_str().to_owned(),
            enabled: true,
        })
    } else {
        explanation.rule_index.map(|_index| RuleDto {
            id: 0,
            kind: explanation.rule_label.clone(),
            value: String::new(),
            target: explanation.target.clone(),
            enabled: true,
        })
    };
    Ok(RouteExplanationDto {
        host,
        port,
        resolved_ips: explanation
            .resolved_ips
            .into_iter()
            .map(|ip| ip.to_string())
            .collect(),
        dns_attempted: explanation.dns_attempted,
        dns_succeeded: explanation.dns_succeeded,
        rule_index: explanation.rule_index,
        rule,
        decision: "matched".into(),
        target: explanation.target,
        note: explanation.note,
    })
}

// ---------- 出口 IP 与带宽测速（设计文档 §7：观测的延伸） ----------

/// 出口 IP + 归属地 + 类型：ip-api 的免费接口一次就能拿到 IP、国家/地区/城市、
/// ISP 与 `hosting` / `mobile` / `proxy` 判定标签，不必再靠猜测。
///
/// 免费版只支持 HTTP（HTTPS 返回 403）；请求经本机代理隧道发出，明文仅存在于
/// 出口节点到 ip-api 这一跳，而查询内容本身就是出口 IP，不泄露额信息。
/// 限制 45 次/分：只在连接时与手动刷新时调用，远低于限额。
const EXIT_TYPE_URL: &str = "http://ip-api.com/json/";
/// 兜底：ipinfo 的 HTTPS 接口，只给归属地，不给 IP 类型。
const EXIT_GEO_URL: &str = "https://ipinfo.io/json";
/// 最后兜底：纯文本返回 IP，体积小、可直接 `trim()` 成 IP。
const EXIT_IP_URL: &str = "https://api.ipify.org";
/// ip-api 的字段裁剪：只要本处展示用得上的键，响应从数 KB 降到几百字节。
/// 不要 `country`（全名）：前端用 `countryCode` 查中文名，全名当代码用会得到一个
/// 无法识别的“代码”。
const EXIT_TYPE_FIELDS: &str =
    "status,message,query,countryCode,regionName,city,isp,org,as,hosting,mobile,proxy";
/// 测速源：按顺序尝试，任一成功即止。
///
/// 不能只依赖一家：Cloudflare 对同一出口 IP 会回 429（共享节点尤其容易撞上），
/// 而用户点一次「一键测速」不应该看到 429 就失败。OVH 的公共样本文件
/// 是稳定的备用源（实测固定返回 10 MiB）。
struct SpeedSource {
    label: &'static str,
    url: &'static str,
    /// 该源的样本体积（字节）：进度条的分母。
    bytes: u64,
}

const SPEED_TEST_SOURCES: &[SpeedSource] = &[
    SpeedSource {
        label: "Cloudflare",
        url: "https://speed.cloudflare.com/__down?bytes=10000000",
        bytes: 10_000_000,
    },
    SpeedSource {
        label: "OVH",
        url: "https://proof.ovh.net/files/10Mb.dat",
        bytes: 10_485_760,
    },
];
/// 测速下载的总时间上限：到此为止用已下载的字节数折算，慢线路也能出结果。
const SPEED_TEST_BUDGET: Duration = Duration::from_secs(8);
/// 进度事件的最小间隔：再密对界面没有意义，反而多占 IPC。
const SPEED_PROGRESS_INTERVAL: Duration = Duration::from_millis(150);
/// 限流后重试的默认等待：够短到用户不觉得卡，又足以渡过瞬时突发。
const SPEED_RETRY_BACKOFF: Duration = Duration::from_millis(400);
/// 尊重 `Retry-After`，但上限 1.5 秒：不让用户为了一个测速条干等。
const SPEED_RETRY_MAX_WAIT: Duration = Duration::from_millis(1500);

#[derive(Serialize)]
pub struct ExitIpDto {
    pub ip: String,
    /// 一次查询的往返耗时（毫秒）。
    pub latency_ms: u32,
    /// ISO 3166-1 alpha-2 国家/地区代码（如 `SG`、`JP`）。
    /// 归属地暂时查不到时为 None，IP 本身仍然有效。
    pub country: Option<String>,
    /// 省/州。
    pub region: Option<String>,
    pub city: Option<String>,
    /// 运营商 / ASN 组织名，如 `AS14061 DigitalOcean, LLC`。
    pub org: Option<String>,
    /// 接入商名称（ip-api 的 isp），比 org 更接近「谁给这条线提供网络」。
    pub isp: Option<String>,
    /// 网络类型：`datacenter` / `mobile` / `proxy` / `residential`。
    /// 由 ip-api 的 hosting / mobile / proxy 判定而来，查不到时为 None。
    pub ip_type: Option<String>,
}

#[derive(Serialize)]
pub struct SpeedTestDto {
    /// 下载速率（Mbps，十进制：1 Mbps = 1e6 bit/s）。
    pub mbps: f64,
    /// 本轮实际下载的字节数。
    pub bytes: u64,
    /// 实际测量耗时（毫秒）。
    pub duration_ms: u32,
    /// 实际出结果的测速源（主源限流时会自动换成备用源）。
    pub source: String,
}

/// 测速进度事件负载（事件名 `speed-progress`）。
///
/// 测速最长会跑 8 秒：界面靠它显示真实下载进度与实时速率，
/// 而不是只能转一个没有信息的圈。
#[derive(Serialize, Clone, Copy)]
pub struct SpeedProgressDto {
    pub bytes: u64,
    /// 本轮计划下载的总字节数（时上限可能先到，此时用已下载字节折算）。
    pub total_bytes: u64,
    pub elapsed_ms: u32,
}

/// 当前运行的本地混合端口；未连接时给出明确提示。
async fn active_mixed_port(state: &AppState) -> Result<u16, String> {
    let plan = state.active_plan.lock().await;
    plan.as_ref()
        .map(|plan| plan.port)
        .ok_or_else(|| "代理未连接".to_string())
}

/// 查询当前出口 IP、归属地与网络类型（经本地代理真实访问）。
///
/// 链路：ip-api（IP + 归属地 + hosting/mobile 判定）→ ipinfo（仅归属地）
/// → ipify（仅 IP）。任一步成功即返回，只是字段多少不同。
///
/// 归属地与类型都是反查结果，新建机房、频繁换绑的 IP 可能滞后，
/// 因此界面把它当参考值展示，而不是定位结论。
pub(crate) async fn exit_ip_inner(state: &AppState) -> Result<ExitIpDto, String> {
    let port = active_mixed_port(state).await?;
    let client = state
        .http
        .proxied_client(port)
        .map_err(|e| format!("初始化代理客户端失败: {e:#}"))?;
    let mut errors: Vec<String> = Vec::new();
    match fetch_exit_type(&client).await {
        Ok(view) => return Ok(view),
        Err(error) => errors.push(error),
    }
    match fetch_exit_geo(&client).await {
        Ok(view) => return Ok(view),
        Err(error) => errors.push(error),
    }
    fetch_exit_ip(&client)
        .await
        .map_err(|error| format!("{}；兜底查询也失败: {error}", errors.join("；")))
}

/// ip-api 的 JSON 视图。字段名按接口的 camelCase 映射。
#[derive(serde::Deserialize)]
struct IpApiBody {
    #[serde(default)]
    status: String,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default, rename = "countryCode")]
    country_code: Option<String>,
    #[serde(default, rename = "regionName")]
    region_name: Option<String>,
    #[serde(default)]
    city: Option<String>,
    #[serde(default)]
    isp: Option<String>,
    #[serde(default)]
    org: Option<String>,
    #[serde(default, rename = "as")]
    asn: Option<String>,
    #[serde(default)]
    hosting: bool,
    #[serde(default)]
    mobile: bool,
    #[serde(default)]
    proxy: bool,
}

/// ipinfo 的 JSON 视图：只取本处需要展示的字段。
#[derive(serde::Deserialize)]
struct IpInfoBody {
    ip: Option<String>,
    country: Option<String>,
    region: Option<String>,
    city: Option<String>,
    org: Option<String>,
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// 把 ip-api 的三个布尔标签归成一个类型。
///
/// 优先级：机房 > 移动 > 已知代理 > 住宅。一个机房里的手机号流量仍然算机房，
/// 用户关心的是「这是不是机房 IP」这个主要问题。
fn classify_network(hosting: bool, mobile: bool, proxy: bool) -> &'static str {
    if hosting {
        "datacenter"
    } else if mobile {
        "mobile"
    } else if proxy {
        "proxy"
    } else {
        "residential"
    }
}

/// 主渠道：ip-api 同时给归属地与 IP 类型（免费版只支持 http）。
async fn fetch_exit_type(client: &reqwest::Client) -> Result<ExitIpDto, String> {
    let url = format!("{EXIT_TYPE_URL}?fields={EXIT_TYPE_FIELDS}");
    let started = Instant::now();
    let response = tokio::time::timeout(Duration::from_secs(5), client.get(&url).send())
        .await
        .map_err(|_| "查询出口 IP 类型超时".to_string())?
        .map_err(|e| format!("查询出口 IP 类型失败: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("IP 类型服务返回 {}", response.status()));
    }
    let body = tokio::time::timeout(Duration::from_secs(3), response.text())
        .await
        .map_err(|_| "读取出口 IP 类型超时".to_string())?
        .map_err(|e| format!("读取出口 IP 类型失败: {e}"))?;
    let parsed: IpApiBody =
        serde_json::from_str(&body).map_err(|_| "IP 类型服务返回了无法解析的内容".to_string())?;
    // 失败响应也是 200：status=fail + message（如 invalid query / private range）。
    if !parsed.status.eq_ignore_ascii_case("success") {
        return Err(format!(
            "IP 类型服务未返回结果：{}",
            parsed.message.unwrap_or_else(|| "未知原因".into())
        ));
    }
    let ip = non_empty(parsed.query).ok_or_else(|| "IP 类型服务没有返回出口 IP".to_string())?;
    Ok(ExitIpDto {
        ip,
        latency_ms: started.elapsed().as_millis().min(u32::MAX as u128) as u32,
        country: non_empty(parsed.country_code).map(|code| code.to_uppercase()),
        region: non_empty(parsed.region_name),
        city: non_empty(parsed.city),
        // org 优先用 ASN 行：它与 ipinfo 的 org 形式一致，也包含自家 AS 号。
        org: non_empty(parsed.asn).or_else(|| non_empty(parsed.org)),
        isp: non_empty(parsed.isp),
        ip_type: Some(classify_network(parsed.hosting, parsed.mobile, parsed.proxy).to_string()),
    })
}

async fn fetch_exit_geo(client: &reqwest::Client) -> Result<ExitIpDto, String> {
    let started = Instant::now();
    let response = tokio::time::timeout(Duration::from_secs(6), client.get(EXIT_GEO_URL).send())
        .await
        .map_err(|_| "查询出口归属地超时".to_string())?
        .map_err(|e| format!("查询出口归属地失败: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("归属地服务返回 {}", response.status()));
    }
    let body = tokio::time::timeout(Duration::from_secs(3), response.text())
        .await
        .map_err(|_| "读取出口归属地超时".to_string())?
        .map_err(|e| format!("读取出口归属地失败: {e}"))?;
    // 限流时 ipinfo 也会回 200 + error 字段：按解析失败走兜底，而不是把错误当归属地。
    let parsed: IpInfoBody =
        serde_json::from_str(&body).map_err(|_| "归属地服务返回了无法解析的内容".to_string())?;
    let ip = non_empty(parsed.ip).ok_or_else(|| "归属地服务没有返回出口 IP".to_string())?;
    Ok(ExitIpDto {
        ip,
        latency_ms: started.elapsed().as_millis().min(u32::MAX as u128) as u32,
        country: non_empty(parsed.country).map(|code| code.to_uppercase()),
        region: non_empty(parsed.region),
        city: non_empty(parsed.city),
        org: non_empty(parsed.org),
        // 这个兜底渠道不给 ISP 与类型：界面就不显示类型标注，不猜。
        isp: None,
        ip_type: None,
    })
}

/// 兜底：只拿 IP，不要求归属地。
async fn fetch_exit_ip(client: &reqwest::Client) -> Result<ExitIpDto, String> {
    let started = Instant::now();
    let response = tokio::time::timeout(Duration::from_secs(6), client.get(EXIT_IP_URL).send())
        .await
        .map_err(|_| "查询出口 IP 超时".to_string())?
        .map_err(|e| format!("查询出口 IP 失败: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("出口 IP 服务返回 {}", response.status()));
    }
    let body = tokio::time::timeout(Duration::from_secs(3), response.text())
        .await
        .map_err(|_| "读取出口 IP 超时".to_string())?
        .map_err(|e| format!("读取出口 IP 失败: {e}"))?;
    let ip = body.trim().to_owned();
    if ip.is_empty() {
        return Err("出口 IP 服务返回了空内容".into());
    }
    Ok(ExitIpDto {
        ip,
        latency_ms: started.elapsed().as_millis().min(u32::MAX as u128) as u32,
        country: None,
        region: None,
        city: None,
        org: None,
        isp: None,
        ip_type: None,
    })
}

/// 单个测速源的失败：既要给人看，也要告诉调度层"还值不值得再来一次"。
struct AttemptError {
    message: String,
    /// 限流（429）与 5xx 属于瞬时故障，换源或稍后重试都可能成功。
    retryable: bool,
    /// 服务端在 `Retry-After` 里要求的等待时长。
    retry_after: Option<Duration>,
}

impl AttemptError {
    fn fatal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            retry_after: None,
        }
    }
}

/// 一键带宽测速：经本地代理下载固定体积，按实际用时折算 Mbps。
///
/// 只统计下载方向（用户感知的「带宽」通常是下行）；达到时间上限即停，
/// 用已下载字节数折算，慢线路也能得到大致数字而不是直接超时。
///
/// 按 [`SPEED_TEST_SOURCES`] 逐个尝试：单源被限流（典型是 429）时，
/// 先按 `Retry-After` 短等一次重试，仍不行就换下一家，而不是把错误丢给用户。
pub(crate) async fn speed_test_inner(
    app: &tauri::AppHandle,
    state: &AppState,
) -> Result<SpeedTestDto, String> {
    let port = active_mixed_port(state).await?;
    let client = state
        .http
        .proxied_client(port)
        .map_err(|e| format!("初始化代理客户端失败: {e:#}"))?;
    let mut failures: Vec<String> = Vec::new();
    for source in SPEED_TEST_SOURCES {
        let mut last_error: Option<AttemptError> = None;
        // 每个源最多两次：瞬时限流往往等半秒就恢复。
        for attempt in 0..2 {
            match download_sample(app, &client, source).await {
                Ok(report) => return Ok(report),
                Err(error) => {
                    // 可重试且还有机会：等一小会儿再试同一个源。
                    let wait = (attempt == 0 && error.retryable).then(|| {
                        error
                            .retry_after
                            .unwrap_or(SPEED_RETRY_BACKOFF)
                            .min(SPEED_RETRY_MAX_WAIT)
                    });
                    last_error = Some(error);
                    match wait {
                        Some(wait) => tokio::time::sleep(wait).await,
                        None => break,
                    }
                }
            }
        }
        if let Some(error) = last_error {
            failures.push(format!("{} {}", source.label, error.message));
        }
    }
    Err(format!(
        "所有测速源都不可用（{}），请稍后重试或换一条线路",
        failures.join("；")
    ))
}

/// 非 2xx 响应分类：给用户看的说法 + 是否值得在原地重试。
fn classify_status(status: reqwest::StatusCode) -> (String, bool) {
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return ("被限流（429）".to_string(), true);
    }
    (
        format!("返回 {}", status.as_u16()),
        status.is_server_error(),
    )
}

/// 从一个源下载样本并折算速率。
async fn download_sample(
    app: &tauri::AppHandle,
    client: &reqwest::Client,
    source: &SpeedSource,
) -> Result<SpeedTestDto, AttemptError> {
    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + SPEED_TEST_BUDGET;
    // 换源/重试时把进度归零：否则界面会看到进度条从上一家的进度倒退回去。
    let _ = app.emit(
        "speed-progress",
        SpeedProgressDto {
            bytes: 0,
            total_bytes: source.bytes,
            elapsed_ms: 0,
        },
    );
    let mut response = tokio::time::timeout(Duration::from_secs(10), client.get(source.url).send())
        .await
        .map_err(|_| AttemptError {
            message: "请求超时".into(),
            retryable: true,
            retry_after: None,
        })?
        .map_err(|e| AttemptError::fatal(format!("请求失败: {e}")))?;
    let status = response.status();
    if !status.is_success() {
        // 429 / 5xx 是瞬时故障：等一会儿重试同一个源有意义。
        // 403/404 这类就不必重试了，直接换下一家。
        let (message, retryable) = classify_status(status);
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        return Err(AttemptError {
            message,
            retryable,
            retry_after,
        });
    }
    let mut bytes: u64 = 0;
    let mut last_report = Instant::now();
    loop {
        match tokio::time::timeout_at(deadline, response.chunk()).await {
            // 到点：用已下载的数据折算。
            Err(_) => break,
            Ok(Ok(Some(chunk))) => {
                bytes += chunk.len() as u64;
                // 每 ~150ms 推一次：界面能画出进度条与实时速率。
                if last_report.elapsed() >= SPEED_PROGRESS_INTERVAL {
                    last_report = Instant::now();
                    let _ = app.emit(
                        "speed-progress",
                        SpeedProgressDto {
                            bytes,
                            total_bytes: source.bytes,
                            elapsed_ms: started.elapsed().as_millis().min(u32::MAX as u128) as u32,
                        },
                    );
                }
            }
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                // 已经下到数据：按已下载量出结果；一个字节都没有才算失败。
                if bytes > 0 {
                    break;
                }
                return Err(AttemptError {
                    message: format!("下载中断: {e}"),
                    retryable: true,
                    retry_after: None,
                });
            }
        }
    }
    let elapsed = started.elapsed();
    if bytes == 0 {
        return Err(AttemptError {
            message: "未收到任何数据".into(),
            retryable: true,
            retry_after: None,
        });
    }
    let secs = elapsed.as_secs_f64().max(0.001);
    Ok(SpeedTestDto {
        mbps: (bytes as f64 * 8.0) / secs / 1_000_000.0,
        bytes,
        duration_ms: elapsed.as_millis().min(u32::MAX as u128) as u32,
        source: source.label.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::{classify_status, SPEED_TEST_SOURCES};
    use reqwest::StatusCode;

    /// 429 必须被判成可重试：这正是用户看到的「测速服务器返回 429」。
    #[test]
    fn throttling_is_retryable() {
        let (message, retryable) = classify_status(StatusCode::TOO_MANY_REQUESTS);
        assert!(retryable);
        assert!(message.contains("429"), "{message}");
    }

    #[test]
    fn server_errors_are_retryable_but_client_errors_are_not() {
        assert!(classify_status(StatusCode::BAD_GATEWAY).1);
        assert!(classify_status(StatusCode::SERVICE_UNAVAILABLE).1);
        assert!(!classify_status(StatusCode::FORBIDDEN).1);
        assert!(!classify_status(StatusCode::NOT_FOUND).1);
    }

    /// 每个源都必须声明正数体积：它为 0 会让进度条除零。
    #[test]
    fn every_source_declares_size() {
        assert!(SPEED_TEST_SOURCES.len() >= 2, "单源被限流就没有兜底了");
        for source in SPEED_TEST_SOURCES {
            assert!(source.bytes > 0, "{} 没声明样本体积", source.label);
            assert!(
                source.url.starts_with("https://"),
                "{} 的样本必须走 HTTPS，否则 IP 与流量会明文暴露",
                source.label
            );
        }
    }

    /// 机房优先：一个机房里的手机号流量仍然是机房 IP。
    #[test]
    fn network_classification_prefers_datacenter() {
        use super::classify_network;
        assert_eq!(classify_network(true, false, false), "datacenter");
        assert_eq!(classify_network(true, true, true), "datacenter");
        assert_eq!(classify_network(false, true, false), "mobile");
        assert_eq!(classify_network(false, false, true), "proxy");
        assert_eq!(classify_network(false, false, false), "residential");
    }

    /// ip-api 的关镀字段必须能解析，否则「机房IP」永远拿不到。
    #[test]
    fn parses_ip_api_payload() {
        use super::IpApiBody;
        let body: IpApiBody = serde_json::from_str(
            r#"{"status":"success","query":"45.32.100.1","country":"Singapore",
                "countryCode":"SG","regionName":"South West","city":"Singapore",
                "isp":"The Constant Company","org":"Vultr Holdings, LLC",
                "as":"AS20473 The Constant Company, LLC",
                "hosting":true,"mobile":false,"proxy":false}"#,
        )
        .expect("真实响应必须能解析");
        assert_eq!(body.status, "success");
        assert_eq!(body.country_code.as_deref(), Some("SG"));
        assert_eq!(
            body.asn.as_deref(),
            Some("AS20473 The Constant Company, LLC")
        );
        assert!(body.hosting);
    }

    /// 失败响应也是 200 + status=fail：必须能读出原因，而不是当成成功。
    #[test]
    fn parses_ip_api_failure_payload() {
        use super::IpApiBody;
        let body: IpApiBody = serde_json::from_str(
            r#"{"status":"fail","message":"private range","query":"10.0.0.1"}"#,
        )
        .expect("失败响应也必须能解析");
        assert_eq!(body.status, "fail");
        assert_eq!(body.message.as_deref(), Some("private range"));
    }
}

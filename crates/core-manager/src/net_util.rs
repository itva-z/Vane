//! 网络工具：CIDR 匹配与经 SOCKS 入口的 URL 延迟探测。
//!
//! 从 `dispatcher` crate 迁入（3c：删除 dispatcher 前先迁移）。

use anyhow::{bail, Result};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

// ─── CIDR ──────────────────────────────────────────────────────────────

/// 校验 CIDR 字符串是否合法（能解析且前缀长度合理）。
pub fn valid_cidr(cidr: &str) -> bool {
    let Some((addr, _)) = cidr.split_once('/') else {
        return false;
    };
    addr.parse::<IpAddr>().is_ok_and(|ip| ip_in_cidr(ip, cidr))
}

/// 无依赖的 CIDR 匹配（IPv4/IPv6 前缀比较；解析失败返回 false）。
pub fn ip_in_cidr(ip: IpAddr, cidr: &str) -> bool {
    let Some((addr, plen)) = cidr.split_once('/') else {
        return false;
    };
    let Ok(net) = addr.parse::<IpAddr>() else {
        return false;
    };
    let Ok(plen) = plen.parse::<u8>() else {
        return false;
    };
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            if plen > 32 {
                return false;
            }
            let mask = if plen == 0 {
                0
            } else {
                u32::MAX << (32 - plen)
            };
            (u32::from(a) & mask) == (u32::from(b) & mask)
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            if plen > 128 {
                return false;
            }
            let mask = if plen == 0 {
                0
            } else {
                u128::MAX << (128 - plen)
            };
            (u128::from(a) & mask) == (u128::from(b) & mask)
        }
        _ => false,
    }
}

// ─── SOCKS5 客户端 ─────────────────────────────────────────────────────

/// 与 SOCKS5 代理建立 TCP 连接（CONNECT）。
async fn socks5_connect(upstream: SocketAddr, host: &str, port: u16) -> Result<TcpStream> {
    let mut s = TcpStream::connect(upstream).await?;
    s.write_all(&[0x05, 0x01, 0x00]).await?;
    let mut resp = [0u8; 2];
    s.read_exact(&mut resp).await?;
    if resp[0] != 0x05 || resp[1] != 0x00 {
        bail!("上游 SOCKS 认证失败");
    }
    // CONNECT request
    let host_bytes = host.as_bytes();
    let mut req = vec![0x05, 0x01, 0x00];
    if let Ok(ip) = host.parse::<IpAddr>() {
        match ip {
            IpAddr::V4(v4) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                req.push(0x04);
                req.extend_from_slice(&v6.octets());
            }
        }
    } else {
        req.push(0x03);
        req.push(host_bytes.len() as u8);
        req.extend_from_slice(host_bytes);
    }
    req.extend_from_slice(&port.to_be_bytes());
    s.write_all(&req).await?;
    let mut reply = [0u8; 4];
    s.read_exact(&mut reply).await?;
    if reply[1] != 0x00 {
        bail!("上游 CONNECT 失败（code={}）", reply[1]);
    }
    // Drain bind address
    let atyp = reply[3];
    let addr_len = match atyp {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut len = [0u8; 1];
            s.read_exact(&mut len).await?;
            len[0] as usize
        }
        _ => bail!("未知 ATYP={atyp}"),
    };
    let mut _addr = vec![0u8; addr_len + 2];
    s.read_exact(&mut _addr).await?;
    Ok(s)
}

// ─── URL 延迟探测 ──────────────────────────────────────────────────────

const PROBE_URL: &str = "http://www.gstatic.com/generate_204";
const FALLBACK_PROBE_URL: &str = "http://cp.cloudflare.com/generate_204";

/// 建连阶段预算，包含 TCP 握手（域名解析已在本机完成，见 `resolve_endpoint`）。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
/// 本机解析预算。系统解析器命中缓存时是毫秒级，这里只防解析器挂死。
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(2);
/// 请求发出后等待响应状态行的预算。
const READ_TIMEOUT: Duration = Duration::from_secs(4);
/// 两个目标都失败后的快速复检间隔：此时解析结果通常已进缓存，二次探测
/// 能迅速成功，用来滤掉单次抖动而不是把抖动升级成故障。
const RETRY_DELAY: Duration = Duration::from_millis(150);
/// 单次探测（含一次复检）的总预算，避免把巡检周期拉得过长。
const TOTAL_BUDGET: Duration = Duration::from_secs(15);
const MAX_STATUS_LINE: u64 = 1024;

/// 一轮探测的结果。
///
/// 判定规则是「任一目标连通即通过」：两个目标只是同一入口的两条对照样本，
/// 单条失败不足以否定入口。失败的那一侧记进 `degraded`，让「部分可用」
/// 既不冒充完全健康，也不被当成完全不可用。
#[derive(Clone, Debug, Default)]
pub struct ProbeOutcome {
    pub latency_ms: u32,
    /// 本轮命中的目标域名。
    pub target: String,
    /// 本轮失败的目标及原因，成功的轮次通常为空。
    pub degraded: Vec<String>,
}

/// 探测预算。抽成结构体是为了让单测能用毫秒级预算覆盖「建连超时 / 响应超时 /
/// 复检」三条路径，而不是让测试真的等 6 秒。
#[derive(Clone, Copy)]
struct ProbeBudget {
    resolve: Duration,
    connect: Duration,
    read: Duration,
    retry: Duration,
    total: Duration,
}

impl Default for ProbeBudget {
    fn default() -> Self {
        Self {
            resolve: RESOLVE_TIMEOUT,
            connect: CONNECT_TIMEOUT,
            read: READ_TIMEOUT,
            retry: RETRY_DELAY,
            total: TOTAL_BUDGET,
        }
    }
}

/// 经 SOCKS 入口请求 HTTP 204，测量连接及响应状态行耗时。
///
/// 两个目标并行探测、取更快的一侧；全部失败才复检一次。错误文本会带上
/// 目标域名与失败阶段（建连 / 响应），便于直接归因而非笼统报「超时」。
pub async fn url_ping(socks_addr: SocketAddr) -> Result<ProbeOutcome> {
    let budget = ProbeBudget::default();
    tokio::time::timeout(budget.total, probe_with_retry(socks_addr, budget))
        .await
        .map_err(|_| anyhow::anyhow!("探测超时（总预算 {}s）", budget.total.as_secs()))?
}

async fn probe_with_retry(socks_addr: SocketAddr, budget: ProbeBudget) -> Result<ProbeOutcome> {
    let mut last_errors = Vec::new();
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(budget.retry).await;
        }
        let (primary, fallback) = tokio::join!(
            probe_target(socks_addr, PROBE_URL, budget),
            probe_target(socks_addr, FALLBACK_PROBE_URL, budget),
        );
        match pick_round(primary, fallback) {
            Ok(outcome) => return Ok(outcome),
            Err(errors) => last_errors = errors,
        }
    }
    Err(anyhow::anyhow!("{}", last_errors.join("；")))
}

/// 单个探测目标的失败分类。
enum ProbeFailure {
    /// 拿到了 HTTP 响应，但状态是 4xx（如 403）：对端拒绝了这个探测 URL。
    /// 路径（本地入口 → 隧道 → 对端）其实是通的，只是目标站点不接受该请求。
    Rejected { latency_ms: u32 },
    /// 其它任何失败：解析 / 建连 / 响应超时、SOCKS 失败。入口或隧道确实不通。
    Unreachable(anyhow::Error),
}

impl From<anyhow::Error> for ProbeFailure {
    fn from(error: anyhow::Error) -> Self {
        ProbeFailure::Unreachable(error)
    }
}

/// 单个探测目标的结论，用于把「对端拒绝」和「真的不通」分开。
#[derive(Clone, Debug)]
enum TargetOutcome {
    /// 收到 204：干净通过。
    Clean { latency_ms: u32, host: String },
    /// 收到 4xx：对端拒绝该 URL，路径是通的，不算入口降级。
    Rejected { latency_ms: u32, host: String },
    /// 建连 / 响应超时或 SOCKS 失败：入口或隧道确实不通。
    Dead { reason: String },
}

/// 从 HTTP 状态行里取状态码（`HTTP/1.1 403 Forbidden` → `403`）。
fn status_code(status_line: &str) -> Option<u16> {
    status_line.split_whitespace().nth(1)?.parse().ok()
}

/// 从一轮的两个结果里挑出结论。抽成纯函数便于覆盖判定规则。
///
/// 判定规则：
/// - 任一侧收到 204 → 通过，取更快的那侧；
/// - 没有 204、但有一侧收到 4xx → 也算通过（HTTP 响应回来说明入口+隧道是通的），
///   403 这类「对端拒绝」不计入 `degraded`；
/// - 只有真正不通（超时 / 建连失败）的目标才进 `degraded`；
/// - 两侧都不通才判失败。
fn pick_round(
    primary: TargetOutcome,
    fallback: TargetOutcome,
) -> Result<ProbeOutcome, Vec<String>> {
    let mut best_clean: Option<(u32, String)> = None;
    let mut best_rejected: Option<(u32, String)> = None;
    let mut dead: Vec<String> = Vec::new();
    for outcome in [primary, fallback] {
        match outcome {
            TargetOutcome::Clean { latency_ms, host } => {
                let better = match &best_clean {
                    Some((best, _)) => latency_ms < *best,
                    None => true,
                };
                if better {
                    best_clean = Some((latency_ms, host));
                }
            }
            TargetOutcome::Rejected { latency_ms, host } => {
                let better = match &best_rejected {
                    Some((best, _)) => latency_ms < *best,
                    None => true,
                };
                if better {
                    best_rejected = Some((latency_ms, host));
                }
            }
            TargetOutcome::Dead { reason } => dead.push(reason),
        }
    }
    match best_clean.or(best_rejected) {
        Some((latency_ms, target)) => Ok(ProbeOutcome {
            latency_ms,
            target,
            // 只有真的不通的目标才计入降级；4xx 已在上面的分支里排除。
            degraded: dead,
        }),
        None => Err(dead),
    }
}

async fn probe_target(socks_addr: SocketAddr, url: &str, budget: ProbeBudget) -> TargetOutcome {
    let host = Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .unwrap_or_else(|| url.to_owned());
    match url_ping_url(socks_addr, url, budget).await {
        Ok(latency_ms) => TargetOutcome::Clean { latency_ms, host },
        Err(ProbeFailure::Rejected { latency_ms }) => TargetOutcome::Rejected { latency_ms, host },
        Err(ProbeFailure::Unreachable(error)) => TargetOutcome::Dead {
            reason: format!("{host}: {error:#}"),
        },
    }
}

async fn url_ping_url(
    socks_addr: SocketAddr,
    url: &str,
    budget: ProbeBudget,
) -> Result<u32, ProbeFailure> {
    let target = Url::parse(url).map_err(|error| ProbeFailure::Unreachable(error.into()))?;
    let host = target.host_str().unwrap_or_default().to_owned();
    let port = target.port_or_known_default().unwrap_or(80);
    let path = target.path().to_owned();
    let start = Instant::now();
    // 先在本机把域名换成地址，Host 头仍用原域名。
    //
    // 实测：经海外家宽节点让出口侧解析域名要 3–6s，同一目标改用已解析 IP
    // 只要 0.1–0.6s；换 DoH、加 nameserver-policy、砍到单个 nameserver 都
    // 没有改善——那是节点侧的解析开销，不属于「本地入口是否可用」。入口巡检
    // 要回答的是「本地入口能否把真实 HTTP 请求送到目的地」，所以解析放在
    // 本机做，Host 头保留域名；4xx 归为「对端拒绝」，只有超时/建连失败才算入口不可用。
    let endpoint = resolve_endpoint(&host, budget.resolve)
        .await
        .unwrap_or_else(|| host.clone());
    // 建连与取响应分开计时：一个是「隧道不通」，一个是「对端不回包」，
    // 两者处置完全不同，合并成一个 timeout 会把原因埋掉。
    let mut stream =
        tokio::time::timeout(budget.connect, socks5_connect(socks_addr, &endpoint, port))
            .await
            .map_err(|_| anyhow::anyhow!("建连超时(>{}s)", budget.connect.as_secs()))??;
    let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    let status_line = tokio::time::timeout(budget.read, async move {
        stream.write_all(request.as_bytes()).await?;
        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        let n = (&mut reader)
            .take(MAX_STATUS_LINE)
            .read_line(&mut status_line)
            .await?;
        if n == 0 {
            bail!("响应为空");
        }
        Ok::<String, anyhow::Error>(status_line)
    })
    .await
    .map_err(|_| anyhow::anyhow!("响应超时(>{}s)", budget.read.as_secs()))??;
    let latency_ms = start.elapsed().as_millis().min(u32::MAX as u128) as u32;
    let status_line = status_line.trim();
    match status_code(status_line) {
        Some(204) => Ok(latency_ms),
        // 4xx = 对端拒绝了这个 URL。请求确实送达到了对端（拿到了 HTTP 响应），
        // 说明本地入口和隧道是通的，所以归为「拒绝」而不是「不可用」。
        Some(code) if (400..500).contains(&code) => Err(ProbeFailure::Rejected { latency_ms }),
        _ => Err(ProbeFailure::Unreachable(anyhow::anyhow!(
            "非 204 响应: {status_line}"
        ))),
    }
}

/// 本机解析：优先 IPv4，取第一个地址。
///
/// 解析失败返回 None，调用方退回域名直连——宁可让这一轮慢一点，也不要因为
/// 本机解析器异常就判入口不可用。
async fn resolve_endpoint(host: &str, timeout: Duration) -> Option<String> {
    if host.parse::<IpAddr>().is_ok() {
        return Some(host.to_owned());
    }
    let addrs = tokio::time::timeout(timeout, tokio::net::lookup_host((host, 80)))
        .await
        .ok()?
        .ok()?;
    let mut fallback = None;
    for addr in addrs {
        match addr.ip() {
            IpAddr::V4(v4) => return Some(v4.to_string()),
            ip => {
                fallback.get_or_insert_with(|| ip.to_string());
            }
        }
    }
    fallback
}

// url crate 依赖
use url::Url;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_cidr_checks_format() {
        assert!(valid_cidr("10.0.0.0/8"));
        assert!(valid_cidr("fd00::/8"));
        assert!(!valid_cidr("10.0.0.0"));
        assert!(!valid_cidr("abc/8"));
    }

    #[test]
    fn ip_in_cidr_matches_prefix() {
        assert!(ip_in_cidr("10.1.2.3".parse().unwrap(), "10.0.0.0/8"));
        assert!(!ip_in_cidr("11.1.2.3".parse().unwrap(), "10.0.0.0/8"));
    }

    #[test]
    fn pick_round_prefers_lower_latency() {
        let outcome = pick_round(
            TargetOutcome::Clean {
                latency_ms: 120,
                host: "a".into(),
            },
            TargetOutcome::Clean {
                latency_ms: 80,
                host: "b".into(),
            },
        )
        .unwrap();
        assert_eq!(outcome.latency_ms, 80);
        assert_eq!(outcome.target, "b");
        assert!(outcome.degraded.is_empty());
    }

    #[test]
    fn one_good_target_is_enough_and_other_side_is_recorded() {
        let outcome = pick_round(
            TargetOutcome::Clean {
                latency_ms: 120,
                host: "a".into(),
            },
            TargetOutcome::Dead {
                reason: "b: 解析/建连超时(>6s)".into(),
            },
        )
        .expect("单个目标成功就必须判定通过");
        assert_eq!(outcome.latency_ms, 120);
        assert_eq!(outcome.degraded, vec!["b: 解析/建连超时(>6s)".to_string()]);
    }

    #[test]
    fn both_targets_failing_keeps_both_reasons() {
        let errors = pick_round(
            TargetOutcome::Dead {
                reason: "a: 响应超时(>4s)".into(),
            },
            TargetOutcome::Dead {
                reason: "b: 解析/建连超时(>6s)".into(),
            },
        )
        .expect_err("两个目标都失败才算失败");
        assert_eq!(errors.len(), 2, "两个目标的原因都要留下");
    }

    /// 403（对端拒绝）说明路径已通，不能计入入口降级噪声。
    #[test]
    fn rejected_url_is_not_counted_as_degraded() {
        let outcome = pick_round(
            TargetOutcome::Clean {
                latency_ms: 90,
                host: "www.gstatic.com".into(),
            },
            TargetOutcome::Rejected {
                latency_ms: 80,
                host: "cp.cloudflare.com".into(),
            },
        )
        .unwrap();
        assert_eq!(outcome.latency_ms, 90);
        assert_eq!(outcome.target, "www.gstatic.com");
        assert!(
            outcome.degraded.is_empty(),
            "403 不能计入降级: {:?}",
            outcome.degraded
        );
    }

    /// 两侧都 403：拿到了 HTTP 响应就说明入口通，不能判成不可用。
    #[test]
    fn both_rejected_still_counts_as_reachable() {
        let outcome = pick_round(
            TargetOutcome::Rejected {
                latency_ms: 70,
                host: "a".into(),
            },
            TargetOutcome::Rejected {
                latency_ms: 60,
                host: "b".into(),
            },
        )
        .unwrap();
        assert_eq!(outcome.latency_ms, 60);
        assert_eq!(outcome.target, "b");
        assert!(outcome.degraded.is_empty());
    }

    /// 一侧 403、另一侧超时：403 证明入口是通的，只有超时那一侧算真正的降级。
    #[test]
    fn rejected_plus_timeout_keeps_only_the_timeout() {
        let outcome = pick_round(
            TargetOutcome::Rejected {
                latency_ms: 70,
                host: "a".into(),
            },
            TargetOutcome::Dead {
                reason: "b: 响应超时(>4s)".into(),
            },
        )
        .unwrap();
        assert_eq!(outcome.target, "a");
        assert_eq!(outcome.degraded, vec!["b: 响应超时(>4s)".to_string()]);
    }

    #[test]
    fn status_code_parses_status_line() {
        assert_eq!(status_code("HTTP/1.1 204 No Content"), Some(204));
        assert_eq!(status_code("HTTP/1.1 403 Forbidden"), Some(403));
        assert_eq!(status_code("garbage"), None);
    }

    /// 入口只接受连接、永远不回 SOCKS 应答：应报「建连超时」，且复检一次后放弃。
    #[tokio::test]
    async fn dead_entry_reports_connect_stage_after_retry() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        let budget = ProbeBudget {
            resolve: Duration::from_millis(10),
            connect: Duration::from_millis(80),
            read: Duration::from_millis(80),
            retry: Duration::from_millis(10),
            total: Duration::from_secs(2),
        };
        let error = tokio::time::timeout(Duration::from_secs(3), probe_with_retry(addr, budget))
            .await
            .expect("复检后必须及时返回")
            .expect_err("入口不可用必须报错")
            .to_string();
        assert!(error.contains("建连超时"), "错误应指明建连阶段: {error}");
        assert!(
            error.contains("www.gstatic.com"),
            "错误应带上目标域名: {error}"
        );
        assert!(
            error.contains("cp.cloudflare.com"),
            "两个目标的原因都要保留: {error}"
        );
    }

    /// 对端接受连接但不回 HTTP：应报「响应超时」，与建连超时区分开。
    #[tokio::test]
    async fn silent_peer_reports_read_stage() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                // 完成 SOCKS5 握手后就不再回应 GET。域名与 IP 两种 ATYP 都要认。
                let mut greet = [0u8; 3];
                if stream.read_exact(&mut greet).await.is_err() {
                    continue;
                }
                let _ = stream.write_all(&[0x05, 0x00]).await;
                let mut head = [0u8; 4];
                if stream.read_exact(&mut head).await.is_err() {
                    continue;
                }
                let tail = match head[3] {
                    0x01 => 4 + 2,
                    0x03 => {
                        let mut len = [0u8; 1];
                        let _ = stream.read_exact(&mut len).await;
                        len[0] as usize + 2
                    }
                    _ => 16 + 2,
                };
                let mut skip = vec![0u8; tail];
                let _ = stream.read_exact(&mut skip).await;
                let _ = stream
                    .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await;
                held.push(stream);
            }
        });
        let budget = ProbeBudget {
            resolve: Duration::from_millis(10),
            connect: Duration::from_secs(1),
            read: Duration::from_millis(80),
            retry: Duration::from_millis(10),
            total: Duration::from_secs(3),
        };
        let error = tokio::time::timeout(Duration::from_secs(4), probe_with_retry(addr, budget))
            .await
            .expect("必须及时返回")
            .expect_err("无响应必须报错")
            .to_string();
        assert!(error.contains("响应超时"), "错误应指明响应阶段: {error}");
    }
}

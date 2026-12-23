//! 节点测速（设计文档 §7：TCP 握手耗时直连节点地址）。
//!
//! 经内核的真实 URL 探测用于当前出口巡检（health / policy_runner），不在节点列表测速里。
//!
//! UDP 传输类协议（hysteria2/tuic/wireguard/hysteria）无法 TCP 握手，
//! 改用 ICMP 回显测 RTT，让这些节点也能参与测速与自动选路，不至于被废弃。

use anyhow::{anyhow, Context, Result};
use std::time::{Duration, Instant};
use vane_config_ir::{ProtocolKind, ProxyNode};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const ICMP_TIMEOUT_MS: u32 = 1500;

/// 该节点能否用 TCP 握手测延迟。
///
/// hysteria / hysteria2 / tuic / wireguard 是 UDP 传输，TCP 探测必然失败，
/// 这类节点走 ICMP 探测（`probe_node_latency`）。
pub fn can_probe_tcp(node: &ProxyNode) -> bool {
    can_probe_tcp_kind(node.protocol)
}

/// 按协议判断是否 TCP 探测。
///
/// 元数据路径（摘要）只有协议枚举、没有完整节点，不能为了一个判断去水合凭据。
pub fn can_probe_tcp_kind(kind: ProtocolKind) -> bool {
    !matches!(
        kind,
        ProtocolKind::Hysteria
            | ProtocolKind::Hysteria2
            | ProtocolKind::Tuic
            | ProtocolKind::WireGuard
    )
}

/// 统一测速入口：TCP 协议握手测速；UDP 传输协议用 ICMP RTT。
/// 两条路径都失败时返回 None（延迟未知，不等于节点不可用）。
pub async fn probe_node_latency(node: &ProxyNode) -> Option<u32> {
    probe_endpoint_latency(&node.server, node.port, node.protocol).await
}

/// 端点探针：只需要协议、地址、端口，供元数据路径（测速页、自动选路）使用。
///
/// 地址为空或端口为 0 说明节点配置已损坏，直接返回 None——不要为这种节点
/// 去 spawn 一个必然失败的 ping。
pub async fn probe_endpoint_latency(server: &str, port: u16, kind: ProtocolKind) -> Option<u32> {
    let server = server.trim();
    if server.is_empty() || port == 0 {
        return None;
    }
    if can_probe_tcp_kind(kind) {
        tcp_ping(server, port).await.ok()
    } else {
        icmp_ping(server).await.ok()
    }
}

/// TCP 握手耗时（毫秒）。域名会经系统解析后连接。
pub async fn tcp_ping(server: &str, port: u16) -> Result<u32> {
    tcp_ping_timeout(server, port, DEFAULT_TIMEOUT).await
}

/// host:port 拼接：IPv6 字面量必须加方括号，否则 `fd01::2:443` 必然解析失败。
pub(crate) fn join_host_port(server: &str, port: u16) -> String {
    if server.contains(':') && !server.starts_with('[') {
        format!("[{server}]:{port}")
    } else {
        format!("{server}:{port}")
    }
}

pub async fn tcp_ping_timeout(server: &str, port: u16, timeout: Duration) -> Result<u32> {
    let addr = join_host_port(server, port);
    let start = Instant::now();
    let fut = tokio::net::TcpStream::connect(&addr);
    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(_stream)) => Ok(start.elapsed().as_millis() as u32),
        Ok(Err(e)) => Err(e).with_context(|| format!("连接 {addr} 失败")),
        Err(_) => Err(anyhow::anyhow!("连接 {addr} 超时")),
    }
}

/// ICMP 回显 RTT（毫秒）：UDP 传输协议的测速依据。
/// 走系统 ping（IcmpSendEcho 在部分环境被策略拒绝 GetLastError=5；ping 免管理员且全平台可用）。
pub async fn icmp_ping(server: &str) -> Result<u32> {
    // server 来自订阅（不可信输入）：既不能当命令行选项（`-t` 会让 ping 无限运行），
    // 也不能含空白/引号等分隔符。
    if !is_safe_ping_target(server) {
        return Err(anyhow!("非法的 ICMP 目标: {server}"));
    }
    // ping 自身可能卡住（驱动异常/目标不可达），外面再包一层硬超时。
    let hard_timeout = Duration::from_millis(u64::from(ICMP_TIMEOUT_MS) + 3_000);
    #[cfg(windows)]
    let output = {
        // tokio 的 Command 自带 creation_flags，无需 std 的 CommandExt
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // 绝对路径：Windows 搜索顺序应用目录优先于 System32，裸 "ping" 可被同目录仿冒文件劫持。
        let ping = std::env::var("SystemRoot")
            .map(|root| format!("{root}\\System32\\PING.EXE"))
            .unwrap_or_else(|_| "ping".to_string());
        // IPv6 字面量走 -6；域名不加族参数，让系统自选（IPv6-only 域名也能通）。
        let mut cmd = tokio::process::Command::new(&ping);
        cmd.args(["-n", "1", "-w", &ICMP_TIMEOUT_MS.to_string()]);
        if server.contains(':') {
            cmd.arg("-6");
        }
        tokio::time::timeout(
            hard_timeout,
            cmd.arg(server).creation_flags(CREATE_NO_WINDOW).output(),
        )
        .await
        .map_err(|_| anyhow!("ping 未在超时内退出"))?
        .context("运行 ping 失败")?
    };
    #[cfg(not(windows))]
    let output = tokio::time::timeout(
        hard_timeout,
        tokio::process::Command::new("ping")
            .args(["-c", "1", "-W", "1", server])
            .output(),
    )
    .await
    .map_err(|_| anyhow!("ping 未在超时内退出"))?
    .context("运行 ping 失败")?;

    if !output.status.success() {
        return Err(anyhow!("ICMP 无响应（超时、被拦截或进程完整性级别受限）"));
    }
    parse_ping_rtt(&String::from_utf8_lossy(&output.stdout))
}

/// ICMP 目标白名单：域名/IP 字面量。拒绝以 `-` 开头（会被当成 ping 选项）。
fn is_safe_ping_target(server: &str) -> bool {
    !server.is_empty()
        && server.len() <= 253
        && !server.starts_with('-')
        && server
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '_' | '[' | ']'))
}

/// 解析 ping 输出里的往返时间：兼容 `time=12ms` / `时间<1ms` / `time<1ms` 等中英文格式。
/// `<1` 记为 0ms。优先取 `time=`/`时间` 前缀行，避免统计行里的 "ms" 被误当响应。
fn parse_ping_rtt(text: &str) -> Result<u32> {
    let mut fallback: Option<u32> = None;
    for line in text.lines() {
        let Some(pos) = line.find("ms") else {
            continue;
        };
        let is_reply = line.contains("time=") || line.contains("时间");
        let before = &line[..pos];
        let digits: String = before
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        if digits.is_empty() {
            continue;
        }
        let value: f64 = digits.parse().unwrap_or(0.0);
        let less_than = before[..before.len() - digits.len()]
            .trim_end()
            .ends_with('<');
        let rtt = if less_than { 0 } else { value.round() as u32 };
        if is_reply {
            return Ok(rtt);
        }
        fallback = Some(fallback.unwrap_or(rtt));
    }
    fallback.ok_or_else(|| anyhow!("无法解析 ping 输出"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_ping_options_as_target() {
        // 订阅可把 server 写成 `-t`，不加校验会让 ping 无限运行。
        let too_long = "a".repeat(300);
        for bad in ["-t", "-f 1.1.1.1", "1.1.1.1 & calc", " ", too_long.as_str()] {
            assert!(!is_safe_ping_target(bad), "应拒绝: {bad:?}");
        }
        for ok in ["1.1.1.1", "example.com", "fd01::2", "[fd01::2]"] {
            assert!(is_safe_ping_target(ok), "应接受: {ok}");
        }
    }

    #[tokio::test]
    async fn ping_localhost_listener() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // 需要有连接被接受才完成握手
        let accept = tokio::spawn(async move {
            let (_s, _) = listener.accept().await.unwrap();
        });
        let ms = tcp_ping_timeout("127.0.0.1", port, Duration::from_secs(2))
            .await
            .unwrap();
        accept.await.unwrap();
        assert!(ms < 2000);
    }

    #[test]
    fn udp_protocols_are_not_tcp_probeable() {
        use vane_config_ir::ProtocolKind;
        for p in [
            ProtocolKind::Hysteria,
            ProtocolKind::Hysteria2,
            ProtocolKind::Tuic,
            ProtocolKind::WireGuard,
        ] {
            let n = ProxyNode {
                protocol: p,
                ..Default::default()
            };
            assert!(!can_probe_tcp(&n), "{p:?} 不应做 TCP 探测");
        }
        for p in [
            ProtocolKind::Shadowsocks,
            ProtocolKind::Vless,
            ProtocolKind::AnyTls,
            ProtocolKind::Socks5,
        ] {
            let n = ProxyNode {
                protocol: p,
                ..Default::default()
            };
            assert!(can_probe_tcp(&n), "{p:?} 应可做 TCP 探测");
        }
    }

    #[test]
    fn parses_ping_output_variants() {
        assert_eq!(
            parse_ping_rtt("来自 127.0.0.1 的回复: 字节=32 时间<1ms TTL=128").unwrap(),
            0
        );
        assert_eq!(
            parse_ping_rtt("Reply from 8.8.8.8: bytes=32 time=45ms TTL=117").unwrap(),
            45
        );
        assert_eq!(
            parse_ping_rtt("来自 1.2.3.4 的回复: 字节=32 时间=128ms TTL=52").unwrap(),
            128
        );
        assert!(parse_ping_rtt("请求超时。").is_err());
    }

    #[tokio::test]
    async fn icmp_ping_localhost() {
        match icmp_ping("127.0.0.1").await {
            Ok(ms) => assert!(ms < 1000, "本地回环 ICMP 应快速返回: {ms}ms"),
            // 低完整性级别（开发目录继承 Low IL）会拒绝 ICMP，跳过而非失败；
            // 安装/打包目录为 Medium，实际应用中 ping 可用。
            Err(e) => eprintln!("skip icmp test (ICMP unavailable): {e}"),
        }
    }

    #[tokio::test]
    async fn udp_node_gets_latency_via_icmp() {
        // hy2 节点（UDP 传输）也要能测出延迟，否则自动选路里等同废弃
        let node = ProxyNode {
            protocol: vane_config_ir::ProtocolKind::Hysteria2,
            server: "127.0.0.1".into(),
            port: 443,
            ..Default::default()
        };
        match probe_node_latency(&node).await {
            Some(ms) => assert!(ms < 1000, "{ms}ms"),
            None => eprintln!("skip udp icmp test (ICMP unavailable in this environment)"),
        }
    }

    #[tokio::test]
    async fn unreachable_target_yields_error() {
        // 用「刚释放的本机端口」构造确定性失败：连接被拒。
        // 不用 203.0.113.1 之类的文档网段——在带透明代理/沙箱网络的环境里，
        // 任意 TCP 连接都可能被本地拦截并直接握手成功，导致用例随环境漂移。
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let r = tcp_ping_timeout("127.0.0.1", port, Duration::from_millis(300)).await;
        assert!(r.is_err());
    }
}

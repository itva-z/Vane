//! 网络变化与系统唤醒的纯判定逻辑（可单测，不依赖 Tauri/AppState）。
//!
//! Windows 上监听网卡事件需要窗口消息钩子或 IP Helper 回调；这里改用低成本轮询：
//! 每 5 秒比较一次「活动接口 + IPv4 地址」指纹，并用单调时钟与墙上时钟的偏差
//! 识别休眠唤醒（唤醒后墙上时钟会跳走一大段，单调时钟不会）。

use std::net::IpAddr;
use std::time::{Duration, Instant, SystemTime};

/// 墙上时钟比单调时钟多走超过该秒数，视为休眠唤醒/时间跳变。
const WAKE_JUMP_SECS: i64 = 5;

/// 活动网络指纹：接口名 + IPv4 地址，排序去重后拼接。
///
/// 只取非回环 IPv4：IPv6 临时地址会周期性轮换，把它算进来会导致每几分钟
/// 误判一次「网络变化」；而 Windows 上 Wi-Fi/有线切换通常至少伴随 IPv4 变化。
pub(crate) fn interface_fingerprint(addrs: impl IntoIterator<Item = (String, IpAddr)>) -> String {
    let mut items: Vec<String> = addrs
        .into_iter()
        .filter_map(|(name, ip)| match ip {
            IpAddr::V4(v4) if !v4.is_loopback() => Some(format!("{name}={v4}")),
            _ => None,
        })
        .collect();
    items.sort();
    items.dedup();
    items.join(";")
}

/// 当前活动接口指纹；枚举失败时返回空串（下一次轮询会再试）。
pub(crate) fn current_fingerprint() -> String {
    let Ok(addrs) = if_addrs::get_if_addrs() else {
        return String::new();
    };
    interface_fingerprint(addrs.into_iter().map(|iface| {
        let ip = match iface.addr {
            if_addrs::IfAddr::V4(v4) => IpAddr::V4(v4.ip),
            if_addrs::IfAddr::V6(v6) => IpAddr::V6(v6.ip),
        };
        (iface.name, ip)
    }))
}

/// 是否发生了休眠唤醒（或系统时间被大幅调整）。
///
/// `prev_mono`/`now_mono` 是 `Instant`，休眠期间通常不前进；`prev_wall`/`now_wall`
/// 是 `SystemTime`，休眠期间照常前进。两者差值超过阈值即判定唤醒。
pub(crate) fn woke_from_sleep(
    prev_mono: Instant,
    prev_wall: SystemTime,
    now_mono: Instant,
    now_wall: SystemTime,
) -> bool {
    let mono = now_mono.saturating_duration_since(prev_mono).as_secs() as i64;
    let wall = match now_wall.duration_since(prev_wall) {
        Ok(delta) => delta.as_secs() as i64,
        // 系统时间被往回拨（唤醒后对时、手动改表）：同样需要重新体检。
        Err(_) => return true,
    };
    (wall - mono).abs() >= WAKE_JUMP_SECS
}

/// 轮询间隔。5 秒足够在 Wi-Fi 切换后察觉，又不会带来可感知的 CPU 开销。
pub(crate) const SCAN_INTERVAL: Duration = Duration::from_secs(5);
/// 检测到变化后稍等一拍再动作：DHCP 地址可能还在分配。
pub(crate) const SETTLE_DELAY: Duration = Duration::from_secs(2);
/// 网络变化后单次健康检查的时间上限。
pub(crate) const HEALTH_TIMEOUT: Duration = Duration::from_secs(8);

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn v4(name: &str, ip: [u8; 4]) -> (String, IpAddr) {
        (name.into(), IpAddr::V4(Ipv4Addr::from(ip)))
    }

    fn v6(name: &str, ip: Ipv6Addr) -> (String, IpAddr) {
        (name.into(), IpAddr::V6(ip))
    }

    #[test]
    fn fingerprint_is_order_independent_and_ignores_loopback_and_ipv6() {
        let a = vec![
            v4("Wi-Fi", [192, 168, 1, 5]),
            v4("Ethernet", [10, 0, 0, 2]),
            v4("Loopback", [127, 0, 0, 1]),
            v6("Loopback6", Ipv6Addr::LOCALHOST),
        ];
        let mut b = a.clone();
        b.reverse();

        let fa = interface_fingerprint(a);
        assert_eq!(fa, interface_fingerprint(b));
        assert!(fa.contains("Wi-Fi=192.168.1.5"));
        assert!(fa.contains("Ethernet=10.0.0.2"));
        assert!(!fa.contains("127.0.0.1"));
        assert!(!fa.contains("::1"));
    }

    #[test]
    fn fingerprint_changes_when_address_changes() {
        let before = interface_fingerprint([v4("Wi-Fi", [192, 168, 1, 5])]);
        let after = interface_fingerprint([v4("Wi-Fi", [192, 168, 1, 6])]);
        assert_ne!(before, after);
        assert!(interface_fingerprint(std::iter::empty()).is_empty());
    }

    #[test]
    fn detects_wake_from_clock_jump() {
        let mono = Instant::now();
        let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);

        // 正常轮询：两种时钟走过的时间一致。
        assert!(!woke_from_sleep(
            mono,
            wall,
            mono + Duration::from_secs(5),
            wall + Duration::from_secs(5),
        ));

        // 休眠 10 分钟：单调时钟几乎没走，墙上时钟跳了一大段。
        assert!(woke_from_sleep(
            mono,
            wall,
            mono + Duration::from_secs(2),
            wall + Duration::from_secs(602),
        ));

        // 系统时间被往回拨。
        assert!(woke_from_sleep(
            mono,
            wall,
            mono + Duration::from_secs(2),
            wall - Duration::from_secs(10),
        ));
    }
}

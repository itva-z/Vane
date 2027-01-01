//! 网络变化与系统唤醒的纯判定逻辑（可单测，不依赖 Tauri/AppState）。
//!
//! Windows 上监听网卡事件需要窗口消息钩子或 IP Helper 回调；这里改用低成本轮询：
//! 每 5 秒比较一次「活动接口 + IPv4 地址」指纹，并用时钟跳变识别休眠唤醒。
//!
//! Linux/macOS 上 `Instant` 休眠期间通常暂停，墙上时钟继续走，两者差值会拉开。
//! Windows 上 `Instant` 基于 `QueryPerformanceCounter`，休眠期间也会前进，差值
//! 往往几乎不变；这时改看单轮轮询里任一把时钟是否走出了远超 5 秒间隔的一大段。
//! 墙上时钟几毫秒到一两秒的 NTP 回拨很常见，只有回拨达到阈值才当作时间跳变。

use std::net::IpAddr;
use std::time::{Duration, Instant, SystemTime};

/// 墙上时钟与单调时钟走过的秒数之差达到该值，视为休眠唤醒/时间跳变。
/// 同时用作墙上时钟回拨阈值：小于该值的 NTP 微调不触发。
const WAKE_JUMP_SECS: u64 = 5;

/// 单轮轮询里墙上时钟或单调时钟前进达到该秒数，视为休眠唤醒。
///
/// 轮询间隔是 [`SCAN_INTERVAL`]（5 秒）。20 秒相对该间隔有足够余量，普通调度
/// 抖动（十几秒）不会误报；Windows 休眠唤醒后两把时钟一起跳过这段时间则会命中。
const WAKE_POLL_GAP_SECS: u64 = 20;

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
/// `prev_mono`/`now_mono` 是 `Instant`；`prev_wall`/`now_wall` 是 `SystemTime`。
/// 命中任一条件即判定唤醒：
/// - 墙上时钟回拨 ≥ [`WAKE_JUMP_SECS`]；
/// - 两把时钟走过的秒数之差 ≥ [`WAKE_JUMP_SECS`]（Linux/macOS 休眠时单调时钟暂停）；
/// - 单轮墙上时钟增量或单调时钟增量 ≥ [`WAKE_POLL_GAP_SECS`]（Windows QPC 休眠时两把时钟一起前进）。
pub(crate) fn woke_from_sleep(
    prev_mono: Instant,
    prev_wall: SystemTime,
    now_mono: Instant,
    now_wall: SystemTime,
) -> bool {
    let mono_secs = now_mono.saturating_duration_since(prev_mono).as_secs();
    match now_wall.duration_since(prev_wall) {
        Ok(wall) => {
            let wall_secs = wall.as_secs();
            if wall_secs.abs_diff(mono_secs) >= WAKE_JUMP_SECS {
                return true;
            }
            wall_secs >= WAKE_POLL_GAP_SECS || mono_secs >= WAKE_POLL_GAP_SECS
        }
        Err(rollback) => {
            // 系统时间被大幅往回拨（唤醒后对时、手动改表）：需要重新体检。
            // 几毫秒到一两秒的 NTP 校时回拨直接忽略。
            if rollback.duration().as_secs() >= WAKE_JUMP_SECS {
                return true;
            }
            // 小幅回拨仍可能叠上 Windows 休眠：单调时钟会走出一大段。
            mono_secs >= WAKE_POLL_GAP_SECS
        }
    }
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

    fn clocks() -> (Instant, SystemTime) {
        (
            Instant::now(),
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_000),
        )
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
    fn normal_five_second_poll_does_not_count_as_wake() {
        let (mono, wall) = clocks();
        assert!(!woke_from_sleep(
            mono,
            wall,
            mono + Duration::from_secs(5),
            wall + Duration::from_secs(5),
        ));
    }

    #[test]
    fn modest_scheduling_delay_does_not_count_as_wake() {
        let (mono, wall) = clocks();
        for delay in [10_u64, 12, 15] {
            assert!(
                !woke_from_sleep(
                    mono,
                    wall,
                    mono + Duration::from_secs(delay),
                    wall + Duration::from_secs(delay),
                ),
                "delay={delay}s should stay below the {WAKE_POLL_GAP_SECS}s poll-gap threshold"
            );
        }
    }

    #[test]
    fn windows_qpc_sleep_with_both_clocks_advancing_counts_as_wake() {
        let (mono, wall) = clocks();
        // Windows 上 Instant 走 QPC，休眠期间墙上时钟与单调时钟一起前进。
        for gap in [25_u64, 600] {
            assert!(
                woke_from_sleep(
                    mono,
                    wall,
                    mono + Duration::from_secs(gap),
                    wall + Duration::from_secs(gap),
                ),
                "both clocks advancing {gap}s should count as sleep/wake"
            );
        }
    }

    #[test]
    fn wall_clock_jump_with_paused_monotonic_clock_counts_as_wake() {
        let (mono, wall) = clocks();
        // Linux/macOS：休眠期间单调时钟几乎不走，墙上时钟跳过 ≥ 5 秒。
        assert!(woke_from_sleep(
            mono,
            wall,
            mono + Duration::from_secs(2),
            wall + Duration::from_secs(7),
        ));
        assert!(woke_from_sleep(
            mono,
            wall,
            mono + Duration::from_secs(2),
            wall + Duration::from_secs(602),
        ));
    }

    #[test]
    fn small_wall_clock_rollback_does_not_count_as_wake() {
        let (mono, wall) = clocks();
        for rollback in [1_u64, 2] {
            assert!(
                !woke_from_sleep(
                    mono,
                    wall,
                    mono + Duration::from_secs(5),
                    wall - Duration::from_secs(rollback),
                ),
                "NTP-style rollback of {rollback}s should be ignored"
            );
        }
    }

    #[test]
    fn large_wall_clock_rollback_counts_as_wake() {
        let (mono, wall) = clocks();
        for rollback in [5_u64, 10] {
            assert!(
                woke_from_sleep(
                    mono,
                    wall,
                    mono + Duration::from_secs(2),
                    wall - Duration::from_secs(rollback),
                ),
                "rollback of {rollback}s should count as a clock jump"
            );
        }
    }
}

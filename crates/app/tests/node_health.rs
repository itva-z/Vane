//! 节点级失败记忆的回归测试。
//!
//! app 库的单元测试不参与 `cargo test`（`[lib] test = false`），
//! 这里用 `#[path]` 镜像模块，保证这些用例真的会执行。

#[allow(dead_code)]
#[path = "../src/node_health.rs"]
mod node_health;

use node_health::NodeHealthRegistry;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone)]
struct ManualClock {
    origin: Instant,
    offset_ms: Arc<AtomicU64>,
}

impl ManualClock {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            offset_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    fn now(&self) -> Instant {
        self.origin + Duration::from_millis(self.offset_ms.load(Ordering::SeqCst))
    }

    fn advance(&self, duration: Duration) {
        self.offset_ms
            .fetch_add(duration.as_millis() as u64, Ordering::SeqCst);
    }
}

fn registry_with_clock(
    threshold: u32,
    open_for: Duration,
    stale_after: Duration,
    clock: &ManualClock,
) -> NodeHealthRegistry {
    let clock = clock.clone();
    NodeHealthRegistry::with_clock(threshold, open_for, stale_after, move || clock.now())
}

#[test]
fn failures_below_threshold_do_not_open() {
    let registry = NodeHealthRegistry::new(3, Duration::from_secs(60), Duration::from_secs(60));
    assert!(!registry.record_failure("fp"));
    assert!(!registry.record_failure("fp"));
    assert!(!registry.is_open("fp"), "未达阈值不应熔断");
}

#[test]
fn threshold_opens_and_success_resets() {
    let registry = NodeHealthRegistry::new(3, Duration::from_secs(60), Duration::from_secs(60));
    assert!(!registry.record_failure("fp"));
    assert!(!registry.record_failure("fp"));
    assert!(registry.record_failure("fp"), "第三次失败应打开熔断");
    assert!(registry.is_open("fp"));
    assert!(registry.open_fingerprints().contains("fp"));

    registry.record_success("fp");
    assert!(!registry.is_open("fp"), "成功一次即清除记忆");
    assert!(registry.open_fingerprints().is_empty());
}

#[test]
fn window_expiry_half_opens_and_reopens_on_failure() {
    let clock = ManualClock::new();
    let registry = registry_with_clock(
        3,
        Duration::from_millis(20),
        Duration::from_secs(60),
        &clock,
    );
    for _ in 0..3 {
        registry.record_failure("fp");
    }
    assert!(registry.is_open("fp"));
    clock.advance(Duration::from_millis(19));
    assert!(registry.is_open("fp"), "窗口结束前 1ms 仍应熔断");
    clock.advance(Duration::from_millis(1));
    assert!(!registry.is_open("fp"), "窗口到期的那一瞬间应允许半开探测");
    assert!(
        registry.record_failure("fp"),
        "半开后的第一次失败应立刻重新打开"
    );
    assert!(registry.is_open("fp"));
}

#[test]
fn cooldown_window_boundary_is_exclusive_at_expiry() {
    let clock = ManualClock::new();
    let open_for = Duration::from_secs(30 * 60);
    let registry = registry_with_clock(3, open_for, Duration::from_secs(60 * 60), &clock);
    for _ in 0..3 {
        registry.record_failure("blocked");
    }
    clock.advance(open_for - Duration::from_millis(1));
    assert!(registry.is_open("blocked"), "冷却窗口最后 1ms 仍排除该节点");
    clock.advance(Duration::from_millis(1));
    assert!(
        !registry.is_open("blocked"),
        "冷却窗口走完后节点应重新进入候选"
    );
    assert!(registry.open_fingerprints().is_empty());
}

#[test]
fn open_fingerprints_only_lists_current_windows() {
    let registry = NodeHealthRegistry::new(2, Duration::from_secs(60), Duration::from_secs(60));
    registry.record_failure("open");
    registry.record_failure("open");
    registry.record_failure("closed-once");
    let open = registry.open_fingerprints();
    assert!(open.contains("open"));
    assert!(!open.contains("closed-once"));
}

#[test]
fn clear_forgets_everything() {
    let registry = NodeHealthRegistry::new(2, Duration::from_secs(60), Duration::from_secs(60));
    registry.record_failure("fp");
    registry.record_failure("fp");
    assert!(registry.is_open("fp"));
    registry.clear();
    assert!(!registry.is_open("fp"));
    assert!(registry.open_fingerprints().is_empty());
}

#[test]
fn stale_entries_are_pruned() {
    let clock = ManualClock::new();
    let registry = registry_with_clock(
        3,
        Duration::from_secs(60),
        Duration::from_millis(10),
        &clock,
    );
    registry.record_failure("fp");
    clock.advance(Duration::from_millis(10));
    assert!(registry.open_fingerprints().is_empty());
    // 过期记忆被丢弃后重新从 1 开始计数。
    assert!(!registry.record_failure("fp"));
    assert!(!registry.is_open("fp"));
}

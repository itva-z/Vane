//! 节点级失败记忆的回归测试。
//!
//! app 库的单元测试不参与 `cargo test`（`[lib] test = false`），
//! 这里用 `#[path]` 镜像模块，保证这些用例真的会执行。

#[allow(dead_code)]
#[path = "../src/node_health.rs"]
mod node_health;

use node_health::NodeHealthRegistry;
use std::time::Duration;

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
    let registry = NodeHealthRegistry::new(3, Duration::from_millis(20), Duration::from_secs(60));
    for _ in 0..3 {
        registry.record_failure("fp");
    }
    assert!(registry.is_open("fp"));
    std::thread::sleep(Duration::from_millis(30));
    assert!(!registry.is_open("fp"), "窗口过期后应允许半开探测");
    assert!(
        registry.record_failure("fp"),
        "半开后的第一次失败应立刻重新打开"
    );
    assert!(registry.is_open("fp"));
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
    let registry = NodeHealthRegistry::new(3, Duration::from_secs(60), Duration::from_millis(10));
    registry.record_failure("fp");
    std::thread::sleep(Duration::from_millis(20));
    assert!(registry.open_fingerprints().is_empty());
    // 过期记忆被丢弃后重新从 1 开始计数。
    assert!(!registry.record_failure("fp"));
    assert!(!registry.is_open("fp"));
}

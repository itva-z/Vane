//! 换线调度的确定性模拟回归。
//!
//! 不拉内核、不走真实时钟：把探测结果按脚本喂给 [`policy::Policy`] 与
//! [`node_health::NodeHealthRegistry`]，覆盖抖动防抖、主备切换、全灭退化/恢复
//! 以及节点熔断冷却窗口边界。

#[allow(dead_code)]
#[path = "../src/node_health.rs"]
mod node_health;
#[allow(dead_code)]
#[path = "../src/policy.rs"]
mod policy;

use node_health::NodeHealthRegistry;
use policy::{
    auto_mode_active, Decision, Phase, Policy, DEGRADED_RECOVERY_MAX_FAILURES,
    DEGRADED_RETRY_FAILURES, FAILURES_BEFORE_ACTION, MAX_SWITCHES_PER_EPOCH,
};
use std::collections::HashMap;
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

struct Sim {
    policy: Policy,
    health: NodeHealthRegistry,
    clock: ManualClock,
    current: String,
    pool: Vec<String>,
    switches: Vec<(String, String)>,
    now: u64,
}

impl Sim {
    fn new(current: &str, pool: &[&str]) -> Self {
        let clock = ManualClock::new();
        let clock_for_health = clock.clone();
        Self {
            policy: Policy::new(),
            health: NodeHealthRegistry::with_clock(
                3,
                Duration::from_secs(30 * 60),
                Duration::from_secs(60 * 60),
                move || clock_for_health.now(),
            ),
            clock,
            current: current.to_string(),
            pool: pool.iter().map(|name| (*name).to_string()).collect(),
            switches: Vec::new(),
            now: 1_700_000_000,
        }
    }

    fn tick(&mut self, probes: &HashMap<String, bool>) -> Decision {
        self.tick_with_mode(probes, true, false, "auto")
    }

    fn tick_with_mode(
        &mut self,
        probes: &HashMap<String, bool>,
        connected: bool,
        direct: bool,
        mode: &str,
    ) -> Decision {
        if !auto_mode_active(connected, direct, mode) {
            self.policy.reset();
            return Decision::Healthy;
        }
        self.now += 10;
        let current_ok = probes.get(&self.current).copied().unwrap_or(false);
        if current_ok {
            self.health.record_success(&self.current);
        } else {
            self.health.record_failure(&self.current);
        }
        let decision = self.policy.on_probe(current_ok, self.now);
        if decision != Decision::Failover {
            return decision;
        }
        if self.try_switch(probes) {
            self.policy.on_switched();
        } else {
            self.policy.on_switch_failed();
        }
        decision
    }

    fn try_switch(&mut self, probes: &HashMap<String, bool>) -> bool {
        for candidate in self.pool.clone() {
            if candidate == self.current || self.health.is_open(&candidate) {
                continue;
            }
            let alive = probes.get(&candidate).copied().unwrap_or(false);
            if alive {
                self.health.record_success(&candidate);
                self.switches
                    .push((self.current.clone(), candidate.clone()));
                self.current = candidate;
                return true;
            }
            self.health.record_failure(&candidate);
        }
        false
    }
}

fn probes(pairs: &[(&str, bool)]) -> HashMap<String, bool> {
    pairs
        .iter()
        .map(|(name, ok)| ((*name).to_string(), *ok))
        .collect()
}

#[test]
fn jitter_does_not_switch_until_three_consecutive_failures() {
    let mut sim = Sim::new("primary", &["primary", "backup"]);
    let up = probes(&[("primary", true), ("backup", true)]);
    let down = probes(&[("primary", false), ("backup", true)]);

    assert_eq!(sim.tick(&down), Decision::Suspect);
    assert_eq!(sim.tick(&down), Decision::Suspect);
    assert_eq!(sim.tick(&up), Decision::Healthy);
    assert!(sim.switches.is_empty(), "两次抖动后恢复不得换线");

    assert_eq!(sim.tick(&down), Decision::Suspect);
    assert_eq!(sim.tick(&up), Decision::Healthy);
    assert_eq!(sim.tick(&down), Decision::Suspect);
    assert_eq!(sim.tick(&down), Decision::Suspect);
    assert!(
        sim.switches.is_empty(),
        "未连续失败满 {FAILURES_BEFORE_ACTION} 次不得换线"
    );
    assert_eq!(sim.current, "primary");
}

#[test]
fn primary_failure_switches_to_backup() {
    let mut sim = Sim::new("primary", &["primary", "backup"]);
    let down = probes(&[("primary", false), ("backup", true)]);
    assert_eq!(sim.tick(&down), Decision::Suspect);
    assert_eq!(sim.tick(&down), Decision::Suspect);
    assert_eq!(sim.tick(&down), Decision::Failover);
    assert_eq!(sim.current, "backup");
    assert_eq!(sim.switches, vec![("primary".into(), "backup".into())]);
    assert_eq!(sim.policy.phase(), Phase::Switching);

    let recovered = probes(&[("primary", true), ("backup", true)]);
    assert_eq!(sim.tick(&recovered), Decision::Healthy);
    assert_eq!(sim.current, "backup", "旧主节点恢复不得自动切回");
    assert_eq!(sim.switches.len(), 1);
}

#[test]
fn all_nodes_down_degrades_then_recovers_on_success() {
    let mut sim = Sim::new("primary", &["primary", "backup"]);
    let all_down = probes(&[("primary", false), ("backup", false)]);
    sim.tick(&all_down);
    sim.tick(&all_down);
    assert_eq!(sim.tick(&all_down), Decision::Failover);
    assert_eq!(sim.policy.phase(), Phase::Degraded);
    assert!(sim.switches.is_empty(), "候选全灭时不得改写出口");
    assert_eq!(sim.current, "primary");

    for _ in 0..(DEGRADED_RETRY_FAILURES - 1) {
        assert_eq!(sim.tick(&all_down), Decision::Degraded);
    }
    assert_eq!(sim.tick(&all_down), Decision::Failover);
    assert_eq!(sim.policy.phase(), Phase::Degraded);
    assert!(sim.switches.is_empty());

    let primary_up = probes(&[("primary", true), ("backup", false)]);
    assert_eq!(sim.tick(&primary_up), Decision::Healthy);
    assert_eq!(sim.policy.phase(), Phase::Healthy);
    assert_eq!(sim.current, "primary");
}

#[test]
fn circuit_open_candidate_is_skipped_until_cooldown_expires() {
    let mut sim = Sim::new("primary", &["primary", "flaky", "backup"]);
    for _ in 0..3 {
        sim.health.record_failure("flaky");
    }
    assert!(sim.health.is_open("flaky"));

    let script = probes(&[("primary", false), ("flaky", true), ("backup", true)]);
    sim.tick(&script);
    sim.tick(&script);
    assert_eq!(sim.tick(&script), Decision::Failover);
    assert_eq!(
        sim.current, "backup",
        "冷却窗口内的节点即使探测脚本为成功也不得入选"
    );

    sim.clock
        .advance(Duration::from_secs(30 * 60) - Duration::from_millis(1));
    assert!(sim.health.is_open("flaky"), "冷却窗口结束前仍排除");
    sim.clock.advance(Duration::from_millis(1));
    assert!(!sim.health.is_open("flaky"), "冷却窗口边界过后应半开");
}

fn fail_over_to(sim: &mut Sim, probes_now: &HashMap<String, bool>, expected: &str) {
    sim.tick(probes_now);
    sim.tick(probes_now);
    assert_eq!(sim.tick(probes_now), Decision::Failover);
    assert_eq!(sim.current, expected);
    assert_eq!(sim.policy.phase(), Phase::Switching);
}

fn exhaust_budget(sim: &mut Sim) {
    let first = probes(&[("primary", false), ("backup", true), ("spare", true)]);
    fail_over_to(sim, &first, "backup");
    let second = probes(&[("primary", false), ("backup", false), ("spare", true)]);
    fail_over_to(sim, &second, "spare");
    let all_down = probes(&[("primary", false), ("backup", false), ("spare", false)]);
    sim.tick(&all_down);
    sim.tick(&all_down);
    assert_eq!(sim.tick(&all_down), Decision::Degraded);
    assert_eq!(sim.policy.phase(), Phase::Degraded);
    assert_eq!(sim.policy.switches(), MAX_SWITCHES_PER_EPOCH);
    assert_eq!(sim.current, "spare");
}

#[test]
fn network_change_resets_spent_budget_and_allows_failover() {
    let mut sim = Sim::new("primary", &["primary", "backup", "spare"]);
    exhaust_budget(&mut sim);
    assert_eq!(sim.switches.len(), MAX_SWITCHES_PER_EPOCH as usize);

    sim.policy.on_network_change();
    sim.health.clear();
    assert_eq!(sim.policy.phase(), Phase::Healthy);
    assert_eq!(sim.policy.switches(), 0);

    let spare_down_backup_up = probes(&[("primary", false), ("backup", true), ("spare", false)]);
    assert_eq!(sim.tick(&spare_down_backup_up), Decision::Suspect);
    assert_eq!(sim.tick(&spare_down_backup_up), Decision::Suspect);
    assert_eq!(sim.tick(&spare_down_backup_up), Decision::Failover);
    assert_eq!(sim.current, "backup");
}

#[test]
fn wake_after_degraded_does_not_skip_failure_debounce() {
    let mut sim = Sim::new("primary", &["primary", "backup", "spare"]);
    exhaust_budget(&mut sim);
    sim.policy.on_network_change();
    sim.health.clear();
    let still_down = probes(&[("primary", false), ("backup", true), ("spare", false)]);
    let switches_before = sim.switches.len();
    assert_eq!(sim.tick(&still_down), Decision::Suspect);
    assert_eq!(sim.tick(&still_down), Decision::Suspect);
    assert_eq!(
        sim.switches.len(),
        switches_before,
        "唤醒后仍须连续失败满阈值才换线"
    );
}

#[test]
fn budget_exhausted_recovery_switches_when_candidate_returns() {
    let mut sim = Sim::new("primary", &["primary", "backup", "spare"]);
    exhaust_budget(&mut sim);
    let all_down = probes(&[("primary", false), ("backup", false), ("spare", false)]);

    for _ in 0..(DEGRADED_RETRY_FAILURES - FAILURES_BEFORE_ACTION - 1) {
        assert_eq!(sim.tick(&all_down), Decision::Degraded);
    }
    // 熔断窗口 30 分钟；先半开，再让 primary 恢复，模拟节点稍后重新可用。
    sim.clock.advance(Duration::from_secs(30 * 60));
    let primary_back = probes(&[("primary", true), ("backup", false), ("spare", false)]);
    assert_eq!(sim.tick(&primary_back), Decision::Failover);
    assert_eq!(sim.current, "primary", "冷却走满后应恢复到已重新可用的候选");
    assert_eq!(sim.policy.phase(), Phase::Switching);
    assert_eq!(sim.tick(&primary_back), Decision::Healthy);
    assert_eq!(sim.policy.phase(), Phase::Healthy);
    assert_eq!(sim.policy.switches(), 0);
}

#[test]
fn budget_exhausted_recovery_backs_off_after_failure() {
    let mut sim = Sim::new("primary", &["primary", "backup", "spare"]);
    exhaust_budget(&mut sim);
    let all_down = probes(&[("primary", false), ("backup", false), ("spare", false)]);

    for _ in 0..(DEGRADED_RETRY_FAILURES - FAILURES_BEFORE_ACTION - 1) {
        assert_eq!(sim.tick(&all_down), Decision::Degraded);
    }
    assert_eq!(sim.tick(&all_down), Decision::Failover);
    assert_eq!(sim.policy.phase(), Phase::Degraded);
    assert_eq!(sim.policy.recovery_shift(), 1);

    for _ in 0..(DEGRADED_RETRY_FAILURES * 2 - 1) {
        assert_eq!(
            sim.tick(&all_down),
            Decision::Degraded,
            "恢复失败后不得按原来的 3 分钟窗口立刻再试"
        );
    }
    assert_eq!(sim.tick(&all_down), Decision::Failover);
    assert!(sim.policy.recovery_shift() >= 2);
    assert!(sim.policy.recovery_shift() < 16, "退避档位应保持有界增长");
    let _ = DEGRADED_RECOVERY_MAX_FAILURES;
}

#[test]
fn manual_mode_and_disconnect_ignore_background_recovery() {
    let mut sim = Sim::new("primary", &["primary", "backup", "spare"]);
    exhaust_budget(&mut sim);
    let recovered = probes(&[("primary", true), ("backup", true), ("spare", true)]);
    let switches_before = sim.switches.len();

    for _ in 0..DEGRADED_RETRY_FAILURES {
        sim.tick_with_mode(&recovered, true, false, "manual");
    }
    assert_eq!(sim.policy.phase(), Phase::Idle, "手动模式必须丢掉恢复状态");
    assert_eq!(sim.current, "spare", "手动模式不得改出口");
    assert_eq!(sim.switches.len(), switches_before);

    sim.policy.reset();
    sim.current = "primary".into();
    sim.switches.clear();
    sim.health.clear();
    exhaust_budget(&mut sim);
    for _ in 0..DEGRADED_RETRY_FAILURES {
        sim.tick_with_mode(&recovered, false, false, "auto");
    }
    assert_eq!(
        sim.policy.phase(),
        Phase::Idle,
        "用户断开后后台恢复必须停止"
    );
    assert_eq!(sim.current, "spare");
}

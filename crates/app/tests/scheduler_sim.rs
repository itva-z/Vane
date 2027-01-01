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
use policy::{Decision, Phase, Policy, DEGRADED_RETRY_FAILURES, FAILURES_BEFORE_ACTION};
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

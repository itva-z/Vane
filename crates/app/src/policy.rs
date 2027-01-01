//! 换线策略（方案 C 的纯决策层）。
//!
//! 边界：
//! - **内核负责观测**：调用方用 `GET /proxies/{name}/delay` 的端到端结果喂 [`Policy::on_probe`]，
//!   这里不发起任何探测，也不知道 TCP/ICMP 的存在。
//! - **应用负责决策**：只有“当前节点连续失败”才允许换线；节点恢复、别的节点更快，
//!   都不构成换线理由。因此不存在“切回”这条路径——不是靠冷却抑制，而是根本没有代码。
//!
//! 状态机：
//!
//! ```text
//! Healthy --失败×3--> Switching --切换成功--> Switching
//!    ^                                  |
//!    |                            探测成功（新节点稳定）
//!    +----------------------------------+
//!
//! Switching --连续失败×3、预算未用完--> Switching
//! Switching --连续失败×3、预算用完--> Degraded --探测成功--> Healthy
//! Degraded --再失败约 3 分钟、预算未用完--> Switching（慢重试）
//! Degraded --预算用完、冷却窗口走满--> Switching（低频恢复）
//! 网络变化 / 休眠唤醒 --> 清零失败计数与切换预算，Degraded 回到 Healthy
//! ```
//!
//! 预算是“一次故障周期最多换 2 个节点”：第一个候选也可能已经坏了，
//! 但绝不能把整份订阅轮询一遍。新节点探测成功后预算清零，下一次故障重新计数。
//! 网络换了或机器刚醒时，旧窗口描述的是另一张网，预算一并清零。

/// 运行实例（会话）是否已变化。
///
/// 控制器端口在重连时可能复用，而 `api_secret` 每个运行实例随机生成一次：
/// 只比端口会让「同一端口上的新会话」继承上一轮的失败计数与切换预算。
pub fn session_changed(previous: Option<&str>, current: &str) -> bool {
    previous != Some(current)
}

/// 连续失败达到这个数才换线：一次抖动不算故障。
pub const FAILURES_BEFORE_ACTION: u32 = 3;

/// 同一故障周期最多换几次。第一个候选也可能坏了，但不再无限轮询。
pub const MAX_SWITCHES_PER_EPOCH: u32 = 2;

/// Degraded 之后的慢重试：连续失败再攒这么久（约 3 分钟）才重试一次。
///
/// 纯 Degraded 会让“节点坏了 + 换线时本机正好断网”永久卡死：当前出口一直失败，
/// 而策略已经放弃。慢重试不重置预算，因此不会变成来回跳；只是给一次自愈机会。
/// 窗口从每次换线失败后重新起算（`on_switch_failed` 清零计数）。
pub const DEGRADED_RETRY_FAILURES: u32 = 18;

/// 预算耗尽后的恢复窗口上限：约 15 分钟（90 × 10s 巡检）。
///
/// 第一次恢复仍等 [`DEGRADED_RETRY_FAILURES`]，失败后窗口翻倍，但不超过该上限，
/// 避免长期故障时每 3 分钟打一轮候选探测。
pub const DEGRADED_RECOVERY_MAX_FAILURES: u32 = 90;

/// 自动换线与 Degraded 恢复是否允许在本轮运行。
///
/// 未连接、直连或手动模式时后台不得探测、换线或做恢复检查：用户断开或
/// 手动选节点后，出口只由用户决定。
pub fn auto_mode_active(connected: bool, direct: bool, selection_mode: &str) -> bool {
    connected && !direct && selection_mode == "auto"
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    /// 未连接、直连或手动模式：策略不参与。
    #[default]
    Idle,
    Healthy,
    /// 已经失败但还没到换线阈值。
    Suspect,
    /// 已换线，等待新节点的探测结果。
    Switching,
    /// 候选全部不可用或预算用完：提示用户，按冷却窗口低频再试。
    Degraded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Healthy,
    Suspect,
    /// 现在换线：调用方去探测候选并写 `PUT /proxies/PROXY`。
    Failover,
    /// 已无候选可换：提示用户，等待冷却后再试。
    Degraded,
}

#[derive(Clone, Debug, Default)]
pub struct Policy {
    phase: Phase,
    failures: u32,
    switches: u32,
    /// 本轮连续失败中第一次失败的时间（Unix 秒）。
    ///
    /// 换线记录要回答「这次故障从什么时候开始」；只存失败次数无法还原。
    /// 成功、换线、降级、换网都会清零，下一次故障重新起算。
    failure_started_at: Option<u64>,
    /// 预算耗尽后的恢复退避档位。0 表示下一轮仍按慢重试窗口等待。
    recovery_shift: u32,
}

impl Policy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// 本轮连续失败中第一次失败的时间；没有失败时为 None。
    pub fn failure_started_at(&self) -> Option<u64> {
        self.failure_started_at
    }

    #[allow(dead_code)]
    pub fn switches(&self) -> u32 {
        self.switches
    }

    #[allow(dead_code)]
    pub fn recovery_shift(&self) -> u32 {
        self.recovery_shift
    }

    /// 当前 Degraded 窗口需要攒满的连续失败次数。
    fn degraded_wait_failures(&self) -> u32 {
        if self.switches < MAX_SWITCHES_PER_EPOCH {
            return DEGRADED_RETRY_FAILURES;
        }
        let shift = self.recovery_shift.min(8);
        DEGRADED_RETRY_FAILURES
            .saturating_mul(1u32 << shift)
            .min(DEGRADED_RECOVERY_MAX_FAILURES)
    }

    /// 连接开始/停止、切到手动或直连时调用：丢弃上一轮故障状态。
    pub fn reset(&mut self) {
        self.phase = Phase::Idle;
        self.failures = 0;
        self.switches = 0;
        self.failure_started_at = None;
        self.recovery_shift = 0;
    }

    /// 喂入一次“当前出口的端到端探测结果”。
    ///
    /// `now` 是本次探测的 Unix 秒，只用于记录本轮第一次失败的时间。
    pub fn on_probe(&mut self, ok: bool, now: u64) -> Decision {
        if ok {
            self.failures = 0;
            self.failure_started_at = None;
            if self.phase == Phase::Degraded {
                // 恢复不等于“切回”：我们从未离开当前节点，只是解除故障提示。
                self.switches = 0;
                self.recovery_shift = 0;
                self.phase = Phase::Healthy;
                return Decision::Healthy;
            }
            let recovered = self.phase == Phase::Switching || self.phase == Phase::Suspect;
            self.phase = Phase::Healthy;
            if recovered {
                // 新节点已经稳定：本次故障周期结束，预算清零。
                self.switches = 0;
                self.recovery_shift = 0;
            }
            return Decision::Healthy;
        }

        self.failures = self.failures.saturating_add(1);
        if self.failures == 1 {
            self.failure_started_at = Some(now);
        }
        if self.phase == Phase::Degraded {
            // 已经放弃自动重试：先维持提示；攒够窗口再试一次。
            // 预算未用完时窗口固定为慢重试；预算用完后窗口按失败次数退避，
            // 上限 [`DEGRADED_RECOVERY_MAX_FAILURES`]，避免永久卡死或高频探测。
            // 只比窗口长度：`on_switch_failed` 已把计数清零，
            // 窗口从“本次换线失败”重新起算。旧实现比 `FAILURES_BEFORE_ACTION + DEGRADED_RETRY_FAILURES`
            // 是为了补偿入口处残留的计数，但换线失败时计数通常早已越过该值
            // （上一轮慢重试就是攒满它才触发的），于是下一次探测失败立刻越过阈值
            // 再 Failover——慢重试退化成“上一轮尝试结束就立即重试”。
            if self.failures < self.degraded_wait_failures() {
                return Decision::Degraded;
            }
        } else if self.failures < FAILURES_BEFORE_ACTION {
            self.phase = Phase::Suspect;
            return Decision::Suspect;
        }
        if self.switches >= MAX_SWITCHES_PER_EPOCH && self.phase != Phase::Degraded {
            self.phase = Phase::Degraded;
            return Decision::Degraded;
        }
        self.phase = Phase::Switching;
        Decision::Failover
    }

    /// 换线成功：次数 +1，等待新节点证明自己。
    ///
    /// 预算耗尽后的恢复换线开启新的故障周期：本次切换计为该周期的第 1 次，
    /// 否则 `switches` 会继续停在上限，新节点稍有抖动就会立刻再次 Degraded。
    pub fn on_switched(&mut self) {
        if self.switches >= MAX_SWITCHES_PER_EPOCH {
            self.switches = 1;
            self.recovery_shift = 0;
        } else {
            self.switches = self.switches.saturating_add(1);
        }
        self.failures = 0;
        self.failure_started_at = None;
        self.phase = Phase::Switching;
    }

    /// 候选都没探测通：可能是本机断网/探测目标被挡，而不是节点故障。
    ///
    /// 这不消耗切换预算，也不进入 Degraded——本地网络恢复后还有必要再试。
    /// 把失败计数清零等于重新走一遍 3 次阈值，即下一轮重试间隔约 30s，
    /// 在不制造“每 10s 打一轮候选”的前提下自愈。
    pub fn on_switch_unavailable(&mut self) {
        self.failures = 0;
        self.failure_started_at = None;
        self.phase = Phase::Suspect;
    }

    /// 池里已经没有可换的节点 / 配置无法加载：进入 Degraded，走慢重试。
    /// 当前出口重新探测成功、冷却窗口走满后的恢复换线、换网，或用户手动操作才会离开。
    ///
    /// 必须清零 `failures`：慢重试窗口要从“本次尝试结束”重新起算。旧实现保留计数，
    /// 而进入本函数时计数通常已 ≥ `FAILURES_BEFORE_ACTION + DEGRADED_RETRY_FAILURES`
    /// （上一轮慢重试正是攒满它才触发的），于是下一次探测失败立刻越过阈值再 Failover——
    /// Degraded 慢重试退化成“尝试结束立即重试”。现场（12-05～12-06）以约 33s 的
    /// 间隔连打 2845 轮候选探测、两天零成功切换，12-10 修复探测目标后仍残留
    /// 55s 一轮的连续小循环，根因都在这里。
    pub fn on_switch_failed(&mut self) {
        self.failures = 0;
        self.failure_started_at = None;
        self.phase = Phase::Degraded;
        if self.switches >= MAX_SWITCHES_PER_EPOCH {
            // 预算耗尽后的恢复尝试失败：拉长下一轮冷却，但不超过上限。
            self.recovery_shift = self.recovery_shift.saturating_add(1);
        }
    }

    /// 网络环境变了（切换 Wi-Fi / 插拔网线 / 休眠唤醒 / 换 IP）。
    ///
    /// 旧的失败计数和切换预算描述的是另一张网，不能再用来决定“现在还要不要等”
    /// 或“还能不能换”。清零失败计数与切换窗口，并把 Degraded 放回 Healthy：
    /// 假如下一轮仍然探测失败，约 30 秒就能重新走到换线，而不会被上一张网
    /// 耗尽的预算卡住。空闲策略（未连接 / 手动 / 直连）保持不动。
    pub fn on_network_change(&mut self) {
        if self.phase == Phase::Idle {
            return;
        }
        self.failures = 0;
        self.failure_started_at = None;
        self.switches = 0;
        self.recovery_shift = 0;
        if self.phase == Phase::Degraded {
            self.phase = Phase::Healthy;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fail_n(policy: &mut Policy, times: u32) -> Decision {
        let mut decision = Decision::Healthy;
        for index in 0..times {
            decision = policy.on_probe(false, 1_000 + u64::from(index));
        }
        decision
    }

    #[test]
    fn a_reused_port_with_a_new_secret_is_a_new_session() {
        assert!(session_changed(Some("old-secret"), "new-secret"));
        assert!(!session_changed(Some("same-secret"), "same-secret"));
        assert!(session_changed(None, "first-session"), "首次连接也算新会话");
    }

    #[test]
    fn three_failures_trigger_one_failover() {
        let mut policy = Policy::new();
        assert_eq!(fail_n(&mut policy, 1), Decision::Suspect);
        assert_eq!(fail_n(&mut policy, 1), Decision::Suspect);
        assert_eq!(fail_n(&mut policy, 1), Decision::Failover);
        assert_eq!(policy.phase(), Phase::Switching);
    }

    #[test]
    fn a_single_success_clears_the_failure_streak() {
        let mut policy = Policy::new();
        fail_n(&mut policy, 2);
        assert_eq!(policy.on_probe(true, 2_000), Decision::Healthy);
        assert_eq!(policy.failures(), 0);
        assert_eq!(fail_n(&mut policy, 2), Decision::Suspect);
    }

    #[test]
    fn failure_start_is_recorded_once_and_cleared() {
        let mut policy = Policy::new();
        assert_eq!(policy.on_probe(false, 100), Decision::Suspect);
        assert_eq!(policy.failure_started_at(), Some(100));
        assert_eq!(policy.on_probe(false, 110), Decision::Suspect);
        assert_eq!(
            policy.failure_started_at(),
            Some(100),
            "连续失败只记第一次的时间"
        );
        assert_eq!(policy.on_probe(true, 120), Decision::Healthy);
        assert_eq!(policy.failure_started_at(), None, "恢复后清空故障起点");
    }

    #[test]
    fn failure_start_restarts_after_a_failed_switch() {
        let mut policy = Policy::new();
        fail_n(&mut policy, FAILURES_BEFORE_ACTION);
        assert_eq!(policy.failure_started_at(), Some(1_000));
        policy.on_switch_failed();
        assert_eq!(policy.failure_started_at(), None);
        policy.on_probe(false, 5_000);
        assert_eq!(
            policy.failure_started_at(),
            Some(5_000),
            "新窗口从本次第一次失败重新起算"
        );
    }

    #[test]
    fn network_change_clears_failure_start() {
        let mut policy = Policy::new();
        fail_n(&mut policy, 2);
        assert!(policy.failure_started_at().is_some());
        policy.on_network_change();
        assert_eq!(policy.failure_started_at(), None);
    }

    #[test]
    fn switch_budget_is_two_per_epoch_then_degraded() {
        let mut policy = Policy::new();
        assert_eq!(
            fail_n(&mut policy, FAILURES_BEFORE_ACTION),
            Decision::Failover
        );
        policy.on_switched();
        assert_eq!(
            fail_n(&mut policy, FAILURES_BEFORE_ACTION),
            Decision::Failover
        );
        policy.on_switched();
        assert_eq!(
            fail_n(&mut policy, FAILURES_BEFORE_ACTION),
            Decision::Degraded
        );
        assert_eq!(policy.phase(), Phase::Degraded);
        // 持续失败不会再次触发换线。
        assert_eq!(fail_n(&mut policy, 10), Decision::Degraded);
    }

    #[test]
    fn once_the_new_node_is_healthy_the_epoch_resets() {
        let mut policy = Policy::new();
        fail_n(&mut policy, FAILURES_BEFORE_ACTION);
        policy.on_switched();
        assert_eq!(policy.switches(), 1);
        assert_eq!(policy.on_probe(true, 2_000), Decision::Healthy);
        assert_eq!(policy.switches(), 0, "新节点稳定 = 新故障周期");
        assert_eq!(
            fail_n(&mut policy, FAILURES_BEFORE_ACTION),
            Decision::Failover
        );
    }

    /// 核心不变量：旧节点恢复不会引发任何写入。
    ///
    /// 策略只观测“当前出口”。切到 B 之后，A 的任何状态都不再进入决策，
    /// 因此不存在“切回 A”的分支——测试用状态机可见的全部输入来固化这一点。
    #[test]
    fn there_is_no_path_back_to_a_recovered_node() {
        let mut policy = Policy::new();
        fail_n(&mut policy, FAILURES_BEFORE_ACTION);
        policy.on_switched(); // 已切到 B
        for _ in 0..20 {
            assert_eq!(policy.on_probe(true, 2_000), Decision::Healthy);
            assert_eq!(policy.phase(), Phase::Healthy);
        }
        assert_eq!(policy.switches(), 0);
    }

    #[test]
    fn degraded_releases_only_on_success() {
        let mut policy = Policy::new();
        fail_n(&mut policy, FAILURES_BEFORE_ACTION);
        policy.on_switch_failed();
        assert_eq!(policy.phase(), Phase::Degraded);
        assert_eq!(policy.on_probe(false, 2_000), Decision::Degraded);
        assert_eq!(policy.on_probe(true, 2_000), Decision::Healthy);
        assert_eq!(policy.phase(), Phase::Healthy);
    }

    /// 候选探测不通（常见于本机断网）不是“池耗尽”：不占预算，约 30s 后重试。
    #[test]
    fn unreachable_candidates_retry_without_spending_budget() {
        let mut policy = Policy::new();
        fail_n(&mut policy, FAILURES_BEFORE_ACTION);
        policy.on_switch_unavailable();
        assert_eq!(policy.phase(), Phase::Suspect);
        assert_eq!(policy.switches(), 0);
        assert_eq!(fail_n(&mut policy, 1), Decision::Suspect);
        assert_eq!(
            fail_n(&mut policy, FAILURES_BEFORE_ACTION - 1),
            Decision::Failover,
            "重新攒满阈值后应再试一次，而不是永远停在故障提示"
        );
    }

    /// Degraded 不是永久判决：预算还没用完时，约 3 分钟后再试一次。
    #[test]
    fn degraded_retries_slowly_only_with_budget_left() {
        let mut policy = Policy::new();
        fail_n(&mut policy, FAILURES_BEFORE_ACTION);
        policy.on_switch_failed();
        assert_eq!(
            fail_n(&mut policy, DEGRADED_RETRY_FAILURES - 1),
            Decision::Degraded
        );
        assert_eq!(policy.on_probe(false, 2_000), Decision::Failover);
        assert_eq!(policy.switches(), 0, "慢重试不消耗预算");
    }

    /// 每次换线失败都必须把慢重试窗口重新起算（第二次及以后的窗口同样要走满）。
    ///
    /// 现场（12-05～12-06）：旧实现的 `on_switch_failed` 不清零 `failures`，而进入
    /// Degraded 时计数通常已 ≥ `FAILURES_BEFORE_ACTION + DEGRADED_RETRY_FAILURES`
    /// （上一轮慢重试正是攒满它才触发的），于是第一次慢重试之后，每次探测失败都
    /// 立刻越过阈值再 Failover——Degraded 慢重试退化成“尝试结束立即重试”，
    /// 以约 33s 的间隔连打 2845 轮候选探测、两天零成功切换。
    #[test]
    fn every_degraded_retry_window_starts_from_zero() {
        let mut policy = Policy::new();
        // 第一轮：3 次失败触发换线，候选全灭。
        fail_n(&mut policy, FAILURES_BEFORE_ACTION);
        policy.on_switch_failed();
        // 第一个慢重试窗口照常走满（约 3 分钟）。
        fail_n(&mut policy, DEGRADED_RETRY_FAILURES - 1);
        assert_eq!(policy.on_probe(false, 2_000), Decision::Failover);
        // 重试仍然失败：第二个窗口必须从零重新攒满，而不是下一次探测失败就立刻再试。
        policy.on_switch_failed();
        assert_eq!(
            policy.failures(),
            0,
            "换线失败必须清零，否则慢重试窗口形同虚设"
        );
        assert_eq!(
            policy.on_probe(false, 2_000),
            Decision::Degraded,
            "第二个窗口必须重新走满"
        );
        assert_eq!(
            fail_n(&mut policy, DEGRADED_RETRY_FAILURES - 2),
            Decision::Degraded
        );
        assert_eq!(policy.on_probe(false, 2_000), Decision::Failover);
    }

    fn exhaust_budget(policy: &mut Policy) {
        for _ in 0..MAX_SWITCHES_PER_EPOCH {
            fail_n(policy, FAILURES_BEFORE_ACTION);
            policy.on_switched();
        }
        fail_n(policy, FAILURES_BEFORE_ACTION);
        assert_eq!(policy.phase(), Phase::Degraded);
        assert_eq!(policy.switches(), MAX_SWITCHES_PER_EPOCH);
    }

    /// 预算刚用完时仍先走满冷却，避免刚 Degraded 就立刻再扫候选。
    #[test]
    fn degraded_waits_before_budget_exhausted_recovery() {
        let mut policy = Policy::new();
        exhaust_budget(&mut policy);
        // 进入 Degraded 时已经攒了 3 次失败；再失败到窗口前仍不得换线。
        assert_eq!(
            fail_n(
                &mut policy,
                DEGRADED_RETRY_FAILURES - FAILURES_BEFORE_ACTION - 1
            ),
            Decision::Degraded
        );
        assert_eq!(policy.on_probe(false, 2_000), Decision::Failover);
        assert_eq!(
            policy.switches(),
            MAX_SWITCHES_PER_EPOCH,
            "恢复尝试本身不改预算"
        );
    }

    /// 预算耗尽后的恢复失败必须拉长下一轮冷却，且窗口有上限。
    #[test]
    fn budget_exhausted_recovery_backs_off_and_caps() {
        let mut policy = Policy::new();
        exhaust_budget(&mut policy);
        fail_n(
            &mut policy,
            DEGRADED_RETRY_FAILURES - FAILURES_BEFORE_ACTION,
        );
        assert_eq!(policy.phase(), Phase::Switching);
        policy.on_switch_failed();
        assert_eq!(policy.recovery_shift(), 1);
        assert_eq!(
            fail_n(&mut policy, DEGRADED_RETRY_FAILURES * 2 - 1),
            Decision::Degraded,
            "第一次恢复失败后窗口应翻倍"
        );
        assert_eq!(policy.on_probe(false, 3_000), Decision::Failover);

        policy.on_switch_failed();
        policy.on_switch_failed();
        policy.on_switch_failed();
        policy.on_switch_failed();
        assert!(
            policy.degraded_wait_failures() <= DEGRADED_RECOVERY_MAX_FAILURES,
            "退避窗口不得超过上限"
        );
        assert_eq!(
            policy.degraded_wait_failures(),
            DEGRADED_RECOVERY_MAX_FAILURES
        );
        assert_eq!(
            fail_n(&mut policy, DEGRADED_RECOVERY_MAX_FAILURES - 1),
            Decision::Degraded
        );
        assert_eq!(policy.on_probe(false, 4_000), Decision::Failover);
    }

    /// 恢复换线成功后开启新周期：当前节点再失败仍可按预算换线。
    #[test]
    fn budget_exhausted_recovery_success_starts_a_new_epoch() {
        let mut policy = Policy::new();
        exhaust_budget(&mut policy);
        fail_n(
            &mut policy,
            DEGRADED_RETRY_FAILURES - FAILURES_BEFORE_ACTION,
        );
        policy.on_switched();
        assert_eq!(policy.switches(), 1, "恢复切换计入新周期的第 1 次");
        assert_eq!(policy.recovery_shift(), 0);
        assert_eq!(policy.on_probe(true, 5_000), Decision::Healthy);
        assert_eq!(policy.phase(), Phase::Healthy);
        assert_eq!(policy.switches(), 0);
        assert_eq!(
            fail_n(&mut policy, FAILURES_BEFORE_ACTION),
            Decision::Failover
        );
    }

    /// 当前出口自己恢复时，预算耗尽状态也必须清掉。
    #[test]
    fn budget_exhausted_releases_when_current_exit_recovers() {
        let mut policy = Policy::new();
        exhaust_budget(&mut policy);
        assert_eq!(policy.on_probe(true, 2_000), Decision::Healthy);
        assert_eq!(policy.phase(), Phase::Healthy);
        assert_eq!(policy.switches(), 0);
        assert_eq!(policy.recovery_shift(), 0);
    }

    #[test]
    fn network_change_resets_spent_budget_and_degraded() {
        let mut policy = Policy::new();
        exhaust_budget(&mut policy);
        policy.on_switch_failed();
        assert_eq!(policy.recovery_shift(), 1);

        policy.on_network_change();
        assert_eq!(policy.phase(), Phase::Healthy, "换网后应重新观察");
        assert_eq!(policy.switches(), 0, "换网必须清掉上一张网的切换窗口");
        assert_eq!(policy.recovery_shift(), 0);
        assert_eq!(
            fail_n(&mut policy, FAILURES_BEFORE_ACTION - 1),
            Decision::Suspect,
            "换网后仍要走满连续失败阈值，防抖不能丢"
        );
        assert_eq!(
            policy.on_probe(false, 2_000),
            Decision::Failover,
            "换网后约 30s 就该重试，且预算已恢复"
        );
    }

    #[test]
    fn network_change_does_not_wake_an_idle_policy() {
        let mut policy = Policy::new();
        policy.on_network_change();
        assert_eq!(policy.phase(), Phase::Idle);
        assert_eq!(policy.failures(), 0);
        assert_eq!(policy.switches(), 0);
    }

    #[test]
    fn reset_drops_all_previous_state() {
        let mut policy = Policy::new();
        exhaust_budget(&mut policy);
        policy.on_switch_failed();
        policy.reset();
        assert_eq!(policy.phase(), Phase::Idle);
        assert_eq!(policy.switches(), 0);
        assert_eq!(policy.failures(), 0);
        assert_eq!(policy.recovery_shift(), 0);
    }

    #[test]
    fn auto_mode_guard_blocks_manual_direct_and_disconnect() {
        assert!(auto_mode_active(true, false, "auto"));
        assert!(
            !auto_mode_active(false, false, "auto"),
            "用户断开后后台恢复不得继续"
        );
        assert!(
            !auto_mode_active(true, false, "manual"),
            "手动模式不得被后台恢复改出口"
        );
        assert!(!auto_mode_active(true, true, "auto"), "直连模式不换线");
    }
}

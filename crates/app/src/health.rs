use serde::Serialize;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{watch, Mutex as AsyncMutex};
use tokio::task::JoinHandle;

use vane_core_manager::net_util::ProbeOutcome;

/// 稳态巡检间隔。正常时不值得每 60s 打扰一次线路：降频后稳态开销减半，
/// 单次抖动被淹没在更长的观测窗口里，日志噪声也随之下降。
const CHECK_INTERVAL: Duration = Duration::from_secs(60);
/// 刚失败后的快速复检。降频不能以拖延故障确认为代价：
/// 失败后 5 秒就复检，3 次连续失败 ≈ 60+5+5 = 70s 即可确认并换线。
const FAST_RECHECK: Duration = Duration::from_secs(5);
/// 持续故障时的复检间隔：确认是长期故障后别把日志和网络刷爆。
const RECHECK_INTERVAL: Duration = Duration::from_secs(15);
/// 有实际流量时的稳态间隔：用户正在用，故障要更早被发现。
const ACTIVE_CHECK_INTERVAL: Duration = Duration::from_secs(20);
/// 「最近有流量」的判定窗口。
const ACTIVE_WINDOW_SECS: u64 = 60;
/// 连续降级多少轮才记一条 INFO。单靶在 gstatic / cloudflare 之间轮换失败时，
/// 降级集合每轮都会变；只在连续多轮降级时记录一次，避免日志被单靶抖动刷屏。
const DEGRADED_LOG_AFTER: u32 = 2;

/// 本轮探测应使用的下次间隔。
///
/// 阶梯而不是两档：故障确认要快（前几次 5s），但持续故障时不能每 5 秒
/// 打一次目标站点，所以确认后放宽到 15s。
///
/// `active` = 最近有实际流量（用户正在用）。有人在用时把稳态周期从 60s
/// 压到 20s：节点挂在两次巡检之间，用户最多转圈 20s 就能被发现，
/// 而不是 60s；空闲时仍按 60s 省开销。
fn interval_after(failures: u32, active: bool) -> Duration {
    match failures {
        0 if active => ACTIVE_CHECK_INTERVAL,
        0 => CHECK_INTERVAL,
        1..=3 => FAST_RECHECK,
        _ => RECHECK_INTERVAL,
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct HealthSnapshot {
    pub status: HealthStatus,
    pub latency_ms: Option<u32>,
    pub duration_ms: Option<u32>,
    pub checked_at: Option<u64>,
    pub consecutive_failures: u32,
    pub error: Option<String>,
    /// 本轮失败但未影响整体判定的探测目标。为空表示两条对照样本都正常。
    #[serde(default)]
    pub degraded_targets: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthStatus {
    #[default]
    Off,
    Checking,
    Healthy,
    Unhealthy,
}

struct Runtime {
    generation: u64,
    target: Option<SocketAddr>,
    snapshot: HealthSnapshot,
    task: Option<JoinHandle<()>>,
    next_check: Option<tokio::time::Instant>,
}

pub struct HealthMonitor {
    /// 运行时状态。锁中毒时继续使用内部数据：
    /// 一次 panic 不该让健康检查永久不可用（panic hook 会每 2 秒弹一次模态框）。
    runtime: Mutex<Runtime>,
    checks: AsyncMutex<()>,
    /// 停止或更换运行实例时递增，用来取消进行中的探测。
    changed: watch::Sender<u64>,
    /// 一次检测真正写完结果后通知观察者。和取消通道分开，避免完成通知被当成“实例已改变”。
    updated: watch::Sender<u64>,
    /// 最近一次观察到实际流量的时刻（Unix 秒）。0 = 还没观察到。
    ///
    /// 有流量说明用户正在用：巡检要更勤（20s），否则保持 60s 稳态省开销。
    /// 这是「事件驱动」的最小实现——不需要解析内核日志，只看流量有没有在走。
    last_activity: std::sync::atomic::AtomicU64,
    /// 连续「部分降级」的轮数。用来过滤单靶在两条样本间轮换造成的抖动：
    /// 只有持续降级（连续 ≥ DEGRADED_LOG_AFTER 轮）才值得记 INFO。
    degraded_rounds: std::sync::atomic::AtomicU32,
    /// 最近一次「外部观测」的时刻（Unix 秒）。0 = 还没收到过。
    ///
    /// 自动模式下 policy_runner 每 10s 已对当前出口做过一次真实探测，结果经
    /// [`HealthMonitor::report_external`] 写进来。定时巡检发现外部观测很新时
    /// 就不再自己打一次外网，避免两套巡检重复发请求。
    last_external: std::sync::atomic::AtomicU64,
}

/// 外部观测的新鲜窗口：这段时间内收到过 policy 的探测结果，定时巡检就让位。
const EXTERNAL_FRESH_SECS: u64 = 45;

impl HealthMonitor {
    pub fn new() -> Arc<Self> {
        let (changed, _) = watch::channel(0);
        let (updated, _) = watch::channel(0);
        Arc::new(Self {
            runtime: Mutex::new(Runtime {
                generation: 0,
                target: None,
                snapshot: HealthSnapshot::default(),
                task: None,
                next_check: None,
            }),
            checks: AsyncMutex::new(()),
            changed,
            updated,
            last_activity: std::sync::atomic::AtomicU64::new(0),
            degraded_rounds: std::sync::atomic::AtomicU32::new(0),
            last_external: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// 记录「刚刚有实际流量」。由流量轮询调用，用来把稳态巡检提速到 20s。
    pub fn note_activity(&self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.last_activity
            .store(now, std::sync::atomic::Ordering::Relaxed);
    }

    /// 最近 60 秒内是否有流量（= 用户正在用）。
    fn active_recently(&self) -> bool {
        let last = self
            .last_activity
            .load(std::sync::atomic::Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        now.saturating_sub(last) <= ACTIVE_WINDOW_SECS
    }

    /// 外部观测是否足够新（定时巡检可以让位，避免重复请求）。
    fn external_report_fresh(&self) -> bool {
        let last = self
            .last_external
            .load(std::sync::atomic::Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        now.saturating_sub(last) <= EXTERNAL_FRESH_SECS
    }

    /// 记录一次来自外部（自动模式下 policy_runner）的真实探测结果。
    ///
    /// 把结果同步进「入口巡检」的快照，并打上时间戳：随后到期的定时巡检若看到
    /// 新鲜外部观测就不再自己探测。这样两套巡检不会各自打一遍外网。
    /// 只更新展示用的健康状态；换线仍由 policy_runner 自己的失败计数决定。
    pub fn report_external(&self, latency_ms: Option<u32>) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut runtime = self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if runtime.target.is_none() {
            return;
        }
        let snapshot = &mut runtime.snapshot;
        snapshot.checked_at = Some(now);
        match latency_ms {
            Some(latency) => {
                snapshot.status = HealthStatus::Healthy;
                snapshot.latency_ms = Some(latency);
                snapshot.consecutive_failures = 0;
                snapshot.error = None;
                snapshot.degraded_targets.clear();
                self.degraded_rounds
                    .store(0, std::sync::atomic::Ordering::Relaxed);
            }
            None => {
                snapshot.status = HealthStatus::Unhealthy;
                snapshot.latency_ms = None;
                snapshot.consecutive_failures = snapshot.consecutive_failures.saturating_add(1);
                snapshot.error = Some("上游探测失败".into());
                snapshot.degraded_targets.clear();
            }
        }
        let generation = runtime.generation;
        self.last_external
            .store(now, std::sync::atomic::Ordering::Relaxed);
        let _ = self.updated.send_replace(generation);
    }

    pub fn snapshot(&self) -> HealthSnapshot {
        self.runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .snapshot
            .clone()
    }

    pub fn stop(&self) {
        let mut runtime = self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        runtime.generation = runtime.generation.wrapping_add(1);
        runtime.target = None;
        runtime.snapshot = HealthSnapshot::default();
        runtime.next_check = None;
        if let Some(task) = runtime.task.take() {
            task.abort();
        }
        let generation = runtime.generation;
        self.degraded_rounds
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.last_external
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.changed.send_replace(generation);
        let _ = self.updated.send_replace(generation);
    }

    pub fn start(self: &Arc<Self>, target: SocketAddr) {
        self.stop();
        let mut runtime = self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        runtime.target = Some(target);
        runtime.snapshot.status = HealthStatus::Checking;
        let generation = runtime.generation;
        let monitor = Arc::downgrade(self);
        runtime.task = Some(tokio::spawn(async move {
            loop {
                let Some(current) = monitor.upgrade() else {
                    break;
                };
                if current
                    .check_generation(generation, target, true)
                    .await
                    .is_err()
                {
                    break;
                }
                let deadline = current
                    .runtime
                    .lock()
                    .unwrap()
                    .next_check
                    .unwrap_or_else(tokio::time::Instant::now);
                drop(current);
                tokio::time::sleep_until(deadline).await;
            }
        }));
    }

    pub async fn check(&self) -> Result<HealthSnapshot, String> {
        let (generation, target) = {
            let runtime = self
                .runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (runtime.generation, runtime.target.ok_or("代理未启动")?)
        };
        self.check_generation(generation, target, false).await
    }

    async fn check_generation(
        &self,
        generation: u64,
        target: SocketAddr,
        scheduled: bool,
    ) -> Result<HealthSnapshot, String> {
        self.check_with_mode(generation, scheduled, async move {
            vane_core_manager::net_util::url_ping(target)
                .await
                .map_err(|error| format!("{error:#}"))
        })
        .await
    }

    #[cfg(test)]
    async fn check_with<F>(&self, generation: u64, probe: F) -> Result<HealthSnapshot, String>
    where
        F: Future<Output = Result<ProbeOutcome, String>>,
    {
        self.check_with_mode(generation, false, probe).await
    }

    async fn check_with_mode<F>(
        &self,
        generation: u64,
        scheduled: bool,
        probe: F,
    ) -> Result<HealthSnapshot, String>
    where
        F: Future<Output = Result<ProbeOutcome, String>>,
    {
        let mut changed = self.changed.subscribe();
        let _check = self.checks.lock().await;
        {
            let mut runtime = self
                .runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if runtime.generation != generation || runtime.target.is_none() {
                return Err("代理运行实例已改变，检测已取消".into());
            }
            // A manual check may have completed while this scheduled check
            // waited for the serial lock. Its completion resets the deadline.
            if scheduled
                && runtime
                    .next_check
                    .is_some_and(|due| due > tokio::time::Instant::now())
            {
                return Ok(runtime.snapshot.clone());
            }
            // 自动模式下 policy_runner 每 10s 已经对当前出口做过一次真实探测；
            // 若刚收到它的外部观测，这次定时巡检就不再重复打一次外网。
            if scheduled && self.external_report_fresh() {
                let active = self.active_recently();
                let failures = runtime.snapshot.consecutive_failures;
                // 外部观测由 policy 每 10s 更新一次，巡检只需在观测可能变旧时再看一眼，
                // 不必按失败后的 5s 快节奏空转。
                let wait = interval_after(failures, active).max(ACTIVE_CHECK_INTERVAL);
                runtime.next_check = Some(tokio::time::Instant::now() + wait);
                return Ok(runtime.snapshot.clone());
            }
            runtime.snapshot.status = HealthStatus::Checking;
        }
        // Stop cancels the network future; the generation guard also rejects a
        // response that wins the race against the cancellation notification.
        let started = tokio::time::Instant::now();
        let result = tokio::select! {
            biased;
            _ = changed.changed() => return Err("代理运行实例已改变，检测已取消".into()),
            result = probe => result,
        };
        let mut runtime = self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if runtime.generation != generation || runtime.target.is_none() {
            return Err("代理运行实例已改变，检测已取消".into());
        }
        let generation = runtime.generation;
        let snapshot = &mut runtime.snapshot;
        snapshot.checked_at = Some(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        );
        snapshot.duration_ms = Some(started.elapsed().as_millis().min(u32::MAX as u128) as u32);
        match result {
            Ok(outcome) => {
                let recovered = snapshot.consecutive_failures > 0;
                let degraded_changed = snapshot.degraded_targets != outcome.degraded;
                snapshot.status = HealthStatus::Healthy;
                snapshot.latency_ms = Some(outcome.latency_ms);
                snapshot.consecutive_failures = 0;
                snapshot.error = None;
                snapshot.degraded_targets = outcome.degraded.clone();
                // 4xx（如 403「对端拒绝」）已在探测层归类掉，这里只剩真正不通的目标。
                // 单靶在 gstatic / cloudflare 间来回切会让降级集合每轮都变，所以
                // 只有连续多轮降级才记一条 INFO，其余变化降到 debug，避免刷屏。
                if outcome.degraded.is_empty() {
                    self.degraded_rounds
                        .store(0, std::sync::atomic::Ordering::Relaxed);
                } else {
                    let rounds = self
                        .degraded_rounds
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        + 1;
                    if rounds == DEGRADED_LOG_AFTER {
                        tracing::info!(
                            target: "health",
                            latency_ms = outcome.latency_ms,
                            degraded = ?outcome.degraded,
                            "入口巡检持续降级"
                        );
                    } else if degraded_changed && !recovered {
                        tracing::debug!(
                            target: "health",
                            latency_ms = outcome.latency_ms,
                            degraded = ?outcome.degraded,
                            "入口巡检部分降级"
                        );
                    }
                }
                if recovered {
                    tracing::info!(
                        target: "health",
                        latency_ms = outcome.latency_ms,
                        duration_ms = snapshot.duration_ms,
                        target = %outcome.target,
                        "入口巡检恢复成功"
                    );
                }
            }
            Err(error) => {
                snapshot.status = HealthStatus::Unhealthy;
                snapshot.latency_ms = None;
                snapshot.consecutive_failures = snapshot.consecutive_failures.saturating_add(1);
                snapshot.error = Some(crate::diagnostics::redact(&error));
                snapshot.degraded_targets.clear();
                self.degraded_rounds
                    .store(0, std::sync::atomic::Ordering::Relaxed);
                // 单次失败只是待定状态，UI 也按灰色处理；到换线阈值才值得 WARN。
                if snapshot.consecutive_failures >= crate::policy::FAILURES_BEFORE_ACTION {
                    tracing::warn!(
                        target: "health",
                        failures = snapshot.consecutive_failures,
                        duration_ms = snapshot.duration_ms,
                        "入口巡检失败: {}",
                        snapshot.error.as_deref().unwrap_or_default()
                    );
                } else {
                    tracing::info!(
                        target: "health",
                        failures = snapshot.consecutive_failures,
                        duration_ms = snapshot.duration_ms,
                        "入口巡检未通过: {}",
                        snapshot.error.as_deref().unwrap_or_default()
                    );
                }
            }
        }
        let snapshot = runtime.snapshot.clone();
        let active = self.active_recently();
        // 下次巡检间隔按「本轮连续失败次数 + 最近有没有流量」决定：
        // 刚失败要快速复检（5s），确认是长期故障后放宽（15s），
        // 恢复后回到 60s 稳态；有人在用时压到 20s。
        runtime.next_check = Some(
            tokio::time::Instant::now() + interval_after(snapshot.consecutive_failures, active),
        );
        // 只通知观察者。取消通道留给 stop()，否则下一次排队中的检测会被误判为实例已改变。
        let _ = self.updated.send_replace(generation);
        Ok(snapshot)
    }

    /// 测试用的完成通知订阅。生产路径已不再监听它（换线只由 policy_runner 驱动），
    /// 但告警/诊断测试仍用它验证“一次检测确实写完了”。
    #[allow(dead_code)]
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.updated.subscribe()
    }
}

impl Drop for HealthMonitor {
    fn drop(&mut self) {
        if let Some(task) = self.runtime.get_mut().unwrap().task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active() -> (Arc<HealthMonitor>, u64) {
        let monitor = HealthMonitor::new();
        monitor
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .target = Some("127.0.0.1:7890".parse().unwrap());
        (monitor, 0)
    }

    fn ok(latency_ms: u32) -> ProbeOutcome {
        ProbeOutcome {
            latency_ms,
            target: "www.gstatic.com".into(),
            degraded: Vec::new(),
        }
    }

    fn partial(latency_ms: u32, reason: &str) -> ProbeOutcome {
        ProbeOutcome {
            latency_ms,
            target: "www.gstatic.com".into(),
            degraded: vec![reason.to_string()],
        }
    }

    #[tokio::test]
    async fn failure_clears_latency_and_recovery_resets_count() {
        let (monitor, generation) = active();
        assert_eq!(
            monitor
                .check_with(generation, async { Ok(ok(42)) })
                .await
                .unwrap()
                .latency_ms,
            Some(42)
        );
        let failed = monitor
            .check_with(generation, async { Err("timeout".into()) })
            .await
            .unwrap();
        assert_eq!(failed.status, HealthStatus::Unhealthy);
        assert_eq!(failed.latency_ms, None);
        assert_eq!(failed.consecutive_failures, 1);
        let recovered = monitor
            .check_with(generation, async { Ok(ok(10)) })
            .await
            .unwrap();
        assert_eq!(recovered.status, HealthStatus::Healthy);
        assert_eq!(recovered.consecutive_failures, 0);
        assert_eq!(recovered.error, None);
    }

    /// 单个目标的失败不能把整体判成故障，但要留下可见的降级记录。
    #[tokio::test]
    async fn partial_target_failure_stays_healthy_and_is_recorded() {
        let (monitor, generation) = active();
        let snapshot = monitor
            .check_with(generation, async {
                Ok(partial(90, "cp.cloudflare.com: 建连超时(>6s)"))
            })
            .await
            .unwrap();
        assert_eq!(snapshot.status, HealthStatus::Healthy);
        assert_eq!(snapshot.consecutive_failures, 0);
        assert_eq!(
            snapshot.degraded_targets,
            vec!["cp.cloudflare.com: 建连超时(>6s)".to_string()]
        );
        // 两条样本都恢复后，降级记录要清空，避免旧噪声长期挂着。
        let clean = monitor
            .check_with(generation, async { Ok(ok(80)) })
            .await
            .unwrap();
        assert!(clean.degraded_targets.is_empty());
    }

    /// 降频只作用于稳态；失败后必须提速复检，否则故障确认会被拖长。
    #[test]
    fn failures_are_rechecked_sooner_than_healthy_rounds() {
        assert_eq!(interval_after(0, false), CHECK_INTERVAL);
        assert_eq!(interval_after(0, true), ACTIVE_CHECK_INTERVAL);
        assert_eq!(interval_after(1, true), FAST_RECHECK);
        assert_eq!(interval_after(3, false), FAST_RECHECK);
        assert_eq!(interval_after(4, false), RECHECK_INTERVAL);
        // 3 次失败的总确认时间（60 + 5 + 5）必须明显快于旧的 90s 口径。
        let confirm = CHECK_INTERVAL + FAST_RECHECK + FAST_RECHECK;
        assert!(
            confirm <= Duration::from_secs(75),
            "故障确认时间不能超过 75 秒，实际 {confirm:?}"
        );
        // 有人在用时稳态周期必须明显短于空闲，故障才不会被拖到一分钟。
        assert!(ACTIVE_CHECK_INTERVAL < CHECK_INTERVAL);
        assert!(
            RECHECK_INTERVAL < CHECK_INTERVAL,
            "持续故障的复检仍要比稳态更密"
        );
    }

    /// 有流量 → 巡检提速；超过窗口没有流量 → 回到稳态。
    #[tokio::test]
    async fn activity_shortens_the_steady_interval() {
        let (monitor, _) = active();
        assert!(!monitor.active_recently(), "从未观察到流量");
        monitor.note_activity();
        assert!(monitor.active_recently(), "刚有流量必须算活跃");
        // 把活跃时间推回窗口之外（直接改原子量，避免真的等 60 秒）。
        monitor.last_activity.store(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                .saturating_sub(ACTIVE_WINDOW_SECS + 5),
            std::sync::atomic::Ordering::Relaxed,
        );
        assert!(!monitor.active_recently(), "窗口外要回到空闲节奏");
    }

    #[tokio::test]
    async fn completed_check_notifies_subscribers() {
        let (monitor, generation) = active();
        let mut updates = monitor.subscribe();
        monitor
            .check_with(generation, async { Err("timeout".into()) })
            .await
            .unwrap();
        updates.changed().await.unwrap();
        assert_eq!(monitor.snapshot().consecutive_failures, 1);
    }

    #[tokio::test]
    async fn stop_cancels_inflight_probe_and_rejects_old_generation() {
        let (monitor, generation) = active();
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let task_monitor = monitor.clone();
        let task = tokio::spawn(async move {
            task_monitor
                .check_with(generation, async {
                    let _ = entered.send(());
                    std::future::pending::<Result<ProbeOutcome, String>>().await
                })
                .await
        });
        waiting.await.unwrap();
        monitor.stop();
        assert!(tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .is_err());
        assert_eq!(monitor.snapshot().status, HealthStatus::Off);
        assert!(monitor
            .check_with(generation, async { Ok(ok(5)) })
            .await
            .is_err());
        assert!(monitor.check().await.is_err());
    }

    #[tokio::test]
    async fn checks_are_serialized() {
        let (monitor, generation) = active();
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let first_monitor = monitor.clone();
        let first = tokio::spawn(async move {
            first_monitor
                .check_with(generation, async {
                    let _ = entered.send(());
                    released.await.unwrap();
                    Ok(ok(1))
                })
                .await
        });
        waiting.await.unwrap();
        let second_monitor = monitor.clone();
        let second = tokio::spawn(async move {
            second_monitor
                .check_with(generation, async { Ok(ok(2)) })
                .await
        });
        tokio::task::yield_now().await;
        assert!(!second.is_finished());
        release.send(()).unwrap();
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        assert_eq!(monitor.snapshot().latency_ms, Some(2));
    }
}

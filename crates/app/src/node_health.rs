//! 节点级失败记忆（节点熔断）。
//!
//! 换线策略只观测当前出口（[`crate::policy`]），候选探测失败原先不留下任何痕迹：
//! 扩池时延迟缓存里那些刚失败的节点看起来仍然最"优"，于是又把它们选回来，
//! 形成"扩池 → 全死 → 再扩池"的循环（见 CHANGELOG 0.8.2 的现场记录）。
//!
//! 这里只做一件事：按节点指纹记录连续探测失败，达到阈值后在一段时间内
//! 把该节点排除在候选之外。窗口过期即半开——允许再试一次，再失败立刻重新计数。
//!
//! 记忆是进程内的、可丢失的：重启后节点重新参与候选，不需要持久化。
//! 网络切换/系统唤醒时调用 [`NodeHealthRegistry::clear`]：上一张网里的失败
//! 不能用来判定当前这张网。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// 连续失败多少次后把节点移出候选。
pub const FAILURE_THRESHOLD: u32 = 3;
/// 熔断窗口：这段时间内不再把该节点放进候选池。
///
/// 2026-12 的日志里，同一个被墙节点在几小时内反复回到候选池：`120s` 只够覆盖
/// 一次换线周期，扩池/重连后它又会被延迟缓存选回来。30 分钟覆盖一次会话内的
/// 多次扩池；窗口过期仍然半开重试，不会永久拉黑。
pub const OPEN_FOR: Duration = Duration::from_secs(30 * 60);
/// 失败记忆的保留时长：超过后连失败计数一起忘记，避免表无限增长。
pub const STALE_AFTER: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone)]
struct Entry {
    failures: u32,
    /// `Some` 表示在熔断窗口内；过期后视为半开。
    open_until: Option<Instant>,
    last_update: Instant,
}

/// 线程安全的节点失败记忆。克隆共享同一份状态。
#[derive(Clone)]
pub struct NodeHealthRegistry {
    inner: Arc<Mutex<HashMap<String, Entry>>>,
    threshold: u32,
    open_for: Duration,
    stale_after: Duration,
    clock: Clock,
}

impl Default for NodeHealthRegistry {
    fn default() -> Self {
        Self::new(FAILURE_THRESHOLD, OPEN_FOR, STALE_AFTER)
    }
}

impl NodeHealthRegistry {
    pub fn new(threshold: u32, open_for: Duration, stale_after: Duration) -> Self {
        Self::with_clock(threshold, open_for, stale_after, Instant::now)
    }

    /// 注入时钟，供确定性模拟测试推进熔断窗口，而不依赖 `thread::sleep`。
    pub fn with_clock(
        threshold: u32,
        open_for: Duration,
        stale_after: Duration,
        clock: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            threshold: threshold.max(1),
            open_for,
            stale_after,
            clock: Arc::new(clock),
        }
    }

    fn now(&self) -> Instant {
        (self.clock)()
    }

    /// 探测成功：彻底清除该节点的失败记忆。
    pub fn record_success(&self, fingerprint: &str) {
        self.lock().remove(fingerprint);
    }

    /// 探测失败（仅限节点不可达；控制器故障不算）。
    ///
    /// 返回本次是否**刚刚**打开熔断——调用方据此记一条日志，不必每轮刷屏。
    pub fn record_failure(&self, fingerprint: &str) -> bool {
        let now = self.now();
        let mut map = self.lock();
        prune(&mut map, now, self.stale_after);
        let entry = map.entry(fingerprint.to_owned()).or_insert(Entry {
            failures: 0,
            open_until: None,
            last_update: now,
        });
        let was_open = entry.open_until.is_some_and(|until| until > now);
        entry.failures = entry.failures.saturating_add(1);
        entry.last_update = now;
        let should_open = entry.failures >= self.threshold;
        if should_open {
            entry.open_until = Some(now + self.open_for);
        }
        should_open && !was_open
    }

    /// 该节点当前是否在熔断窗口内。
    pub fn is_open(&self, fingerprint: &str) -> bool {
        let now = self.now();
        let mut map = self.lock();
        prune(&mut map, now, self.stale_after);
        map.get(fingerprint)
            .and_then(|entry| entry.open_until)
            .is_some_and(|until| until > now)
    }

    /// 当前处于熔断窗口内的指纹集合（候选排除用）。
    pub fn open_fingerprints(&self) -> HashSet<String> {
        let now = self.now();
        let mut map = self.lock();
        prune(&mut map, now, self.stale_after);
        map.iter()
            .filter(|(_, entry)| entry.open_until.is_some_and(|until| until > now))
            .map(|(fingerprint, _)| fingerprint.clone())
            .collect()
    }

    /// 网络切换/唤醒：上一张网的失败计数不再适用。
    pub fn clear(&self) {
        self.lock().clear();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 丢弃已过保留期的记忆；保留 `open_until` 尚在窗口内的条目。
fn prune(map: &mut HashMap<String, Entry>, now: Instant, stale_after: Duration) {
    map.retain(|_, entry| {
        if entry.open_until.is_some_and(|until| until > now) {
            return true;
        }
        now.saturating_duration_since(entry.last_update) < stale_after
    });
}

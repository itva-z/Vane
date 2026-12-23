use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{watch, Semaphore};

pub struct ProbeBudget {
    limit: Arc<Semaphore>,
    generation: watch::Sender<u64>,
}

impl ProbeBudget {
    pub fn new(limit: usize) -> Self {
        let (generation, _) = watch::channel(0u64);
        Self {
            limit: Arc::new(Semaphore::new(limit.max(1))),
            generation,
        }
    }

    pub fn invalidate(&self) {
        self.generation
            .send_modify(|value| *value = value.wrapping_add(1));
    }

    fn subscribe(&self) -> watch::Receiver<u64> {
        self.generation.subscribe()
    }
}

static SHARED_BUDGET: std::sync::OnceLock<Arc<ProbeBudget>> = std::sync::OnceLock::new();
static HEALTH_BUDGET: std::sync::OnceLock<Arc<ProbeBudget>> = std::sync::OnceLock::new();

/// 批量探测（节点列表测速）的并发预算。
///
/// 与 [`health_budget`] 分开：批量测速可能同时占用几十个许可好几秒，
/// 若与出口健康探测共享，换线发现会被测速饿死。
pub fn shared_budget() -> Arc<ProbeBudget> {
    Arc::clone(SHARED_BUDGET.get_or_init(|| Arc::new(ProbeBudget::new(32))))
}

/// 出口健康与换线候选探测的専用预算：小但不会被批量测速占用。
pub fn health_budget() -> Arc<ProbeBudget> {
    Arc::clone(HEALTH_BUDGET.get_or_init(|| Arc::new(ProbeBudget::new(6))))
}

pub fn invalidate_shared() {
    for budget in [SHARED_BUDGET.get(), HEALTH_BUDGET.get()]
        .into_iter()
        .flatten()
    {
        budget.invalidate();
    }
}

#[derive(Clone)]
struct Cached<T, E> {
    at: Instant,
    generation: u64,
    result: Result<T, E>,
}

/// 有界、按 key 去重、可按代次取消的异步任务协调器。
///
/// 同一个 key 同时只运行一个任务；同一代次内短时间重复请求复用结果。
/// invalidate 会唤醒等待中的任务，并使旧任务的结果不能写回缓存。
pub struct ProbeGate<T, E> {
    budget: Arc<ProbeBudget>,
    slots: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    cache: Mutex<HashMap<String, Cached<T, E>>>,
    ttl: Duration,
}

impl<T, E> ProbeGate<T, E>
where
    T: Clone,
    E: Clone,
{
    #[cfg(test)]
    pub fn new(limit: usize, ttl: Duration) -> Self {
        Self::with_budget(Arc::new(ProbeBudget::new(limit)), ttl)
    }

    pub fn with_budget(budget: Arc<ProbeBudget>, ttl: Duration) -> Self {
        Self {
            budget,
            slots: Mutex::new(HashMap::new()),
            cache: Mutex::new(HashMap::new()),
            ttl,
        }
    }

    pub fn invalidate(&self) {
        self.budget.invalidate();
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    fn prune(&self) {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.retain(|_, entry| entry.at.elapsed() < self.ttl);
        drop(cache);

        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slots.retain(|_, slot| Arc::strong_count(slot) > 1);
    }

    fn slot(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            slots
                .entry(key.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn remove_idle_slot(&self, key: &str, slot: &Arc<tokio::sync::Mutex<()>>) {
        if Arc::strong_count(slot) != 2 {
            return;
        }
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slots
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, slot))
            && Arc::strong_count(slot) == 2
        {
            slots.remove(key);
        }
    }

    pub async fn run<F>(&self, key: &str, operation: F) -> Option<Result<T, E>>
    where
        F: Future<Output = Result<T, E>>,
    {
        self.prune();
        let mut generation = self.budget.subscribe();
        let before = *generation.borrow();
        let slot = self.slot(key);
        let _slot = tokio::select! {
            changed = generation.changed() => {
                let _ = changed;
                self.remove_idle_slot(key, &slot);
                return None;
            }
            guard = slot.lock() => guard,
        };
        if *generation.borrow() != before {
            self.remove_idle_slot(key, &slot);
            return None;
        }

        if let Some(cached) = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(key)
            .cloned()
        {
            if cached.generation == before && cached.at.elapsed() < self.ttl {
                return Some(cached.result);
            }
        }

        let permit = tokio::select! {
            changed = generation.changed() => {
                let _ = changed;
                drop(_slot);
                self.remove_idle_slot(key, &slot);
                return None;
            }
            permit = self.budget.limit.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => return None,
            },
        };

        let result = tokio::select! {
            changed = generation.changed() => {
                let _ = changed;
                drop(_slot);
                self.remove_idle_slot(key, &slot);
                return None;
            }
            result = operation => result,
        };
        drop(permit);

        if *generation.borrow() != before {
            drop(_slot);
            self.remove_idle_slot(key, &slot);
            return None;
        }
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                key.to_owned(),
                Cached {
                    at: Instant::now(),
                    generation: before,
                    result: result.clone(),
                },
            );
        drop(_slot);
        self.remove_idle_slot(key, &slot);
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::ProbeGate;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn same_key_reuses_recent_result() {
        let gate = ProbeGate::<u32, &'static str>::new(1, Duration::from_secs(1));
        let calls = Arc::new(AtomicUsize::new(0));
        let first_calls = calls.clone();
        assert_eq!(
            gate.run("a", async move {
                first_calls.fetch_add(1, Ordering::SeqCst);
                Ok(7)
            })
            .await,
            Some(Ok(7))
        );
        let second_calls = calls.clone();
        assert_eq!(
            gate.run("a", async move {
                second_calls.fetch_add(1, Ordering::SeqCst);
                Ok(8)
            })
            .await,
            Some(Ok(7))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn invalidation_cancels_running_work() {
        let gate = Arc::new(ProbeGate::<u32, &'static str>::new(
            1,
            Duration::from_secs(1),
        ));
        // 先等被测任务真正进入探测，再触发失效——不能靠 yield 猜时序。
        let (entered, entered_rx) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let task_gate = gate.clone();
        let task = tokio::spawn(async move {
            task_gate
                .run("a", async move {
                    let _ = entered.send(());
                    let _ = released.await;
                    Ok(1)
                })
                .await
        });
        entered_rx.await.expect("探测应已开始");
        gate.invalidate();
        // release 保持存活，探测只能以「被取消」而不是「完成」收场。
        let result = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("失效后探测应及时返回");
        assert_eq!(result.unwrap(), None);
        drop(release);
    }
}

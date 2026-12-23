//! 带 TTL 的单值缓存：给「每 2 秒轮询一次的只读查询」用。
//!
//! 典型场景：界面每 2 秒拉一次系统代理状态、一次运行状态。
//! 这些查询背后是同步的注册表读与文件 stat，放在异步命令里既占着
//! 事件循环，又把同样的答案重复算了 N 次。
//!
//! 语义：读缓存时若未过期直接返回；写入时刷新时间戳与值。
//! 过期后由下一次读取触发重新计算（惰性刷新，不额外起后台任务）。
//! 计算失败不写缓存——错误每次都如实返回，不被缓存掩盖。

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 单值 TTL 缓存。`T: Clone`。
pub struct TtlCache<T> {
    ttl: Duration,
    inner: Mutex<Option<(Instant, T)>>,
}

impl<T: Clone> TtlCache<T> {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            inner: Mutex::new(None),
        }
    }

    /// 取缓存值；未命中或已过期时用 `compute` 重算并写入。
    /// 计算失败时返回错误且**不**缓存（错误不被缓存掩盖）。
    pub fn get_or_compute<F, E>(&self, compute: F) -> Result<T, E>
    where
        F: FnOnce() -> Result<T, E>,
    {
        {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, value)) = guard.as_ref() {
                if at.elapsed() < self.ttl {
                    return Ok(value.clone());
                }
            }
        }
        let value = compute()?;
        self.put(value.clone());
        Ok(value)
    }

    /// 直接写入缓存（例如刚做完一次系统代理写入，顺手把新值缓存起来）。
    pub fn put(&self, value: T) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some((Instant::now(), value));
    }

    /// 让缓存立即失效（下次读取重新计算）。
    pub fn invalidate(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn caches_within_ttl_and_recomputes_after() {
        let calls = AtomicUsize::new(0);
        let cache: TtlCache<u32> = TtlCache::new(Duration::from_secs(60));
        let compute = || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok::<_, ()>(7)
        };
        assert_eq!(cache.get_or_compute(compute).unwrap(), 7);
        let compute = || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok::<_, ()>(8)
        };
        assert_eq!(cache.get_or_compute(compute).unwrap(), 7);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "TTL 内不应重复计算");

        let expired: TtlCache<u32> = TtlCache::new(Duration::from_millis(1));
        assert_eq!(expired.get_or_compute(|| Ok::<_, ()>(1)).unwrap(), 1);
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(
            expired.get_or_compute(|| Ok::<_, ()>(2)).unwrap(),
            2,
            "过期后必须重算"
        );
    }

    #[test]
    fn errors_are_not_cached() {
        let calls = AtomicUsize::new(0);
        let cache: TtlCache<u32> = TtlCache::new(Duration::from_secs(60));
        let compute = || {
            calls.fetch_add(1, Ordering::SeqCst);
            Err::<u32, &str>("boom")
        };
        assert!(cache.get_or_compute(compute).is_err());
        let compute = || {
            calls.fetch_add(1, Ordering::SeqCst);
            Err::<u32, &str>("boom")
        };
        assert!(cache.get_or_compute(compute).is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 2, "失败不应被缓存");
    }

    #[test]
    fn invalidate_forces_recompute() {
        let calls = AtomicUsize::new(0);
        let cache: TtlCache<u32> = TtlCache::new(Duration::from_secs(60));
        cache
            .get_or_compute(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok::<_, ()>(1)
            })
            .unwrap();
        cache.invalidate();
        cache
            .get_or_compute(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok::<_, ()>(2)
            })
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}

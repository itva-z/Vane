//! Vane 存储层（设计文档 §6.3）：
//! - SQLite：节点、订阅、分组、内核注册表
//! - OS Keyring：UUID / 密码 / 私钥等敏感字段加密存储，数据库中只存占位引用

pub mod kernels;
pub mod migrate;
pub mod models;
pub mod nodes;
pub mod redact;
pub mod rules;
mod secret_gate;
pub mod secrets;
pub mod settings;
pub mod subscriptions;

pub use models::{KernelRecord, NodeRecord, SubscriptionRecord};
pub use nodes::NodeStats;
pub use secrets::{
    migrate_fingerprints, migrate_plaintext_secrets, migrate_secrets_from, platform_secret_backend,
    CachedSecretBackend, KeyringSecretBackend, MemorySecretBackend, SecretBackend,
};
#[cfg(windows)]
pub use secrets::{migrate_from_credential_manager, DpapiFileSecretBackend};

use anyhow::Result;
use rusqlite::Connection;
use std::sync::Mutex;

pub struct Database {
    conn: Mutex<Connection>,
}

/// 取连接锁；持锁线程 panic 导致锁中毒时继续使用内部连接。
///
/// `with_tx` 的事务守卫在 unwind 时已回滚，连接本身仍然可用。若这里直接
/// `expect`，一次 panic 就会让数据库功能永久不可用（每次访问都再 panic），
/// 只能重启应用，代价远大于继续使用。
fn conn_guard(conn: &Mutex<Connection>) -> std::sync::MutexGuard<'_, Connection> {
    conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Database {
    pub fn open(path: &str) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        migrate::run(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        migrate::run(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// 在同一连接上执行一段操作（持锁，不含事务——需要事务请用 `with_tx`）。
    pub fn with_conn<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut guard = conn_guard(&self.conn);
        f(&mut guard)
    }

    /// 在事务中执行一段操作：全部成功才提交，任何错误自动回滚。
    pub fn with_tx<T>(&self, f: impl FnOnce(&mut rusqlite::Transaction) -> Result<T>) -> Result<T> {
        let mut guard = conn_guard(&self.conn);
        let mut tx = guard.transaction()?;
        match f(&mut tx) {
            Ok(val) => {
                tx.commit()?;
                Ok(val)
            }
            Err(e) => {
                // tx drop 时自动回滚
                Err(e)
            }
        }
    }

    /// 事务一致的库快照（`VACUUM INTO`）。
    /// 并发写入下也能得到完整库文件；直接读磁盘文件可能读到撕裂页。
    pub fn vacuum_snapshot(&self, dest: &std::path::Path) -> Result<()> {
        let guard = conn_guard(&self.conn);
        if dest.exists() {
            std::fs::remove_file(dest)?;
        }
        guard.execute("VACUUM INTO ?1", [dest.to_string_lossy().as_ref()])?;
        Ok(())
    }
}

/// 判断「打开数据库失败」是否由库文件本身损坏引起。
///
/// 损坏与「权限不足 / 路径不对 / 目录不可写」要分开处理：
/// 前者可以安全地把旧库改名留底后重建（否则应用永久起不来），
/// 后者重建只会把问题掩盖掉。
pub fn is_corrupt_database(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_lowercase();
    const MARKERS: [&str; 5] = [
        "file is not a database",
        "not a database",
        "database disk image is malformed",
        "malformed database schema",
        "file is encrypted",
    ];
    MARKERS.iter().any(|marker| text.contains(marker))
}

#[cfg(test)]
pub(crate) mod test_util {
    use super::*;
    use crate::secrets::{MemorySecretBackend, SecretBackend};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    pub fn mem_db() -> Arc<Database> {
        Arc::new(Database::open_in_memory().unwrap())
    }

    pub fn mem_secrets() -> Arc<MemorySecretBackend> {
        Arc::new(MemorySecretBackend::default())
    }

    /// 记录 `get`/`set` 次数的内存后端。
    ///
    /// 「Keyring ≤ N」这类验收指标只能靠计数来断言——墙钟耗时在 CI 上不可靠，
    /// 而「读了多少次系统凭据」是结构事实。
    #[derive(Default)]
    pub struct CountingSecretBackend {
        inner: MemorySecretBackend,
        gets: AtomicUsize,
        sets: AtomicUsize,
    }

    impl CountingSecretBackend {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn gets(&self) -> usize {
            self.gets.load(Ordering::SeqCst)
        }

        pub fn sets(&self) -> usize {
            self.sets.load(Ordering::SeqCst)
        }

        pub fn reset_counters(&self) {
            self.gets.store(0, Ordering::SeqCst);
            self.sets.store(0, Ordering::SeqCst);
        }
    }

    impl SecretBackend for CountingSecretBackend {
        fn get(&self, key: &str) -> anyhow::Result<Option<String>> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            self.inner.get(key)
        }

        fn set(&self, key: &str, value: &str) -> anyhow::Result<()> {
            self.sets.fetch_add(1, Ordering::SeqCst);
            self.inner.set(key, value)
        }

        fn delete(&self, key: &str) -> anyhow::Result<()> {
            self.inner.delete(key)
        }
    }

    pub fn counting_secrets() -> Arc<CountingSecretBackend> {
        Arc::new(CountingSecretBackend::new())
    }
}

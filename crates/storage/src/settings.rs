//! 键值设置仓储（settings 表，v1 迁移即有）。

use crate::Database;
use anyhow::Result;
use rusqlite::{params, OptionalExtension};

pub struct SettingsRepository<'a> {
    pub db: &'a Database,
}

impl<'a> SettingsRepository<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }

    pub fn get(&self, key: &str) -> Result<Option<String>> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        self.db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO settings(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
            Ok(())
        })
    }

    pub fn delete(&self, key: &str) -> Result<()> {
        self.db.with_conn(|conn| {
            conn.execute("DELETE FROM settings WHERE key = ?1", params![key])?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::test_util::mem_db;

    #[test]
    fn set_get_delete() {
        let db = mem_db();
        let repo = super::SettingsRepository::new(&db);
        assert!(repo.get("k").unwrap().is_none());
        repo.set("k", "v1").unwrap();
        repo.set("k", "v2").unwrap();
        assert_eq!(repo.get("k").unwrap().as_deref(), Some("v2"));
        repo.delete("k").unwrap();
        assert!(repo.get("k").unwrap().is_none());
        repo.delete("k").unwrap(); // 幂等
    }
}

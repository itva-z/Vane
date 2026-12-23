//! 内核注册表仓储（设计文档 §4.5）。

use crate::models::KernelRecord;
use crate::Database;
use anyhow::Result;
use rusqlite::{params, OptionalExtension};

pub struct KernelRepository<'a> {
    pub db: &'a Database,
}

impl<'a> KernelRepository<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// 注册/更新内核（下载后由 core-manager 调用，§4.5）。
    pub fn upsert(&self, rec: &KernelRecord) -> Result<()> {
        self.db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO kernels(id, version, bin_path, enabled) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(id) DO UPDATE SET version = excluded.version,
                     bin_path = excluded.bin_path, enabled = excluded.enabled",
                params![rec.id, rec.version, rec.bin_path, rec.enabled as i64],
            )?;
            Ok(())
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<KernelRecord>> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT id, version, bin_path, enabled FROM kernels WHERE id = ?1",
                params![id],
                row_to_record,
            )
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn list(&self) -> Result<Vec<KernelRecord>> {
        self.db.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT id, version, bin_path, enabled FROM kernels ORDER BY id")?;
            let rows = stmt
                .query_map([], row_to_record)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE kernels SET enabled = ?1 WHERE id = ?2",
                params![enabled as i64, id],
            )?;
            Ok(())
        })
    }
}

fn row_to_record(r: &rusqlite::Row<'_>) -> rusqlite::Result<KernelRecord> {
    Ok(KernelRecord {
        id: r.get(0)?,
        version: r.get(1)?,
        bin_path: r.get(2)?,
        enabled: r.get::<_, i64>(3)? != 0,
    })
}

#[cfg(test)]
mod tests {
    use crate::models::KernelRecord;
    use crate::test_util::mem_db;

    #[test]
    fn upsert_and_query() {
        let db = mem_db();
        let repo = super::KernelRepository::new(&db);
        repo.upsert(&KernelRecord {
            id: "mihomo".into(),
            version: None,
            bin_path: "D:/kernels/mihomo.exe".into(),
            enabled: false,
        })
        .unwrap();
        repo.upsert(&KernelRecord {
            id: "mihomo".into(),
            version: Some("1.19.0".into()),
            bin_path: "D:/kernels/mihomo.exe".into(),
            enabled: true,
        })
        .unwrap();

        let rec = repo.get("mihomo").unwrap().unwrap();
        assert_eq!(rec.version.as_deref(), Some("1.19.0"));
        assert!(rec.enabled);
        assert!(repo.get("unknown").unwrap().is_none());
        repo.set_enabled("mihomo", false).unwrap();
        assert!(!repo.get("mihomo").unwrap().unwrap().enabled);
    }
}

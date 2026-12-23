//! 分流规则仓储（设计文档 §4.4：规则编辑器 + 调度器分流依据）。

use crate::Database;
use anyhow::Result;
use rusqlite::{params, OptionalExtension};

#[derive(Debug, Clone)]
pub struct RuleRecord {
    pub id: i64,
    /// domain_suffix / domain_keyword / ip_cidr / final
    pub kind: String,
    pub value: String,
    /// 内核 id 或 "DIRECT"
    pub target: String,
    pub enabled: bool,
    pub position: i64,
}

pub struct RuleRepository<'a> {
    pub db: &'a Database,
}

impl<'a> RuleRepository<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }

    pub fn list(&self) -> Result<Vec<RuleRecord>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, kind, value, target, enabled, position FROM rules ORDER BY position, id",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(RuleRecord {
                        id: r.get(0)?,
                        kind: r.get(1)?,
                        value: r.get(2)?,
                        target: r.get(3)?,
                        enabled: r.get::<_, i64>(4)? != 0,
                        position: r.get(5)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// 已启用规则数量（概览页指标）。
    pub fn enabled_count(&self) -> Result<u32> {
        self.db.with_conn(|conn| {
            let n: i64 =
                conn.query_row("SELECT COUNT(*) FROM rules WHERE enabled = 1", [], |r| {
                    r.get(0)
                })?;
            Ok(n as u32)
        })
    }

    /// 新增规则（追加到末尾；kind 合法性由调用方校验）。
    pub fn insert(&self, kind: &str, value: &str, target: &str) -> Result<i64> {
        self.db.with_conn(|conn| {
            let pos: i64 = conn.query_row(
                "SELECT COALESCE(MAX(position), 0) + 1 FROM rules",
                [],
                |r| r.get(0),
            )?;
            conn.execute(
                "INSERT INTO rules(kind, value, target, enabled, position) VALUES (?1, ?2, ?3, 1, ?4)",
                params![kind, value, target, pos],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// 恢复已删除规则的完整记录；保留原 ID、排序和开关状态，ID 冲突时返回错误。
    pub fn restore(&self, rule: &RuleRecord) -> Result<()> {
        self.db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO rules(id, kind, value, target, enabled, position) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    rule.id,
                    rule.kind,
                    rule.value,
                    rule.target,
                    rule.enabled as i64,
                    rule.position,
                ],
            )?;
            Ok(())
        })
    }

    pub fn delete(&self, id: i64) -> Result<()> {
        self.db.with_conn(|conn| {
            conn.execute("DELETE FROM rules WHERE id = ?1", params![id])?;
            Ok(())
        })
    }

    pub fn set_enabled(&self, id: i64, enabled: bool) -> Result<()> {
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE rules SET enabled = ?1 WHERE id = ?2",
                params![enabled as i64, id],
            )?;
            Ok(())
        })
    }

    pub fn get(&self, id: i64) -> Result<Option<RuleRecord>> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT id, kind, value, target, enabled, position FROM rules WHERE id = ?1",
                params![id],
                |r| {
                    Ok(RuleRecord {
                        id: r.get(0)?,
                        kind: r.get(1)?,
                        value: r.get(2)?,
                        target: r.get(3)?,
                        enabled: r.get::<_, i64>(4)? != 0,
                        position: r.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
        })
    }
}

pub const RULE_KINDS: [&str; 4] = ["domain_suffix", "domain_keyword", "ip_cidr", "final"];

#[cfg(test)]
mod tests {
    use crate::test_util::mem_db;

    fn assert_same_rule(actual: &super::RuleRecord, expected: &super::RuleRecord) {
        assert_eq!(actual.id, expected.id);
        assert_eq!(actual.kind, expected.kind);
        assert_eq!(actual.value, expected.value);
        assert_eq!(actual.target, expected.target);
        assert_eq!(actual.enabled, expected.enabled);
        assert_eq!(actual.position, expected.position);
    }

    #[test]
    fn restore_preserves_full_record_and_ordering() {
        for enabled in [true, false] {
            let db = mem_db();
            let repo = super::RuleRepository::new(&db);
            repo.insert("domain_suffix", "example.com", "PROXY")
                .unwrap();
            let id = repo.insert("domain_keyword", "blocked", "REJECT").unwrap();
            repo.insert("final", "", "DIRECT").unwrap();
            repo.set_enabled(id, enabled).unwrap();
            let before = repo.list().unwrap();
            let old = repo.get(id).unwrap().unwrap();

            repo.delete(id).unwrap();
            assert!(repo.get(id).unwrap().is_none());
            repo.restore(&old).unwrap();

            assert_same_rule(&repo.get(id).unwrap().unwrap(), &old);
            let after = repo.list().unwrap();
            assert_eq!(after.len(), before.len());
            for (actual, expected) in after.iter().zip(&before) {
                assert_same_rule(actual, expected);
            }
        }
    }

    #[test]
    fn restore_reports_id_conflict_without_overwriting() {
        let db = mem_db();
        let repo = super::RuleRepository::new(&db);
        let id = repo
            .insert("domain_suffix", "example.com", "PROXY")
            .unwrap();
        let old = repo.get(id).unwrap().unwrap();
        let mut conflicting = old.clone();
        conflicting.kind = "domain_keyword".into();
        conflicting.value = "blocked".into();
        conflicting.target = "REJECT".into();
        conflicting.enabled = false;
        conflicting.position += 10;

        assert!(repo.restore(&conflicting).is_err());
        assert_eq!(repo.list().unwrap().len(), 1);
        assert_same_rule(&repo.get(id).unwrap().unwrap(), &old);
    }

    #[test]
    fn crud_and_ordering() {
        let db = mem_db();
        let repo = super::RuleRepository::new(&db);
        let a = repo
            .insert("domain_suffix", "example.com", "mihomo")
            .unwrap();
        let b = repo.insert("ip_cidr", "10.0.0.0/8", "DIRECT").unwrap();
        let c = repo.insert("final", "", "mihomo").unwrap();

        let all = repo.list().unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].id, a);
        assert_eq!(all[2].id, c);
        assert_eq!(all[2].target, "mihomo");

        repo.set_enabled(b, false).unwrap();
        assert!(!repo.get(b).unwrap().unwrap().enabled);

        repo.delete(a).unwrap();
        assert!(repo.get(a).unwrap().is_none());
        assert_eq!(repo.list().unwrap().len(), 2);

        // 非法 kind 由调用方校验，此处仅确认存储透明
        let kinds: Vec<String> = repo.list().unwrap().into_iter().map(|r| r.kind).collect();
        assert!(kinds
            .iter()
            .all(|k| super::RULE_KINDS.contains(&k.as_str())));
    }
}

//! SQLite 迁移（PRAGMA user_version 递增式）。

use anyhow::Result;
use rusqlite::Connection;

pub(crate) fn run(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "foreign_keys", true)?;
    let ver: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if ver < 1 {
        conn.execute_batch(
            r#"
            BEGIN;
            CREATE TABLE IF NOT EXISTS subscriptions (
                id                 INTEGER PRIMARY KEY AUTOINCREMENT,
                name               TEXT    NOT NULL,
                url                TEXT    NOT NULL UNIQUE,
                user_agent         TEXT,
                update_interval_min INTEGER NOT NULL DEFAULT 0,  -- 0 = 不自动更新
                last_updated_at    INTEGER,
                upload_bytes       INTEGER NOT NULL DEFAULT 0,
                download_bytes     INTEGER NOT NULL DEFAULT 0,
                total_bytes        INTEGER NOT NULL DEFAULT 0,
                expire_at          INTEGER
            );
            CREATE TABLE IF NOT EXISTS nodes (
                id              INTEGER PRIMARY KEY AUTOINCREMENT,
                subscription_id INTEGER REFERENCES subscriptions(id) ON DELETE CASCADE,
                fingerprint     TEXT    NOT NULL UNIQUE,
                name            TEXT    NOT NULL,
                protocol        TEXT    NOT NULL,
                config_json     TEXT    NOT NULL,  -- 敏感字段已替换为 $VANE_SECRET 占位引用
                latency_ms      INTEGER,
                alive           INTEGER NOT NULL DEFAULT 1,
                created_at      INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_nodes_sub ON nodes(subscription_id);
            CREATE TABLE IF NOT EXISTS kernels (
                id       TEXT PRIMARY KEY,   -- 内核 id，当前只有 "mihomo"
                version  TEXT,
                bin_path TEXT NOT NULL,
                enabled  INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS settings (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            PRAGMA user_version = 1;
            COMMIT;
            "#,
        )?;
    }
    if ver < 2 {
        // 分流规则（设计文档 §4.4 调度器 + 规则编辑器）
        conn.execute_batch(
            r#"
            BEGIN;
            CREATE TABLE IF NOT EXISTS rules (
                id      INTEGER PRIMARY KEY AUTOINCREMENT,
                kind    TEXT NOT NULL,   -- domain_suffix / domain_keyword / ip_cidr / final
                value   TEXT NOT NULL,
                target  TEXT NOT NULL,   -- 内核 id 或 DIRECT
                enabled INTEGER NOT NULL DEFAULT 1,
                position INTEGER NOT NULL DEFAULT 0
            );
            PRAGMA user_version = 2;
            COMMIT;
            "#,
        )?;
    }
    if ver < 3 {
        // 测速打点：区分「未测速」与「测速失败」（latency_ms 为 NULL 时二者无法分辨）
        conn.execute_batch(
            r#"
            BEGIN;
            ALTER TABLE nodes ADD COLUMN probed_at INTEGER;
            PRAGMA user_version = 3;
            COMMIT;
            "#,
        )?;
    }
    if ver < 4 {
        // 订阅手动启用/禁用：禁用后不参与定时自动更新（显式「更新」仍可用）。
        // 新人导入默认启用；已有数据在升级时按 1 补齐。
        conn.execute_batch(
            r#"
            BEGIN;
            ALTER TABLE subscriptions ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1;
            PRAGMA user_version = 4;
            COMMIT;
            "#,
        )?;
    }
    if ver < 5 {
        // 订阅下载路线：0 = 直连，1 = 经本地代理（订阅地址被墙时用）。
        conn.execute_batch(
            r#"
            BEGIN;
            ALTER TABLE subscriptions ADD COLUMN via_proxy INTEGER NOT NULL DEFAULT 0;
            PRAGMA user_version = 5;
            COMMIT;
            "#,
        )?;
    }
    if ver < 6 {
        // 连续失败计数：订阅拉取失败时累加，成功时清零。
        // 失败计数用于自动更新的退避（连续失败越多，重试间隔越长），
        // 避免一个坏订阅被每 60 秒扫描一次地反复请求。
        conn.execute_batch(
            r#"
            BEGIN;
            ALTER TABLE subscriptions ADD COLUMN consecutive_failures INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE subscriptions ADD COLUMN last_failure_at INTEGER;
            ALTER TABLE subscriptions ADD COLUMN last_error TEXT;
            PRAGMA user_version = 6;
            COMMIT;
            "#,
        )?;
    }
    if ver < 7 {
        // 订阅原样模式：
        // - clash_mode：rewrite（应用重写规则与策略组，默认）/ passthrough（原样透传）。
        // - clash_groups / clash_rules：订阅自带的策略组与规则，供原样模式写回内核配置。
        //   没有它们，用户切模式就得重新下载订阅；而默认模式下这两个字段
        //   也让界面能明确告诉用户「这份订阅含 N 个策略组、M 条规则，当前不生效」。
        conn.execute_batch(
            r#"
            BEGIN;
            ALTER TABLE subscriptions ADD COLUMN clash_mode TEXT NOT NULL DEFAULT 'rewrite';
            ALTER TABLE subscriptions ADD COLUMN clash_groups TEXT;
            ALTER TABLE subscriptions ADD COLUMN clash_rules TEXT;
            ALTER TABLE subscriptions ADD COLUMN clash_providers INTEGER NOT NULL DEFAULT 0;
            PRAGMA user_version = 7;
            COMMIT;
            "#,
        )?;
    }
    if ver < 8 {
        // 节点改为「按订阅分组」：同一节点出现在多份订阅时，每份订阅各留一行。
        //
        // 旧约束 `fingerprint UNIQUE` 是全局唯一，后刷新的订阅会「接管」已有行
        // （直接把 subscription_id 改走），于是删除其中一份订阅会连带删掉另一份
        // 订阅仍在使用的节点。新约束 `UNIQUE(subscription_id, fingerprint)` 让
        // 归属互不干扰；手动节点（subscription_id IS NULL）在仓储层按指纹去重。
        //
        // SQLite 不能直接修改约束，只能重建表；整段在同一个事务里完成。
        conn.execute_batch(
            r#"
            BEGIN;
            CREATE TABLE nodes_v8 (
                id              INTEGER PRIMARY KEY AUTOINCREMENT,
                subscription_id INTEGER REFERENCES subscriptions(id) ON DELETE CASCADE,
                fingerprint     TEXT    NOT NULL,
                name            TEXT    NOT NULL,
                protocol        TEXT    NOT NULL,
                config_json     TEXT    NOT NULL,
                latency_ms      INTEGER,
                alive           INTEGER NOT NULL DEFAULT 1,
                created_at      INTEGER NOT NULL,
                probed_at       INTEGER,
                UNIQUE(subscription_id, fingerprint)
            );
            INSERT INTO nodes_v8 (id, subscription_id, fingerprint, name, protocol,
                                  config_json, latency_ms, alive, created_at, probed_at)
            SELECT id, subscription_id, fingerprint, name, protocol,
                   config_json, latency_ms, alive, created_at, probed_at
            FROM nodes;
            DROP TABLE nodes;
            ALTER TABLE nodes_v8 RENAME TO nodes;
            CREATE INDEX IF NOT EXISTS idx_nodes_sub ON nodes(subscription_id);
            PRAGMA user_version = 8;
            COMMIT;
            "#,
        )?;
    }
    if ver < 9 {
        // 订阅配置代次：刷新开始后若用户编辑了订阅，旧刷新结果必须作废。
        conn.execute_batch(
            r#"
            BEGIN;
            ALTER TABLE subscriptions ADD COLUMN config_revision INTEGER NOT NULL DEFAULT 0;
            PRAGMA user_version = 9;
            COMMIT;
            "#,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 迁移必须在「DDL + user_version」同一个事务里完成：
    /// 否则崩溃窗口会让下次启动重跑 ALTER TABLE，直接把应用卡死在启动失败上。
    #[test]
    fn upgrades_partially_migrated_database() {
        let conn = Connection::open_in_memory().unwrap();
        run(&conn).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 9);

        // 模拟「DDL 已提交、user_version 还没更新」的崩溃窗口：
        // 把 v3 之后的列去掉，只留下 v3 的结构。
        conn.execute("ALTER TABLE nodes DROP COLUMN probed_at", [])
            .unwrap();
        conn.execute("ALTER TABLE subscriptions DROP COLUMN enabled", [])
            .unwrap();
        conn.execute("ALTER TABLE subscriptions DROP COLUMN via_proxy", [])
            .unwrap();
        conn.execute(
            "ALTER TABLE subscriptions DROP COLUMN consecutive_failures",
            [],
        )
        .unwrap();
        conn.execute("ALTER TABLE subscriptions DROP COLUMN last_failure_at", [])
            .unwrap();
        conn.execute("ALTER TABLE subscriptions DROP COLUMN last_error", [])
            .unwrap();
        conn.execute("ALTER TABLE subscriptions DROP COLUMN clash_mode", [])
            .unwrap();
        conn.execute("ALTER TABLE subscriptions DROP COLUMN clash_groups", [])
            .unwrap();
        conn.execute("ALTER TABLE subscriptions DROP COLUMN clash_rules", [])
            .unwrap();
        conn.execute("ALTER TABLE subscriptions DROP COLUMN clash_providers", [])
            .unwrap();
        conn.execute("ALTER TABLE subscriptions DROP COLUMN config_revision", [])
            .unwrap();
        conn.pragma_update(None, "user_version", 2).unwrap();
        run(&conn).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 9, "迁移后 user_version 必须回到最新");
        let has_column: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('nodes') WHERE name = 'probed_at'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_column, 1, "缺失的列必须被补齐");
        let has_enabled: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('subscriptions') WHERE name = 'enabled'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_enabled, 1, "v4 的列必须被补齐");
        let has_failures: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('subscriptions') WHERE name = 'consecutive_failures'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_failures, 1, "v6 的连续失败计数列必须被补齐");
        let has_revision: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('subscriptions') WHERE name = 'config_revision'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_revision, 1, "配置代次列必须被补齐");

        let has_clash_mode: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('subscriptions') WHERE name = 'clash_mode'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_clash_mode, 1, "v7 的订阅原样模式列必须被补齐");
    }
}

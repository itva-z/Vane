//! 节点仓储（设计文档 §6.1/§6.2：导入去重、订阅更新 diff 标记失效）。

use crate::models::NodeRecord;
use crate::secrets::{
    hydrate_node_detailed, purge_node_secrets_unlocked, redact_node_unlocked, HydrateError,
    SecretBackend,
};
use crate::Database;
use anyhow::Result;
use rusqlite::{params, OptionalExtension};
use vane_config_ir::{ProtocolKind, ProxyNode};

/// 概览页用的节点统计（一次查询，避免前端拉全量节点）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NodeStats {
    pub total: u32,
    pub alive: u32,
    pub avg_latency_ms: Option<u32>,
}

/// `list_nodes` 的原始行：(id, subscription_id, fingerprint, config_json, latency_ms, alive, probed_at)。
type NodeRow = (
    i64,
    Option<i64>,
    String,
    String,
    Option<i64>,
    bool,
    Option<i64>,
);

/// `get_node` 的原始行：(id, subscription_id, fingerprint, name, config_json,
/// latency_ms, alive, probed_at)。
type NodeRowFull = (
    i64,
    Option<i64>,
    String,
    String,
    String,
    Option<i64>,
    bool,
    Option<i64>,
);

/// `list_node_summaries` 的原始行(id, subscription_id, fingerprint, name, protocol,
/// config_json, latency_ms, alive, probed_at)。
type NodeSummaryRow = (
    i64,
    Option<i64>,
    String,
    String,
    String,
    String,
    Option<i64>,
    bool,
    Option<i64>,
);

/// 节点列表用的轻量摘要：不解密 Keyring 秘密。
///
/// 列表页、选路与测速只需要名称/协议/地址/延迟；全量 `list_nodes` 会为每个节点
/// 读取一次 Windows 凭据，明显拖慢大订阅。摘要还带 `protocol_kind`，
/// 让选路不必为拿一个枚举去水合整个节点。
#[derive(Debug, Clone)]
pub struct NodeSummary {
    pub id: i64,
    pub subscription_id: Option<i64>,
    pub fingerprint: String,
    pub name: String,
    /// 数据库列里的协议文本（仅供展示，DTO 直接透传）。
    pub protocol: String,
    /// 从 `config_json.protocol` 反解出来的枚举；识别不了为 `None`。
    ///
    /// 必须用 JSON 而不是 `protocol` 列：旧的水合路径协议真值来自 JSON，
    /// 用列会在「列与 JSON 不一致」时静默改变选路结果。
    pub protocol_kind: Option<ProtocolKind>,
    pub server: String,
    pub port: u16,
    pub latency_ms: Option<u32>,
    pub probed_at: Option<i64>,
    pub alive: bool,
}

/// 节点加载失败的原因分类（与 [`crate::secrets::HydrateError`] 一一对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeLoadErrorKind {
    /// 这台机器上没有该节点的凭据：换下一个节点即可。
    CredentialMissing,
    /// 钥匙串本身不可用：换节点也没用。
    Backend,
    /// 节点数据损坏：只能重新导入。
    Corrupt,
}

impl From<&HydrateError> for NodeLoadErrorKind {
    fn from(error: &HydrateError) -> Self {
        match error {
            HydrateError::Missing { .. } => NodeLoadErrorKind::CredentialMissing,
            HydrateError::Backend { .. } => NodeLoadErrorKind::Backend,
            HydrateError::Corrupt { .. } => NodeLoadErrorKind::Corrupt,
        }
    }
}

/// 单节点加载失败。
#[derive(Debug, thiserror::Error)]
pub enum GetNodeError {
    #[error("节点不存在或所属订阅已停用")]
    NotFound,
    #[error("读取节点失败：{0}")]
    Db(#[from] anyhow::Error),
    #[error("{detail}")]
    Load {
        id: i64,
        name: String,
        kind: NodeLoadErrorKind,
        detail: String,
    },
}

/// 节点配置里列表只需要的三个字段。
///
/// serde 只反序列化这三个字段，其余字段直接跳过——不会像 `Value` 那样
/// 把整棵树物化出来。
#[derive(serde::Deserialize)]
struct NodeMeta {
    #[serde(default)]
    server: String,
    #[serde(default)]
    port: u64,
    #[serde(default)]
    protocol: Option<String>,
}

pub struct NodeRepository<'a> {
    pub db: &'a Database,
    pub secrets: &'a dyn SecretBackend,
}

impl<'a> NodeRepository<'a> {
    pub fn new(db: &'a Database, secrets: &'a dyn SecretBackend) -> Self {
        Self { db, secrets }
    }

    /// 导入/更新节点（按指纹去重，设计文档 §6.1 步骤 5）。
    /// Keyring 写入在 DB 锁外完成，避免大批量导入时阻塞并发读写。
    /// 整批在一个事务里提交：既是性能（一次 fsync，而不是每个节点一次），
    /// 也是正确性（中途失败不留半份数据）。
    pub fn upsert_nodes(
        &self,
        subscription_id: Option<i64>,
        nodes: &[ProxyNode],
    ) -> Result<UpsertReport> {
        let _secret_gate = crate::secret_gate::lock();
        let prepared = self.prepare_upsert(nodes)?;
        let mut report = UpsertReport::default();
        self.db
            .with_tx(|tx| Self::upsert_in_conn(tx, subscription_id, &prepared, &mut report))?;
        report.total = report.added + report.updated;
        Ok(report)
    }

    /// 锁外完成 redact（Keyring 写入），收集元组。
    ///
    /// 同一份订阅里重复出现的同一节点按指纹去重（保留最后一次），否则会撞
    /// `UNIQUE(subscription_id, fingerprint)`。
    pub(crate) fn prepare_upsert(
        &self,
        nodes: &[ProxyNode],
    ) -> Result<Vec<(String, String, String, String)>> {
        let mut prepared: Vec<(String, String, String, String)> = Vec::with_capacity(nodes.len());
        let mut index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for n in nodes {
            let fp = n.fingerprint();
            let redacted = redact_node_unlocked(n, &fp, self.secrets)?;
            let entry = (
                fp.clone(),
                n.name.clone(),
                n.protocol.name().to_string(),
                redacted,
            );
            match index.get(&fp) {
                Some(position) => prepared[*position] = entry,
                None => {
                    index.insert(fp, prepared.len());
                    prepared.push(entry);
                }
            }
        }
        Ok(prepared)
    }

    /// 在已有连接/事务内执行批量 upsert。
    ///
    /// 归属按订阅分组：同一节点出现在另一份订阅里是**另一行**，不再跨订阅「接管」。
    /// 手动节点（`subscription_id IS NULL`）仍按指纹去重。
    pub(crate) fn upsert_in_conn(
        conn: &rusqlite::Connection,
        subscription_id: Option<i64>,
        prepared: &[(String, String, String, String)],
        report: &mut UpsertReport,
    ) -> Result<()> {
        for (fp, name, protocol, redacted) in prepared {
            let existing: Option<i64> = conn
                .query_row(
                    "SELECT id FROM nodes WHERE fingerprint = ?1 AND subscription_id IS ?2",
                    params![fp, subscription_id],
                    |r| r.get(0),
                )
                .optional()?;
            match existing {
                Some(id) => {
                    conn.execute(
                        "UPDATE nodes SET name = ?1, config_json = ?2, alive = 1 WHERE id = ?3",
                        params![name, redacted, id],
                    )?;
                    report.updated += 1;
                }
                None => {
                    conn.execute(
                        "INSERT INTO nodes(subscription_id, fingerprint, name, protocol, config_json, alive, created_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, 1, unixepoch())",
                        params![subscription_id, fp, name, protocol, redacted],
                    )?;
                    report.added += 1;
                }
            }
        }
        Ok(())
    }

    /// 订阅整体刷新：新列表入库后，把已从订阅里消失的旧节点**连同凭据一起删掉**。
    ///
    /// 以前的做法是打 `alive = 0` 标记保留行。但这些行既不能选也不能连，
    /// 却会长期堆在库里（以及系统凭据管理器里），除了让列表变长没有任何用途。
    ///
    /// 新列表为空时拒绝执行：上游偶尔会返回一份语法合法但没有 proxies 的内容，
    /// 那时把用户的线路和凭据全删掉是灾难性的，宁可报错让用户再拉一次。
    ///
    /// 删除与 upsert 在同一事务内完成：全部成功才提交，任一步失败自动回滚。
    pub fn replace_subscription_nodes(
        &self,
        subscription_id: i64,
        nodes: &[ProxyNode],
    ) -> Result<UpsertReport> {
        let _secret_gate = crate::secret_gate::lock();
        if nodes.is_empty() {
            anyhow::bail!(
                "订阅没有返回任何线路，已保留现有线路（避免误删）；请确认订阅地址或稍后重试"
            );
        }
        // 锁外完成 Keyring 写入
        let prepared = self.prepare_upsert(nodes)?;
        let live: std::collections::HashSet<String> =
            nodes.iter().map(|n| n.fingerprint()).collect();

        let mut report = UpsertReport::default();
        let mut purged: Vec<String> = Vec::new();
        self.db.with_tx(|tx| {
            // ① 读旧指纹
            let old_live: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT fingerprint FROM nodes WHERE subscription_id = ?1 AND alive = 1",
                )?;
                let rows = stmt
                    .query_map(params![subscription_id], |r| r.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            // ② upsert 新节点
            Self::upsert_in_conn(tx, Some(subscription_id), &prepared, &mut report)?;
            // ③ 删除本订阅里已消失的节点
            //
            // 节点按订阅分组（schema v8）：只删属于本次订阅的行，同一节点在
            // 其它订阅下的行不受影响。
            let mut removed = 0usize;
            for fingerprint in old_live.iter().filter(|f| !live.contains(*f)) {
                let affected = tx.execute(
                    "DELETE FROM nodes WHERE subscription_id = ?1 AND fingerprint = ?2",
                    params![subscription_id, fingerprint],
                )?;
                if affected > 0 {
                    removed += affected;
                    purged.push(fingerprint.clone());
                }
            }
            report.removed = removed;
            Ok(())
        })?;
        // 凭据在事务外清（系统凭据管理器的调用不属于数据库事务）：
        // 残留凭据既不干净也不安全，但清不掉也不该让整次刷新失败。
        // 只有当该指纹已无任何行引用时才清：同一节点可能还挂在另一份订阅下。
        for fingerprint in &purged {
            if let Err(error) = self.purge_if_unreferenced_unlocked(fingerprint) {
                // storage 不依赖 tracing：与 secrets.rs 的同类失败一致，直写 stderr。
                eprintln!("删除订阅旧节点后清理凭据失败 [{fingerprint}]: {error:#}");
            }
        }
        report.total = report.added + report.updated;
        Ok(report)
    }

    /// 列出节点；subscription_id 为 None 列出全部，only_alive 只看订阅仍有效的节点。
    ///
    /// 所属订阅被禁用时，其节点整批从结果里消失（行保留，重新启用即恢复），
    /// 因此列表、选路、测速都不会再碰到它们。手动导入（`subscription_id` 为空）的
    /// 节点不受影响。
    pub fn list_nodes(
        &self,
        subscription_id: Option<i64>,
        only_alive: bool,
    ) -> Result<Vec<NodeRecord>> {
        let rows: Vec<NodeRow> = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT n.id, n.subscription_id, n.fingerprint, n.config_json, n.latency_ms,
                        n.alive, n.probed_at
                 FROM nodes n LEFT JOIN subscriptions s ON s.id = n.subscription_id
                 WHERE (n.subscription_id IS NULL OR s.enabled = 1)
                   AND (?1 IS NULL OR n.subscription_id = ?1)
                   AND (?2 = 0 OR n.alive = 1)
                 ORDER BY n.id",
            )?;
            let rows = stmt
                .query_map(params![subscription_id, only_alive as i64], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, i64>(5)? != 0,
                        r.get::<_, Option<i64>>(6)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })?;
        let mut out = Vec::with_capacity(rows.len());
        let mut failed = 0usize;
        for (id, sub_id, fp, json, latency_ms, alive, probed_at) in rows {
            // 单点降级（D15/S-07）：一条坏凭据不该让整张表读不出来。
            // 需要区分失败原因的调用方用 `get_node`。
            match hydrate_node_detailed(&json, &fp, self.secrets) {
                Ok(node) => out.push(NodeRecord {
                    id,
                    subscription_id: sub_id,
                    fingerprint: fp,
                    node,
                    latency_ms: latency_ms.map(|x| x as u32),
                    probed_at,
                    alive,
                }),
                Err(error) => {
                    failed += 1;
                    eprintln!("跳过无法加载的节点 {fp}: {error}");
                }
            }
        }
        if failed > 0 {
            eprintln!("共 {failed} 个节点因凭据或配置问题被跳过");
        }
        Ok(out)
    }

    /// 读取单个节点并水合凭据（P-01：连接路径只解一个节点）。
    ///
    /// 口径与列表一致：所属订阅被禁用时同样视为不存在。
    /// 失败原因分类返回，调用方据此决定「换下一个」还是「直接报错」。
    pub fn get_node(&self, id: i64) -> std::result::Result<NodeRecord, GetNodeError> {
        let row: Option<NodeRowFull> = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT n.id, n.subscription_id, n.fingerprint, n.name, n.config_json,
                        n.latency_ms, n.alive, n.probed_at
                 FROM nodes n LEFT JOIN subscriptions s ON s.id = n.subscription_id
                 WHERE n.id = ?1 AND (n.subscription_id IS NULL OR s.enabled = 1)",
            )?;
            let row = stmt
                .query_row(params![id], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<i64>>(5)?,
                        r.get::<_, i64>(6)? != 0,
                        r.get::<_, Option<i64>>(7)?,
                    ))
                })
                .optional()?;
            Ok(row)
        })?;
        let Some((id, subscription_id, fingerprint, name, json, latency_ms, alive, probed_at)) =
            row
        else {
            return Err(GetNodeError::NotFound);
        };
        match hydrate_node_detailed(&json, &fingerprint, self.secrets) {
            Ok(node) => Ok(NodeRecord {
                id,
                subscription_id,
                fingerprint,
                node,
                latency_ms: latency_ms.map(|x| x as u32),
                probed_at,
                alive,
            }),
            Err(error) => Err(GetNodeError::Load {
                id,
                name,
                kind: NodeLoadErrorKind::from(&error),
                detail: error.to_string(),
            }),
        }
    }

    /// 列出节点摘要（不解密 Keyring）。单个节点配置损坏时降级为空地址，
    /// 不影响其余节点展示。所属订阅被禁用时同样不出现。
    pub fn list_node_summaries(
        &self,
        subscription_id: Option<i64>,
        only_alive: bool,
    ) -> Result<Vec<NodeSummary>> {
        let rows: Vec<NodeSummaryRow> = self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT n.id, n.subscription_id, n.fingerprint, n.name, n.protocol, n.config_json,
                        n.latency_ms, n.alive, n.probed_at
                 FROM nodes n LEFT JOIN subscriptions s ON s.id = n.subscription_id
                 WHERE (n.subscription_id IS NULL OR s.enabled = 1)
                   AND (?1 IS NULL OR n.subscription_id = ?1)
                   AND (?2 = 0 OR n.alive = 1)
                 ORDER BY n.id",
            )?;
            let rows = stmt
                .query_map(params![subscription_id, only_alive as i64], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<i64>>(6)?,
                        r.get::<_, i64>(7)? != 0,
                        r.get::<_, Option<i64>>(8)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })?;

        let mut out = Vec::with_capacity(rows.len());
        for (id, sub_id, fingerprint, name, protocol, json, latency_ms, alive, probed_at) in rows {
            // 只取列表需要的三个字段：整份 config_json 解析成 Value 树会把
            // 凭据占位、传输参数等全部物化一遍，2000 节点时是纯浪费。
            let (server, port, protocol_kind) = match serde_json::from_str::<NodeMeta>(&json) {
                Ok(meta) => (
                    meta.server,
                    meta.port.min(u16::MAX as u64) as u16,
                    // 协议真值取 JSON，不取 DB 列：旧水合路径就是这么做的。
                    meta.protocol.as_deref().and_then(ProtocolKind::from_name),
                ),
                Err(error) => {
                    eprintln!("节点 {id} 配置解析失败，列表降级显示: {error}");
                    (String::new(), 0, None)
                }
            };
            out.push(NodeSummary {
                id,
                subscription_id: sub_id,
                fingerprint,
                name,
                protocol,
                protocol_kind,
                server,
                port,
                latency_ms: latency_ms.map(|x| x as u32),
                probed_at,
                alive,
            });
        }
        Ok(out)
    }

    /// 节点总数 / 可用数 / 平均延迟（仅统计已测速节点）。
    /// 与列表口径一致：所属订阅被禁用的节点不计入。
    pub fn stats(&self) -> Result<NodeStats> {
        self.db.with_conn(|conn| {
            let (total, alive, avg): (i64, i64, Option<f64>) = conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(n.alive), 0), AVG(n.latency_ms)
                 FROM nodes n LEFT JOIN subscriptions s ON s.id = n.subscription_id
                 WHERE n.subscription_id IS NULL OR s.enabled = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            Ok(NodeStats {
                total: total as u32,
                alive: alive as u32,
                avg_latency_ms: avg.map(|v| v.round() as u32),
            })
        })
    }

    /// 清理历史遗留的失效行（旧版本把订阅里已消失的节点标记为 `alive = 0` 留着）。
    ///
    /// 现在刷新直接删行，`alive = 0` 只可能来自升级前的数据库；这些行既不能选
    /// 也不能连，启动时连同凭据一起清掉。返回被删除的节点数。
    pub fn purge_dead_nodes(&self) -> Result<usize> {
        let _secret_gate = crate::secret_gate::lock();
        let fingerprints: Vec<String> = self.db.with_tx(|tx| {
            let rows = {
                let mut stmt = tx.prepare("SELECT fingerprint FROM nodes WHERE alive = 0")?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            tx.execute("DELETE FROM nodes WHERE alive = 0", [])?;
            Ok(rows)
        })?;
        for fingerprint in &fingerprints {
            if let Err(error) = self.purge_if_unreferenced_unlocked(fingerprint) {
                eprintln!("清理遗留失效节点后删除凭据失败 [{fingerprint}]: {error:#}");
            }
        }
        Ok(fingerprints.len())
    }

    /// 写回测速结果并打点 `probed_at`（区分「未测速」与「测速失败」）。
    /// None 表示测速失败（清空旧延迟），失败节点仍可重测。
    /// alive 表示订阅有效性，仅由导入/订阅刷新维护，测速不得使节点失效或复活。
    pub fn set_latency(&self, fingerprint: &str, latency_ms: Option<u32>) -> Result<()> {
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE nodes SET latency_ms = ?1, probed_at = unixepoch() WHERE fingerprint = ?2",
                params![latency_ms.map(|x| x as i64), fingerprint],
            )?;
            Ok(())
        })
    }

    /// 批量写回测速结果（一个事务一次提交）。
    ///
    /// 逐节点单独提交时，2000 条线路 = 2000 次 WAL 提交 + fsync，
    /// 测速尾段会卡在磁盘上。
    pub fn set_latencies(&self, results: &[(String, Option<u32>)]) -> Result<()> {
        if results.is_empty() {
            return Ok(());
        }
        self.db.with_tx(|tx| {
            for (fingerprint, latency_ms) in results {
                tx.execute(
                    "UPDATE nodes SET latency_ms = ?1, probed_at = unixepoch() WHERE fingerprint = ?2",
                    params![latency_ms.map(|x| x as i64), fingerprint],
                )?;
            }
            Ok(())
        })
    }

    /// 删除节点及其秘密。
    ///
    /// 删除该指纹的**所有**行（同一节点可能同时属于多份订阅）。凭据只在没有
    /// 任何行再引用该指纹时才清，避免删一行把另一份订阅的凭据一并抹掉。
    pub fn delete_node(&self, fingerprint: &str) -> Result<()> {
        let _secret_gate = crate::secret_gate::lock();
        self.db.with_conn(|conn| {
            conn.execute(
                "DELETE FROM nodes WHERE fingerprint = ?1",
                params![fingerprint],
            )?;
            Ok(())
        })?;
        self.purge_if_unreferenced_unlocked(fingerprint)
    }

    /// 该指纹是否仍被任意节点行引用（跨订阅共享节点的判断依据）。
    pub fn fingerprint_referenced(&self, fingerprint: &str) -> Result<bool> {
        self.db.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM nodes WHERE fingerprint = ?1)",
                params![fingerprint],
                |r| r.get::<_, bool>(0),
            )?)
        })
    }

    /// 没有行再引用该指纹时才删凭据。
    pub(crate) fn purge_if_unreferenced(&self, fingerprint: &str) -> Result<()> {
        let _secret_gate = crate::secret_gate::lock();
        self.purge_if_unreferenced_unlocked(fingerprint)
    }

    pub(crate) fn purge_if_unreferenced_unlocked(&self, fingerprint: &str) -> Result<()> {
        if self.fingerprint_referenced(fingerprint)? {
            return Ok(());
        }
        purge_node_secrets_unlocked(fingerprint, self.secrets)
    }

    /// 对外提供「引用检查 + 清理」的原子序列化入口。
    pub fn purge_if_unreferenced_serialized(&self, fingerprint: &str) -> Result<()> {
        self.purge_if_unreferenced(fingerprint)
    }

    /// 该订阅下的全部节点 id
    ///
    /// 禁用订阅后其节点会被 `list_nodes` 隐藏，事后再查就看不到了；调用方需要在
    /// 改状态之前取快照，用来判断「当前线路 / 手动选择」是否属于这批节点。
    pub fn node_ids_of_subscription(&self, subscription_id: i64) -> Result<Vec<i64>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT id FROM nodes WHERE subscription_id = ?1")?;
            let rows = stmt
                .query_map(params![subscription_id], |r| r.get::<_, i64>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// 按 id 删除节点及其秘密；返回是否找到了该节点。
    ///
    /// 只删这一行：同一节点可能同时属于多份订阅。凭据只在该指纹再无其它行
    /// 引用时才清，且**先清凭据再删行**：清理失败时行还在，用户可以重试，
    /// 不会出现「行已删、凭据删不掉且无法再触发」的孤儿状态。
    pub fn delete_node_by_id(&self, id: i64) -> Result<bool> {
        let _secret_gate = crate::secret_gate::lock();
        let row: Option<(String, i64)> = self.db.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT fingerprint,
                            (SELECT COUNT(*) FROM nodes other WHERE other.fingerprint = nodes.fingerprint) AS refs
                     FROM nodes WHERE id = ?1",
                    params![id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()?)
        })?;
        let Some((fingerprint, references)) = row else {
            return Ok(false);
        };
        if references <= 1 {
            purge_node_secrets_unlocked(&fingerprint, self.secrets)?;
        }
        self.db.with_conn(|conn| {
            conn.execute("DELETE FROM nodes WHERE id = ?1", params![id])?;
            Ok(())
        })?;
        Ok(true)
    }
}

#[derive(Debug, Default, Clone)]
pub struct UpsertReport {
    pub added: usize,
    pub updated: usize,
    pub total: usize,
    pub removed: usize,
}

#[cfg(test)]
mod tests {
    use super::{GetNodeError, NodeLoadErrorKind, NodeRepository};
    use crate::secrets::SecretBackend;
    use crate::subscriptions::SubscriptionRepository;
    use crate::test_util::{mem_db, mem_secrets};
    use vane_config_ir::{ProtocolKind, ProxyNode};

    fn trojan(name: &str, server: &str, auth: &str) -> ProxyNode {
        ProxyNode {
            name: name.into(),
            protocol: ProtocolKind::Trojan,
            server: server.into(),
            port: 443,
            password: Some(auth.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn upsert_dedupes_by_fingerprint() {
        let db = mem_db();
        let secrets = mem_secrets();
        let repo = NodeRepository::new(&db, &*secrets);

        let r1 = repo
            .upsert_nodes(None, &[trojan("a", "1.1.1.1", "pw")])
            .unwrap();
        assert_eq!(r1.added, 1);
        // 同一节点不同备注：更新而非新增
        let r2 = repo
            .upsert_nodes(None, &[trojan("新备注", "1.1.1.1", "pw")])
            .unwrap();
        assert_eq!(r2.added, 0);
        assert_eq!(r2.updated, 1);

        let all = repo.list_nodes(None, false).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].node.name, "新备注");
        assert_eq!(
            all[0].node.password.as_deref(),
            Some("pw"),
            "水合后凭据应还原"
        );
    }

    #[test]
    fn summaries_skip_secrets_and_survive_corrupt_config() {
        let db = mem_db();
        let secrets = mem_secrets();
        let sub_id = SubscriptionRepository::new(&db)
            .insert("s", "https://example.com/sub", None, 0, false)
            .unwrap();
        let repo = NodeRepository::new(&db, &*secrets);
        repo.upsert_nodes(
            Some(sub_id),
            &[trojan("a", "1.1.1.1", "pw"), trojan("b", "2.2.2.2", "pw")],
        )
        .unwrap();
        // 单行配置损坏不应拖垮列表（列表只读元数据，不触碰 Keyring）
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE nodes SET config_json = '{broken' WHERE name = 'b'",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        let summaries = repo.list_node_summaries(None, false).unwrap();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].name, "a");
        assert_eq!(summaries[0].server, "1.1.1.1");
        assert_eq!(summaries[1].server, "");
        assert_eq!(summaries[1].port, 0);
    }

    #[test]
    fn replace_marks_stale_nodes_dead() {
        let db = mem_db();
        let secrets = mem_secrets();
        let sub_id = SubscriptionRepository::new(&db)
            .insert("s", "https://example.com/sub", None, 0, false)
            .unwrap();
        let repo = NodeRepository::new(&db, &*secrets);

        repo.upsert_nodes(
            Some(sub_id),
            &[trojan("a", "1.1.1.1", "pw"), trojan("b", "2.2.2.2", "pw")],
        )
        .unwrap();

        // 刷新：只保留 a + 新增 c
        let r = repo
            .replace_subscription_nodes(
                sub_id,
                &[trojan("a2", "1.1.1.1", "pw"), trojan("c", "3.3.3.3", "pw")],
            )
            .unwrap();
        assert_eq!(r.added, 1);
        assert_eq!(r.updated, 1);
        assert_eq!(r.removed, 1, "b 应从库里删掉");

        let alive = repo.list_nodes(Some(sub_id), true).unwrap();
        assert_eq!(alive.len(), 2);
        // 失效行不再保留：连「列出全部」也看不到 b。
        let all = repo.list_nodes(Some(sub_id), false).unwrap();
        assert_eq!(all.len(), 2);
        assert!(
            all.iter().all(|node| node.node.name != "b"),
            "已从订阅消失的节点不该残留"
        );
    }

    /// 空列表不能把用户现有线路（和凭据）一并抹掉：那是误删，不是更新。
    #[test]
    fn empty_refresh_is_rejected_without_touching_existing_nodes() {
        let db = mem_db();
        let secrets = mem_secrets();
        let sub_id = SubscriptionRepository::new(&db)
            .insert("s", "https://example.com/sub", None, 0, false)
            .unwrap();
        let repo = NodeRepository::new(&db, &*secrets);
        repo.upsert_nodes(Some(sub_id), &[trojan("a", "1.1.1.1", "pw")])
            .unwrap();

        let error = repo
            .replace_subscription_nodes(sub_id, &[])
            .unwrap_err()
            .to_string();
        assert!(error.contains("已保留现有线路"), "{error}");
        assert_eq!(repo.list_nodes(Some(sub_id), true).unwrap().len(), 1);
    }

    /// 同一节点出现在两份订阅里：各留一行，刷新一份不影响另一份。
    #[test]
    fn same_node_in_two_subscriptions_keeps_both_rows() {
        let db = mem_db();
        let secrets = mem_secrets();
        let subs = SubscriptionRepository::new(&db);
        let first = subs
            .insert("a", "https://example.com/a", None, 0, false)
            .unwrap();
        let second = subs
            .insert("b", "https://example.com/b", None, 0, false)
            .unwrap();
        let repo = NodeRepository::new(&db, &*secrets);
        let shared = trojan("shared", "9.9.9.9", "pw");
        let fp = shared.fingerprint();
        repo.upsert_nodes(Some(first), std::slice::from_ref(&shared))
            .unwrap();
        // 第二份订阅也提供同一节点：按订阅分组，新增一行而不是接管。
        repo.replace_subscription_nodes(second, std::slice::from_ref(&shared))
            .unwrap();
        assert_eq!(
            repo.list_nodes(Some(first), true).unwrap().len(),
            1,
            "第一份订阅仍拥有自己的行"
        );
        assert_eq!(repo.list_nodes(Some(second), true).unwrap().len(), 1);

        // first 刷新时不再含该节点：只删 first 自己的行。
        let r = repo
            .replace_subscription_nodes(first, &[trojan("x", "1.1.1.1", "pw")])
            .unwrap();
        assert_eq!(r.removed, 1);
        assert!(
            repo.list_nodes(None, true)
                .unwrap()
                .iter()
                .any(|node| node.fingerprint == fp),
            "另一份订阅仍在提供的节点不能删"
        );
        assert!(
            secrets
                .get(&format!("node/{fp}/password"))
                .unwrap()
                .is_some(),
            "行仍有引用时不能清凭据"
        );
    }

    /// 删除其中一份订阅的节点，不得连带删掉另一份订阅的同一节点。
    #[test]
    fn deleting_one_subscription_row_keeps_the_other_and_its_secrets() {
        let db = mem_db();
        let secrets = mem_secrets();
        let subs = SubscriptionRepository::new(&db);
        let first = subs
            .insert("a", "https://example.com/a", None, 0, false)
            .unwrap();
        let second = subs
            .insert("b", "https://example.com/b", None, 0, false)
            .unwrap();
        let repo = NodeRepository::new(&db, &*secrets);
        let shared = trojan("shared", "9.9.9.9", "pw");
        let fp = shared.fingerprint();
        repo.replace_subscription_nodes(first, std::slice::from_ref(&shared))
            .unwrap();
        repo.replace_subscription_nodes(second, std::slice::from_ref(&shared))
            .unwrap();

        let first_id = repo.list_nodes(Some(first), true).unwrap()[0].id;
        assert!(repo.delete_node_by_id(first_id).unwrap());
        assert_eq!(repo.list_nodes(Some(first), true).unwrap().len(), 0);
        assert_eq!(
            repo.list_nodes(Some(second), true).unwrap().len(),
            1,
            "另一份订阅的同一节点必须保留"
        );
        assert!(
            repo.get_node(repo.list_nodes(Some(second), true).unwrap()[0].id)
                .is_ok(),
            "保留行的凭据必须可用"
        );
        assert!(secrets
            .get(&format!("node/{fp}/password"))
            .unwrap()
            .is_some());

        // 最后一行删除后才清凭据。
        let second_id = repo.list_nodes(Some(second), true).unwrap()[0].id;
        repo.delete_node_by_id(second_id).unwrap();
        assert!(secrets
            .get(&format!("node/{fp}/password"))
            .unwrap()
            .is_none());
    }

    /// 旧版本留下的 `alive = 0` 行要在启动时被清掉（连带凭据）。
    #[test]
    fn purge_dead_nodes_removes_legacy_rows_and_secrets() {
        let db = mem_db();
        let secrets = mem_secrets();
        let repo = NodeRepository::new(&db, &*secrets);
        let dead = trojan("dead", "1.1.1.1", "pw");
        let kept = trojan("kept", "2.2.2.2", "pw");
        let dead_fp = dead.fingerprint();
        repo.upsert_nodes(None, &[dead, kept.clone()]).unwrap();
        // 模拟旧版本的标记结果。
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE nodes SET alive = 0 WHERE fingerprint = ?1",
                [&dead_fp],
            )?;
            Ok(())
        })
        .unwrap();

        assert_eq!(repo.purge_dead_nodes().unwrap(), 1);
        let left = repo.list_nodes(None, false).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].fingerprint, kept.fingerprint());
        assert!(
            secrets
                .get(&format!("node/{dead_fp}/password"))
                .unwrap()
                .is_none(),
            "失效行的凭据要一并清掉"
        );
        // 幂等：再跑一次什么也不做。
        assert_eq!(repo.purge_dead_nodes().unwrap(), 0);
    }

    #[test]
    fn failed_probe_remains_eligible_and_successful_retry_restores_latency() {
        let db = mem_db();
        let secrets = mem_secrets();
        let repo = NodeRepository::new(&db, &*secrets);
        let node = trojan("a", "1.1.1.1", "pw");
        let fp = node.fingerprint();
        repo.upsert_nodes(None, &[node]).unwrap();
        assert_eq!(
            repo.list_nodes(None, true).unwrap()[0].probed_at,
            None,
            "导入后从未测速"
        );
        repo.set_latency(&fp, Some(42)).unwrap();

        // 与 app 测速相同的筛选条件：连续失败也必须仍能进入下一轮测速。
        for _ in 0..2 {
            repo.set_latency(&fp, None).unwrap();
            let candidates = repo.list_nodes(None, true).unwrap();
            assert_eq!(candidates.len(), 1);
            assert_eq!(candidates[0].fingerprint, fp);
            assert!(candidates[0].alive);
            assert_eq!(candidates[0].latency_ms, None);
            assert!(
                candidates[0].probed_at.is_some(),
                "测速失败也应打点 probed_at（区分「未测速」）"
            );
        }

        repo.set_latency(&fp, Some(17)).unwrap();
        let candidates = repo.list_nodes(None, true).unwrap();
        assert_eq!(candidates.len(), 1);
        assert!(candidates[0].alive);
        assert_eq!(candidates[0].latency_ms, Some(17));
    }

    #[test]
    fn summaries_survive_missing_keyring_secrets() {
        // 换机/系统重置后 Keyring 是空的:节点列表仍必须能展示,
        // 否则用户看到一个空列表,连"删除订阅重来"都做不到。
        let db = mem_db();
        let secrets = mem_secrets();
        let sub_id = SubscriptionRepository::new(&db)
            .insert("s", "https://example.com/sub", None, 0, false)
            .unwrap();
        let json = format!(
            r#"{{"name":"x","protocol":"trojan","server":"9.9.9.9","port":8443,"password":"{}node/fp-x/password"}}"#,
            crate::secrets::SECRET_PREFIX
        );
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO nodes(subscription_id, fingerprint, name, protocol, config_json, alive, created_at)
                 VALUES (?1, 'fp-x', 'x', 'trojan', ?2, 1, unixepoch())",
                rusqlite::params![sub_id, json],
            )?;
            Ok(())
        })
        .unwrap();

        let repo = NodeRepository::new(&db, &*secrets);
        let summaries = repo.list_node_summaries(None, false).unwrap();
        assert_eq!(summaries.len(), 1, "摘要不应因凭据缺失而整体失败");
        assert_eq!(summaries[0].server, "9.9.9.9");
        assert_eq!(summaries[0].port, 8443);
        // 对照：全量列表已改为单点降级（D15），凭据缺失只让该节点消失，不再整体报错。
        assert!(repo.list_nodes(None, false).unwrap().is_empty());
    }

    #[test]
    fn late_probe_results_do_not_revive_subscription_removed_nodes() {
        let db = mem_db();
        let secrets = mem_secrets();
        let sub_id = SubscriptionRepository::new(&db)
            .insert("s", "https://example.com/sub", None, 0, false)
            .unwrap();
        let repo = NodeRepository::new(&db, &*secrets);
        let removed = trojan("removed", "1.1.1.1", "pw");
        let retained = trojan("retained", "2.2.2.2", "pw");
        let fp = removed.fingerprint();
        repo.upsert_nodes(Some(sub_id), &[removed, retained.clone()])
            .unwrap();
        repo.set_latency(&fp, None).unwrap();
        let report = repo
            .replace_subscription_nodes(sub_id, std::slice::from_ref(&retained))
            .unwrap();
        assert_eq!(report.removed, 1);

        // 刷新期间在途的探测结果晚到：行已经删了，只能是无操作的 UPDATE，
        // 不能把已消失的线路复活或把延迟写回幽灵行。
        for latency in [None, Some(23)] {
            repo.set_latency(&fp, latency).unwrap();
            let candidates = repo.list_nodes(None, true).unwrap();
            assert_eq!(candidates.len(), 1);
            assert_eq!(candidates[0].fingerprint, retained.fingerprint());
            assert!(
                repo.list_nodes(Some(sub_id), false)
                    .unwrap()
                    .iter()
                    .all(|node| node.fingerprint != fp),
                "已删除的节点不应存在任何残留行"
            );
        }

        repo.delete_node(&fp).unwrap();
        repo.set_latency(&fp, Some(5)).unwrap();
        repo.set_latency(&fp, None).unwrap();
        assert!(repo
            .list_nodes(None, false)
            .unwrap()
            .iter()
            .all(|n| n.fingerprint != fp));
    }

    #[test]
    fn delete_purges_secrets() {
        let db = mem_db();
        let secrets = mem_secrets();
        let repo = NodeRepository::new(&db, &*secrets);
        let n = trojan("a", "1.1.1.1", "pw");
        repo.upsert_nodes(None, std::slice::from_ref(&n)).unwrap();
        let fp = n.fingerprint();
        repo.delete_node(&fp).unwrap();
        assert!(repo.list_nodes(None, false).unwrap().is_empty());
        assert!(secrets
            .get(&format!("node/{fp}/password"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn delete_by_id_removes_node_and_reports_missing() {
        let db = mem_db();
        let secrets = mem_secrets();
        let repo = NodeRepository::new(&db, &*secrets);
        let n = trojan("a", "1.1.1.1", "pw");
        repo.upsert_nodes(None, std::slice::from_ref(&n)).unwrap();
        let id = repo.list_nodes(None, false).unwrap()[0].id;
        assert!(repo.delete_node_by_id(id).unwrap());
        assert!(repo.list_nodes(None, false).unwrap().is_empty());
        assert!(
            !repo.delete_node_by_id(id).unwrap(),
            "已删除的节点应返回 false"
        );
        assert!(!repo.delete_node_by_id(999).unwrap());
    }

    #[test]
    fn disabled_subscription_hides_its_nodes_everywhere() {
        let db = mem_db();
        let secrets = mem_secrets();
        let subs = SubscriptionRepository::new(&db);
        let sub = subs
            .insert("机场", "https://example.com/hidden", None, 60, false)
            .unwrap();
        let repo = NodeRepository::new(&db, &*secrets);
        repo.upsert_nodes(Some(sub), &[trojan("机场节点", "1.1.1.1", "pw")])
            .unwrap();
        repo.upsert_nodes(None, &[trojan("手动节点", "2.2.2.2", "pw")])
            .unwrap();
        assert_eq!(repo.list_node_summaries(None, true).unwrap().len(), 2);
        assert_eq!(repo.stats().unwrap().total, 2);

        // 停用：列表、摘要、统计、按订阅查询都看不到这批节点
        subs.set_enabled(sub, false).unwrap();
        let visible = repo.list_node_summaries(None, true).unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].name, "手动节点");
        assert!(repo
            .list_nodes(None, true)
            .unwrap()
            .iter()
            .all(|n| n.subscription_id.is_none()));
        assert!(repo
            .list_node_summaries(Some(sub), true)
            .unwrap()
            .is_empty());
        assert_eq!(repo.stats().unwrap().total, 1);
        // 行还在库里（不删数据），重新启用即恢复
        assert_eq!(repo.node_ids_of_subscription(sub).unwrap().len(), 1);
        subs.set_enabled(sub, true).unwrap();
        assert_eq!(repo.list_node_summaries(None, true).unwrap().len(), 2);
        assert_eq!(repo.stats().unwrap().total, 2);
    }

    #[test]
    fn refresh_while_disabled_stays_hidden_until_enabled() {
        let db = mem_db();
        let secrets = mem_secrets();
        let subs = SubscriptionRepository::new(&db);
        let sub = subs
            .insert(
                "机场",
                "https://example.com/refresh-hidden",
                None,
                60,
                false,
            )
            .unwrap();
        let repo = NodeRepository::new(&db, &*secrets);
        repo.upsert_nodes(Some(sub), &[trojan("旧节点", "1.1.1.1", "pw")])
            .unwrap();
        subs.set_enabled(sub, false).unwrap();

        // 停用期间手动「更新」：新节点照常入库，但不该因此出现在列表里
        repo.replace_subscription_nodes(
            sub,
            &[
                trojan("新节点 A", "2.2.2.2", "pw"),
                trojan("新节点 B", "3.3.3.3", "pw"),
            ],
        )
        .unwrap();
        assert!(repo.list_node_summaries(None, true).unwrap().is_empty());
        assert_eq!(repo.stats().unwrap().total, 0);

        subs.set_enabled(sub, true).unwrap();
        let names: Vec<String> = repo
            .list_node_summaries(None, true)
            .unwrap()
            .into_iter()
            .map(|n| n.name)
            .collect();
        assert_eq!(names.len(), 2);
        assert!(names.iter().all(|n| n.starts_with("新节点")));
    }

    #[test]
    fn get_node_classifies_failures() {
        let db = mem_db();
        let secrets = mem_secrets();
        let repo = NodeRepository::new(&db, &*secrets);
        repo.upsert_nodes(
            None,
            &[
                trojan("a", "1.1.1.1", "pw-a"),
                trojan("b", "2.2.2.2", "pw-b"),
            ],
        )
        .unwrap();
        let summaries = repo.list_node_summaries(None, false).unwrap();
        let a = summaries.iter().find(|s| s.name == "a").unwrap().clone();

        // 正常：拿到明文凭据
        let record = repo.get_node(a.id).unwrap();
        assert_eq!(record.node.password.as_deref(), Some("pw-a"));

        // 凭据被清理 → CredentialMissing（调用方据此换下一个节点）
        secrets
            .delete(&format!("node/{}/password", a.fingerprint))
            .unwrap();
        match repo.get_node(a.id) {
            Err(GetNodeError::Load { kind, .. }) => {
                assert_eq!(kind, NodeLoadErrorKind::CredentialMissing);
            }
            other => panic!("应分类为凭据缺失，实际 {other:?}"),
        }

        // 配置损坏 → Corrupt
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO nodes(subscription_id, fingerprint, name, protocol, config_json, alive, created_at)
                 VALUES (NULL, 'fp-broken', 'broken', 'trojan', 'not json', 1, unixepoch())",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let broken = repo
            .list_node_summaries(None, false)
            .unwrap()
            .into_iter()
            .find(|s| s.fingerprint == "fp-broken")
            .unwrap();
        match repo.get_node(broken.id) {
            Err(GetNodeError::Load { kind, .. }) => assert_eq!(kind, NodeLoadErrorKind::Corrupt),
            other => panic!("应分类为配置损坏，实际 {other:?}"),
        }

        // 不存在的 id → NotFound
        assert!(matches!(repo.get_node(9999), Err(GetNodeError::NotFound)));
    }

    #[test]
    fn get_node_hides_nodes_of_disabled_subscription() {
        let db = mem_db();
        let secrets = mem_secrets();
        let repo = NodeRepository::new(&db, &*secrets);
        let subs = SubscriptionRepository::new(&db);
        let sub_id = subs
            .insert("s", "https://example.com/sub", None, 0, false)
            .unwrap();
        repo.upsert_nodes(Some(sub_id), &[trojan("x", "3.3.3.3", "pw")])
            .unwrap();
        let id = repo.list_node_summaries(None, false).unwrap()[0].id;
        assert!(repo.get_node(id).is_ok());

        subs.set_enabled(sub_id, false).unwrap();
        assert!(matches!(repo.get_node(id), Err(GetNodeError::NotFound)));
    }

    #[test]
    fn list_nodes_degrades_per_node_instead_of_failing_whole_table() {
        let db = mem_db();
        let secrets = mem_secrets();
        let repo = NodeRepository::new(&db, &*secrets);
        repo.upsert_nodes(
            None,
            &[
                trojan("a", "1.1.1.1", "pw-a"),
                trojan("b", "2.2.2.2", "pw-b"),
                trojan("c", "3.3.3.3", "pw-c"),
            ],
        )
        .unwrap();
        let summaries = repo.list_node_summaries(None, false).unwrap();
        let b = summaries.iter().find(|s| s.name == "b").unwrap();
        secrets
            .delete(&format!("node/{}/password", b.fingerprint))
            .unwrap();

        let records = repo.list_nodes(None, false).unwrap();
        assert_eq!(records.len(), 2, "只有坏凭据的那条被跳过");
        assert!(records.iter().all(|r| r.node.name != "b"));
    }

    #[test]
    fn summary_protocol_kind_comes_from_config_json() {
        let db = mem_db();
        let secrets = mem_secrets();
        let repo = NodeRepository::new(&db, &*secrets);
        repo.upsert_nodes(None, &[trojan("a", "1.1.1.1", "pw")])
            .unwrap();
        // DB 的 protocol 列写成脏值：摘要的 protocol_kind 仍应来自 config_json。
        db.with_conn(|conn| {
            conn.execute("UPDATE nodes SET protocol = 'garbage'", [])?;
            Ok(())
        })
        .unwrap();

        let summary = repo.list_node_summaries(None, false).unwrap().remove(0);
        assert_eq!(summary.protocol, "garbage");
        assert_eq!(summary.protocol_kind, Some(ProtocolKind::Trojan));
    }

    #[test]
    fn large_subscription_is_read_without_touching_keyring() {
        use crate::test_util::counting_secrets;

        let db = mem_db();
        let secrets = counting_secrets();
        let repo = NodeRepository::new(&db, &*secrets);

        let nodes: Vec<ProxyNode> = (0..2000)
            .map(|i| {
                let mut node = trojan(
                    &format!("n{i}"),
                    &format!("10.0.{}.{}", i / 250, i % 250),
                    &format!("pw{i}"),
                );
                node.port = 1000 + (i % 60000) as u16;
                node
            })
            .collect();
        repo.upsert_nodes(None, &nodes).unwrap();
        assert!(secrets.sets() > 0, "upsert 应把凭据写入后端");
        secrets.reset_counters();

        // 选路/测速路径只读元数据：2000 条摘要，0 次钥匙串读取。
        let summaries = repo.list_node_summaries(None, true).unwrap();
        assert_eq!(summaries.len(), 2000);
        assert_eq!(secrets.gets(), 0, "摘要读取不得访问钥匙串");

        // 单节点水合只解这一个节点：最多 5 个秘密字段。
        let first = summaries[0].clone();
        assert_eq!(first.protocol_kind, Some(ProtocolKind::Trojan));
        repo.get_node(first.id).unwrap();
        assert!(
            secrets.gets() <= 5,
            "单节点水合应 ≤5 次读取，实际 {}",
            secrets.gets()
        );
    }
}

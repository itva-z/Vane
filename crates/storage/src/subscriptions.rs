//! 订阅仓储（设计文档 §6.1）。

use crate::models::SubscriptionRecord;
use crate::nodes::{NodeRepository, UpsertReport};
use crate::secrets::{restore_secret_mutations, snapshot_node_secrets, SecretBackend};
use crate::Database;
use anyhow::{Context, Result};
use rusqlite::{params, OptionalExtension};
use std::collections::HashSet;
use std::net::IpAddr;
use vane_config_ir::ProxyNode;

/// 订阅地址是否指向本机/内网/云元数据等不可信目标。
///
/// 订阅 URL 来自用户输入，但会被后台每 60 秒自动请求；允许任意地址等于
/// 给 WebView 一个可反复触发的 SSRF 原语（探测内网端口、读取云元数据）。
pub fn is_public_host(host: &str) -> bool {
    // `Url::host_str` 对 IPv6 返回带方括号的形式（`[::1]`），先剥掉再按 IP 解析。
    let host = host
        .trim()
        .trim_end_matches('.')
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return !is_blocked_ip(ip);
    }
    // 这些后缀在局域网/开发环境里必然解析到本机或内网。
    !(host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".home.arpa"))
}

/// 是否是可对外发起连接的地址（供 DNS 解析结果复核使用）。
///
/// 主机名文本只能拦住 `localhost` 这类字面量；`foo.example.com` 仍可能在解析时
/// 指向 `127.0.0.1` 或云元数据地址（DNS rebinding）。调用方必须在拿到真实 IP
/// 后逐个过这一关。
pub fn is_public_ip(ip: IpAddr) -> bool {
    !is_blocked_ip(ip)
}

fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_documentation()
                // 0.0.0.0/8（本网络）
                || octets[0] == 0
                // 192.0.0.0/24（IETF 协议分配）
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
                // 198.18.0.0/15（基准测试）
                || (octets[0] == 198 && (18..=19).contains(&octets[1]))
                // 240.0.0.0/4（保留）
                || octets[0] >= 240
                // CGNAT 100.64.0.0/10
                || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                // fc00::/7 唯一本地地址
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                // fe80::/10 链路本地
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || v6.to_ipv4_mapped()
                    .map(|v4| is_blocked_ip(IpAddr::V4(v4)))
                    .unwrap_or(false)
        }
    }
}

/// 校验订阅 URL：只允许 http/https，且主机必须是公网地址。
/// 返回规范化后的 URL 字符串。
pub fn validate_subscription_url(raw: &str) -> Result<String> {
    let raw = raw.trim();
    anyhow::ensure!(!raw.is_empty(), "订阅 URL 不能为空");
    let parsed = url::Url::parse(raw).context("订阅 URL 格式无效")?;
    anyhow::ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "订阅 URL 仅支持 http/https"
    );
    let host = parsed.host_str().context("订阅 URL 缺少主机名")?;
    anyhow::ensure!(
        is_public_host(host),
        "订阅 URL 指向本机或内网地址（{host}），已拒绝"
    );
    Ok(raw.to_string())
}

pub struct SubscriptionRepository<'a> {
    pub db: &'a Database,
}

/// 订阅刷新是否成功落库；Stale 表示刷新输入已过期，调用方应丢弃结果。
#[derive(Debug)]
pub enum RefreshCommit {
    Applied(UpsertReport),
    Stale,
}

/// 订阅显示名：留空时用主机名兜底，再用整条地址兜底。
fn display_name(name: &str, url: &str) -> String {
    if name.trim().is_empty() {
        url::Url::parse(url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(str::to_owned))
            .unwrap_or_else(|| url.to_owned())
    } else {
        name.trim().to_owned()
    }
}

impl<'a> SubscriptionRepository<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// 新增订阅；URL 已存在时更新名称/UA/间隔并返回已有 id（§6.1 步骤 1）。
    pub fn insert(
        &self,
        name: &str,
        url: &str,
        user_agent: Option<&str>,
        update_interval_min: i64,
        via_proxy: bool,
    ) -> Result<i64> {
        let url = validate_subscription_url(url)?;
        anyhow::ensure!(
            (0..=1440).contains(&update_interval_min),
            "更新间隔需在 0–1440 分钟之间（0 表示不自动更新）"
        );
        let name = display_name(name, &url);
        self.db.with_conn(|conn| {
            conn.execute(
                // via_proxy 只认表单值：表单里没勾选就等于直连（enabled 不在表单里，故 upsert 不动它）。
                // 重新导入同一 URL 是用户的显式动作：清空失败计数，让自动更新立刻回到正常节奏。
                "INSERT INTO subscriptions(name, url, user_agent, update_interval_min, via_proxy)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(url) DO UPDATE SET name = excluded.name,
                     user_agent = COALESCE(excluded.user_agent, user_agent),
                     update_interval_min = excluded.update_interval_min,
                     via_proxy = excluded.via_proxy,
                     config_revision = config_revision + 1,
                     consecutive_failures = 0,
                     last_failure_at = NULL,
                     last_error = NULL",
                params![
                    name,
                    url,
                    user_agent,
                    update_interval_min,
                    if via_proxy { 1 } else { 0 }
                ],
            )?;
            let id: i64 = conn.query_row(
                "SELECT id FROM subscriptions WHERE url = ?1",
                params![url],
                |r| r.get(0),
            )?;
            Ok(id)
        })
    }

    /// 编辑订阅：改名称/地址/UA/间隔/下载路线。
    ///
    /// 只改这几列：
    /// - `enabled` 不动（启停是卡片上的独立开关）；
    /// - 失败计数清零（用户显式改过订阅，多半是在修问题，不该继续背退避）；
    /// - 节点不动（刷新时由 `replace_subscription_nodes` 统一作废旧线路）。
    ///
    /// 地址换成别的订阅已用的 URL 时报错（`url` 上有唯一约束）。
    pub fn update(
        &self,
        id: i64,
        name: &str,
        url: &str,
        user_agent: Option<&str>,
        update_interval_min: i64,
        via_proxy: bool,
    ) -> Result<()> {
        let url = validate_subscription_url(url)?;
        anyhow::ensure!(
            (0..=1440).contains(&update_interval_min),
            "更新间隔需在 0–1440 分钟之间（0 表示不自动更新）"
        );
        let name = display_name(name, &url);
        self.db.with_conn(|conn| {
            // 先查冲突再改：唯一约束的报错不好转成用户能看懂的话。
            let taken: i64 = conn.query_row(
                "SELECT COUNT(*) FROM subscriptions WHERE url = ?1 AND id != ?2",
                params![url, id],
                |r| r.get(0),
            )?;
            anyhow::ensure!(taken == 0, "该订阅地址已被其它订阅使用");
            let changed = conn.execute(
                "UPDATE subscriptions
                    SET name = ?2, url = ?3, user_agent = ?4,
                        update_interval_min = ?5, via_proxy = ?6,
                        config_revision = config_revision + 1,
                        consecutive_failures = 0,
                        last_failure_at = NULL, last_error = NULL
                  WHERE id = ?1",
                params![
                    id,
                    name,
                    url,
                    user_agent,
                    update_interval_min,
                    if via_proxy { 1 } else { 0 }
                ],
            )?;
            anyhow::ensure!(changed > 0, "订阅不存在: {id}");
            Ok(())
        })
    }

    /// 该地址是否已被**别的**订阅占用（编辑时查冲突）。
    pub fn url_taken(&self, url: &str, except_id: i64) -> Result<bool> {
        let url = url.trim();
        self.db.with_conn(|conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM subscriptions WHERE url = ?1 AND id != ?2",
                params![url, except_id],
                |r| r.get(0),
            )?;
            Ok(count > 0)
        })
    }

    pub fn list(&self) -> Result<Vec<SubscriptionRecord>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, url, user_agent, update_interval_min, enabled, via_proxy, config_revision,
                        last_updated_at, upload_bytes, download_bytes, total_bytes, expire_at,
                        consecutive_failures, last_failure_at, last_error,
                        clash_mode, clash_groups, clash_rules, clash_providers
                 FROM subscriptions ORDER BY id",
            )?;
            let rows = stmt
                .query_map([], row_to_record)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// 订阅来源数量（概览页指标）。
    pub fn count(&self) -> Result<u32> {
        self.db.with_conn(|conn| {
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM subscriptions", [], |r| r.get(0))?;
            Ok(n as u32)
        })
    }

    pub fn get(&self, id: i64) -> Result<Option<SubscriptionRecord>> {
        self.db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, url, user_agent, update_interval_min, enabled, via_proxy, config_revision,
                        last_updated_at, upload_bytes, download_bytes, total_bytes, expire_at,
                        consecutive_failures, last_failure_at, last_error,
                        clash_mode, clash_groups, clash_rules, clash_providers
                 FROM subscriptions WHERE id = ?1",
            )?;
            stmt.query_row(params![id], row_to_record)
                .optional()
                .map_err(Into::into)
        })
    }

    /// 切换订阅的配置使用方式。
    ///
    /// - `rewrite`：应用自己生成策略组与规则（默认）。订阅自带的策略组/规则不生效，
    ///   但界面会明确告诉用户这件事。
    /// - `passthrough`：订阅自带的策略组与规则原样写进内核配置。
    pub fn set_clash_mode(&self, id: i64, mode: &str) -> Result<()> {
        let mode = match mode {
            "rewrite" | "passthrough" => mode,
            other => anyhow::bail!("未知的订阅配置模式: {other}"),
        };
        self.db.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE subscriptions SET clash_mode = ?2, config_revision = config_revision + 1 WHERE id = ?1",
                params![id, mode],
            )?;
            anyhow::ensure!(changed > 0, "订阅不存在: {id}");
            Ok(())
        })
    }

    /// 保存订阅自带的策略组与规则（原样模式用）。
    ///
    /// 内容没变时不写库：订阅每 60 秒可能被扫一次，无脑重写大段规则会徒增 IO。
    pub fn save_clash_extras(
        &self,
        id: i64,
        groups: Option<&str>,
        rules: Option<&str>,
        providers: i64,
    ) -> Result<()> {
        self.db.with_conn(|conn| {
            let current: (Option<String>, Option<String>, i64) = conn.query_row(
                "SELECT clash_groups, clash_rules, clash_providers FROM subscriptions WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            if current.0.as_deref() == groups
                && current.1.as_deref() == rules
                && current.2 == providers
            {
                return Ok(());
            }
            conn.execute(
                "UPDATE subscriptions SET clash_groups = ?2, clash_rules = ?3, clash_providers = ?4,
                        config_revision = config_revision + 1
                 WHERE id = ?1",
                params![id, groups, rules, providers],
            )?;
            Ok(())
        })
    }

    /// 订阅当前的配置代次；订阅不存在时返回 `None`。
    pub fn config_revision(&self, id: i64) -> Result<Option<i64>> {
        self.db.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT config_revision FROM subscriptions WHERE id = ?1",
                    params![id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?)
        })
    }

    /// 一次性提交订阅刷新结果。
    ///
    /// 节点、流量、Clash 原样数据和刷新状态在同一事务中落库，且只有当
    /// `config_revision` 仍等于刷新开始时的值才会提交。用户在下载期间编辑、
    /// 禁用或切换订阅模式时，旧刷新结果会被丢弃。
    // 这是一整组不可拆分的刷新输入；拆成结构体只会把同样的字段搬到调用点。
    #[allow(clippy::too_many_arguments)]
    pub fn commit_refresh(
        &self,
        secrets: &dyn SecretBackend,
        subscription_id: i64,
        expected_revision: i64,
        nodes: &[ProxyNode],
        traffic: Option<(u64, u64, u64, Option<i64>)>,
        clash_groups: Option<&str>,
        clash_rules: Option<&str>,
        clash_providers: i64,
    ) -> Result<RefreshCommit> {
        if nodes.is_empty() {
            anyhow::bail!(
                "订阅没有返回任何线路，已保留现有线路（避免误删）；请确认订阅地址或稍后重试"
            );
        }

        // 1) 廉价代次预检：过期刷新连凭据都不必碰。
        if self.config_revision(subscription_id)? != Some(expected_revision) {
            return Ok(RefreshCommit::Stale);
        }

        // 2) 凭据快照与新值写入放在数据库锁之外。Windows 默认后端每个字段都要
        //    重新加密并重写整份凭据文件，放进 with_conn 会把节点列表、测速落库
        //    等所有读库操作一起堵住。secret_gate 保证同一批键不会被并发改写。
        let _secret_gate = crate::secret_gate::lock();
        let node_repo = NodeRepository::new(self.db, secrets);
        let secret_snapshot = snapshot_node_secrets(nodes, secrets)?;
        let prepared = match node_repo.prepare_upsert(nodes) {
            Ok(prepared) => prepared,
            Err(error) => {
                // prepare_upsert 在逐节点写凭据时可能已经成功写入前面的节点；
                // 后续节点失败时也必须恢复整批快照，不能留下半批凭据。
                if let Err(restore) = restore_secret_mutations(secrets, &secret_snapshot) {
                    eprintln!("准备订阅刷新节点失败后恢复凭据失败: {restore:#}");
                }
                return Err(error);
            }
        };
        let live: HashSet<String> = prepared.iter().map(|(fp, _, _, _)| fp.clone()).collect();
        let mut removed_fingerprints = Vec::new();

        let result = self.db.with_conn(|conn| {
            let tx = conn.transaction()?;
            // 3) 落库前二次校验：写凭据期间用户可能改了订阅。
            let current: Option<i64> = tx
                .query_row(
                    "SELECT config_revision FROM subscriptions WHERE id = ?1",
                    params![subscription_id],
                    |row| row.get(0),
                )
                .optional()?;
            if current != Some(expected_revision) {
                tx.rollback()?;
                return Ok(RefreshCommit::Stale);
            }

            let old_live: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT fingerprint FROM nodes WHERE subscription_id = ?1 AND alive = 1",
                )?;
                let rows = stmt
                    .query_map(params![subscription_id], |row| row.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };

            let mut report = UpsertReport::default();
            NodeRepository::upsert_in_conn(&tx, Some(subscription_id), &prepared, &mut report)?;
            for fingerprint in old_live.iter().filter(|fp| !live.contains(*fp)) {
                if tx.execute(
                    "DELETE FROM nodes WHERE subscription_id = ?1 AND fingerprint = ?2",
                    params![subscription_id, fingerprint],
                )? > 0
                {
                    report.removed += 1;
                    removed_fingerprints.push(fingerprint.clone());
                }
            }

            let (upload, download, total, expire) = traffic
                .map(|(upload, download, total, expire)| {
                    (
                        Some(upload as i64),
                        Some(download as i64),
                        Some(total as i64),
                        expire,
                    )
                })
                .unwrap_or((None, None, None, None));
            let changed = tx.execute(
                "UPDATE subscriptions
                    SET upload_bytes = COALESCE(?1, upload_bytes),
                        download_bytes = COALESCE(?2, download_bytes),
                        total_bytes = COALESCE(?3, total_bytes),
                        expire_at = COALESCE(?4, expire_at),
                        last_updated_at = unixepoch(),
                        consecutive_failures = 0,
                        last_failure_at = NULL,
                        last_error = NULL,
                        clash_groups = ?5,
                        clash_rules = ?6,
                        clash_providers = ?7
                  WHERE id = ?8 AND config_revision = ?9",
                params![
                    upload,
                    download,
                    total,
                    expire,
                    clash_groups,
                    clash_rules,
                    clash_providers,
                    subscription_id,
                    expected_revision,
                ],
            )?;
            anyhow::ensure!(changed == 1, "订阅在刷新提交期间发生变化");
            report.total = report.added + report.updated;
            tx.commit()?;
            Ok(RefreshCommit::Applied(report))
        });

        match result {
            Ok(RefreshCommit::Applied(report)) => {
                for fingerprint in removed_fingerprints {
                    if let Err(error) = node_repo.purge_if_unreferenced_unlocked(&fingerprint) {
                        eprintln!("删除订阅旧节点后清理凭据失败 [{fingerprint}]: {error:#}");
                    }
                }
                Ok(RefreshCommit::Applied(report))
            }
            Ok(RefreshCommit::Stale) => {
                if let Err(error) = restore_secret_mutations(secrets, &secret_snapshot) {
                    eprintln!("过期刷新恢复凭据失败: {error:#}");
                }
                for (fingerprint, _, _, _) in &prepared {
                    if let Err(error) = node_repo.purge_if_unreferenced_unlocked(fingerprint) {
                        eprintln!("丢弃过期订阅刷新后清理凭据失败 [{fingerprint}]: {error:#}");
                    }
                }
                Ok(RefreshCommit::Stale)
            }
            Err(error) => {
                if let Err(restore) = restore_secret_mutations(secrets, &secret_snapshot) {
                    eprintln!("刷新事务失败恢复凭据失败: {restore:#}");
                }
                for (fingerprint, _, _, _) in &prepared {
                    if let Err(cleanup) = node_repo.purge_if_unreferenced_unlocked(fingerprint) {
                        eprintln!("订阅刷新事务失败后清理凭据失败 [{fingerprint}]: {cleanup:#}");
                    }
                }
                Err(error)
            }
        }
    }

    /// 写入 subscription-userinfo 流量信息（§6.1 步骤 4）。
    pub fn update_traffic(
        &self,
        id: i64,
        upload: u64,
        download: u64,
        total: u64,
        expire_at: Option<i64>,
    ) -> Result<()> {
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE subscriptions SET upload_bytes = ?1, download_bytes = ?2,
                        total_bytes = ?3, expire_at = COALESCE(?4, expire_at)
                 WHERE id = ?5",
                params![upload as i64, download as i64, total as i64, expire_at, id],
            )?;
            Ok(())
        })
    }

    /// 启用/禁用订阅。只改这一列：刷新、改间隔、重新导入都不会覆盖用户的选择。
    pub fn set_enabled(&self, id: i64, enabled: bool) -> Result<()> {
        self.db.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE subscriptions SET enabled = ?1, config_revision = config_revision + 1 WHERE id = ?2",
                params![if enabled { 1 } else { 0 }, id],
            )?;
            anyhow::ensure!(changed > 0, "订阅不存在: {id}");
            Ok(())
        })
    }

    /// 切换下载路线（直连 / 经本地代理）。只改这一列，不影响启用状态与节点。
    pub fn set_via_proxy(&self, id: i64, via_proxy: bool) -> Result<()> {
        self.db.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE subscriptions SET via_proxy = ?1, config_revision = config_revision + 1 WHERE id = ?2",
                params![if via_proxy { 1 } else { 0 }, id]
            )?;
            anyhow::ensure!(changed > 0, "订阅不存在: {id}");
            Ok(())
        })
    }

    pub fn touch(&self, id: i64) -> Result<()> {
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE subscriptions SET last_updated_at = unixepoch() WHERE id = ?1",
                params![id],
            )?;
            Ok(())
        })
    }

    /// 记录一次拉取失败：连续失败次数 +1，并记下失败时间与原因。
    ///
    /// 连续失败次数驱动自动更新的退避（见 core-manager 的 scheduler）：
    /// 失败到阈值后重试间隔逐级拉长，不再每分钟骚扰一次坏订阅。
    /// 返回累加后的连续失败次数；订阅已被删除时返回 0。
    pub fn record_failure(&self, id: i64, error: &str) -> Result<i64> {
        let error = crate::redact::sanitize_error(error, 200);
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE subscriptions
                    SET consecutive_failures = consecutive_failures + 1,
                        last_failure_at = unixepoch(),
                        last_error = ?2
                  WHERE id = ?1",
                params![id, error],
            )?;
            let failures = conn
                .query_row(
                    "SELECT consecutive_failures FROM subscriptions WHERE id = ?1",
                    params![id],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?;
            Ok(failures.unwrap_or(0))
        })
    }

    /// 拉取成功后清空失败状态：连续失败次数归零，恢复正常更新节奏。
    pub fn clear_failures(&self, id: i64) -> Result<()> {
        self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE subscriptions
                    SET consecutive_failures = 0, last_failure_at = NULL, last_error = NULL
                  WHERE id = ?1",
                params![id],
            )?;
            Ok(())
        })
    }

    pub fn delete(&self, id: i64) -> Result<RemovedSubscriptionNodes> {
        self.db.with_tx(|tx| {
            let rows: Vec<(i64, String)> = {
                let mut stmt =
                    tx.prepare("SELECT id, fingerprint FROM nodes WHERE subscription_id = ?1")?;
                let rows = stmt
                    .query_map(params![id], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            // 级联删除节点行；Keyring 秘密由命令层按 fingerprint 清理。
            tx.execute("DELETE FROM subscriptions WHERE id = ?1", params![id])?;
            Ok(RemovedSubscriptionNodes {
                ids: rows.iter().map(|(node_id, _)| *node_id).collect(),
                fingerprints: rows.into_iter().map(|(_, fp)| fp).collect(),
            })
        })
    }
}

/// 删除订阅时一并移除的节点。调用方据此清理 Keyring 与失效的选路状态。
#[derive(Debug, Default)]
pub struct RemovedSubscriptionNodes {
    pub ids: Vec<i64>,
    pub fingerprints: Vec<String>,
}

fn row_to_record(r: &rusqlite::Row<'_>) -> rusqlite::Result<SubscriptionRecord> {
    Ok(SubscriptionRecord {
        id: r.get(0)?,
        name: r.get(1)?,
        url: r.get(2)?,
        user_agent: r.get(3)?,
        update_interval_min: r.get(4)?,
        enabled: r.get::<_, i64>(5)? != 0,
        via_proxy: r.get::<_, i64>(6)? != 0,
        config_revision: r.get(7)?,
        last_updated_at: r.get(8)?,
        upload_bytes: r.get::<_, i64>(9)?.max(0) as u64,
        download_bytes: r.get::<_, i64>(10)?.max(0) as u64,
        total_bytes: r.get::<_, i64>(11)?.max(0) as u64,
        expire_at: r.get(12)?,
        consecutive_failures: r.get::<_, i64>(13)?.max(0),
        last_failure_at: r.get(14)?,
        last_error: r.get(15)?,
        clash_mode: r.get(16)?,
        clash_groups: r.get(17)?,
        clash_rules: r.get(18)?,
        clash_providers: r.get::<_, i64>(19)?.max(0),
    })
}

#[cfg(test)]
mod tests {
    use crate::test_util::mem_db;

    #[test]
    fn insert_upsert_and_traffic() {
        let db = mem_db();
        let repo = super::SubscriptionRepository::new(&db);
        let id = repo
            .insert("默认订阅", "https://a.example.com/s", None, 360, false)
            .unwrap();
        let id2 = repo
            .insert("改名", "https://a.example.com/s", Some("clash"), 60, false)
            .unwrap();
        assert_eq!(id, id2, "同 URL 应复用同一订阅");

        let rec = repo.get(id).unwrap().unwrap();
        assert_eq!(rec.name, "改名");
        assert_eq!(rec.user_agent.as_deref(), Some("clash"));

        repo.update_traffic(id, 100, 200, 1000, Some(1760000000))
            .unwrap();
        let rec = repo.get(id).unwrap().unwrap();
        assert_eq!(rec.upload_bytes, 100);
        assert_eq!(rec.total_bytes, 1000);
        assert_eq!(rec.expire_at, Some(1760000000));
    }

    #[test]
    fn stale_refresh_does_not_replace_nodes_or_revision() {
        use crate::secrets::MemorySecretBackend;
        use vane_config_ir::{ProtocolKind, ProxyNode};

        let db = crate::test_util::mem_db();
        let secrets = MemorySecretBackend::default();
        let repo = super::SubscriptionRepository::new(&db);
        let id = repo
            .insert("s", "https://example.com/sub", None, 60, false)
            .unwrap();
        let old = repo.get(id).unwrap().unwrap();
        repo.update(id, "edited", "https://example.com/new", None, 60, false)
            .unwrap();
        let latest = repo.get(id).unwrap().unwrap();
        assert!(latest.config_revision > old.config_revision);

        let node = ProxyNode {
            name: "stale-node".into(),
            protocol: ProtocolKind::Trojan,
            server: "1.2.3.4".into(),
            port: 443,
            password: Some("secret".into()),
            ..Default::default()
        };
        let result = repo
            .commit_refresh(
                &secrets,
                id,
                old.config_revision,
                &[node],
                None,
                None,
                None,
                0,
            )
            .unwrap();
        assert!(matches!(result, super::RefreshCommit::Stale));
        assert!(crate::nodes::NodeRepository::new(&db, &secrets)
            .list_nodes(Some(id), true)
            .unwrap()
            .is_empty());
        assert_eq!(
            repo.get(id).unwrap().unwrap().config_revision,
            latest.config_revision
        );
    }

    #[test]
    fn enabled_toggle_survives_upsert_and_refresh() {
        let db = mem_db();
        let repo = super::SubscriptionRepository::new(&db);
        let id = repo
            .insert("默认订阅", "https://example.com/sub", None, 60, false)
            .unwrap();
        // 新导入默认启用
        assert!(repo.get(id).unwrap().unwrap().enabled);

        repo.set_enabled(id, false).unwrap();
        assert!(!repo.get(id).unwrap().unwrap().enabled);

        // 重新导入同一 URL（upsert）：不能把用户禁用的订阅重新启用
        repo.insert("改名", "https://example.com/sub", None, 30, false)
            .unwrap();
        let rec = repo.get(id).unwrap().unwrap();
        assert!(!rec.enabled, "重新导入不应覆盖禁用状态");
        assert_eq!(rec.name, "改名");

        // 刷新流程只写流量与更新时间，也不动启用状态
        repo.touch(id).unwrap();
        repo.update_traffic(id, 1, 2, 3, None).unwrap();
        assert!(!repo.get(id).unwrap().unwrap().enabled);
        // 列表接口同样带出状态
        let listed = repo.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].enabled);

        repo.set_enabled(id, true).unwrap();
        assert!(repo.get(id).unwrap().unwrap().enabled);

        // 不存在的订阅要报错，而不是静默成功
        assert!(repo.set_enabled(id + 999, true).is_err());
    }

    #[test]
    fn via_proxy_toggle_and_upsert() {
        let db = mem_db();
        let repo = super::SubscriptionRepository::new(&db);
        let id = repo
            .insert("s", "https://example.com/proxy", None, 60, true)
            .unwrap();
        // 新导入按表单勾选
        assert!(repo.get(id).unwrap().unwrap().via_proxy);
        // 卡片上切换
        repo.set_via_proxy(id, false).unwrap();
        assert!(!repo.get(id).unwrap().unwrap().via_proxy);
        // 重新导入：表单是显式选择，以表单为准
        repo.insert("s", "https://example.com/proxy", None, 60, true)
            .unwrap();
        assert!(repo.get(id).unwrap().unwrap().via_proxy);
        // 列表接口同样带出
        assert!(repo.list().unwrap()[0].via_proxy);
        // 不存在的订阅要报错
        assert!(repo.set_via_proxy(id + 999, true).is_err());
    }

    #[test]
    fn rejects_out_of_range_interval() {
        let db = mem_db();
        let repo = super::SubscriptionRepository::new(&db);
        for bad in [-1, 1441] {
            assert!(
                repo.insert("s", "https://example.com/sub", None, bad, false)
                    .is_err(),
                "应拒绝更新间隔: {bad}"
            );
        }
        for ok in [0, 60, 1440] {
            assert!(
                repo.insert("s", "https://example.com/sub", None, ok, false)
                    .is_ok(),
                "应接受更新间隔: {ok}"
            );
        }
    }

    #[test]
    fn delete_returns_removed_nodes() {
        let db = mem_db();
        let repo = super::SubscriptionRepository::new(&db);
        let id = repo
            .insert("s", "https://example.com/sub", None, 0, false)
            .unwrap();
        // 直接落两行节点（节点行的细节由 nodes 测试覆盖）
        db.with_conn(|conn| {
            for (fp, name) in [("fp-a", "a"), ("fp-b", "b")] {
                conn.execute(
                    "INSERT INTO nodes(subscription_id, fingerprint, name, protocol, config_json, alive, created_at)
                     VALUES (?1, ?2, ?3, 'trojan', '{}', 1, unixepoch())",
                    rusqlite::params![id, fp, name],
                )?;
            }
            Ok(())
        })
        .unwrap();

        let removed = repo.delete(id).unwrap();
        assert_eq!(removed.ids.len(), 2);
        assert_eq!(removed.fingerprints, ["fp-a", "fp-b"]);
        // 订阅与节点行一起消失（ON DELETE CASCADE），调用方据此清理 Keyring。
        assert!(repo.get(id).unwrap().is_none());
        let left: i64 = db
            .with_conn(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(left, 0);
        // 重复删除返回空结果而不是报错
        let again = repo.delete(id).unwrap();
        assert!(again.ids.is_empty() && again.fingerprints.is_empty());
    }

    #[test]
    fn failure_counter_accumulates_and_clears() {
        let db = mem_db();
        let repo = super::SubscriptionRepository::new(&db);
        let id = repo
            .insert("s", "https://example.com/sub", None, 60, false)
            .unwrap();

        let rec = repo.get(id).unwrap().unwrap();
        assert_eq!(rec.consecutive_failures, 0);
        assert!(rec.last_failure_at.is_none());
        assert!(rec.last_error.is_none());

        repo.record_failure(id, "订阅请求失败: https://example.com/sub?token=secret")
            .unwrap();
        // 失败原因里的 query（订阅 token）不能落库
        let first = repo
            .get(id)
            .unwrap()
            .unwrap()
            .last_error
            .unwrap_or_default();
        assert!(
            !first.contains("token=secret"),
            "失败原因不能带 token: {first}"
        );

        repo.record_failure(id, "读取订阅内容失败").unwrap();
        let rec = repo.get(id).unwrap().unwrap();
        assert_eq!(rec.consecutive_failures, 2, "失败次数必须累加");
        assert!(rec.last_failure_at.is_some());
        assert_eq!(rec.last_error.as_deref(), Some("读取订阅内容失败"));

        // 成功一次即清零，恢复正常更新节奏
        repo.clear_failures(id).unwrap();
        let rec = repo.get(id).unwrap().unwrap();
        assert_eq!(rec.consecutive_failures, 0);
        assert!(rec.last_failure_at.is_none());
        assert!(rec.last_error.is_none());

        // 重新导入同一 URL（用户显式动作）同样清零
        repo.record_failure(id, "boom").unwrap();
        repo.insert("s", "https://example.com/sub", None, 60, false)
            .unwrap();
        assert_eq!(repo.get(id).unwrap().unwrap().consecutive_failures, 0);
    }

    #[test]
    fn update_changes_fields_and_resets_failures() {
        let db = mem_db();
        let repo = super::SubscriptionRepository::new(&db);
        let id = repo
            .insert(
                "旧名字",
                "https://a.example.com/sub",
                Some("old-ua"),
                60,
                false,
            )
            .unwrap();
        repo.record_failure(id, "boom").unwrap();

        repo.update(id, "新名字", "https://b.example.com/sub", None, 120, true)
            .unwrap();
        let rec = repo.get(id).unwrap().unwrap();
        assert_eq!(rec.name, "新名字");
        assert_eq!(rec.url, "https://b.example.com/sub");
        // UA 显式置空 = 回到默认 UA（与新增的 COALESCE 语义不同）
        assert!(rec.user_agent.is_none());
        assert_eq!(rec.update_interval_min, 120);
        assert!(rec.via_proxy);
        // 启用状态与节点不受编辑影响
        assert!(rec.enabled);
        // 编辑是用户显式动作：失败计数清零，不继续背退避
        assert_eq!(rec.consecutive_failures, 0);
        assert!(rec.last_error.is_none());

        // 留空的名字回落到主机名
        repo.update(id, "", "https://c.example.com/sub", None, 0, false)
            .unwrap();
        assert_eq!(repo.get(id).unwrap().unwrap().name, "c.example.com");
    }

    #[test]
    fn update_rejects_conflicting_url_and_bad_input() {
        let db = mem_db();
        let repo = super::SubscriptionRepository::new(&db);
        let a = repo
            .insert("a", "https://a.example.com/sub", None, 60, false)
            .unwrap();
        let b = repo
            .insert("b", "https://b.example.com/sub", None, 60, false)
            .unwrap();

        // 地址换成别的订阅已用的 → 拒绝，且原记录不变
        assert!(repo
            .update(a, "a", "https://b.example.com/sub", None, 60, false)
            .is_err());
        assert_eq!(
            repo.get(a).unwrap().unwrap().url,
            "https://a.example.com/sub"
        );

        // 自己沿用自己的地址不算冲突
        assert!(repo
            .update(a, "a2", "https://a.example.com/sub", None, 60, false)
            .is_ok());

        // 内网地址 / 越界间隔 → 拒绝
        assert!(repo
            .update(a, "a", "http://127.0.0.1/sub", None, 60, false)
            .is_err());
        assert!(repo
            .update(a, "a", "https://a.example.com/sub", None, 1441, false)
            .is_err());

        // 不存在的订阅 → 报错
        assert!(repo
            .update(a + 999, "x", "https://x.example.com/sub", None, 60, false)
            .is_err());

        // 冲突查询
        assert!(repo.url_taken("https://b.example.com/sub", a).unwrap());
        assert!(!repo.url_taken("https://b.example.com/sub", b).unwrap());
        assert!(!repo.url_taken("https://new.example.com/sub", a).unwrap());
    }

    /// DNS 解析出的 IP 也要过同一道筛子：文本校验挡不住 rebinding。
    #[test]
    fn resolver_ip_filter_blocks_reserved_ranges() {
        for bad in [
            "0.0.0.0",
            "0.1.2.3",
            "127.0.0.1",
            "10.1.2.3",
            "169.254.169.254",
            "192.0.0.5",
            "198.18.0.1",
            "198.19.255.255",
            "240.0.0.1",
            "100.64.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
        ] {
            let ip = bad.parse().unwrap();
            assert!(!super::is_public_ip(ip), "应拦下保留地址: {bad}");
        }
        for ok in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] {
            let ip = ok.parse().unwrap();
            assert!(super::is_public_ip(ip), "公网地址不应误拦: {ok}");
        }
    }

    #[test]
    fn rejects_private_and_non_http_urls() {
        for bad in [
            "http://127.0.0.1:8080/sub",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.5/sub",
            "http://192.168.1.1/sub",
            "http://172.16.0.1/sub",
            "http://100.64.0.1/sub",
            "http://[::1]/sub",
            "http://[fe80::1]/sub",
            "http://[fd00::1]/sub",
            "http://localhost/sub",
            "http://foo.local/sub",
            "file:///C:/secret.txt",
            "ftp://example.com/sub",
        ] {
            assert!(
                super::validate_subscription_url(bad).is_err(),
                "应拒绝: {bad}"
            );
        }
        for ok in [
            "https://example.com/sub",
            "http://sub.example.org:8443/feed",
            "https://1.1.1.1/sub",
        ] {
            assert!(super::validate_subscription_url(ok).is_ok(), "应接受: {ok}");
        }
    }
}

#[cfg(test)]
mod automatic_name_tests {
    use super::*;
    #[test]
    fn blank_name_uses_host_or_url_and_preserves_custom_name() {
        let db = crate::test_util::mem_db();
        let repo = SubscriptionRepository::new(&db);
        for (name, link, expected) in [
            ("", "https://example.com/sub?token=private", "example.com"),
            (
                "  ",
                " https://sub.example.org:8443/feed ",
                "sub.example.org",
            ),
            (" 我的订阅 ", "https://custom.example/feed", "我的订阅"),
        ] {
            let id = repo.insert(name, link, None, 60, false).unwrap();
            let record = repo.get(id).unwrap().unwrap();
            assert_eq!(record.name, expected);
            assert_eq!(record.url, link.trim());
        }
        assert!(repo.insert("", "  ", None, 60, false).is_err());
        // 无 scheme 的相对链接不是可拉取的订阅，入库即拒绝。
        assert!(repo
            .insert("", "relative-subscription-link", None, 60, false)
            .is_err());
    }
}

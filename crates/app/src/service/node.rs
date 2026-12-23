//! 节点编排（设计文档 §6.2）：导入、列表、删除后的换线、选路偏好。

use crate::error::{CommandError, CommandResult};
use crate::state::AppState;
use crate::switch::SwitchEvent;
use serde::Serialize;
use vane_config_ir::subscription::parse_import_text;
use vane_storage::nodes::{NodeRepository, UpsertReport};

use super::proxy::{failover_away_from_nodes, start_single_locked, FailoverAway, NodePick};

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeAvailability {
    SubscriptionInvalid,
    ConfigInvalid,
    KernelUnsupported,
    CredentialUnavailable,
    Unmeasured,
    ProbeFailed,
    Available,
}

#[derive(Serialize)]
pub struct NodeDto {
    pub id: i64,
    pub subscription_id: Option<i64>,
    pub name: String,
    pub protocol: String,
    pub server: String,
    pub port: u16,
    pub latency_ms: Option<u32>,
    /// 是否测速过（false = 未测速；true 且 latency_ms 为 None = 测速失败）。
    pub probed: bool,
    pub alive: bool,
    /// 后端能够确定的可用性状态；不会将订阅失效、凭据缺失和探测失败混为一类。
    pub availability: NodeAvailability,
}

#[derive(Serialize)]
pub struct ImportReportDto {
    pub added: usize,
    pub updated: usize,
    pub errors: Vec<String>,
}

/// 批量导入分享链接。
pub fn import_links_inner(state: &AppState, text: &str) -> CommandResult<ImportReportDto> {
    let (nodes, errors) = parse_import_text(text);
    if nodes.is_empty() {
        return Err(CommandError::new(
            "IMPORT_PARSE_FAILED",
            format!("未能解析出任何节点（{} 条失败）", errors.len()),
        ));
    }
    let repo = NodeRepository::new(&state.db, &*state.secrets);
    let UpsertReport { added, updated, .. } = repo
        .upsert_nodes(None, &nodes)
        .map_err(|e| CommandError::from_anyhow("IMPORT_SAVE_FAILED", &e))?;
    Ok(ImportReportDto {
        added,
        updated,
        errors,
    })
}

/// 从本地文件导入（Clash/mihomo YAML 或分享链接列表）。
///
/// 只读 UTF-8 文本，体积上限 2 MiB：节点配置文件远小于此，过大的多半是误选。
pub fn import_file_inner(state: &AppState, path: &str) -> CommandResult<ImportReportDto> {
    const MAX_BYTES: u64 = 2 * 1024 * 1024;
    let path = std::path::Path::new(path);
    let meta = std::fs::metadata(path)
        .map_err(|e| CommandError::new("IMPORT_FILE_FAILED", format!("读取文件失败: {e}")))?;
    if meta.len() > MAX_BYTES {
        return Err(CommandError::new(
            "IMPORT_FILE_FAILED",
            "文件超过 2 MiB，可能不是节点配置文件",
        ));
    }
    let text = std::fs::read_to_string(path).map_err(|e| {
        CommandError::new(
            "IMPORT_FILE_FAILED",
            format!("读取文件失败（需 UTF-8 文本）: {e}"),
        )
    })?;
    import_links_inner(state, &text)
}

/// 节点列表（只读元数据，不触碰 Keyring：单个节点凭据缺失不会拖垮整个列表）。
pub fn list_nodes_inner(state: &AppState, only_alive: bool) -> Result<Vec<NodeDto>, String> {
    let repo = NodeRepository::new(&state.db, &*state.secrets);
    let records = repo
        .list_node_summaries(None, only_alive)
        .map_err(|e| e.to_string())?;
    Ok(records
        .into_iter()
        .map(|r| {
            let probed = r.probed_at.is_some();
            let availability = if !r.alive {
                NodeAvailability::SubscriptionInvalid
            } else if r.server.trim().is_empty() || r.port == 0 {
                NodeAvailability::ConfigInvalid
            } else if r.protocol_kind.is_none() {
                NodeAvailability::KernelUnsupported
            } else if !state
                .secrets_available
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                NodeAvailability::CredentialUnavailable
            } else if !probed {
                NodeAvailability::Unmeasured
            } else if r.latency_ms.is_none() {
                NodeAvailability::ProbeFailed
            } else {
                NodeAvailability::Available
            };
            NodeDto {
                id: r.id,
                subscription_id: r.subscription_id,
                name: r.name,
                protocol: r.protocol,
                server: r.server,
                port: r.port,
                latency_ms: r.latency_ms,
                probed,
                alive: r.alive,
                availability,
            }
        })
        .collect())
}

/// 删除节点（含 Keyring 秘密）。
/// 删行是唯一硬失败；删行成功后任何后续步骤（降级选路/换线/系统代理）都尽力而为，
/// 绝不返回 Err——否则前端提示「删除失败」且列表不刷新，会造成"删不掉"的假象。
pub(crate) async fn delete_node_inner(state: &AppState, id: i64) -> CommandResult<String> {
    let repo = NodeRepository::new(&state.db, &*state.secrets);
    let deleted = repo
        .delete_node_by_id(id)
        .map_err(|e| CommandError::internal("删除节点失败", e))?;
    if !deleted {
        return Err(CommandError::new("NODE_NOT_FOUND", "节点不存在或已删除"));
    }

    // 删行之后再读状态决定是否降级/换线；读不到就跳过，不影响删除结果。
    let selection = crate::selection::load(&state.db).ok();
    let was_selected = selection
        .as_ref()
        .is_some_and(|s| s.mode == "manual" && s.node_id == Some(id));

    // 手动选择已指向被删节点：降级为自动，避免下次启动报「手动节点已删除」
    if was_selected {
        if let Err(error) = crate::selection::save(
            &state.db,
            &crate::selection::Selection {
                mode: "auto".into(),
                node_id: None,
            },
        ) {
            tracing::warn!("删除节点后降级自动选路失败: {error}");
        }
    }

    // 正在使用的节点被删除：立即换线；唯一线路被删时 start 失败 → 停止代理
    match failover_away_from_nodes(state, &[id]).await {
        FailoverAway::NotActive => Ok("线路已删除".into()),
        FailoverAway::Switched(name) => Ok(format!("线路已删除，已换到 {name}")),
        FailoverAway::Stopped(detail) => Ok(format!(
            "线路已删除；没有其他可用线路，代理已停止：{detail}"
        )),
    }
}

/// 设置选路偏好（auto / manual + 节点）。连接中立即按新偏好重启；
/// 失败回滚选路偏好（运行实例由启动事务负责恢复）。
pub(crate) async fn set_node_selection_inner(
    state: &AppState,
    selection: crate::selection::Selection,
) -> CommandResult<()> {
    let _lifecycle = state.lifecycle.lock().await;
    let previous = crate::selection::load(&state.db)?;
    let plan = state.active_plan.lock().await.clone();
    if selection.mode == "manual" {
        let exists = state
            .db
            .with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM nodes WHERE id=?1 AND alive=1)",
                    [selection.node_id.unwrap()],
                    |row| row.get::<_, bool>(0),
                )?)
            })
            .map_err(|e| CommandError::internal("校验节点失败", e))?;
        if !exists {
            return Err(CommandError::new(
                "NODE_NOT_FOUND",
                "所选节点已删除或不再有效，请刷新节点列表",
            ));
        }
    }
    if selection.mode == previous.mode && selection.node_id == previous.node_id {
        return Ok(());
    }
    crate::selection::save(&state.db, &selection)?;
    if let Some(plan) = plan {
        if let Err(error) = start_single_locked(
            state,
            "mihomo",
            plan.tun,
            plan.routing_mode,
            NodePick {
                preferred: if selection.mode == "auto" {
                    plan.node_id
                } else {
                    None
                },
                ..NodePick::default()
            },
        )
        .await
        {
            // 运行实例由启动事务负责恢复，此处只回滚选路偏好。
            let error = match crate::selection::save(&state.db, &previous) {
                Ok(()) => error,
                Err(rollback) => format!("{error}；恢复原节点选择偏好失败: {rollback}"),
            };
            return Err(CommandError::new("PROXY_START_FAILED", error));
        }
        // 用户主动改选路也是换线：记录原因，避免和自动故障切换混在一条时间线里。
        let to = state
            .active_plan
            .lock()
            .await
            .as_ref()
            .and_then(|plan| plan.node_name.clone());
        if let Some(to) = to {
            // 同一节点只重启配置（例如切模式但节点未变）不算换线。
            if plan.node_name.as_deref() != Some(to.as_str()) {
                let reason = if selection.mode == "manual" {
                    "manual-selection"
                } else {
                    "auto-selection"
                };
                state.proxy_state.record_switch(SwitchEvent::new(
                    reason,
                    plan.node_name.clone(),
                    to,
                ));
            }
        }
    }
    Ok(())
}

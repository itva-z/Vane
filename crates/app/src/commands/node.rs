//! 节点命令（设计文档 §6.2）——薄壳，编排见 [`crate::service::node`]。

use crate::error::{CommandError, CommandResult};
use crate::service as svc;
use crate::state::AppState;
use tauri::State;

pub use svc::node::{ImportReportDto, NodeDto};

#[tauri::command]
pub async fn import_links(
    state: State<'_, AppState>,
    text: String,
) -> CommandResult<ImportReportDto> {
    svc::node::import_links_inner(&state, &text)
}

/// 从本地文件导入（Clash/mihomo YAML 或分享链接列表）。
#[tauri::command]
pub async fn import_node_file(
    state: State<'_, AppState>,
    path: String,
) -> CommandResult<ImportReportDto> {
    svc::node::import_file_inner(&state, &path)
}

#[tauri::command]
pub async fn list_nodes(
    state: State<'_, AppState>,
    only_alive: bool,
) -> CommandResult<Vec<NodeDto>> {
    svc::node::list_nodes_inner(&state, only_alive)
        .map_err(|e| CommandError::new("NODE_LIST_FAILED", e))
}

/// 删除节点（含 Keyring 秘密）；正在使用的线路被删时立即换线。
#[tauri::command]
pub async fn delete_node(state: State<'_, AppState>, id: i64) -> CommandResult<String> {
    svc::node::delete_node_inner(&state, id).await
}

#[tauri::command]
pub async fn get_node_selection(
    state: State<'_, AppState>,
) -> CommandResult<crate::selection::Selection> {
    crate::selection::load(&state.db).map_err(|e| CommandError::new("SELECTION_FAILED", e))
}

/// 设置选路偏好；连接中立即按新偏好重启并尽量留在当前节点。
#[tauri::command]
pub async fn set_node_selection(
    state: State<'_, AppState>,
    mode: String,
    node_id: Option<i64>,
) -> CommandResult<()> {
    let selection = crate::selection::Selection {
        node_id: if mode == "auto" { None } else { node_id },
        mode,
    };
    selection
        .validate()
        .map_err(|e| crate::error::CommandError::new("INVALID_INPUT", e))?;
    svc::node::set_node_selection_inner(&state, selection).await
}

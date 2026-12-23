//! 内核启停命令（设计文档 §4.3）——薄壳，编排见 [`crate::service::proxy`]。

use crate::error::{CommandError, CommandResult};
use crate::service as svc;
use crate::state::AppState;
use tauri::State;

#[tauri::command]
pub async fn start_proxy(
    state: State<'_, AppState>,
    kernel_id: Option<String>,
    tun: Option<bool>,
    routing_mode: Option<String>,
) -> CommandResult<String> {
    let routing = match routing_mode.as_deref() {
        Some(value) => {
            let mode =
                crate::routing::parse(value).map_err(|e| CommandError::new("INVALID_INPUT", e))?;
            crate::routing::save(&state.db, mode)?;
            mode
        }
        None => crate::routing::load(&state.db)?,
    };
    svc::start_proxy_with_mode(
        &state,
        kernel_id.as_deref().unwrap_or("mihomo"),
        tun.unwrap_or(false),
        routing,
    )
    .await
}

/// 运行中会立刻按新路由重启，并尽量留在当前节点。
#[tauri::command]
pub async fn set_routing_mode(state: State<'_, AppState>, mode: String) -> CommandResult<String> {
    svc::proxy::set_routing_mode_inner(&state, &mode)
        .await
        .map_err(|e| CommandError::new("ROUTING_SET_FAILED", e))
}

#[tauri::command]
pub async fn get_routing_mode(state: State<'_, AppState>) -> CommandResult<String> {
    crate::routing::load(&state.db)
        .map(|mode| mode.as_str().to_string())
        .map_err(|e| CommandError::new("PROXY_STATE_FAILED", e))
}

#[tauri::command]
pub async fn stop_proxy(state: State<'_, AppState>) -> CommandResult<()> {
    svc::stop_proxy_inner(&state).await
}

#[tauri::command]
pub async fn proxy_status(state: State<'_, AppState>) -> CommandResult<svc::ProxyStatusDto> {
    svc::proxy_status_inner(&state)
        .await
        .map_err(|e| CommandError::new("PROXY_STATE_FAILED", e))
}

/// 2 秒轮询聚合快照：一次 IPC 带回原来 4 个命令的数据（可见 IPC ≤ 40/min 的
/// 验收口径，P-02 状态轮询合并）。旧命令保留：bootstrap 与旧前端契约不受影响。
#[tauri::command]
pub async fn runtime_snapshot(
    state: State<'_, AppState>,
) -> CommandResult<svc::status::RuntimeSnapshotDto> {
    svc::status::runtime_snapshot_inner(&state)
        .await
        .map_err(|e| CommandError::new("PROXY_STATE_FAILED", e))
}

#[tauri::command]
pub async fn get_candidate_pool(
    state: State<'_, AppState>,
) -> CommandResult<svc::CandidatePoolDto> {
    svc::status::candidate_pool_inner(&state)
        .await
        .map_err(|e| CommandError::new("PROXY_STATE_FAILED", e))
}

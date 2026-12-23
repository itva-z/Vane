//! Windows 系统代理与本地端口命令（设计文档 §7）——薄壳，编排见 [`crate::service::sysproxy`]。

use crate::error::{CommandError, CommandResult};
use crate::service as svc;
use crate::state::AppState;
use tauri::State;

pub use svc::sysproxy::SystemProxyDto;

#[tauri::command]
pub async fn set_system_proxy(
    state: State<'_, AppState>,
    enable: bool,
    port: u16,
) -> CommandResult<()> {
    svc::sysproxy::set_system_proxy_inner(&state, enable, port).await
}

#[tauri::command]
pub async fn get_system_proxy(state: State<'_, AppState>) -> CommandResult<SystemProxyDto> {
    // 注册表读是同步的，而界面每 2 秒轮询一次：走缓存。
    let sp = svc::read_system_proxy_cached(&state)
        .map_err(|e| CommandError::new("SYSPROXY_READ_FAILED", e))?;
    Ok(SystemProxyDto {
        enable: sp.enable,
        host: sp.host,
        port: sp.port,
        bypass: sp.bypass,
    })
}

#[tauri::command]
pub async fn get_proxy_port(state: State<'_, AppState>) -> CommandResult<u16> {
    crate::ports::load(&state.db).map_err(|e| CommandError::new("PROXY_STATE_FAILED", e))
}

#[tauri::command]
pub async fn set_proxy_port(state: State<'_, AppState>, port: u32) -> CommandResult<()> {
    svc::sysproxy::set_proxy_port_inner(&state, port)
        .await
        .map_err(|e| CommandError::new("PORT_SET_FAILED", e))
}

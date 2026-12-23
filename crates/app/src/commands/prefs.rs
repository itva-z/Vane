//! 应用偏好命令（设置页）——薄壳，编排见 [`crate::service::prefs`]。

use crate::error::{CommandError, CommandResult};
use crate::service as svc;
use crate::state::AppState;
use tauri::State;

pub use svc::prefs::AppPreferences;

#[tauri::command]
pub async fn get_app_preferences(state: State<'_, AppState>) -> CommandResult<AppPreferences> {
    svc::prefs::get_app_preferences_inner(&state)
        .await
        .map_err(|e| CommandError::new("PREF_LOAD_FAILED", e))
}

/// 写入应用偏好。只接受已知键，避免 settings 表变成任意字符串垃圾桶。
#[tauri::command]
pub fn set_app_preference(
    state: State<'_, AppState>,
    key: String,
    value: String,
) -> CommandResult<()> {
    svc::prefs::set_app_preference_inner(&state, &key, &value)
        .map_err(|e| CommandError::new("PREF_SAVE_FAILED", e))
}

/// 开关 TUN 虚拟网卡；连接中按新偏好断开重连。
#[tauri::command]
pub async fn set_tun_enabled(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    enabled: bool,
) -> CommandResult<String> {
    svc::prefs::set_tun_enabled_inner(&app, &state, enabled).await
}

/// 开关 TUN 严格路由（SM-4）；连接中热加载配置。
#[tauri::command]
pub async fn set_tun_strict_route(
    state: State<'_, AppState>,
    enabled: bool,
) -> CommandResult<String> {
    svc::prefs::set_tun_strict_route_inner(&state, enabled).await
}

/// DoH 优选当前主备状态（SM-4，只读展示）。未探测过时各组为 None。
#[tauri::command]
pub async fn get_doh_status(
    state: State<'_, AppState>,
) -> CommandResult<vane_core_manager::DohStatus> {
    svc::prefs::doh_status(&state)
        .await
        .map_err(|e| CommandError::new("DOH_STATUS_FAILED", e))
}

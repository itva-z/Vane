//! 订阅命令（设计文档 §6.1）——薄壳，编排见 [`crate::service::subscription`]。

use crate::error::{CommandError, CommandResult};
use crate::service as svc;
use crate::state::AppState;
use tauri::State;

pub use svc::subscription::{RefreshReportDto, SubsBatchReportDto, SubscriptionDto};

#[tauri::command]
pub async fn list_subscriptions(state: State<'_, AppState>) -> CommandResult<Vec<SubscriptionDto>> {
    svc::subscription::list_subscriptions_inner(&state)
        .map_err(|e| CommandError::new("DB_READ_FAILED", e))
}

#[tauri::command]
pub async fn add_subscription(
    state: State<'_, AppState>,
    name: String,
    url: String,
    user_agent: Option<String>,
    update_interval_min: i64,
    via_proxy: Option<bool>,
) -> CommandResult<i64> {
    svc::subscription::add_subscription_inner(
        &state,
        &name,
        &url,
        user_agent.as_deref(),
        update_interval_min,
        via_proxy.unwrap_or(false),
    )
}

#[tauri::command]
pub async fn update_subscription(
    state: State<'_, AppState>,
    id: i64,
    name: String,
    url: String,
    user_agent: Option<String>,
    update_interval_min: i64,
    via_proxy: Option<bool>,
) -> CommandResult<i64> {
    svc::subscription::update_subscription_inner(
        &state,
        id,
        &name,
        &url,
        user_agent.as_deref(),
        update_interval_min,
        via_proxy.unwrap_or(false),
    )
}

#[tauri::command]
pub async fn delete_subscription(state: State<'_, AppState>, id: i64) -> CommandResult<()> {
    svc::subscription::delete_subscription_inner(&state, id)
        .await
        .map_err(|e| CommandError::new("SUB_WRITE_FAILED", e))
}

/// 启用/禁用订阅；当前线路属于该订阅时立刻换线。
#[tauri::command]
pub async fn set_subscription_enabled(
    state: State<'_, AppState>,
    id: i64,
    enabled: bool,
) -> CommandResult<String> {
    svc::subscription::set_subscription_enabled_inner(&state, id, enabled)
        .await
        .map_err(|e| CommandError::new("SUB_WRITE_FAILED", e))
}

#[tauri::command]
pub async fn set_subscription_via_proxy(
    state: State<'_, AppState>,
    id: i64,
    via_proxy: bool,
) -> CommandResult<()> {
    vane_storage::subscriptions::SubscriptionRepository::new(&state.db)
        .set_via_proxy(id, via_proxy)
        .map_err(|e| CommandError::new("SUB_WRITE_FAILED", e.to_string()))
}

/// 切换订阅的配置使用方式（应用重写 / 订阅原样）；连接中热加载。
#[tauri::command]
pub async fn set_subscription_clash_mode(
    state: State<'_, AppState>,
    id: i64,
    mode: String,
) -> CommandResult<String> {
    svc::subscription::set_clash_mode_inner(&state, id, &mode).await
}

#[tauri::command]
pub async fn refresh_subscription(
    state: State<'_, AppState>,
    id: i64,
) -> CommandResult<RefreshReportDto> {
    svc::subscription::refresh_subscription_inner(&state, id).await
}

/// 批量添加订阅：粘贴多条/base64 形态的订阅地址，逐条入库并拉取线路。
#[tauri::command]
pub async fn add_subscriptions_from_text(
    state: State<'_, AppState>,
    text: String,
    update_interval_min: i64,
    via_proxy: Option<bool>,
) -> CommandResult<SubsBatchReportDto> {
    svc::subscription::add_subscriptions_from_text_inner(
        &state,
        &text,
        update_interval_min,
        via_proxy.unwrap_or(false),
    )
    .await
}

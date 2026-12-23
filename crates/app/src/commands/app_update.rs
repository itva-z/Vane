//! 应用自更新命令——薄壳，编排见 [`crate::service::app_update`]。

use crate::error::CommandResult;
use crate::service as svc;
use crate::state::AppState;
use tauri::State;

pub use svc::app_update::AppUpdateDto;

/// 检查 GitHub Releases 是否有比当前版本更新的发布。
#[tauri::command]
pub async fn check_app_update(state: State<'_, AppState>) -> Result<AppUpdateDto, String> {
    Ok(svc::app_update::check_inner(&state).await)
}

/// 下载并安装应用更新：校验通过后由外部脚本在进程退出后替换并重启。
#[tauri::command]
pub async fn install_app_update(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> CommandResult<String> {
    svc::app_update::install_inner(&state, &app).await
}

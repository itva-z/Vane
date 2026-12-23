//! 内核命令（设计文档 §4.1/§4.5）——薄壳，编排见 [`crate::service::kernel`]。

use crate::error::CommandResult;
use crate::service as svc;
use crate::state::AppState;
use tauri::State;

pub use svc::kernel::KernelUpdateInfo;

#[tauri::command]
pub async fn list_kernels(
    state: State<'_, AppState>,
) -> Result<Vec<svc::kernel::KernelDto>, String> {
    svc::kernel::kernels_inner(&state)
}

/// 检查内核更新（只查不下载）。
#[tauri::command]
pub async fn check_kernel_updates(
    state: State<'_, AppState>,
) -> Result<Vec<KernelUpdateInfo>, String> {
    svc::kernel::check_kernel_updates_inner(&state).await
}

/// 下载并安装内核更新。运行中的 exe 在 Windows 上无法替换，必须先停止代理。
#[tauri::command]
pub async fn install_kernel_update(
    state: State<'_, AppState>,
    id: String,
) -> CommandResult<String> {
    svc::kernel::install_kernel_update_inner(&state, &id).await
}

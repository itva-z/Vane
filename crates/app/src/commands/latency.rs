//! 节点测速命令（设计文档 §7）——薄壳，编排见 [`crate::service::latency`]。

use crate::error::{CommandError, CommandResult};
use crate::service as svc;
use crate::state::AppState;
use tauri::State;

pub use svc::latency::LatencyDto;

#[tauri::command]
pub async fn test_latencies(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> CommandResult<Vec<LatencyDto>> {
    svc::latency::run_latency_test(&app, &state)
        .await
        .map_err(|e| CommandError::new("LATENCY_TEST_FAILED", e))
}

/// 取消正在进行的测速:只置位标志,任务在下一个结果返回时收尾。
#[tauri::command]
pub async fn cancel_latency_test(state: State<'_, AppState>) -> CommandResult<()> {
    state
        .latency_cancel
        .store(true, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

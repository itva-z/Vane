//! 分流规则命令（设计文档 §4.4）——薄壳，编排与热生效回滚见 [`crate::service::rules`]。

use crate::error::{CommandError, CommandResult};
use crate::service as svc;
use crate::state::AppState;
use tauri::State;

pub use svc::rules::RuleDto;

#[tauri::command]
pub async fn list_rules(state: State<'_, AppState>) -> CommandResult<Vec<RuleDto>> {
    vane_storage::rules::RuleRepository::new(&state.db)
        .list()
        .map_err(|e| CommandError::new("DB_READ_FAILED", e.to_string()))
        .map(|v| {
            v.into_iter()
                .map(|r| RuleDto {
                    id: r.id,
                    kind: r.kind,
                    value: r.value,
                    target: r.target,
                    enabled: r.enabled,
                })
                .collect()
        })
}

#[tauri::command]
pub async fn add_rule(
    state: State<'_, AppState>,
    kind: String,
    value: String,
    target: String,
) -> CommandResult<i64> {
    svc::rules::add_rule_inner(&state, &kind, &value, &target)
        .await
        .map_err(|e| CommandError::new("RULE_WRITE_FAILED", e))
}

#[tauri::command]
pub async fn delete_rule(state: State<'_, AppState>, id: i64) -> CommandResult<()> {
    svc::rules::delete_rule_inner(&state, id)
        .await
        .map_err(|e| CommandError::new("RULE_WRITE_FAILED", e))
}

#[tauri::command]
pub async fn set_rule_enabled(
    state: State<'_, AppState>,
    id: i64,
    enabled: bool,
) -> CommandResult<()> {
    svc::rules::set_rule_enabled_inner(&state, id, enabled)
        .await
        .map_err(|e| CommandError::new("RULE_WRITE_FAILED", e))
}

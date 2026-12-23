//! 路由模式设置（settings 表，键 `routing.mode`）。
//!
//! 界面只暴露智能/全局/直连三档，等价配置由内核翻译器落地。

use vane_config_ir::RoutingMode;
use vane_storage::{settings::SettingsRepository, Database};

const KEY: &str = "routing.mode";

pub fn load(db: &Database) -> Result<RoutingMode, String> {
    let stored = SettingsRepository::new(db)
        .get(KEY)
        .map_err(|e| e.to_string())?;
    Ok(stored
        .as_deref()
        .and_then(RoutingMode::parse)
        .unwrap_or_default())
}

pub fn save(db: &Database, mode: RoutingMode) -> Result<(), String> {
    SettingsRepository::new(db)
        .set(KEY, mode.as_str())
        .map_err(|e| e.to_string())
}

/// 解析界面上送的模式字符串。
pub fn parse(value: &str) -> Result<RoutingMode, String> {
    RoutingMode::parse(value).ok_or_else(|| format!("未知的路由模式: {value}"))
}

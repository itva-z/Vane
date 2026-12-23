//! 运行时日志级别控制（实施方案 §4.6：`reload::Layer`，1 秒内生效）。
//!
//! 订阅者只在启动时构建一次，因此把 `reload::Handle` 存成全局：
//! 命令层不需要认识 `tracing_subscriber` 的类型，也不必把它塞进 `AppState`。

use std::sync::OnceLock;
use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::reload;
use tracing_subscriber::Registry;

static HANDLE: OnceLock<reload::Handle<EnvFilter, Registry>> = OnceLock::new();

pub fn install(handle: reload::Handle<EnvFilter, Registry>) {
    // 重复安装只可能发生在测试里，直接忽略后一次。
    let _ = HANDLE.set(handle);
}

/// 切换全局过滤条件。
///
/// 接受标准 `EnvFilter` 语法：`debug`、`info,vane_app=debug`、`super=trace`。
pub fn set(filter: &str) -> Result<(), String> {
    let trimmed = filter.trim();
    if trimmed.is_empty() {
        return Err("日志级别不能为空".into());
    }
    let next = EnvFilter::try_new(trimmed).map_err(|e| format!("日志过滤条件无效：{e}"))?;
    let handle = HANDLE.get().ok_or("日志系统未初始化")?;
    handle
        .reload(next)
        .map_err(|e| format!("切换日志级别失败：{e}"))?;
    tracing::info!(target: "log", "日志级别已切换为 {trimmed}");
    Ok(())
}

//! 首屏聚合、自检与数据维护命令（设计文档 §A2）——薄壳，编排见 [`crate::service::bootstrap`]。

use crate::error::{CommandError, CommandResult};
use crate::runtime_config_summary::summarize_runtime_config;
use crate::service as svc;
use crate::state::AppState;
use serde::Serialize;
use std::time::UNIX_EPOCH;
use tauri::State;

pub use crate::runtime_config_summary::RuntimeConfigSummary;

#[tauri::command]
pub async fn bootstrap(state: State<'_, AppState>) -> CommandResult<svc::BootstrapDto> {
    svc::bootstrap::bootstrap_snapshot(&state)
        .await
        .map_err(|e| CommandError::new("PROXY_STATE_FAILED", e))
}

/// 开机自启状态（默认关闭）。
#[tauri::command]
pub async fn get_autostart() -> crate::autostart::AutostartStatus {
    // 注册表读取是同步阻塞的：放到阻塞线程池，避免卡住 WebView2 的 UI 线程。
    tokio::task::spawn_blocking(crate::autostart::status)
        .await
        .unwrap_or_else(|_| crate::autostart::status())
}

/// 开启/关闭开机自启（写 HKCU Run 项，开机启动只驻留托盘）。
#[tauri::command]
pub async fn set_autostart(enabled: bool) -> CommandResult<String> {
    tokio::task::spawn_blocking(move || crate::autostart::set_enabled(enabled))
        .await
        .map_err(|e| CommandError::new("AUTOSTART_FAILED", format!("设置开机自启失败: {e}")))?
        .map_err(|e| CommandError::new("AUTOSTART_FAILED", e))
}

/// 重新跑一次自检（修复后刷新用）。
#[tauri::command]
pub async fn checkup(state: State<'_, AppState>) -> Result<Vec<crate::doctor::CheckItem>, String> {
    Ok(crate::doctor::run(&state).await)
}

/// 诊断页「当前生效配置」视图：原文 + 结构化摘要。
#[derive(Serialize)]
pub struct RuntimeConfigView {
    /// 内核实际加载的配置（凭据已脱敏）。
    pub yaml: String,
    /// 落盘时间（Unix 秒）：用来判断这份配置是不是本次连接刚生成的。
    pub generated_at: u64,
    /// 配置文件绝对路径，方便用户自己定位。
    pub path: String,
    pub summary: RuntimeConfigSummary,
}

/// 读取当前生效的内核配置（已脱敏的 YAML）及其摘要。
///
/// 回答「我到底在被怎么路由、用了什么 DNS」这个最基本的问题：
/// 配置由 `service::enhance::write_runtime_config` 在每次连接/热加载后落盘，
/// 密码/UUID/私钥已替换为占位符，可以直接展示给用户。
///
/// 未连接时文件不存在（停止代理会删除），返回 `None` 而不是报错——
/// 「没连接所以没有生效配置」是正常状态，不是故障。
#[tauri::command]
pub async fn get_runtime_config(
    state: State<'_, AppState>,
) -> Result<Option<RuntimeConfigView>, String> {
    let path = state.data_dir.join("configs").join("runtime-config.yaml");
    let yaml = match tokio::fs::read_to_string(&path).await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("读取生效配置失败: {error}")),
    };
    let generated_at = tokio::fs::metadata(&path)
        .await
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    Ok(Some(RuntimeConfigView {
        summary: summarize_runtime_config(&yaml),
        generated_at,
        path: path.display().to_string(),
        yaml,
    }))
}

/// 逐项修复；返回每项的修复结果说明。
#[tauri::command]
pub async fn repair_issues(
    state: State<'_, AppState>,
    ids: Vec<String>,
) -> Result<Vec<String>, String> {
    let mut results = Vec::new();
    for id in ids {
        let message = match crate::doctor::repair(&state, &id).await {
            Ok(msg) => msg,
            Err(error) => error,
        };
        results.push(message);
    }
    Ok(results)
}

#[tauri::command]
pub async fn get_diagnostic_logs(
    state: State<'_, AppState>,
    min_level: Option<String>,
    target: Option<String>,
) -> Result<Vec<crate::diagnostics::LogEntry>, String> {
    let diagnostics = state.diagnostics.clone();
    let min_level = min_level.unwrap_or_else(|| "INFO".to_string());
    // 最多 2000 条的克隆与过滤在阻塞线程池做，别占着 UI 线程。
    tokio::task::spawn_blocking(move || diagnostics.entries(&min_level, target.as_deref()))
        .await
        .map_err(|e| format!("读取日志失败: {e}"))?
}

/// 日志里出现过的模块名，供界面做过滤下拉。
#[tauri::command]
pub fn list_log_targets(state: State<'_, AppState>) -> Vec<String> {
    state.diagnostics.targets()
}

/// 日志按错误码聚合（WARN 及以上）。次数多的在前，供诊断页一眼看出哪一类在反复失败。
#[tauri::command]
pub fn error_code_summary(state: State<'_, AppState>) -> Vec<crate::diagnostics::ErrorCodeCount> {
    state.diagnostics.error_code_counts()
}

/// 运行时切换日志级别（`reload::Layer`，1 秒内生效）。
#[tauri::command]
pub fn set_log_level(level: String) -> CommandResult<()> {
    crate::logctl::set(&level).map_err(|e| CommandError::new("LOG_LEVEL_FAILED", e))
}

/// 打开日志目录（文件日志，含界面上被过滤掉的模块）。
#[tauri::command]
pub async fn open_log_dir(state: State<'_, AppState>) -> CommandResult<()> {
    let dir = state.data_dir.join("logs");
    // 显式标注闭包返回类型：Windows 分支只有 `Ok(())`，错误类型全靠内层
    // `map_err(...)` 推导；而外层 `CommandError::new` 接受 `impl Into<String>`，
    // 推导会在这里断链（E0282）。`#[cfg(not(windows))]` 分支会掩盖这个问题的原因，
    // 所以只能靠显式标注——它也确实是这条链上唯一能钉死类型的地方。
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        #[cfg(windows)]
        {
            if !dir.is_dir() {
                std::fs::create_dir_all(&dir).map_err(|e| format!("创建日志目录失败: {e}"))?;
            }
            std::process::Command::new("explorer.exe")
                .arg(&dir)
                .spawn()
                .map_err(|e| format!("打开日志目录失败: {e}"))?;
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = dir;
            Err("当前平台暂不支持打开日志目录".to_string())
        }
    })
    .await
    .map_err(|e| CommandError::new("OPEN_DIR_FAILED", format!("打开日志目录失败: {e}")))?
    .map_err(|e| CommandError::new("OPEN_DIR_FAILED", e))
}

#[tauri::command]
pub async fn open_data_dir(state: State<'_, AppState>) -> CommandResult<()> {
    let dir = state.data_dir.clone();
    // 同上：显式标注返回类型，避免 Windows 分支的错误类型推导失败（E0282）。
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        #[cfg(windows)]
        {
            std::process::Command::new("explorer.exe")
                .arg(&dir)
                .spawn()
                .map_err(|e| format!("打开数据目录失败: {e}"))?;
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = dir;
            Err("当前平台暂不支持打开数据目录".to_string())
        }
    })
    .await
    .map_err(|e| CommandError::new("OPEN_DIR_FAILED", format!("打开数据目录失败: {e}")))?
    .map_err(|e| CommandError::new("OPEN_DIR_FAILED", e))
}

/// 导出会话诊断文本（已脱敏）。
#[tauri::command]
pub async fn export_diagnostics(
    state: State<'_, AppState>,
    min_level: Option<String>,
) -> CommandResult<String> {
    svc::bootstrap::export_diagnostics_inner(&state, min_level.as_deref())
        .await
        .map_err(|e| CommandError::new("DIAGNOSTICS_EXPORT_FAILED", e))
}

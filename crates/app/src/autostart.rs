//! 开机自启（HKCU 下的 Run 项）。
//!
//! 默认关闭，只在用户主动开启后写入；写入时带 `--hidden`，开机启动只驻留托盘不弹窗。

use std::path::{Path, PathBuf};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "Vane";
/// 旧版本写入的 Run 项名；开启或关闭自启时一并删除，避免留下指向旧路径的启动项。
const LEGACY_VALUE_NAME: &str = "myProxy";
/// 开机启动时使用的参数：不显示主窗口，只驻留托盘。
pub const HIDDEN_FLAG: &str = "--hidden";

#[derive(Debug, Clone, serde::Serialize)]
pub struct AutostartStatus {
    /// 是否已写入 Run 项（且指向当前程序）
    pub enabled: bool,
    /// 当前 Run 项里记录的命令（便于诊断路径是否过期）
    pub command: Option<String>,
}

/// 当前可执行文件路径。
fn current_exe() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| format!("无法定位程序路径: {e}"))
}

/// 写入注册表的值：带引号的完整路径 + `--hidden`。
pub fn command_for(exe: &Path) -> String {
    format!("\"{}\" {HIDDEN_FLAG}", exe.display())
}

#[cfg(windows)]
fn read_value() -> Result<Option<String>, String> {
    use winreg::{enums::*, RegKey};
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(RUN_KEY)
        .map_err(|e| e.to_string())?;
    match key.get_value::<String, _>(VALUE_NAME) {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(not(windows))]
fn read_value() -> Result<Option<String>, String> {
    Ok(None)
}

/// 取命令行的可执行文件部分（兼容引号包裹与带参数）。
fn command_exe(value: &str) -> &str {
    let v = value.trim();
    if let Some(rest) = v.strip_prefix('"') {
        rest.split('"').next().unwrap_or(rest)
    } else {
        v.split_whitespace().next().unwrap_or(v)
    }
}

pub fn status() -> AutostartStatus {
    let command = read_value().unwrap_or(None);
    let enabled = match (&command, current_exe()) {
        (Some(value), Ok(exe)) => {
            // 命令首 token 严格相等才算已启用；前缀匹配会把 Vane.exe.bak 之类误判为已启用
            let head = command_exe(value);
            head.eq_ignore_ascii_case(&exe.display().to_string())
        }
        _ => false,
    };
    AutostartStatus { enabled, command }
}

#[cfg(windows)]
pub fn set_enabled(enabled: bool) -> Result<String, String> {
    use winreg::{enums::*, RegKey};
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = hkcu
        .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE | KEY_QUERY_VALUE)
        .map_err(|e| format!("打开注册表失败: {e}"))?;
    if enabled {
        let exe = current_exe()?;
        let command = command_for(&exe);
        key.set_value(VALUE_NAME, &command)
            .map_err(|e| format!("写入开机自启失败: {e}"))?;
        let _ = key.delete_value(LEGACY_VALUE_NAME);
        Ok(format!("已开启开机自启：{}", exe.display()))
    } else {
        match key.delete_value(VALUE_NAME) {
            Ok(()) => {
                let _ = key.delete_value(LEGACY_VALUE_NAME);
                Ok("已关闭开机自启".into())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let _ = key.delete_value(LEGACY_VALUE_NAME);
                Ok("开机自启原本就是关闭的".into())
            }
            Err(e) => Err(format!("删除开机自启失败: {e}")),
        }
    }
}

#[cfg(not(windows))]
pub fn set_enabled(_enabled: bool) -> Result<String, String> {
    Err("仅 Windows 支持开机自启".into())
}

/// 本次启动是否由开机自启触发（带 `--hidden`）。
pub fn launched_hidden() -> bool {
    std::env::args().any(|arg| arg == HIDDEN_FLAG)
}

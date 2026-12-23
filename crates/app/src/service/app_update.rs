//! 应用自更新：检查 GitHub Releases、下载校验、生成替换脚本并重启。
//!
//! 安装包的解析与校验在 [`vane_core_manager::app_update`]；本模块只处理本机路径、
//! 可写性检查与进程替换。

use crate::error::{CommandError, CommandResult};
use crate::state::AppState;
use crate::update_script::{self, Plan};
use serde::Serialize;
use std::path::{Path, PathBuf};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const EXE_NAME: &str = "Vane.exe";

#[derive(Serialize)]
pub struct AppUpdateDto {
    pub current: String,
    pub latest: Option<String>,
    pub available: bool,
    pub page: Option<String>,
    pub error: Option<String>,
}

pub async fn check_inner(state: &AppState) -> AppUpdateDto {
    let client = match http_client(state).await {
        Ok(client) => client,
        Err(error) => {
            return AppUpdateDto {
                current: CURRENT_VERSION.to_string(),
                latest: None,
                available: false,
                page: None,
                error: Some(error.message),
            };
        }
    };
    match vane_core_manager::app_update::latest(&client, CURRENT_VERSION).await {
        Ok(Some(release)) => AppUpdateDto {
            current: CURRENT_VERSION.to_string(),
            latest: Some(release.version),
            available: true,
            page: release.page,
            error: None,
        },
        Ok(None) => AppUpdateDto {
            current: CURRENT_VERSION.to_string(),
            latest: None,
            available: false,
            page: None,
            error: None,
        },
        Err(error) => AppUpdateDto {
            current: CURRENT_VERSION.to_string(),
            latest: None,
            available: false,
            page: None,
            error: Some(format!("{error:#}")),
        },
    }
}

pub async fn install_inner(state: &AppState, app: &tauri::AppHandle) -> CommandResult<String> {
    let client = http_client(state).await?;
    let release = vane_core_manager::app_update::latest(&client, CURRENT_VERSION)
        .await
        .map_err(|error| CommandError::from_anyhow("APP_UPDATE_FAILED", &error))?
        .ok_or_else(|| CommandError::new("APP_UPDATE_FAILED", "当前已是最新版本"))?;
    let install_dir = install_dir()?;
    ensure_writable(&install_dir)?;
    let staging_root = staging_root();
    let staged = vane_core_manager::app_update::stage(&client, &release, &staging_root)
        .await
        .map_err(|error| CommandError::from_anyhow("APP_UPDATE_FAILED", &error))?;

    let log_path = staging_root.join("update.log");
    let script = update_script::render(&Plan {
        pid: std::process::id(),
        install_dir: &install_dir,
        staging_dir: &staged,
        exe_name: EXE_NAME,
        log_path: &log_path,
    });
    let script_path = staging_root.join("apply-update.ps1");
    write_script(&script_path, &script)
        .map_err(|error| CommandError::from_anyhow("APP_UPDATE_FAILED", &error))?;
    spawn_script(&script_path).map_err(|error| {
        CommandError::from_anyhow("APP_UPDATE_FAILED", &anyhow::Error::new(error))
    })?;

    let handle = app.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        handle.exit(0);
    });
    Ok(format!(
        "正在安装 v{}，应用将在替换完成后自动重启",
        release.version
    ))
}

/// 更新请求在代理运行时走本地 mixed 端口：本机网络下直连 GitHub 对象存储不稳定。
async fn http_client(state: &AppState) -> CommandResult<reqwest::Client> {
    let port = match super::proxy_status_inner(state).await {
        Ok(status) if status.active => Some(status.port),
        _ => None,
    };
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(60))
        .user_agent("Vane-updater");
    if let Some(port) = port {
        let proxy = reqwest::Proxy::all(format!("http://127.0.0.1:{port}")).map_err(|error| {
            CommandError::from_anyhow("APP_UPDATE_FAILED", &anyhow::Error::new(error))
        })?;
        builder = builder.proxy(proxy);
    }
    builder
        .build()
        .map_err(|error| CommandError::from_anyhow("APP_UPDATE_FAILED", &anyhow::Error::new(error)))
}

fn install_dir() -> CommandResult<PathBuf> {
    let exe = std::env::current_exe().map_err(|error| {
        CommandError::from_anyhow("APP_UPDATE_FAILED", &anyhow::Error::new(error))
    })?;
    let name = exe
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    if !name.eq_ignore_ascii_case(EXE_NAME) {
        return Err(CommandError::new(
            "APP_UPDATE_UNSUPPORTED",
            format!("自更新只支持发布包中的 {EXE_NAME}，当前运行的是 {name}"),
        ));
    }
    exe.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| CommandError::new("APP_UPDATE_FAILED", "无法定位安装目录"))
}

fn ensure_writable(install_dir: &Path) -> CommandResult<()> {
    let probe = install_dir.join(".vane-update-probe");
    let result = std::fs::write(&probe, b"probe").and_then(|_| std::fs::remove_file(&probe));
    result.map_err(|error| {
        CommandError::new(
            "APP_UPDATE_NOT_WRITABLE",
            format!("安装目录不可写：{}（{error}）", install_dir.display()),
        )
    })
}

fn staging_root() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Vane")
        .join("update")
}

fn write_script(path: &Path, script: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // PowerShell 5.1 按 BOM 识别 UTF-8；缺少 BOM 时非 ASCII 路径会被按 ANSI 解码。
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(script.as_bytes());
    std::fs::write(path, bytes)?;
    Ok(())
}

fn spawn_script(path: &Path) -> std::io::Result<()> {
    let mut command = std::process::Command::new("powershell.exe");
    command.args([
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-WindowStyle",
        "Hidden",
        "-File",
    ]);
    command.arg(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command.spawn()?;
    Ok(())
}

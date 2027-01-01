//! 应用自更新：检查 GitHub Releases、下载校验、生成替换脚本并重启。
//!
//! 安装包的解析与校验在 [`vane_core_manager::app_update`]；本模块只处理本机路径、
//! 可写性检查、进度事件与进程替换。

use crate::error::{CommandError, CommandResult};
use crate::state::AppState;
use crate::update_script::{self, Plan};
use serde::Serialize;
use std::path::{Path, PathBuf};
use tauri::Emitter;
use vane_core_manager::app_update::UpdateProgress;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const EXE_NAME: &str = "Vane.exe";
const PROGRESS_EVENT: &str = "app-update-progress";

#[derive(Serialize)]
pub struct AppUpdateDto {
    pub current: String,
    pub latest: Option<String>,
    pub available: bool,
    pub page: Option<String>,
    pub error: Option<String>,
}

pub async fn check_inner(state: &AppState) -> AppUpdateDto {
    let routes = routes(state).await;
    match find_release(&routes).await {
        Ok(Some((release, _))) => AppUpdateDto {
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
    let routes = routes(state).await;
    let (release, start) = find_release(&routes)
        .await
        .map_err(|error| CommandError::from_anyhow("APP_UPDATE_FAILED", &error))?
        .ok_or_else(|| CommandError::new("APP_UPDATE_FAILED", "当前已是最新版本"))?;
    let install_dir = install_dir()?;
    ensure_writable(&install_dir)?;
    let staging_root = staging_root();

    emit_progress(
        app,
        UpdateProgress::new(
            vane_core_manager::app_update::UpdateStage::Downloading,
            0,
            None,
        ),
    );

    let mut staged = None;
    let mut last: Option<anyhow::Error> = None;
    for offset in 0..routes.len() {
        let route = &routes[(start + offset) % routes.len()];
        let handle = app.clone();
        match vane_core_manager::app_update::stage_with_progress(
            &route.client,
            &release,
            &staging_root,
            move |progress| emit_progress(&handle, progress),
        )
        .await
        {
            Ok(path) => {
                tracing::info!("更新包已就绪（经 {}）", route.label);
                staged = Some(path);
                break;
            }
            Err(error) => {
                tracing::warn!("更新包下载经 {} 失败: {error:#}", route.label);
                last = Some(error);
            }
        }
    }
    let staged = staged.ok_or_else(|| match last {
        Some(error) => CommandError::from_anyhow("APP_UPDATE_FAILED", &error),
        None => CommandError::new("APP_UPDATE_FAILED", "没有可用的下载路由"),
    })?;

    emit_progress(
        app,
        UpdateProgress::new(
            vane_core_manager::app_update::UpdateStage::Ready,
            1,
            Some(1),
        ),
    );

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

fn emit_progress(app: &tauri::AppHandle, progress: UpdateProgress) {
    let _ = app.emit(PROGRESS_EVENT, progress);
}

/// 更新请求的路由候选：应用自身代理 → 系统代理 → 直连。
struct Route {
    label: String,
    client: reqwest::Client,
}

async fn routes(state: &AppState) -> Vec<Route> {
    let own_port = match super::proxy_status_inner(state).await {
        Ok(status) if status.running => Some(status.port),
        _ => None,
    };
    let own_port = match own_port {
        Some(port) if vane_core_manager::app_update::proxy_reachable(port).await => Some(port),
        Some(port) => {
            tracing::warn!("本地代理端口 {port} 不可达，更新请求跳过该路由");
            None
        }
        None => None,
    };
    let system_proxy = super::read_system_proxy_cached(state)
        .ok()
        .filter(|proxy| proxy.enable && !proxy.host.is_empty() && proxy.port != 0)
        .map(|proxy| format!("{}:{}", proxy.host, proxy.port));
    let system_proxy = match system_proxy {
        Some(endpoint) => {
            if system_proxy_reachable(&endpoint).await {
                Some(endpoint)
            } else {
                tracing::warn!("系统代理 {endpoint} 不可达，更新请求跳过该路由");
                None
            }
        }
        None => None,
    };
    let mut routes = Vec::new();
    for url in vane_core_manager::app_update::route_plan(own_port, system_proxy) {
        match client_for(&url) {
            Ok(client) => routes.push(Route { label: url, client }),
            Err(error) => tracing::warn!("更新路由 {} 不可用: {}", url, error.message),
        }
    }
    routes
}

async fn system_proxy_reachable(endpoint: &str) -> bool {
    let trimmed = endpoint
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://");
    let Some((host, port)) = trimmed.rsplit_once(':') else {
        return false;
    };
    let Ok(port) = port.parse::<u16>() else {
        return false;
    };
    vane_core_manager::app_update::endpoint_reachable(host, port).await
}

async fn find_release(
    routes: &[Route],
) -> anyhow::Result<Option<(vane_core_manager::app_update::Release, usize)>> {
    let mut last = None;
    for (index, route) in routes.iter().enumerate() {
        match vane_core_manager::app_update::latest(&route.client, CURRENT_VERSION).await {
            Ok(release) => {
                tracing::info!("更新检查经 {}", route.label);
                return Ok(release.map(|release| (release, index)));
            }
            Err(error) => {
                tracing::warn!("更新检查经 {} 失败: {error:#}", route.label);
                last = Some(error);
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("没有可用的更新路由")))
}

fn client_for(route: &str) -> CommandResult<reqwest::Client> {
    // 只限制连接与单次读空闲：整包 `.timeout()` 会把慢速网络下的 ~40MB 下载误杀。
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(60))
        .user_agent("Vane-updater");
    if route != "direct" {
        let proxy = reqwest::Proxy::all(route).map_err(|error| {
            CommandError::from_anyhow("APP_UPDATE_FAILED", &anyhow::Error::new(error))
        })?;
        builder = builder.proxy(proxy);
    } else {
        builder = builder.no_proxy();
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

//! 启动自检与一键修复。
//!
//! README 里的每一条排障步骤（低完整性标签、WebView2 目录不可写、系统代理残留、
//! 内核缺失、端口被占）在这里变成一项可检测、可修复的检查，界面只在异常时展示。

use crate::state::AppState;
use serde::Serialize;
use std::path::Path;
use std::sync::atomic::Ordering;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Ok,
    Warn,
    Error,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckItem {
    pub id: &'static str,
    pub title: &'static str,
    pub status: CheckStatus,
    /// 一句话说明：正常时说明现状，异常时说明后果与处理方向。
    pub detail: String,
    /// 可自动修复时的按钮文案；None 表示需要手动处理。
    pub fix_label: Option<&'static str>,
}

pub async fn run(state: &AppState) -> Vec<CheckItem> {
    let mut items = vec![
        integrity_check(),
        writable_check(
            "data_dir",
            "设置保存不了",
            &state.data_dir,
            "点修复后即可继续使用",
        ),
        webview_check(state),
        system_proxy_check(state).await,
        sysproxy_takeover_check(state).await,
        kernels_check(),
        kernel_cache_check(state),
        port_check(state).await,
        secrets_check(state),
    ];
    items.retain(|item| item.status != CheckStatus::Ok);
    items
}

/// 凭据后端不可用时，线路列表还在，但一连接就失败（读不到密码/UUID）。
/// 必须单独提示，否则用户只会看到「连不上」。
///
/// Windows 的凭据后端是 DPAPI 加密文件（`<数据目录>/secrets.dat`），不是系统
/// 凭据管理器——文案必须跟着实现走，否则用户会去排查一个根本不存在的服务。
fn secrets_check(state: &AppState) -> CheckItem {
    if state.secrets_available.load(Ordering::Relaxed) {
        return CheckItem {
            id: "secrets",
            title: "凭据存储",
            status: CheckStatus::Ok,
            detail: "凭据存储正常".into(),
            fix_label: None,
        };
    }
    CheckItem {
        id: "secrets",
        title: "凭据存储不可用",
        status: CheckStatus::Error,
        detail: "无法读写本机凭据文件（数据目录下的 secrets.dat，Windows 用 DPAPI 加密），线路的密码/UUID 读不出来，连接会失败。请确认数据目录可写、磁盘未满，并允许 Vane 被安全软件访问；处理后点击「重新检测」。"
            .into(),
        fix_label: Some("重新检测"),
    }
}

/// 执行修复；返回给用户看的一句话结果。
pub async fn repair(state: &AppState, id: &str) -> Result<String, String> {
    match id {
        "integrity" => {
            // UAC 弹窗要等用户点确认（ShellExecuteW 一直阻塞到对话框关闭），
            // 放到阻塞线程池，避免占住 tokio worker 让整个界面卡住。
            tokio::task::spawn_blocking(fix_integrity)
                .await
                .map_err(|e| format!("修复任务失败: {e}"))?
        }
        "data_dir" => {
            ensure_writable(&state.data_dir)?;
            Ok("设置已可以保存".into())
        }
        "webview_dir" => {
            ensure_writable(&state.data_dir.join("WebView2"))?;
            Ok("界面已可以打开".into())
        }
        "kernel_cache" => match crate::runtime_files::prepare_kernel_cache(&state.data_dir) {
            Ok(Some(path)) => Ok(format!(
                "已隔离不可写缓存 {}，下次连接时重建",
                path.display()
            )),
            Ok(None) => Ok("内核配置目录可写，缓存状态正常".into()),
            Err(error) => Err(error),
        },
        "secrets" => match state.secrets.probe() {
            Ok(()) => {
                state.secrets_available.store(true, Ordering::Relaxed);
                Ok("凭据存储已恢复，可以重新连接".into())
            }
            Err(error) => {
                state.secrets_available.store(false, Ordering::Relaxed);
                Err(format!(
                    "仍无法读写凭据文件：请确认数据目录可写、磁盘空间充足，并解除安全软件拦截后再检测（{error:#})"
                ))
            }
        },
        "system_proxy" => {
            crate::proxy_watch::restore(&state.db)?;
            Ok("已恢复原来的系统代理".into())
        }
        "sysproxy_takeover" => {
            let port = crate::ports::load(&state.db)?;
            crate::proxy_settings::set_auto_on_connect(&state.db, true)?;
            crate::proxy_watch::enable(
                &state.db,
                &crate::service::enhance::sysproxy_bypass(&state.db),
                port,
            )?;
            Ok("系统代理已接管，浏览器会走本应用".into())
        }
        other => Err(format!("该项需要手动处理：{other}")),
    }
}

// ---------- 各项检查 ----------

fn writable_check(
    id: &'static str,
    title: &'static str,
    dir: &Path,
    consequence: &str,
) -> CheckItem {
    match probe_writable(dir) {
        Ok(()) => CheckItem {
            id,
            title,
            status: CheckStatus::Ok,
            detail: format!("{} 可正常写入", dir.display()),
            fix_label: None,
        },
        Err(_) => CheckItem {
            id,
            title,
            status: CheckStatus::Error,
            detail: consequence.into(),
            fix_label: Some("修复"),
        },
    }
}

/// 界面缓存：主目录不可写时会自动降级到临时目录，这里如实说明原因。
fn webview_check(state: &AppState) -> CheckItem {
    let primary = state.data_dir.join("WebView2");
    let active = crate::webview_dir();
    if active == primary {
        return writable_check("webview_dir", "界面打不开", &primary, "请点修复后重新打开");
    }
    CheckItem {
        id: "webview_dir",
        title: "界面用了临时位置",
        status: CheckStatus::Warn,
        detail: "不影响订阅和线路，只是这次的页面缓存放在了临时目录".into(),
        fix_label: None,
    }
}

async fn system_proxy_check(state: &AppState) -> CheckItem {
    let owned = crate::proxy_settings::is_owned(&state.db).unwrap_or(false);
    let running = state.active_plan.lock().await.is_some();
    if owned && !running {
        CheckItem {
            id: "system_proxy",
            title: "系统代理还留着",
            status: CheckStatus::Warn,
            detail: "代理已经断开，但系统代理仍指向这里，其他软件可能上不了网".into(),
            fix_label: Some("恢复"),
        }
    } else {
        CheckItem {
            id: "system_proxy",
            title: "系统代理",
            status: CheckStatus::Ok,
            detail: "系统代理状态正常".into(),
            fix_label: None,
        }
    }
}

pub(crate) async fn runtime_watch_input(state: &AppState) -> crate::sysproxy_watch::WatchInput {
    let (running, tun) = {
        let plan = state.active_plan.lock().await;
        (plan.is_some(), plan.as_ref().is_some_and(|plan| plan.tun))
    };
    crate::sysproxy_watch::WatchInput {
        running,
        tun,
        auto_on_connect: crate::proxy_settings::auto_on_connect(&state.db),
        owned: crate::proxy_settings::is_owned(&state.db).unwrap_or(false),
    }
}

pub(crate) async fn runtime_sysproxy_alert(state: &AppState) -> Option<CheckItem> {
    let item = sysproxy_takeover_check(state).await;
    (item.status != CheckStatus::Ok).then_some(item)
}

/// 连接了但没接管系统代理：浏览器不会走本应用，表现是"连上了但上不了网"。
async fn sysproxy_takeover_check(state: &AppState) -> CheckItem {
    let input = runtime_watch_input(state).await;
    match crate::sysproxy_watch::evaluate(input) {
        crate::sysproxy_watch::WatchAlert::Clear => CheckItem {
            id: "sysproxy_takeover",
            title: "系统代理接管",
            status: CheckStatus::Ok,
            detail: if !input.auto_on_connect && input.running {
                "自动接管已关闭，系统代理由你自己管理".into()
            } else {
                "无需处理".into()
            },
            fix_label: None,
        },
        crate::sysproxy_watch::WatchAlert::Hijacked => CheckItem {
            id: "sysproxy_takeover",
            title: "系统代理没有接管",
            status: CheckStatus::Warn,
            detail: "浏览器等软件不会走本应用，表现是连上了但上不了网".into(),
            fix_label: Some("接管"),
        },
    }
}

fn kernel_cache_check(state: &AppState) -> CheckItem {
    let configs = state.data_dir.join("configs");
    let cache = configs.join("cache.db");
    let directory_writable = probe_writable(&configs).is_ok();
    if !directory_writable {
        return CheckItem {
            id: "kernel_cache",
            title: "内核缓存目录不可写",
            status: CheckStatus::Error,
            detail: "mihomo 无法创建或更新 cache.db。请修复数据目录权限，或解除安全软件拦截".into(),
            fix_label: Some("重新检测"),
        };
    }
    if cache.exists()
        && std::fs::OpenOptions::new()
            .write(true)
            .open(&cache)
            .is_err()
    {
        return CheckItem {
            id: "kernel_cache",
            title: "内核缓存不可写",
            status: CheckStatus::Warn,
            detail: "现有 cache.db 不可写；一键修复会保留旧文件副本并在下次连接时重建".into(),
            fix_label: Some("隔离并重建"),
        };
    }
    CheckItem {
        id: "kernel_cache",
        title: "内核缓存",
        status: CheckStatus::Ok,
        detail: "内核配置目录和缓存文件可写".into(),
        fix_label: None,
    }
}

fn kernels_check() -> CheckItem {
    if crate::state::locate_kernel("mihomo").is_some() {
        CheckItem {
            id: "kernels",
            title: "内核文件",
            status: CheckStatus::Ok,
            detail: "mihomo 可用".into(),
            fix_label: None,
        }
    } else {
        CheckItem {
            id: "kernels",
            title: "程序不完整",
            status: CheckStatus::Error,
            detail: "缺少必要文件，请重新解压完整压缩包".into(),
            fix_label: None,
        }
    }
}

async fn port_check(state: &AppState) -> CheckItem {
    let port = match crate::ports::load(&state.db) {
        Ok(p) => p,
        Err(error) => {
            return CheckItem {
                id: "port",
                title: "代理端口",
                status: CheckStatus::Error,
                detail: format!("保存的端口无效：{error}"),
                fix_label: None,
            }
        }
    };
    let running = state.active_plan.lock().await.is_some();
    if running {
        return CheckItem {
            id: "port",
            title: "代理端口",
            status: CheckStatus::Ok,
            detail: format!("代理运行中，使用端口 {port}"),
            fix_label: None,
        };
    }
    match std::net::TcpListener::bind(("127.0.0.1", port)) {
        Ok(_) => CheckItem {
            id: "port",
            title: "代理端口",
            status: CheckStatus::Ok,
            detail: format!("端口 {port} 可用"),
            fix_label: None,
        },
        Err(_) => CheckItem {
            id: "port",
            title: "端口被占用",
            status: CheckStatus::Warn,
            detail: format!("本地端口 {port} 已被其他程序使用。可在「设置 → 网络」换一个"),
            fix_label: None,
        },
    }
}

// ---------- 可写性探测 ----------

fn probe_writable(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("创建失败: {e}"))?;
    let probe = dir.join(".doctor-probe");
    std::fs::write(&probe, b"ok").map_err(|e| format!("写入失败: {e}"))?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

fn ensure_writable(dir: &Path) -> Result<(), String> {
    probe_writable(dir)
}

// ---------- 完整性级别 ----------

fn integrity_check() -> CheckItem {
    match crate::native_integrity::level() {
        Some(crate::native_integrity::IntegrityLevel::Low) => CheckItem {
            id: "integrity",
            title: "需要修复权限",
            status: CheckStatus::Error,
            detail: "当前无法保存设置。点修复后重新打开即可".into(),
            fix_label: Some("修复并重新打开"),
        },
        Some(_) => CheckItem {
            id: "integrity",
            title: "运行权限",
            status: CheckStatus::Ok,
            detail: "完整性级别正常".into(),
            fix_label: None,
        },
        None => CheckItem {
            id: "integrity",
            title: "运行权限",
            status: CheckStatus::Ok,
            detail: "无法读取完整性级别，跳过检查".into(),
            fix_label: None,
        },
    }
}

/// cmd 命令行里无法安全引用的字符（引号、环境变量展开、延迟展开、换行）。
#[cfg(windows)]
fn cmd_safe_path(path: &std::path::Path) -> bool {
    let text = path.to_string_lossy();
    !text.is_empty()
        && !text
            .chars()
            .any(|c| matches!(c, '"' | '%' | '!' | '\r' | '\n' | '\0'))
}

pub(crate) fn fix_integrity() -> Result<String, String> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().map_err(|e| format!("无法定位程序路径: {e}"))?;
        // 同时修复程序与所在目录：只改 exe 的话，重新构建出来的文件仍会继承目录的 Low 标签。
        let dir = exe
            .parent()
            .ok_or_else(|| "无法定位程序所在目录".to_string())?;
        // 路径会进入 cmd 命令行：拒绝可绕过引号或在引号内展开的元字符。
        // 目录名里的 `%VAR%` 即使加引号也会被 cmd 展开，必须挡掉。
        for path in [&exe, dir] {
            if !cmd_safe_path(path) {
                return Err(format!(
                    "路径包含无法安全转义的字符，请手动执行 icacls: {}",
                    path.display()
                ));
            }
        }
        let cmd = std::env::var("SystemRoot")
            .map(|root| format!("{root}\\System32\\cmd.exe"))
            .unwrap_or_else(|_| "cmd.exe".to_string());
        let args = format!(
            "/c icacls \"{}\" /setintegritylevel M & icacls \"{}\" /setintegritylevel M",
            exe.display(),
            dir.display()
        );
        let ok = crate::native_integrity::run_as_admin(&cmd, &args)?;
        if ok {
            Ok("已修复程序与所在目录的权限，请退出并重新启动应用".into())
        } else {
            Err("已取消授权，未做修改".into())
        }
    }
    #[cfg(not(windows))]
    {
        Err("仅 Windows 需要该项修复".into())
    }
}

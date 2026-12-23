//! 应用偏好与 TUN 开关编排（设置页）。
//!
//! 偏好读取是纯 DB 查询（`&Database`），被命令层与 lib.rs（托盘/自启）共用；
//! TUN 开关是编排：UAC 授权 → 落库 → 通知界面 →（连接中则）断开重连。

use crate::error::{CommandError, CommandResult};
use crate::state::AppState;
use serde::Serialize;
use tauri::Emitter;

use super::proxy::{reload_config, start_proxy_with_mode, stop_proxy_inner};

/// 关闭主窗口时的行为。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CloseBehavior {
    /// 隐藏到托盘，代理继续运行。
    Tray,
    /// 退出应用。
    Exit,
}

impl CloseBehavior {
    pub fn as_str(self) -> &'static str {
        match self {
            CloseBehavior::Tray => "tray",
            CloseBehavior::Exit => "exit",
        }
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "tray" => Ok(CloseBehavior::Tray),
            "exit" => Ok(CloseBehavior::Exit),
            other => Err(format!("未知的关闭窗口行为：{other}")),
        }
    }
}

const KEY_CLOSE_BEHAVIOR: &str = "app.close_behavior";
const KEY_SILENT_START: &str = "app.silent_start";
const KEY_AUTO_CONNECT: &str = "app.auto_connect";
const KEY_KERNEL_DEFAULT: &str = "kernel.default";
const KEY_TUN_ENABLED: &str = "tun.enabled";
const KEY_TUN_STRICT_ROUTE: &str = "tun.strict_route";

/// 关闭窗口时是否只隐藏到托盘（默认是）。
pub fn close_to_tray(db: &vane_storage::Database) -> bool {
    vane_storage::settings::SettingsRepository::new(db)
        .get(KEY_CLOSE_BEHAVIOR)
        .ok()
        .flatten()
        .as_deref()
        != Some("exit")
}

/// 开机自启启动时是否静默（默认是：只留托盘）。
pub fn silent_start(db: &vane_storage::Database) -> bool {
    vane_storage::settings::SettingsRepository::new(db)
        .get(KEY_SILENT_START)
        .ok()
        .flatten()
        .map(|value| value != "0")
        .unwrap_or(true)
}

/// 启动时是否自动连接代理（默认关闭：由用户显式开启）。
pub fn auto_connect(db: &vane_storage::Database) -> bool {
    vane_storage::settings::SettingsRepository::new(db)
        .get(KEY_AUTO_CONNECT)
        .ok()
        .flatten()
        .map(|value| value == "1")
        .unwrap_or(false)
}

/// 连接时是否启用 TUN 虚拟网卡（默认关闭）。
pub fn tun_enabled(db: &vane_storage::Database) -> bool {
    vane_storage::settings::SettingsRepository::new(db)
        .get(KEY_TUN_ENABLED)
        .ok()
        .flatten()
        .map(|value| value == "1")
        .unwrap_or(false)
}

/// TUN 严格路由（SM-4，默认关闭）：由内核强制阻止多宿主 DNS 泄漏。
pub fn strict_route_enabled(db: &vane_storage::Database) -> bool {
    vane_storage::settings::SettingsRepository::new(db)
        .get(KEY_TUN_STRICT_ROUTE)
        .ok()
        .flatten()
        .map(|value| value == "1")
        .unwrap_or(false)
}

#[derive(Serialize)]
pub struct AppPreferences {
    /// 连接时是否自动接管系统代理（默认开启）。
    pub auto_on_connect: bool,
    /// 启动时是否自动连接代理（默认关闭）。
    pub auto_connect: bool,
    /// 关闭主窗口时：tray / exit。
    pub close_behavior: String,
    /// 开机自启启动时是否静默（只留托盘）。
    pub silent_start: bool,
    /// 默认内核（当前只支持 mihomo）。
    pub kernel_default: String,
    /// 连接时启用 TUN 虚拟网卡（需要管理员权限）。
    pub tun_enabled: bool,
    /// 提权助手是否已就绪（TUN 的实际前提；未就绪时开关会弹一次 UAC）。
    pub tun_ready: bool,
    /// TUN 严格路由（SM-4）：阻止多宿主 DNS 泄漏，默认关闭。
    pub tun_strict_route: bool,
    /// IPv6（实验）：允许内核使用 IPv6 出口，默认关闭。
    pub ipv6_enabled: bool,
    /// 系统代理绕过列表（分号分隔，WinINET 语法）。
    pub sysproxy_bypass: String,
    /// AI 网站自动走非香港节点（默认开启）。
    pub ai_non_hk: bool,
    /// DNS 兼容模式：DoH 不可达时回退明文 DNS（默认关闭，会削弱防泄漏）。
    pub dns_compat: bool,
    pub data_dir: String,
}

/// 应用偏好（设置页读取）。
pub(crate) async fn get_app_preferences_inner(state: &AppState) -> Result<AppPreferences, String> {
    let db = state.db.clone();
    let data_dir = state.data_dir.to_string_lossy().to_string();
    let tun_ready = state.tun_host.is_ready();
    // 7 次同步 SQLite 查询：放到阻塞线程池，避免卡住 WebView2 的 UI 线程。
    let (
        auto_on_connect,
        auto_connect,
        close_behavior,
        silent_start,
        kernel_default,
        tun_enabled,
        tun_strict_route,
        ipv6_enabled,
        sysproxy_bypass,
        ai_non_hk,
        dns_compat,
    ) = tokio::task::spawn_blocking(move || {
        let repo = vane_storage::settings::SettingsRepository::new(&db);
        let close_behavior = repo
            .get(KEY_CLOSE_BEHAVIOR)
            .ok()
            .flatten()
            .and_then(|value| CloseBehavior::parse(&value).ok())
            .unwrap_or(CloseBehavior::Tray);
        let silent_start = repo
            .get(KEY_SILENT_START)
            .ok()
            .flatten()
            .map(|value| value != "0")
            .unwrap_or(true);
        (
            crate::proxy_settings::auto_on_connect(&db),
            auto_connect(&db),
            close_behavior,
            silent_start,
            repo.get(KEY_KERNEL_DEFAULT)
                .ok()
                .flatten()
                .unwrap_or_default(),
            repo.get(KEY_TUN_ENABLED)
                .ok()
                .flatten()
                .map(|value| value == "1")
                .unwrap_or(false),
            strict_route_enabled(&db),
            super::enhance::ipv6_enabled(&db),
            super::enhance::sysproxy_bypass(&db),
            super::enhance::ai_non_hk_enabled(&db),
            super::enhance::dns_compat_enabled(&db),
        )
    })
    .await
    .unwrap_or((
        false,
        false,
        CloseBehavior::Tray,
        true,
        String::new(),
        false,
        false,
        false,
        super::sysproxy::BYPASS.to_string(),
        true,
        false,
    ));
    Ok(AppPreferences {
        auto_on_connect,
        auto_connect,
        close_behavior: close_behavior.as_str().to_string(),
        silent_start,
        kernel_default,
        tun_enabled,
        tun_ready,
        tun_strict_route,
        ipv6_enabled,
        sysproxy_bypass,
        ai_non_hk,
        dns_compat,
        data_dir,
    })
}

/// 写入应用偏好。只接受已知键，避免 settings 表变成任意字符串垃圾桶。
pub fn set_app_preference_inner(state: &AppState, key: &str, value: &str) -> Result<(), String> {
    let repo = vane_storage::settings::SettingsRepository::new(&state.db);
    match key {
        "auto_on_connect" => crate::proxy_settings::set_auto_on_connect(&state.db, value != "0"),
        "auto_connect" => repo
            .set(KEY_AUTO_CONNECT, if value == "0" { "0" } else { "1" })
            .map_err(|e| e.to_string()),
        "close_behavior" => {
            CloseBehavior::parse(value)?;
            repo.set(KEY_CLOSE_BEHAVIOR, value)
                .map_err(|e| e.to_string())
        }
        "silent_start" => repo
            .set(KEY_SILENT_START, if value == "0" { "0" } else { "1" })
            .map_err(|e| e.to_string()),
        "kernel_default" => {
            if value.is_empty() {
                repo.delete(KEY_KERNEL_DEFAULT).map_err(|e| e.to_string())
            } else {
                repo.set(KEY_KERNEL_DEFAULT, value)
                    .map_err(|e| e.to_string())
            }
        }
        "tun_enabled" => repo
            .set(KEY_TUN_ENABLED, if value == "0" { "0" } else { "1" })
            .map_err(|e| e.to_string()),
        "ipv6_enabled" => repo
            .set(
                super::enhance::KEY_IPV6,
                if value == "0" { "0" } else { "1" },
            )
            .map_err(|e| e.to_string()),
        "ai_non_hk" => repo
            .set(
                super::enhance::KEY_AI_NON_HK,
                if value == "0" { "0" } else { "1" },
            )
            .map_err(|e| e.to_string()),
        "dns_compat" => repo
            .set(
                super::enhance::KEY_DNS_COMPAT,
                if value == "0" { "0" } else { "1" },
            )
            .map_err(|e| e.to_string()),
        "sysproxy_bypass" => {
            // 绕过列表是 WinINET 的分号分隔语法：空串等于不绕过任何地址，
            // 但那样连局域网都走代理，通常是误操作——空则回退默认列表。
            let text = value.trim();
            if text.is_empty() {
                repo.delete(super::enhance::KEY_SYSPROXY_BYPASS)
                    .map_err(|e| e.to_string())
            } else {
                repo.set(super::enhance::KEY_SYSPROXY_BYPASS, text)
                    .map_err(|e| e.to_string())
            }
        }
        other => Err(format!("未知的设置项：{other}")),
    }
}

/// 开关 TUN 虚拟网卡。
///
/// 首次开启会弹一次 UAC 拉起提权助手（助手托管内核，界面进程保持普通权限、不重启）；
/// 已经在连接中就按新偏好热重启内核，授权完就能直接连上。取消授权不会落库。
///
/// 需要 `AppHandle` 只为 emit `tun-changed`（授权已过、内核重启前先让徽标变绿）。
pub(crate) async fn set_tun_enabled_inner(
    app: &tauri::AppHandle,
    state: &AppState,
    enabled: bool,
) -> CommandResult<String> {
    if enabled {
        state
            .tun_host
            .ensure_ready()
            .await
            .map_err(|e| CommandError::new("TUN_UAC_DENIED", e))?;
    }
    vane_storage::settings::SettingsRepository::new(&state.db)
        .set(KEY_TUN_ENABLED, if enabled { "1" } else { "0" })
        .map_err(|e| CommandError::internal("保存 TUN 偏好失败", e))?;
    // 授权已经过了：先让徽标变绿，再慢慢重启内核（热切换要一两秒）。
    let _ = app.emit("tun-changed", serde_json::json!({ "enabled": enabled }));

    let plan = state.active_plan.lock().await.clone();
    let Some(plan) = plan else {
        return Ok(if enabled {
            "虚拟网卡已开启，连接时生效".into()
        } else {
            "虚拟网卡已关闭".into()
        });
    };
    // TUN 只能在启动时决定：断开后按新偏好重连，用户不需要再点一次「连接」。
    stop_proxy_inner(state).await?;
    let message = start_proxy_with_mode(state, "mihomo", enabled, plan.routing_mode).await?;
    Ok(if enabled {
        format!("{message}，虚拟网卡已开启")
    } else {
        format!("{message}，虚拟网卡已关闭")
    })
}

/// 开关 TUN 严格路由（SM-4）。
///
/// 仅在 TUN 模式下生效：已连接且开着 TUN 时热加载配置（不重启内核、不断流），
/// 其余情况只保存偏好，下次连接生效。严格路由由内核强制，可能影响 VirtualBox/其它 VPN 共存。
pub(crate) async fn set_tun_strict_route_inner(
    state: &AppState,
    enabled: bool,
) -> CommandResult<String> {
    vane_storage::settings::SettingsRepository::new(&state.db)
        .set(KEY_TUN_STRICT_ROUTE, if enabled { "1" } else { "0" })
        .map_err(|e| CommandError::internal("保存严格路由偏好失败", e))?;
    let plan = state.active_plan.lock().await.clone();
    let Some(plan) = plan else {
        return Ok(if enabled {
            "严格路由已开启，连接虚拟网卡时生效".into()
        } else {
            "严格路由已关闭".into()
        });
    };
    if !plan.tun {
        return Ok(if enabled {
            "严格路由已开启，开启虚拟网卡后生效".into()
        } else {
            "严格路由已关闭".into()
        });
    }
    let _lifecycle = state.lifecycle.lock().await;
    reload_config(state)
        .await
        .map_err(|e| CommandError::new("CONFIG_RELOAD_FAILED", e))?;
    Ok(if enabled {
        "严格路由已开启（已热加载，连接未中断）".into()
    } else {
        "严格路由已关闭（已热加载，连接未中断）".into()
    })
}

/// DoH 优选当前主备状态（SM-4，只读展示）。未探测过时各组为 None。
pub async fn doh_status(state: &AppState) -> Result<vane_core_manager::DohStatus, String> {
    Ok(state.doh.lock().await.status())
}

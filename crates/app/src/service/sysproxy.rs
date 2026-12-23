//! Windows 系统代理与本地端口编排（设计文档 §7）。
//!
//! 接管/恢复系统代理是「对用户机器状态的承诺」：连接时改写 WinINET 设置，
//! 停止/崩溃/换线时必须恢复原值。所有写注册表的路径都收拢到这里，
//! 便于 [`super::session`]（停止时清理）与命令层共用同一套缓存失效逻辑。

use crate::error::{CommandError, CommandResult};
use crate::state::AppState;
use serde::Serialize;

#[derive(Serialize)]
pub struct SystemProxyDto {
    pub enable: bool,
    pub host: String,
    pub port: u16,
    pub bypass: String,
}

pub(crate) const BYPASS: &str = "localhost;127.*;192.168.*;10.*;172.16.*;172.17.*;172.18.*;172.19.*;172.20.*;172.21.*;172.22.*;172.23.*;172.24.*;172.25.*;172.26.*;172.27.*;172.28.*;172.29.*;172.30.*;172.31.*;169.254.*;100.64.*;100.65.*;100.66.*;100.67.*;100.68.*;100.69.*;100.70.*;100.71.*;100.72.*;100.73.*;100.74.*;100.75.*;100.76.*;100.77.*;100.78.*;100.79.*;100.80.*;100.81.*;100.82.*;100.83.*;100.84.*;100.85.*;100.86.*;100.87.*;100.88.*;100.89.*;100.90.*;100.91.*;100.92.*;100.93.*;100.94.*;100.95.*;100.96.*;100.97.*;100.98.*;100.99.*;100.100.*;100.101.*;100.102.*;100.103.*;100.104.*;100.105.*;100.106.*;100.107.*;100.108.*;100.109.*;100.110.*;100.111.*;100.112.*;100.113.*;100.114.*;100.115.*;100.116.*;100.117.*;100.118.*;100.119.*;100.120.*;100.121.*;100.122.*;100.123.*;100.124.*;100.125.*;100.126.*;100.127.*;<local>";

/// 恢复由本应用接管的系统代理。
pub(crate) fn clear_owned_system_proxy(state: &AppState) -> Result<(), String> {
    let result = crate::proxy_settings::restore(&state.db);
    // 代理状态可能已经变了：缓存必须失效，否则界面显示的是旧值。
    state.sysproxy_cache.invalidate();
    result
}

/// 带缓存读取系统代理状态。
///
/// 注册表读是同步且不便宜，而界面每 2 秒轮询一次状态：
/// 直接读等于每 2 秒一次注册表访问。缓存几秒即可，写操作后由调用方失效。
pub(crate) fn read_system_proxy_cached(state: &AppState) -> Result<sysproxy::Sysproxy, String> {
    state
        .sysproxy_cache
        .get_or_compute(crate::proxy_settings::read_system_proxy)
}

/// 开/关系统代理（设置页「接管」开关）。
pub(crate) async fn set_system_proxy_inner(
    state: &AppState,
    enable: bool,
    port: u16,
) -> CommandResult<()> {
    let _lifecycle = state.lifecycle.lock().await;
    if enable {
        if port != crate::ports::load(&state.db)? {
            return Err(CommandError::new(
                "INVALID_INPUT",
                "系统代理端口与当前代理配置不一致，请刷新界面",
            ));
        }
        let running = super::proxy_status_inner(state).await?.running;
        if !running {
            return Err(CommandError::new(
                "PROXY_NOT_RUNNING",
                "代理未运行，无法开启系统代理",
            ));
        }
    }
    if enable {
        crate::proxy_settings::enable(&state.db, &super::enhance::sysproxy_bypass(&state.db), port)
            .map_err(|e| CommandError::new("SYSTEM_PROXY_FAILED", e))?;
        // 刚写过系统代理：缓存必须失效。
        state.sysproxy_cache.invalidate();
        Ok(())
    } else {
        // 只关系统代理，不动 auto_on_connect 偏好（由设置页开关管理）。
        clear_owned_system_proxy(state).map_err(|e| CommandError::new("SYSTEM_PROXY_FAILED", e))
    }
}

/// 修改本地代理端口：必须先停止代理（含重启退避中的内核），并恢复系统代理原值。
pub(crate) async fn set_proxy_port_inner(state: &AppState, port: u32) -> Result<(), String> {
    let port = crate::ports::validate(port)?;
    let _lifecycle = state.lifecycle.lock().await;
    // 包含处于重启退避中的内核，必须明确停止后才能改配置。
    if !state.km.status().await.is_empty() {
        return Err("请先停止代理，再修改端口".into());
    }
    clear_owned_system_proxy(state)?;
    crate::ports::save(&state.db, port)
}

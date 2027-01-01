//! 业务编排层（service）：命令层与托盘/后台任务共用的多步流程。
//!
//! # 与命令层的分工
//!
//! - [`crate::commands`]：薄壳。只做参数接收（Tauri `State`/`AppHandle`）、
//!   调用 service、返回 DTO；不含业务步骤。
//! - [`service`]：编排。启动事务、换线、热加载、订阅刷新后的故障转移、
//!   规则热生效回滚等跨仓储/跨内核的多步流程都在这里，可被三处复用：
//!   Tauri 命令、托盘菜单（lib.rs）、后台任务（policy_runner / 定时刷新）。
//!
//! service 函数的两种形态：
//! - 纯编排：只吃 `&AppState`（可脱离 Tauri 复用与测试）；
//! - 带界面副作用：显式收 `&tauri::AppHandle`（仅限需要 emit 事件的少数函数，
//!   如测速进度、TUN 开关通知）。
//!
//! 锁层级与 [`crate::state`] 一致：`lifecycle > active_plan > db/health`。

pub mod app_update;
pub mod bootstrap;
pub mod enhance;
pub mod failover;
pub mod kernel;
pub mod latency;
pub mod node;
pub mod prefs;
pub mod probe;
pub mod proxy;
pub mod rules;
pub mod session;
pub mod status;
pub mod subscription;
pub mod sysproxy;

pub use bootstrap::BootstrapDto;
pub use kernel::register_bundled_kernels;
pub use prefs::{auto_connect, close_to_tray, silent_start, tun_enabled};
pub(crate) use proxy::{
    reload_config, start_proxy_inner, start_proxy_with_mode, start_single_locked, stop_proxy_inner,
    NodePick,
};
pub(crate) use session::{recover_kernel_gave_up, run_startup_cleanup};
pub(crate) use status::proxy_status_inner;
pub use status::{CandidatePoolDto, ProxyStatusDto};
pub(crate) use sysproxy::{clear_owned_system_proxy, read_system_proxy_cached};

/// 停止路径上的运行时残留清理：脱敏配置归应用层，内核配置由 `km.stop()` 删除。
/// 启动时的残留清理走已持锁的 `session::stop_locked`，由一次性门卫保证最多一次。
pub(crate) fn cleanup_runtime_artifacts(state: &crate::state::AppState) {
    crate::runtime_files::remove_runtime_config(&state.data_dir);
}

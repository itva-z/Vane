//! Vane 业务核心（设计文档 §3/§4）：
//! - [`capability`]：内核能力矩阵（§4.2 自动选核）
//! - [`kernel`]：KernelDriver 抽象与各内核驱动（§4.1）
//! - [`supervisor`]：内核子进程守护（§4.1：崩溃自动重启、日志采集、优雅停止）
//! - [`manager`]：KernelManager（注册内核、按 IR 启动配置、单活模式管理）
//! - [`subscription_manager`]：订阅拉取/刷新（§6.1）

pub mod app_update;
pub mod capability;
pub mod doh;
pub mod file_acl;
pub mod host;
pub mod kernel;
pub mod latency;
pub mod manager;
pub mod net_util;
pub mod port_guard;
pub mod proc_util;
mod process_guard;
pub mod scheduler;
pub mod subscription_manager;
pub mod supervisor;
pub mod updater;

pub use doh::{DohEndpoints, DohGroup, DohSelector, DohStatus};
pub use file_acl::{restrict_to_owner, write_owner_only};
pub use host::ProcessHost;
pub use kernel::{KernelDriver, PortPlan};
pub use latency::tcp_ping;
pub use manager::{KernelManager, KernelSnapshot, RunningKernel, StartPhaseTiming, StartReport};
pub use subscription_manager::{
    FetchResult, FetchRoute, RefreshReport, SubscriptionManager, TrafficInfo,
};
pub use supervisor::CrashReport;

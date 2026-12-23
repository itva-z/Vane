//! 内核进程宿主抽象。
//!
//! 普通模式下内核是本进程的子进程（[`crate::proc_util::quiet_command`]）；
//! TUN 模式需要管理员权限，内核改由提权助手托管——本进程仍负责配置、就绪探测与
//! 崩溃重启决策，只是把"拉起 / 结束 / 是否存活"这三件事委托出去。

use anyhow::Result;
use async_trait::async_trait;
use std::path::Path;

#[async_trait]
pub trait ProcessHost: Send + Sync {
    /// 启动并托管进程，返回 PID。工作目录固定为内核二进制所在目录。
    async fn start(&self, bin: &Path, args: &[String]) -> Result<u32>;

    /// 结束托管进程（幂等）。
    async fn stop(&self);

    /// 托管进程是否仍在运行。
    async fn running(&self) -> bool;
}

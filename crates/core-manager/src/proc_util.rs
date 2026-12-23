//! 子进程拉起统一入口：GUI 宿主下隐藏控制台窗口、隔离 stdin。

use std::path::Path;
use std::process::Stdio;
use tokio::process::Command;

/// 构建内核子进程命令。
///
/// Windows 上 GUI 进程没有控制台，直接 spawn 控制台程序会弹出黑色窗口；
/// `CREATE_NO_WINDOW` 让子进程不创建控制台。stdin 置空避免子进程读到宿主输入。
pub fn quiet_command(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.stdin(Stdio::null());
    // 子进程默认继承宿主工作目录：mihomo 的 TUN 模式会从当前目录加载 wintun.dll，
    // 从用户可写目录启动时可能被同名 DLL 劫持。固定到二进制所在目录。
    if let Some(dir) = bin.parent() {
        if dir.is_dir() {
            cmd.current_dir(dir);
        }
    }
    cmd
}

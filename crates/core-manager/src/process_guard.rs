//! 内核子进程的生命周期保护。
//!
//! `kill_on_drop` 只在正常析构时生效：应用被任务管理器强杀、崩溃（访问冲突）
//! 或掉电时，mihomo 子进程可能存活下来继续占用 7890，导致下次连接直接失败。
//!
//! 这里把本地拉起的子进程放进一个带 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
//! 的 Windows Job Object：应用进程一旦退出（无论是否优雅），系统关闭最后一个
//! Job 句柄时会一并结束内核。TUN 模式由提权助手托管，助手已经通过管道 EOF
//! 感知界面进程退出，不需要重复保护。

#[cfg(windows)]
#[derive(Default)]
pub(crate) struct ProcessGuard {
    /// 保存为 `usize` 而不是 `HANDLE`（裸指针）：避免让整个 `Runtime` 带上
    /// `!Send`，它需要跨 tokio 任务移动。句柄只在锁内使用，`CloseHandle` 本身线程安全。
    job: Option<usize>,
}

#[cfg(not(windows))]
#[derive(Default)]
pub(crate) struct ProcessGuard;

impl ProcessGuard {
    /// 把 `pid` 对应的进程加入 kill-on-close 的 Job Object。
    ///
    /// 任何一步失败都降级为「无保护」并只记 debug 日志：Job Object 只是
    /// 崩溃兜底，不能因为它失败而阻止内核启动（例如应用本身已在一个
    /// 禁止嵌套 Job 的环境里运行）。
    #[cfg(windows)]
    pub(crate) fn attach(pid: u32) -> Self {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };

        unsafe {
            let job: HANDLE = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                tracing::debug!(target: "supervisor", "创建 Job Object 失败，内核不受 kill-on-close 保护");
                return Self::default();
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let configured = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if configured == 0 {
                tracing::debug!(target: "supervisor", "设置 Job Object 失败，内核不受 kill-on-close 保护");
                CloseHandle(job);
                return Self::default();
            }
            let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if process.is_null() {
                tracing::debug!(target: "supervisor", "打开内核进程句柄失败（pid {pid}），跳过 Job 保护");
                CloseHandle(job);
                return Self::default();
            }
            let assigned = AssignProcessToJobObject(job, process);
            CloseHandle(process);
            if assigned == 0 {
                tracing::debug!(target: "supervisor", "内核进程加入 Job Object 失败（可能已在其他 Job 中），跳过保护");
                CloseHandle(job);
                return Self::default();
            }
            Self {
                job: Some(job as usize),
            }
        }
    }

    #[cfg(not(windows))]
    pub(crate) fn attach(_pid: u32) -> Self {
        Self
    }
}

#[cfg(windows)]
impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            use windows_sys::Win32::Foundation::CloseHandle;
            // 关闭最后一个 Job 句柄会按 LimitFlags 结束仍在其中的进程。
            unsafe {
                CloseHandle(job as *mut std::ffi::c_void);
            }
        }
    }
}

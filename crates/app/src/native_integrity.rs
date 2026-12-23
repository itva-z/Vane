//! Windows 完整性级别检测与 UAC 提权执行（自检修复用）。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityLevel {
    Low,
    Medium,
    High,
    System,
}

#[cfg(windows)]
mod imp {
    use super::IntegrityLevel;
    use std::ffi::c_void;

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(process: isize, desired: u32, token: *mut isize) -> i32;
        fn GetTokenInformation(
            token: isize,
            class: u32,
            info: *mut c_void,
            len: u32,
            needed: *mut u32,
        ) -> i32;
        fn GetSidSubAuthorityCount(sid: *mut c_void) -> *mut u8;
        fn GetSidSubAuthority(sid: *mut c_void, index: u32) -> *mut u32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn CloseHandle(handle: isize) -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: isize,
            op: *const u16,
            file: *const u16,
            params: *const u16,
            dir: *const u16,
            show: i32,
        ) -> isize;
    }

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_INTEGRITY_LEVEL: u32 = 25;
    const SW_SHOWNORMAL: i32 = 1;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    pub fn level() -> Option<IntegrityLevel> {
        unsafe {
            let mut token: isize = 0;
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return None;
            }
            // TOKEN_MANDATORY_LABEL { SID_AND_ATTRIBUTES { PSID Sid; DWORD Attributes } }
            // 用 u64 数组保证 8 字节对齐，否则解引用 SID 指针会触发未对齐访问
            let mut buffer = [0u64; 8];
            let mut needed: u32 = 0;
            let ok = GetTokenInformation(
                token,
                TOKEN_INTEGRITY_LEVEL,
                buffer.as_mut_ptr() as *mut c_void,
                std::mem::size_of_val(&buffer) as u32,
                &mut needed,
            );
            CloseHandle(token);
            if ok == 0 {
                return None;
            }
            let sid = *(buffer.as_ptr() as *const *mut c_void);
            if sid.is_null() {
                return None;
            }
            let count = *GetSidSubAuthorityCount(sid) as u32;
            if count == 0 {
                return None;
            }
            let rid = *GetSidSubAuthority(sid, count - 1);
            // RID 分档：0x0000 → Low ≈ Untrusted；0x1000 → Medium；0x2000 → High；0x4000+ → System。
            Some(match rid {
                0x0000..=0x0FFF => IntegrityLevel::Low,
                0x1000..=0x1FFF => IntegrityLevel::Low,
                0x2000..=0x2FFF => IntegrityLevel::Medium,
                0x3000..=0x3FFF => IntegrityLevel::High,
                _ => IntegrityLevel::System,
            })
        }
    }

    /// 以管理员身份执行命令；返回 false 表示用户取消了 UAC。
    pub fn run_as_admin(file: &str, args: &str) -> Result<bool, String> {
        let op = wide("runas");
        let file_w = wide(file);
        let args_w = wide(args);
        let result = unsafe {
            ShellExecuteW(
                0,
                op.as_ptr(),
                file_w.as_ptr(),
                args_w.as_ptr(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if result > 32 {
            Ok(true)
        } else if result == 5 {
            Ok(false)
        } else {
            Err(format!("提权执行失败（ShellExecute 返回 {result}）"))
        }
    }
}

#[cfg(windows)]
pub fn level() -> Option<IntegrityLevel> {
    imp::level()
}

#[cfg(not(windows))]
pub fn level() -> Option<IntegrityLevel> {
    None
}

#[cfg(windows)]
pub fn run_as_admin(file: &str, args: &str) -> Result<bool, String> {
    imp::run_as_admin(file, args)
}

#[cfg(not(windows))]
pub fn run_as_admin(_file: &str, _args: &str) -> Result<bool, String> {
    Err("仅 Windows 支持该操作".into())
}

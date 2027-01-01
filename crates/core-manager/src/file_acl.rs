//! 运行期敏感文件的单用户访问控制。
//!
//! Windows 上把 DACL 收成「当前用户 + SYSTEM + Administrators」，并剥离继承，
//! 避免同机其他普通用户读到内核配置或提权口令。历史实现用 `icacls` 只授
//! Administrators/SYSTEM，会剥掉当前用户，内核读不到配置；这里必须保留当前用户。
//!
//! Unix 上等价于 `0600`。其他平台保持可编译的空操作。

use std::io::{self, Write};
use std::path::Path;

/// 把 `path` 收成仅所有者（及 Windows 上的 SYSTEM / Administrators）可访问。
pub fn restrict_to_owner(path: &Path) -> io::Result<()> {
    restrict_to_owner_impl(path)
}

/// 独占创建空文件 → 收紧单用户 ACL → 写入内容。任一步失败都删除该文件。
///
/// 先落盘明文再收紧会留下其他用户可读窗口；这里保证秘密字节只出现在已收紧的文件里。
/// 若目标已存在则先删除再独占创建，避免沿用旧 ACL 或半写入内容。
pub fn write_owner_only(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let result = (|| {
        let mut file = create_empty_exclusive(path)?;
        let write_result = (|| {
            restrict_to_owner(path)?;
            file.write_all(bytes)?;
            file.flush()?;
            Ok(())
        })();
        drop(file);
        write_result
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(path);
    }
    result
}

fn create_empty_exclusive(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(unix)]
fn restrict_to_owner_impl(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(windows)]
fn restrict_to_owner_impl(path: &Path) -> io::Result<()> {
    windows_acl::restrict_to_owner(path)
}

#[cfg(not(any(unix, windows)))]
fn restrict_to_owner_impl(path: &Path) -> io::Result<()> {
    let _ = path;
    Ok(())
}

#[cfg(windows)]
mod windows_acl {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, ERROR_SUCCESS, HANDLE, HLOCAL};
    use windows_sys::Win32::Security::Authorization::{
        SetEntriesInAclW, SetNamedSecurityInfoW, EXPLICIT_ACCESS_W, NO_MULTIPLE_TRUSTEE,
        SET_ACCESS, SE_FILE_OBJECT, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_IS_WELL_KNOWN_GROUP,
        TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        CreateWellKnownSid, GetTokenInformation, TokenUser, WinBuiltinAdministratorsSid,
        WinLocalSystemSid, ACL, DACL_SECURITY_INFORMATION, NO_INHERITANCE,
        PROTECTED_DACL_SECURITY_INFORMATION, PSID, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    struct LocalMem(*mut core::ffi::c_void);

    impl Drop for LocalMem {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    LocalFree(self.0 as HLOCAL);
                }
            }
        }
    }

    fn wide_path(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    fn win32_error() -> io::Error {
        io::Error::last_os_error()
    }

    fn current_user_sid() -> io::Result<(Handle, Vec<u64>, PSID)> {
        let mut token: HANDLE = std::ptr::null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(win32_error());
        }
        let token = Handle(token);
        let mut needed = 0u32;
        unsafe {
            GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            return Err(win32_error());
        }
        let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
        if unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        } == 0
        {
            return Err(win32_error());
        }
        let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        if sid.is_null() {
            return Err(io::Error::other("当前用户 SID 为空"));
        }
        Ok((token, buf, sid))
    }

    fn well_known_sid(kind: i32) -> io::Result<Vec<u8>> {
        let mut sid = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
        let mut size = sid.len() as u32;
        if unsafe {
            CreateWellKnownSid(
                kind,
                std::ptr::null_mut(),
                sid.as_mut_ptr().cast(),
                &mut size,
            )
        } == 0
        {
            return Err(win32_error());
        }
        sid.truncate(size as usize);
        Ok(sid)
    }

    fn explicit_access(sid: PSID, trustee_type: i32) -> EXPLICIT_ACCESS_W {
        EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS,
            grfAccessMode: SET_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: trustee_type,
                ptstrName: sid.cast(),
            },
        }
    }

    pub(super) fn restrict_to_owner(path: &Path) -> io::Result<()> {
        let (_token, _user_buf, user_sid) = current_user_sid()?;
        let system_sid = well_known_sid(WinLocalSystemSid)?;
        let admin_sid = well_known_sid(WinBuiltinAdministratorsSid)?;
        let entries = [
            explicit_access(user_sid, TRUSTEE_IS_USER),
            explicit_access(system_sid.as_ptr() as PSID, TRUSTEE_IS_WELL_KNOWN_GROUP),
            explicit_access(admin_sid.as_ptr() as PSID, TRUSTEE_IS_WELL_KNOWN_GROUP),
        ];
        let mut acl: *mut ACL = std::ptr::null_mut();
        let status = unsafe {
            SetEntriesInAclW(
                entries.len() as u32,
                entries.as_ptr(),
                std::ptr::null(),
                &mut acl,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let _acl = LocalMem(acl.cast());
        let wide = wide_path(path);
        let status = unsafe {
            SetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                acl,
                std::ptr::null(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn file_dacl_sddl(path: &Path) -> io::Result<String> {
        use windows_sys::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
            SDDL_REVISION_1,
        };
        use windows_sys::Win32::Security::{
            GetSecurityDescriptorControl, PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
        };

        let wide = wide_path(path);
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let status = unsafe {
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let _descriptor = LocalMem(descriptor.cast());

        let mut control = 0u16;
        let mut revision = 0u32;
        if unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) } == 0 {
            return Err(win32_error());
        }
        if control & SE_DACL_PROTECTED == 0 {
            return Err(io::Error::other("DACL 仍继承父目录"));
        }

        let mut sddl_ptr = std::ptr::null_mut();
        if unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut sddl_ptr,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(win32_error());
        }
        let _sddl = LocalMem(sddl_ptr.cast());
        let mut len = 0usize;
        unsafe {
            while *sddl_ptr.add(len) != 0 {
                len += 1;
            }
            Ok(String::from_utf16_lossy(std::slice::from_raw_parts(
                sddl_ptr, len,
            )))
        }
    }

    #[cfg(test)]
    pub(super) fn assert_protected_owner_system_admin(path: &Path) {
        let sddl = file_dacl_sddl(path).expect("应能读取受保护 DACL");
        let user = current_user_sid_string().unwrap();
        // GitHub `windows-latest` 默认以本地 Administrator 运行，SDDL 会把该 SID
        // 写成别名 `LA`，而不是完整的 `S-1-5-21-…-500`。
        let grants_current_user = sddl.contains(&user)
            || (user.ends_with("-500") && (sddl.contains(";;;LA)") || sddl.contains(";LA)")));
        assert!(
            grants_current_user,
            "DACL 必须保留当前用户，否则内核读不到配置: user={user} sddl={sddl}"
        );
        assert!(
            sddl.contains(";;;SY)") || sddl.contains(";SY)") || sddl.contains("S-1-5-18"),
            "DACL 应包含 SYSTEM: {sddl}"
        );
        assert!(
            sddl.contains(";;;BA)") || sddl.contains(";BA)") || sddl.contains("S-1-5-32-544"),
            "DACL 应包含 Administrators: {sddl}"
        );
        for banned in [
            ";;;WD)",
            ";;;BU)",
            ";;;AU)",
            ";;;IU)",
            ";WD)",
            ";BU)",
            ";AU)",
            "S-1-1-0",
            "S-1-5-32-545",
            "S-1-5-11",
        ] {
            assert!(
                !sddl.contains(banned),
                "DACL 不得授予其他普通用户/Everyone ({banned}): {sddl}"
            );
        }
    }

    #[cfg(test)]
    pub(super) fn current_user_sid_string() -> io::Result<String> {
        use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;

        let (_token, _buf, sid) = current_user_sid()?;
        let mut sid_ptr = std::ptr::null_mut();
        if unsafe { ConvertSidToStringSidW(sid, &mut sid_ptr) } == 0 {
            return Err(win32_error());
        }
        let _sid = LocalMem(sid_ptr.cast());
        let mut len = 0usize;
        unsafe {
            while *sid_ptr.add(len) != 0 {
                len += 1;
            }
            Ok(String::from_utf16_lossy(std::slice::from_raw_parts(
                sid_ptr, len,
            )))
        }
    }
}

/// 测试用：断言文件已被收成所有者可访问。
#[cfg(test)]
pub(crate) fn assert_restricted(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode,
            0o600,
            "Unix 上运行期配置应为 0600: {}",
            path.display()
        );
    }
    #[cfg(windows)]
    {
        windows_acl::assert_protected_owner_system_admin(path);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_can_rewrite_after_restrict() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mihomo-current.json");
        std::fs::write(&path, b"{\"secret\":1}").unwrap();
        restrict_to_owner(&path).unwrap();
        std::fs::write(&path, b"{\"secret\":2}").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"secret\":2}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"secret\":2}");
    }

    #[cfg(unix)]
    #[test]
    fn unix_mode_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.json");
        std::fs::write(&path, b"x").unwrap();
        restrict_to_owner(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(windows)]
    #[test]
    fn windows_dacl_is_protected_owner_system_admin_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mihomo-current.json");
        std::fs::write(&path, b"{\"password\":\"secret\"}").unwrap();
        restrict_to_owner(&path).unwrap();
        windows_acl::assert_protected_owner_system_admin(&path);
        std::fs::write(&path, b"rewritten").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"rewritten");
    }

    #[test]
    fn write_owner_only_creates_restricted_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mihomo-current.json");
        write_owner_only(&path, b"{\"password\":\"secret\"}").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"password\":\"secret\"}");
        assert_restricted(&path);
        write_owner_only(&path, b"{\"password\":\"rotated\"}").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"password\":\"rotated\"}");
        assert_restricted(&path);
    }

    #[test]
    fn write_owner_only_cleans_up_when_parent_is_file() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        let path = blocker.join("secret.json");
        assert!(write_owner_only(&path, b"secret").is_err());
        assert!(!path.exists());
    }
}

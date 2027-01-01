//! 持久化系统代理接管前的快照；仅在代理仍归本应用管理时恢复。
use serde::{Deserialize, Serialize};
use vane_storage::{settings::SettingsRepository, Database};

const OWNED: &str = "sysproxy.owned";
const PREVIOUS: &str = "sysproxy.previous";
/// 用户偏好：连接时是否自动接管系统代理（"0" = 不接管）。
const AUTO: &str = "sysproxy.auto";

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct Snapshot {
    pub(crate) enable: bool,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) bypass: String,
    #[serde(default)]
    pub(crate) raw_server: Option<String>,
}
impl From<sysproxy::Sysproxy> for Snapshot {
    fn from(p: sysproxy::Sysproxy) -> Self {
        Self {
            enable: p.enable,
            host: p.host,
            port: p.port,
            bypass: p.bypass,
            raw_server: None,
        }
    }
}
impl Snapshot {
    fn apply(&self) -> Result<(), String> {
        #[cfg(windows)]
        if let Some(server) = &self.raw_server {
            return apply_raw(self.enable, server, &self.bypass);
        }
        sysproxy::Sysproxy {
            enable: self.enable,
            host: self.host.clone(),
            port: self.port,
            bypass: self.bypass.clone(),
        }
        .set_system_proxy()
        .map_err(|e| format!("恢复系统代理失败: {e}"))
    }
    fn is_owned_endpoint(&self, port: u16) -> bool {
        self.enable && self.host == "127.0.0.1" && self.port == port
    }
}

pub fn restore(db: &Database) -> Result<(), String> {
    restore_with(db, read_snapshot, |p| p.apply())
}

pub(crate) fn restore_with(
    db: &Database,
    get: impl FnOnce() -> Result<Snapshot, String>,
    apply: impl FnOnce(&Snapshot) -> Result<(), String>,
) -> Result<(), String> {
    let repo = SettingsRepository::new(db);
    if repo.get(OWNED).map_err(|e| e.to_string())?.as_deref() != Some("1") {
        return Ok(());
    }
    let owned_port = repo
        .get("sysproxy.port")
        .map_err(|e| e.to_string())?
        .map(|value| value.parse::<u16>().map_err(|e| e.to_string()))
        .transpose()?
        .unwrap_or(7890);
    let current = get()?;
    if current.is_owned_endpoint(owned_port) {
        let previous = repo.get(PREVIOUS).map_err(|e| e.to_string())?;
        let original = match previous {
            Some(json) => {
                serde_json::from_str(&json).map_err(|e| format!("系统代理快照损坏: {e}"))?
            }
            None => Snapshot {
                enable: false,
                ..current
            }, // 兼容旧版本标记
        };
        apply(&original)?;
    }
    // 恢复失败时保留快照与标记；外部程序已修改代理时不覆盖其设置。
    db.with_conn(|conn| {
        conn.execute("DELETE FROM settings WHERE key IN ('sysproxy.owned', 'sysproxy.previous', 'sysproxy.port')", [])?;
        Ok(())
    }).map_err(|e| e.to_string())
}

pub fn enable(db: &Database, bypass: &str, port: u16) -> Result<(), String> {
    let current = read_snapshot()?;
    let repo = SettingsRepository::new(db);
    let owned_port = repo
        .get("sysproxy.port")
        .map_err(|e| e.to_string())?
        .map(|value| value.parse::<u16>().map_err(|e| e.to_string()))
        .transpose()?
        .unwrap_or(7890);
    let already_owned = repo.get(OWNED).map_err(|e| e.to_string())?.as_deref() == Some("1")
        && current.is_owned_endpoint(owned_port);
    if !already_owned {
        let json = serde_json::to_string(&current).map_err(|e| e.to_string())?;
        // 一条 SQL 原子保存快照和标记；先落盘，避免应用中断后无法恢复。
        db.with_conn(|conn| {
            conn.execute("INSERT INTO settings(key,value) VALUES ('sysproxy.previous',?1),('sysproxy.owned','1'),('sysproxy.port',?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [&json, &port.to_string()])?;
            Ok(())
        }).map_err(|e| e.to_string())?;
    }
    if already_owned && owned_port != port {
        return Err("请先停止代理再修改系统代理端口".into());
    }
    sysproxy::Sysproxy {
        enable: true,
        host: "127.0.0.1".into(),
        port,
        bypass: bypass.into(),
    }
    .set_system_proxy()
    .map_err(|e| format!("设置系统代理失败（已保留恢复快照）: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn snapshot(host: &str) -> Snapshot {
        Snapshot {
            enable: true,
            host: host.into(),
            port: 7890,
            bypass: "local".into(),
            raw_server: None,
        }
    }
    fn db() -> Database {
        let db = Database::open(":memory:").unwrap();
        let repo = SettingsRepository::new(&db);
        repo.set(OWNED, "1").unwrap();
        repo.set(
            PREVIOUS,
            &serde_json::to_string(&snapshot("original.proxy")).unwrap(),
        )
        .unwrap();
        db
    }
    #[test]
    fn auto_takeover_defaults_on_and_can_be_disabled() {
        let db = Database::open(":memory:").unwrap();
        // 默认连接即接管，避免"连上了但流量还在别的客户端上"
        assert!(auto_on_connect(&db));
        set_auto_on_connect(&db, false).unwrap();
        assert!(!auto_on_connect(&db));
        set_auto_on_connect(&db, true).unwrap();
        assert!(auto_on_connect(&db));
    }

    #[test]
    fn restores_previous_proxy() {
        let db = db();
        restore_with(
            &db,
            || Ok(snapshot("127.0.0.1")),
            |p| {
                assert_eq!(*p, snapshot("original.proxy"));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(SettingsRepository::new(&db).get(OWNED).unwrap(), None);
    }
    #[test]
    fn preserves_external_change() {
        let db = db();
        restore_with(
            &db,
            || Ok(snapshot("external.proxy")),
            |_| panic!("must not overwrite external proxy"),
        )
        .unwrap();
    }
    #[test]
    fn failed_restore_keeps_recovery_state() {
        let db = db();
        assert!(restore_with(&db, || Ok(snapshot("127.0.0.1")), |_| Err("denied".into())).is_err());
        assert_eq!(
            SettingsRepository::new(&db).get(OWNED).unwrap().as_deref(),
            Some("1")
        );
        assert!(SettingsRepository::new(&db)
            .get(PREVIOUS)
            .unwrap()
            .is_some());
    }
    #[test]
    fn restores_custom_owned_port_but_not_another_port() {
        let db = db();
        SettingsRepository::new(&db)
            .set("sysproxy.port", "9000")
            .unwrap();
        let mut current = snapshot("127.0.0.1");
        current.port = 9000;
        restore_with(
            &db,
            || Ok(current),
            |p| {
                assert_eq!(*p, snapshot("original.proxy"));
                Ok(())
            },
        )
        .unwrap();
        let db = self::db();
        SettingsRepository::new(&db)
            .set("sysproxy.port", "9000")
            .unwrap();
        restore_with(
            &db,
            || Ok(snapshot("127.0.0.1")),
            |_| panic!("other port is external"),
        )
        .unwrap();
    }
}

pub fn is_owned(db: &Database) -> Result<bool, String> {
    let repo = SettingsRepository::new(db);
    if repo.get(OWNED).map_err(|e| e.to_string())?.as_deref() != Some("1") {
        return Ok(false);
    }
    let port = repo
        .get("sysproxy.port")
        .map_err(|e| e.to_string())?
        .map(|p| p.parse::<u16>().map_err(|e| e.to_string()))
        .transpose()?
        .unwrap_or(7890);
    Ok(read_snapshot()?.is_owned_endpoint(port))
}

/// 连接时是否自动接管系统代理（默认开启）。
///
/// 代理客户端「连接」的语义就是让流量走本程序；只起内核不改系统代理时，
/// 用户看到的是"连上了但还是上不了网"（系统代理仍指向别的客户端）。
pub fn auto_on_connect(db: &Database) -> bool {
    SettingsRepository::new(db)
        .get(AUTO)
        .ok()
        .flatten()
        .map(|value| value != "0")
        .unwrap_or(true)
}

/// 记录用户对系统代理的偏好：手动关闭后，下次连接不再自动接管。
pub fn set_auto_on_connect(db: &Database, enabled: bool) -> Result<(), String> {
    SettingsRepository::new(db)
        .set(AUTO, if enabled { "1" } else { "0" })
        .map_err(|e| e.to_string())
}

pub fn read_system_proxy() -> Result<sysproxy::Sysproxy, String> {
    let p = read_snapshot()?;
    Ok(sysproxy::Sysproxy {
        enable: p.enable,
        host: p.host,
        port: p.port,
        bypass: p.bypass,
    })
}

#[cfg(windows)]
const INTERNET_SETTINGS: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

#[cfg(windows)]
fn read_snapshot() -> Result<Snapshot, String> {
    use winreg::{enums::*, RegKey};
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(INTERNET_SETTINGS)
        .map_err(|e| e.to_string())?;
    fn optional<T: winreg::types::FromRegValue + Default>(
        key: &RegKey,
        name: &str,
    ) -> Result<T, String> {
        match key.get_value(name) {
            Ok(value) => Ok(value),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
            Err(e) => Err(e.to_string()),
        }
    }
    Ok(from_raw(
        optional::<u32>(&key, "ProxyEnable")? != 0,
        optional(&key, "ProxyServer")?,
        optional(&key, "ProxyOverride")?,
    ))
}

fn from_raw(enable: bool, server: String, bypass: String) -> Snapshot {
    // 非单一 IP:端口作为外部代理展示，保留原始配置供完整恢复。
    let (host, port) = server
        .parse::<std::net::SocketAddr>()
        .map(|addr| (addr.ip().to_string(), addr.port()))
        .unwrap_or_else(|_| (server.clone(), 0));
    Snapshot {
        enable,
        host,
        port,
        bypass,
        raw_server: Some(server),
    }
}

#[cfg(not(windows))]
fn read_snapshot() -> Result<Snapshot, String> {
    sysproxy::Sysproxy::get_system_proxy()
        .map(Snapshot::from)
        .map_err(|e| e.to_string())
}

#[cfg(windows)]
fn apply_raw(enable: bool, server: &str, bypass: &str) -> Result<(), String> {
    use winreg::{enums::*, RegKey};
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(INTERNET_SETTINGS, KEY_SET_VALUE)
        .map_err(|e| e.to_string())?;
    key.set_value("ProxyServer", &server)
        .map_err(|e| e.to_string())?;
    key.set_value("ProxyOverride", &bypass)
        .map_err(|e| e.to_string())?;
    key.set_value("ProxyEnable", &u32::from(enable))
        .map_err(|e| e.to_string())?;
    #[link(name = "wininet")]
    extern "system" {
        fn InternetSetOptionW(
            handle: *mut std::ffi::c_void,
            option: u32,
            buffer: *mut std::ffi::c_void,
            length: u32,
        ) -> i32;
    }
    // 返回 0 表示失败：浏览器不会刷新代理设置，报错而不是假装成功。
    let ok1 = unsafe { InternetSetOptionW(std::ptr::null_mut(), 39, std::ptr::null_mut(), 0) };
    let ok2 = unsafe { InternetSetOptionW(std::ptr::null_mut(), 37, std::ptr::null_mut(), 0) };
    if ok1 == 0 || ok2 == 0 {
        return Err("通知系统代理变更失败（InternetSetOptionW 返回 0），浏览器可能不刷新".into());
    }
    Ok(())
}

#[cfg(test)]
mod compatibility_tests {
    use super::*;
    #[test]
    fn protocol_specific_and_empty_settings_are_readable_and_preserved() {
        for server in [
            "",
            "http=127.0.0.1:2080;https=127.0.0.1:2080",
            "proxy.example.com:8080",
        ] {
            let p = from_raw(false, server.into(), "<local>".into());
            assert!(!p.is_owned_endpoint(2080));
            let restored: Snapshot =
                serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
            assert_eq!(restored.raw_server.as_deref(), Some(server));
        }
        assert!(from_raw(true, "127.0.0.1:9000".into(), String::new()).is_owned_endpoint(9000));
    }
    #[cfg(windows)]
    fn lock_system_proxy_test() -> std::fs::File {
        use std::fs::OpenOptions;
        use std::os::windows::fs::OpenOptionsExt;
        let path = std::env::temp_dir().join("vane-sysproxy-test.lock");
        let started = std::time::Instant::now();
        loop {
            match OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .share_mode(0)
                .open(&path)
            {
                Ok(file) => return file,
                Err(_) if started.elapsed() < std::time::Duration::from_secs(30) => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(error) => panic!("等待系统代理测试锁失败: {error}"),
            }
        }
    }

    #[test]
    #[cfg(windows)]
    fn reads_current_windows_settings_without_modifying_them() {
        read_system_proxy().unwrap();
    }

    /// 真实 WinINET：接管后恢复必须回到接管前快照，失败路径也不得留下本应用代理。
    #[test]
    #[cfg(windows)]
    fn windows_enable_then_restore_returns_to_previous_system_proxy() {
        let _lock = lock_system_proxy_test();
        struct RestoreGuard {
            db: Database,
            original: sysproxy::Sysproxy,
        }
        impl Drop for RestoreGuard {
            fn drop(&mut self) {
                let _ = restore(&self.db);
                let _ = self.original.set_system_proxy();
            }
        }

        let original = read_system_proxy().expect("读取当前系统代理");
        let db = Database::open(":memory:").unwrap();
        let _guard = RestoreGuard {
            db,
            original: original.clone(),
        };
        let port = 17991;
        enable(&_guard.db, "localhost", port).expect("接管系统代理");
        let owned = read_system_proxy().expect("读取接管后的系统代理");
        assert!(owned.enable, "接管后系统代理应开启");
        assert_eq!(owned.host, "127.0.0.1");
        assert_eq!(owned.port, port);
        restore(&_guard.db).expect("恢复系统代理");
        let after = read_system_proxy().expect("读取恢复后的系统代理");
        assert_eq!(after.enable, original.enable);
        assert_eq!(after.host, original.host);
        assert_eq!(after.port, original.port);
        assert_eq!(after.bypass, original.bypass);
        assert!(
            !is_owned(&_guard.db).unwrap_or(true),
            "恢复后不得再标记为本应用接管"
        );
    }
}

//! `proxy_watch` 的单元测试镜像（见 README「测试门禁」）。
//!
//! `crates/app/Cargo.toml` 里 `[lib] test = false`，lib 的 `#[cfg(test)]`
//! 不会被执行，必须通过 `#[path]` 镜像进集成测试。

#[allow(dead_code)]
#[path = "../src/legacy_layout.rs"]
mod legacy_layout;
#[allow(dead_code)]
#[path = "../src/proxy_settings.rs"]
mod proxy_settings;
#[allow(dead_code)]
#[path = "../src/proxy_watch.rs"]
mod proxy_watch;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use vane_storage::settings::SettingsRepository;
use vane_storage::Database;

fn sandbox(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "vane-proxy-watch-bin-{}-{}-{tag}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn wait_timeout(child: &mut Child, timeout: Duration) -> std::process::ExitStatus {
    let started = Instant::now();
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return status;
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            panic!("监视子进程超时未退出");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn spawn_vane_watch(data_dir: &Path) -> (Child, std::process::ChildStdin) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_vane-app"));
    cmd.arg("--proxy-watch")
        .env("VANE_DATA_DIR", data_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().unwrap();
    let stdin = child.stdin.take().unwrap();
    (child, stdin)
}

#[test]
fn vane_binary_disarm_exits_without_opening_gui() {
    if std::env::var_os("VANE_PROXY_WATCH_TEST_CHILD").is_some() {
        return;
    }
    let dir = sandbox("bin-disarm");
    let db = Database::open(dir.join("vane.db").to_str().unwrap()).unwrap();
    SettingsRepository::new(&db)
        .set("sysproxy.owned", "1")
        .unwrap();
    drop(db);
    let (mut child, mut stdin) = spawn_vane_watch(&dir);
    stdin.write_all(b"DISARM\n").unwrap();
    drop(stdin);
    let status = wait_timeout(&mut child, Duration::from_secs(8));
    assert!(status.success());
    let db = Database::open(dir.join("vane.db").to_str().unwrap()).unwrap();
    assert_eq!(
        SettingsRepository::new(&db)
            .get("sysproxy.owned")
            .unwrap()
            .as_deref(),
        Some("1"),
        "DISARM 后真实 --proxy-watch 进程不得清掉接管标记"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn vane_binary_eof_without_owned_proxy_exits() {
    if std::env::var_os("VANE_PROXY_WATCH_TEST_CHILD").is_some() {
        return;
    }
    let dir = sandbox("bin-eof");
    let _ = Database::open(dir.join("vane.db").to_str().unwrap()).unwrap();
    let (mut child, stdin) = spawn_vane_watch(&dir);
    drop(stdin);
    let status = wait_timeout(&mut child, Duration::from_secs(8));
    assert!(status.success());
    let _ = std::fs::remove_dir_all(&dir);
}

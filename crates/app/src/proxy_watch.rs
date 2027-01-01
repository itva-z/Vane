//! 系统代理监视子进程：主进程被强杀或崩溃时立刻恢复接管前快照。
//!
//! 监视进程不能进随主进程一起结束的 Job Object，否则来不及恢复。
//! 正常断开先恢复代理再写 DISARM，避免解除后、恢复前崩溃留下死端口。

use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use vane_storage::Database;

const ARG: &str = "--proxy-watch";
const DISARM: &[u8] = b"DISARM\n";
const STDIN_LIMIT: u64 = 256;
const DISARM_WAIT: Duration = Duration::from_secs(2);

struct WatchChild {
    child: Child,
    stdin: Option<ChildStdin>,
}

static WATCH: Mutex<Option<WatchChild>> = Mutex::new(None);

fn watch_slot() -> std::sync::MutexGuard<'static, Option<WatchChild>> {
    WATCH
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn run_if_requested() -> bool {
    if !std::env::args().any(|arg| arg == ARG) {
        return false;
    }
    run_child(std::io::stdin(), restore_owned_snapshot);
    true
}

fn run_child(reader: impl Read, restore: impl FnOnce()) {
    if stdin_disarmed(reader) {
        return;
    }
    restore();
}

fn stdin_disarmed(reader: impl Read) -> bool {
    let mut buf = Vec::new();
    let _ = reader.take(STDIN_LIMIT).read_to_end(&mut buf);
    is_disarm_token(&buf)
}

fn is_disarm_token(buf: &[u8]) -> bool {
    std::str::from_utf8(buf)
        .map(|text| text.trim() == "DISARM")
        .unwrap_or(false)
}

fn restore_owned_snapshot() {
    let data = crate::legacy_layout::data_root();
    let path = crate::legacy_layout::db_path(&data);
    let Ok(db) = Database::open(&path.to_string_lossy()) else {
        return;
    };
    let _ = crate::proxy_settings::restore(&db);
}

pub fn enable(db: &Database, bypass: &str, port: u16) -> Result<(), String> {
    crate::proxy_settings::enable(db, bypass, port)?;
    arm_best_effort();
    Ok(())
}

pub fn restore(db: &Database) -> Result<(), String> {
    let result = crate::proxy_settings::restore(db);
    if result.is_ok() {
        disarm();
    }
    result
}

pub fn arm_best_effort() {
    if let Err(error) = arm_with(spawn_watcher) {
        tracing::warn!("系统代理监视进程未能启动: {error}");
    }
}

fn arm_with(spawn: impl FnOnce() -> Result<WatchChild, String>) -> Result<(), String> {
    let mut slot = watch_slot();
    if let Some(existing) = slot.as_mut() {
        if child_alive(&mut existing.child) {
            return Ok(());
        }
        reap(slot.take());
    }
    *slot = Some(spawn()?);
    Ok(())
}

pub fn disarm() {
    let mut slot = watch_slot();
    let Some(mut watch) = slot.take() else {
        return;
    };
    if let Some(mut stdin) = watch.stdin.take() {
        let _ = stdin.write_all(DISARM);
        let _ = stdin.flush();
    }
    wait_or_kill(&mut watch.child);
}

fn spawn_watcher() -> Result<WatchChild, String> {
    let exe = std::env::current_exe().map_err(|e| format!("定位主程序失败: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.arg(ARG)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动系统代理监视进程失败: {e}"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "系统代理监视进程缺少 stdin 管道".to_string())?;
    Ok(WatchChild {
        child,
        stdin: Some(stdin),
    })
}

fn child_alive(child: &mut Child) -> bool {
    matches!(child.try_wait(), Ok(None))
}

fn wait_or_kill(child: &mut Child) {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if started.elapsed() < DISARM_WAIT => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

fn reap(watch: Option<WatchChild>) {
    if let Some(mut watch) = watch {
        let _ = watch.child.kill();
        let _ = watch.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use vane_storage::settings::SettingsRepository;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn test_guard() -> std::sync::MutexGuard<'static, ()> {
        disarm();
        TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn sandbox(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vane-proxy-watch-{}-{}-{tag}",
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

    #[test]
    fn child_process_disarm_and_crash_paths() {
        if std::env::var_os("VANE_PROXY_WATCH_TEST_CHILD").is_none() {
            return;
        }
        let restore_flag = std::env::var_os("VANE_PROXY_WATCH_RESTORE_FLAG");
        run_child(std::io::stdin(), || {
            if let Some(path) = restore_flag {
                let _ = std::fs::write(path, b"restored");
            }
        });
        std::process::exit(0);
    }

    fn spawn_test_child(flag: &Path) -> WatchChild {
        let exe = std::env::current_exe().unwrap();
        let mut cmd = Command::new(exe);
        cmd.args([
            "--exact",
            "proxy_watch::tests::child_process_disarm_and_crash_paths",
            "--nocapture",
        ])
        .env("VANE_PROXY_WATCH_TEST_CHILD", "1")
        .env("VANE_PROXY_WATCH_RESTORE_FLAG", flag)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        WatchChild {
            child,
            stdin: Some(stdin),
        }
    }

    fn spawn_test_child_result() -> Result<WatchChild, String> {
        let flag = sandbox("waiter").join("restored");
        Ok(spawn_test_child(&flag))
    }

    #[test]
    fn disarm_token_skips_restore() {
        let restored = AtomicUsize::new(0);
        run_child(Cursor::new(b"DISARM\n"), || {
            restored.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(restored.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn unexpected_eof_runs_restore() {
        let restored = AtomicUsize::new(0);
        run_child(Cursor::new(Vec::<u8>::new()), || {
            restored.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(restored.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn crash_restore_reuses_owned_snapshot_and_skips_external_change() {
        let db = Database::open(":memory:").unwrap();
        let repo = SettingsRepository::new(&db);
        repo.set("sysproxy.owned", "1").unwrap();
        repo.set(
            "sysproxy.previous",
            r#"{"enable":true,"host":"original.proxy","port":7890,"bypass":"local"}"#,
        )
        .unwrap();

        let applied = AtomicUsize::new(0);
        run_child(Cursor::new(Vec::<u8>::new()), || {
            crate::proxy_settings::restore_with(
                &db,
                || {
                    Ok(crate::proxy_settings::Snapshot {
                        enable: true,
                        host: "127.0.0.1".into(),
                        port: 7890,
                        bypass: "local".into(),
                        raw_server: None,
                    })
                },
                |_| {
                    applied.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .unwrap();
        });
        assert_eq!(applied.load(Ordering::SeqCst), 1);
        assert_eq!(repo.get("sysproxy.owned").unwrap(), None);

        repo.set("sysproxy.owned", "1").unwrap();
        repo.set(
            "sysproxy.previous",
            r#"{"enable":true,"host":"original.proxy","port":7890,"bypass":"local"}"#,
        )
        .unwrap();
        run_child(Cursor::new(Vec::<u8>::new()), || {
            crate::proxy_settings::restore_with(
                &db,
                || {
                    Ok(crate::proxy_settings::Snapshot {
                        enable: true,
                        host: "external.proxy".into(),
                        port: 7890,
                        bypass: "local".into(),
                        raw_server: None,
                    })
                },
                |_| panic!("must not overwrite external proxy"),
            )
            .unwrap();
        });
        assert_eq!(repo.get("sysproxy.owned").unwrap(), None);
    }

    #[test]
    fn repeated_arm_keeps_a_single_watcher_and_spawn_failure_is_non_fatal() {
        if std::env::var_os("VANE_PROXY_WATCH_TEST_CHILD").is_some() {
            return;
        }
        let _guard = test_guard();
        let first = spawn_test_child_result().unwrap();
        let pid = first.child.id();
        *watch_slot() = Some(first);
        arm_with(spawn_test_child_result).unwrap();
        assert_eq!(watch_slot().as_ref().unwrap().child.id(), pid);

        disarm();
        assert!(watch_slot().is_none());

        arm_with(spawn_test_child_result).unwrap();
        assert!(watch_slot().is_some());
        disarm();

        let failed = arm_with(|| Err("spawn failed".into()));
        assert!(failed.is_err());
        assert!(watch_slot().is_none());
        let _ = arm_with(|| Err("spawn failed".into()));
        assert!(watch_slot().is_none());
    }

    #[test]
    fn subprocess_disarm_then_close_does_not_restore() {
        if std::env::var_os("VANE_PROXY_WATCH_TEST_CHILD").is_some() {
            return;
        }
        let dir = sandbox("disarm");
        let flag = dir.join("restored");
        let mut watch = spawn_test_child(&flag);
        watch.stdin.take().unwrap().write_all(DISARM).unwrap();
        let status = wait_timeout(&mut watch.child, Duration::from_secs(5));
        assert!(status.success());
        assert!(!flag.exists(), "收到 DISARM 后不得恢复代理");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn subprocess_eof_without_disarm_restores() {
        if std::env::var_os("VANE_PROXY_WATCH_TEST_CHILD").is_some() {
            return;
        }
        let dir = sandbox("eof");
        let flag = dir.join("restored");
        let mut watch = spawn_test_child(&flag);
        drop(watch.stdin.take());
        let status = wait_timeout(&mut watch.child, Duration::from_secs(5));
        assert!(status.success());
        assert_eq!(std::fs::read(&flag).unwrap(), b"restored");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

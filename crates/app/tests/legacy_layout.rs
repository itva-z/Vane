//! 旧版磁盘布局迁移的集成测试（app lib 单测二进制受 WebView2 链接限制无法启动）。
#[allow(dead_code)]
#[path = "../src/legacy_layout.rs"]
mod legacy_layout;

use std::fs;
use std::path::PathBuf;

fn sandbox(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("vane-legacy-layout-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn adopts_legacy_dir_and_db_files() {
    let base = sandbox("adopt");
    let legacy = base.join("myProxy");
    let root = base.join("Vane");
    fs::create_dir_all(legacy.join("configs")).unwrap();
    fs::write(legacy.join("configs").join("mihomo-current.json"), b"{}").unwrap();
    for suffix in ["", "-shm", "-wal"] {
        fs::write(legacy.join(format!("myproxy.db{suffix}")), b"x").unwrap();
    }

    assert!(legacy_layout::adopt(&legacy, &root).unwrap());

    assert!(!legacy.exists(), "旧目录应已改名");
    assert_eq!(
        fs::read(root.join("configs").join("mihomo-current.json")).unwrap(),
        b"{}"
    );
    for suffix in ["", "-shm", "-wal"] {
        assert!(
            root.join(format!("vane.db{suffix}")).exists(),
            "缺少 vane.db{suffix}"
        );
        assert!(!root.join(format!("myproxy.db{suffix}")).exists());
    }
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn keeps_existing_new_dir_untouched() {
    let base = sandbox("occupied");
    let legacy = base.join("myProxy");
    let root = base.join("Vane");
    fs::create_dir_all(&legacy).unwrap();
    fs::write(legacy.join("myproxy.db"), b"old").unwrap();
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("vane.db"), b"new").unwrap();

    assert!(!legacy_layout::adopt(&legacy, &root).unwrap());

    assert_eq!(fs::read(root.join("vane.db")).unwrap(), b"new");
    assert_eq!(fs::read(legacy.join("myproxy.db")).unwrap(), b"old");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn no_legacy_dir_is_noop() {
    let base = sandbox("absent");
    let root = base.join("Vane");

    assert!(!legacy_layout::adopt(&base.join("myProxy"), &root).unwrap());

    assert!(!root.exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn db_path_falls_back_to_legacy_file() {
    let base = sandbox("db");
    fs::write(base.join("myproxy.db"), b"old").unwrap();

    assert_eq!(legacy_layout::db_path(&base), base.join("myproxy.db"));

    fs::write(base.join("vane.db"), b"new").unwrap();
    assert_eq!(legacy_layout::db_path(&base), base.join("vane.db"));
    let _ = fs::remove_dir_all(&base);
}

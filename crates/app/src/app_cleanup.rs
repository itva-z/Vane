//! 单文件包解压目录的清理。
//!
//! 每个版本的安装包解压到 `%LOCALAPPDATA%\Vane\app\<内容哈希>`。新版启动时把同级
//! 的旧目录删掉，避免每发一次版本就在磁盘上多留一份 100MB 以上的副本。
//! 只有当前进程确实从该目录下运行时才动手，zip 解压或开发构建运行不受影响。

use std::path::{Path, PathBuf};

fn local_appdata() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
}

fn install_root(base: &Path) -> PathBuf {
    base.join("Vane").join("app")
}

/// 当前运行目录是否位于 `root` 之下（即由单文件包解压而来）。
pub fn is_managed_install(root: &Path, current: &Path) -> bool {
    current.parent() == Some(root)
}

/// `root` 下除 `current` 之外的子目录。文件与 `current` 本身不计入。
pub fn stale_dirs(root: &Path, current: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.path())
        .filter(|path| path != current)
        .collect()
}

/// 删除旧目录；被占用或权限不足的目录跳过，返回删除成功的个数。
pub fn remove_stale(root: &Path, current: &Path) -> usize {
    let mut removed = 0;
    for path in stale_dirs(root, current) {
        match std::fs::remove_dir_all(&path) {
            Ok(()) => removed += 1,
            Err(error) => {
                tracing::warn!(target: "cleanup", "清理旧版本目录失败 {}: {error}", path.display());
            }
        }
    }
    removed
}

/// 启动时调用：清理与当前实例同级的旧版本目录。
pub fn cleanup_current_install() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(current) = exe.parent() else {
        return;
    };
    let Some(root) = local_appdata().map(|base| install_root(&base)) else {
        return;
    };
    if !is_managed_install(&root, current) {
        return;
    }
    let removed = remove_stale(&root, current);
    if removed > 0 {
        tracing::info!("已清理 {removed} 个旧版本解压目录");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_dir(root: &Path, name: &str) -> PathBuf {
        let path = root.join(name);
        std::fs::create_dir_all(path.join("kernels")).unwrap();
        std::fs::write(path.join("Vane.exe"), b"exe").unwrap();
        path
    }

    #[test]
    fn lists_siblings_except_current() {
        let dir = tempfile::tempdir().unwrap();
        let current = make_dir(dir.path(), "current");
        make_dir(dir.path(), "old-a");
        make_dir(dir.path(), "old-b");
        std::fs::write(dir.path().join("keep.txt"), b"x").unwrap();

        let mut stale: Vec<String> = stale_dirs(dir.path(), &current)
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        stale.sort();
        assert_eq!(stale, vec!["old-a", "old-b"]);
    }

    #[test]
    fn removes_stale_and_keeps_current() {
        let dir = tempfile::tempdir().unwrap();
        let current = make_dir(dir.path(), "current");
        make_dir(dir.path(), "old-a");

        assert_eq!(remove_stale(dir.path(), &current), 1);
        assert!(current.join("Vane.exe").is_file());
        assert!(!dir.path().join("old-a").exists());
    }

    #[test]
    fn ignores_unmanaged_install() {
        let root = Path::new(r"C:\Users\me\AppData\Local\Vane\app");
        assert!(is_managed_install(
            root,
            Path::new(r"C:\Users\me\AppData\Local\Vane\app\abc")
        ));
        assert!(!is_managed_install(root, Path::new(r"C:\Apps\Vane")));
        assert!(!is_managed_install(root, root));
    }
}

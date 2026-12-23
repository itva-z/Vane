//! 内核二进制路径的信任边界。
//!
//! `kernels` 表的 `bin_path` 最终会直接交给 `Command::new` 执行，而该表可以
//! 被外部写入整表替换（或数据库被直接编辑）。只判断「文件存在」挡不住把启动
//! 路径指向任意可执行文件，因此启动前要求路径满足下列任一条件：
//!
//! 1. 与本程序自己定位到的内核（[`crate::state::locate_kernel`]）是同一个文件；
//! 2. 位于受信任根目录（安装目录下的 `kernels/`）之内。
//!
//! 开发态可执行文件在 `target/<profile>/`，内核在仓库根 `kernels/`，靠条件 1 覆盖。

use std::path::{Component, Path, PathBuf};

/// 受信任的内核根目录：当前可执行文件同级的 `kernels/`。
///
/// 安装/便携布局下内核就在这里；开发态该目录通常不存在，此时只有
/// [`crate::state::locate_kernel`] 的结果会被接受。
pub fn trusted_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            roots.push(dir.join("kernels"));
        }
    }
    roots
}

/// 判断内核路径是否可信。
///
/// `located` 是本程序自己定位到的内核（`None` 表示没找到）；`roots` 是允许的
/// 安装目录。路径必须真实存在，且规范化后落在某个根目录内或与 `located` 相同。
pub fn is_trusted(bin: &Path, located: Option<&Path>, roots: &[PathBuf]) -> bool {
    let Some(bin) = normalize(bin) else {
        return false;
    };
    if !bin.is_file() {
        return false;
    }
    if let Some(located) = located {
        if normalize(located).as_deref() == Some(bin.as_path()) {
            return true;
        }
    }
    roots.iter().any(|root| is_within(&bin, root))
}

/// `child` 是否严格位于 `root` 之内。
///
/// 按路径分量比较，避免 `C:\Vane-evil` 命中根目录 `C:\Vane`。
pub fn is_within(child: &Path, root: &Path) -> bool {
    let (Some(child), Some(root)) = (normalize(child), normalize(root)) else {
        return false;
    };
    let mut child_parts = child.components();
    for root_part in root.components() {
        match child_parts.next() {
            Some(part) if component_eq(part, root_part) => {}
            _ => return false,
        }
    }
    // 必须比根目录更深：根目录自身不算「位于其内」。
    child_parts.next().is_some()
}

/// 规范化：解析 `.`/`..`、符号链接与 8.3 短名。失败（不存在）返回 `None`。
fn normalize(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

/// Windows 路径不区分大小写；规范化后的磁盘大小写可能与记录不同。
fn component_eq(a: Component<'_>, b: Component<'_>) -> bool {
    let (a, b) = (a.as_os_str(), b.as_os_str());
    if cfg!(windows) {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// 独立临时目录；调用方负责清理。
    fn sandbox(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("vane-kernel-path-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn is_within_ignores_sibling_with_common_prefix() {
        let root = sandbox("prefix");
        let inside = root.join("kernels");
        let sibling = root.join("kernels-evil");
        fs::create_dir_all(&inside).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        let exe = inside.join("mihomo.exe");
        fs::write(&exe, b"x").unwrap();
        let evil = sibling.join("mihomo.exe");
        fs::write(&evil, b"x").unwrap();

        assert!(is_within(&exe, &inside), "同一目录内的文件应通过");
        assert!(!is_within(&evil, &inside), "同名前缀的兄弟目录不应通过");
        assert!(!is_within(&inside, &inside), "根目录自身不算位于其内");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn is_trusted_accepts_root_and_located() {
        let root = sandbox("accept");
        let install = root.join("kernels");
        fs::create_dir_all(&install).unwrap();
        let packaged = install.join("mihomo.exe");
        fs::write(&packaged, b"x").unwrap();
        // 开发态：内核在仓库里，不在可执行文件同级。
        let dev = root.join("repo").join("kernels");
        fs::create_dir_all(&dev).unwrap();
        let dev_bin = dev.join("mihomo.exe");
        fs::write(&dev_bin, b"x").unwrap();

        assert!(is_trusted(&packaged, None, std::slice::from_ref(&install)));
        assert!(
            is_trusted(&dev_bin, Some(&dev_bin), std::slice::from_ref(&install)),
            "与 locate_kernel 结果一致时应接受（开发态）"
        );
        assert!(
            !is_trusted(&dev_bin, None, std::slice::from_ref(&install)),
            "根目录之外、且无法定位时应拒绝"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn trusted_roots_are_exe_sibling_kernels_dir() {
        let roots = trusted_roots();
        assert!(!roots.is_empty(), "应至少给出可执行文件同级的 kernels/");
        for root in &roots {
            assert_eq!(root.file_name().and_then(|n| n.to_str()), Some("kernels"));
        }
    }

    #[test]
    fn is_trusted_rejects_missing_and_foreign_paths() {
        let root = sandbox("reject");
        let install = root.join("kernels");
        fs::create_dir_all(&install).unwrap();
        let foreign = root.join("evil.exe");
        fs::write(&foreign, b"x").unwrap();

        assert!(!is_trusted(&foreign, None, std::slice::from_ref(&install)));
        assert!(!is_trusted(
            &install.join("missing.exe"),
            None,
            std::slice::from_ref(&install)
        ));
        let _ = fs::remove_dir_all(&root);
    }
}

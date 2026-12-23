//! 旧版（myProxy）磁盘布局并入 Vane 布局。
//!
//! 数据目录与库文件都已改名。旧目录整体改名而不是复制，避免同一份凭据在两处并存。

use std::path::{Path, PathBuf};

pub const DATA_DIR_NAME: &str = "Vane";
pub const LEGACY_DATA_DIR_NAME: &str = "myProxy";
pub const DB_FILE_NAME: &str = "vane.db";
pub const LEGACY_DB_FILE_NAME: &str = "myproxy.db";
const WAL_SUFFIXES: [&str; 3] = ["", "-shm", "-wal"];

/// 新目录不存在而旧目录存在时，把旧目录整体改名为新目录，并同步改名库与 WAL 边车文件。
pub fn adopt(legacy: &Path, root: &Path) -> std::io::Result<bool> {
    if root.exists() || !legacy.exists() {
        return Ok(false);
    }
    std::fs::rename(legacy, root)?;
    for suffix in WAL_SUFFIXES {
        let from = root.join(format!("{LEGACY_DB_FILE_NAME}{suffix}"));
        if from.exists() {
            std::fs::rename(&from, root.join(format!("{DB_FILE_NAME}{suffix}")))?;
        }
    }
    Ok(true)
}

/// 库文件路径：目录改名失败时继续沿用旧目录里的旧库，避免在用户不知情时打开一个空库。
pub fn db_path(data_dir: &Path) -> PathBuf {
    let legacy = data_dir.join(LEGACY_DB_FILE_NAME);
    if !data_dir.join(DB_FILE_NAME).exists() && legacy.exists() {
        return legacy;
    }
    data_dir.join(DB_FILE_NAME)
}

/// 数据目录：默认 `%APPDATA%\Vane`，可用 VANE_DATA_DIR 覆盖。
pub fn data_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("VANE_DATA_DIR") {
        return PathBuf::from(dir);
    }
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let root = base.join(DATA_DIR_NAME);
    let legacy = base.join(LEGACY_DATA_DIR_NAME);
    if adopt(&legacy, &root).is_err() && legacy.exists() {
        return legacy;
    }
    root
}

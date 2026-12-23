//! 运行时残留文件清理：正常停止与崩溃/强杀后的下次启动共用。
//!
//! `runtime-config.yaml` 是诊断页「当前生效配置」的数据源（已脱敏）。正常停止时
//! 应删除；进程被强杀时不会走停止流程，必须在下次启动时主动清掉，避免诊断页
//! 展示上一份配置、或让用户误以为它仍在生效。

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

/// 内核实际加载配置的脱敏副本，位于 `<数据目录>/configs/`。
pub(crate) const RUNTIME_CONFIG_FILE: &str = "runtime-config.yaml";

/// 准备 mihomo 的工作目录；不可写的旧缓存不是业务数据，可以隔离后重建。
///
/// 返回被隔离的旧缓存路径。目录本身不可写时返回错误，由自检页给出处理方向。
pub(crate) fn prepare_kernel_cache(data_dir: &Path) -> Result<Option<PathBuf>, String> {
    let configs = data_dir.join("configs");
    std::fs::create_dir_all(&configs).map_err(|error| format!("创建内核配置目录失败: {error}"))?;
    probe_configs_writable(&configs)?;
    let cache = configs.join("cache.db");
    if !cache.exists() {
        return Ok(None);
    }
    if OpenOptions::new().write(true).open(&cache).is_ok() {
        return Ok(None);
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let quarantined = configs.join(format!("cache.db.unwritable-{stamp}"));
    std::fs::rename(&cache, &quarantined)
        .map_err(|error| format!("隔离不可写的内核缓存失败: {error}"))?;
    for suffix in ["-wal", "-shm"] {
        let sidecar = configs.join(format!("cache.db{suffix}"));
        let _ = std::fs::remove_file(sidecar);
    }
    Ok(Some(quarantined))
}

fn probe_configs_writable(configs: &Path) -> Result<(), String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let probe = configs.join(format!(".cache-write-probe-{}-{stamp}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .map_err(|error| format!("内核配置目录不可写: {error}"))?;
    file.write_all(b"ok")
        .map_err(|error| format!("写入内核配置目录失败: {error}"))?;
    drop(file);
    std::fs::remove_file(probe).map_err(|error| format!("清理内核目录探针失败: {error}"))?;
    Ok(())
}

/// 删除上次运行残留
pub(crate) fn remove_runtime_config(data_dir: &Path) {
    let path = data_dir.join("configs").join(RUNTIME_CONFIG_FILE);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!("清理运行时配置失败（{}）: {error}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepares_missing_cache_without_creating_one() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(prepare_kernel_cache(dir.path()).unwrap(), None);
        assert!(dir.path().join("configs").is_dir());
    }

    #[test]
    fn removes_only_runtime_config() {
        let dir = tempfile::tempdir().unwrap();
        let configs = dir.path().join("configs");
        std::fs::create_dir_all(&configs).unwrap();
        std::fs::write(configs.join(RUNTIME_CONFIG_FILE), b"x").unwrap();
        std::fs::write(configs.join("mihomo-current.json"), b"x").unwrap();
        std::fs::write(configs.join("geoip.dat"), b"x").unwrap();

        remove_runtime_config(dir.path());

        assert!(!configs.join(RUNTIME_CONFIG_FILE).exists());
        assert!(configs.join("mihomo-current.json").exists());
        assert!(configs.join("geoip.dat").exists());
        // 重复调用幂等；目录不存在也不报错。
        remove_runtime_config(dir.path());
        remove_runtime_config(&dir.path().join("missing"));
    }
}

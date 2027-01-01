//! 单文件分发包的自解压外壳。
//!
//! 打包脚本用 `VANE_SFX_PAYLOAD` 指向便携包 zip，构建时整包编译进本程序。
//! 运行后解压到 `%LOCALAPPDATA%\Vane\app\<内容哈希>`，再启动其中的 `Vane.exe`；
//! 同一份包重复运行命中已有完整目录，不会重复解压。
//!
//! 解压先写入同级临时目录，校验完整后写入完成标记再原子改名到目标目录。
//! 若上次解压中途被打断，目标目录即使已经出现 `Vane.exe` 也不会被当成可用安装，
//! 下次启动会重新解压。

#![cfg_attr(windows, windows_subsystem = "windows")]

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// 构建期嵌入的便携包；未设置 `VANE_SFX_PAYLOAD` 时为空。
const PAYLOAD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/payload.bin"));
/// 解压完成标记。内容为 payload 的内容哈希，避免把半成品目录当成已安装。
const COMPLETE_MARKER: &str = ".vane-extract-complete";

fn content_tag(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

fn app_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Vane")
        .join("app")
}

fn staging_dir(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|name| format!("{}.partial", name.to_string_lossy()))
        .unwrap_or_else(|| "extract.partial".into());
    dest.with_file_name(name)
}

fn marker_path(dir: &Path) -> PathBuf {
    dir.join(COMPLETE_MARKER)
}

fn is_complete(dest: &Path, tag: &str) -> bool {
    dest.join("Vane.exe").is_file()
        && std::fs::read_to_string(marker_path(dest))
            .map(|text| text.trim() == tag)
            .unwrap_or(false)
}

fn extract(zip_bytes: &[u8], dest: &Path) -> anyhow::Result<()> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes))?;
    std::fs::create_dir_all(dest)?;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let Some(relative) = entry.enclosed_name() else {
            anyhow::bail!("包内路径非法: {}", entry.name());
        };
        let output = dest.join(relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&output)?;
            continue;
        }
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut writer = std::fs::File::create(&output)?;
        std::io::copy(&mut entry, &mut writer)?;
    }
    Ok(())
}

fn verify_staging(staging: &Path) -> anyhow::Result<()> {
    if !staging.join("Vane.exe").is_file() {
        anyhow::bail!("解压结果缺少 Vane.exe");
    }
    Ok(())
}

fn finalize_staging(staging: &Path, dest: &Path, tag: &str) -> anyhow::Result<()> {
    verify_staging(staging)?;
    std::fs::write(marker_path(staging), tag)?;
    if dest.exists() {
        std::fs::remove_dir_all(dest)?;
    }
    std::fs::rename(staging, dest)?;
    Ok(())
}

/// 确保 `dest` 是一份完整解压结果。中断留下的半成品会在下次调用时重建。
fn ensure_extracted(zip_bytes: &[u8], dest: &Path) -> anyhow::Result<()> {
    let tag = content_tag(zip_bytes);
    if is_complete(dest, &tag) {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let staging = staging_dir(dest);
    let _ = std::fs::remove_dir_all(&staging);
    if let Err(error) = extract(zip_bytes, &staging) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    if let Err(error) = finalize_staging(&staging, dest, &tag) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    Ok(())
}

fn run() -> anyhow::Result<()> {
    if PAYLOAD.is_empty() {
        message("安装包缺少内嵌数据，请重新下载");
        return Ok(());
    }
    let dest = app_dir().join(content_tag(PAYLOAD));
    if let Err(error) = ensure_extracted(PAYLOAD, &dest) {
        message(&format!(
            "解压失败：{error:#}\n目标目录：{}",
            dest.display()
        ));
        return Ok(());
    }
    let app = dest.join("Vane.exe");
    if let Err(error) = std::process::Command::new(&app).current_dir(&dest).spawn() {
        message(&format!(
            "启动 Vane.exe 失败：{error}\n路径：{}",
            app.display()
        ));
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let result = std::panic::catch_unwind(run);
    match result {
        Ok(inner) => inner,
        Err(_) => {
            message(&format!(
                "安装包运行失败，请重新下载\n目标目录：{}",
                app_dir().display()
            ));
            Ok(())
        }
    }
}

#[cfg(windows)]
fn message(text: &str) {
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(hwnd: isize, text: *const u16, caption: *const u16, flags: u32) -> i32;
    }
    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(Some(0)).collect()
    }
    let _ = std::panic::catch_unwind(|| unsafe {
        MessageBoxW(
            0,
            wide(text).as_ptr(),
            wide("Vane 安装包").as_ptr(),
            0x0001_0010,
        )
    });
}

#[cfg(not(windows))]
fn message(text: &str) {
    eprintln!("{text}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn sample_zip() -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut bytes));
            writer
                .start_file("Vane.exe", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"exe").unwrap();
            writer
                .start_file("kernels/mihomo.exe", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"kernel").unwrap();
            writer.finish().unwrap();
        }
        bytes
    }

    #[test]
    fn extracts_into_target_dir() {
        let dir = tempfile::tempdir().unwrap();
        extract(&sample_zip(), dir.path()).unwrap();
        assert_eq!(std::fs::read(dir.path().join("Vane.exe")).unwrap(), b"exe");
        assert_eq!(
            std::fs::read(dir.path().join("kernels").join("mihomo.exe")).unwrap(),
            b"kernel"
        );
    }

    #[test]
    fn content_tag_is_stable_and_distinct() {
        let a = sample_zip();
        assert_eq!(content_tag(&a), content_tag(&a));
        assert_ne!(content_tag(&a), content_tag(b"another package"));
    }

    fn zip_with_entry(name: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut bytes));
            writer
                .start_file(name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"x").unwrap();
            writer.finish().unwrap();
        }
        bytes
    }

    fn assert_rejects_entry(name: &str) {
        let bytes = zip_with_entry(name);
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("extract");
        std::fs::create_dir_all(&dest).unwrap();
        assert!(
            extract(&bytes, &dest).is_err(),
            "应拒绝路径穿越条目: {name}"
        );
        assert!(
            ensure_extracted(&bytes, &dest).is_err(),
            "ensure_extracted 应拒绝: {name}"
        );
        assert!(
            !root.path().join("escape.txt").exists(),
            "穿越文件不得落到目标目录之外: {name}"
        );
        assert!(
            !dest.join("escape.txt").exists(),
            "被拒绝的条目不得写入目标目录: {name}"
        );
    }

    #[test]
    fn rejects_traversal_entries() {
        assert_rejects_entry("../escape.txt");
    }

    #[test]
    fn rejects_nested_parent_dir_traversal() {
        assert_rejects_entry("foo/../../escape.txt");
        assert_rejects_entry("nested/../../../../escape.txt");
        assert_rejects_entry("foo/../../../escape.txt");
    }

    #[test]
    fn rejects_absolute_and_root_paths() {
        assert_rejects_entry("/tmp/escape.txt");
        assert_rejects_entry("/escape.txt");
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_drive_and_root_paths() {
        assert_rejects_entry(r"C:\Windows\Temp\escape.txt");
        assert_rejects_entry("C:/Windows/Temp/escape.txt");
        assert_rejects_entry(r"\Windows\escape.txt");
        assert_rejects_entry(r"\\?\C:\escape.txt");
        assert_rejects_entry(r"foo\..\..\escape.txt");
        assert_rejects_entry(r"..\escape.txt");
    }

    #[test]
    fn incomplete_dir_with_vane_exe_is_reextracted() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("install");
        std::fs::create_dir_all(dest.join("kernels")).unwrap();
        std::fs::write(dest.join("Vane.exe"), b"partial").unwrap();
        // 模拟中断：只有 Vane.exe，没有内核，也没有完成标记。
        ensure_extracted(&sample_zip(), &dest).unwrap();
        assert_eq!(std::fs::read(dest.join("Vane.exe")).unwrap(), b"exe");
        assert_eq!(
            std::fs::read(dest.join("kernels").join("mihomo.exe")).unwrap(),
            b"kernel"
        );
        assert!(is_complete(&dest, &content_tag(&sample_zip())));
    }

    #[test]
    fn leftover_partial_staging_is_replaced_on_retry() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("install");
        let staging = staging_dir(&dest);
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("Vane.exe"), b"stale").unwrap();
        ensure_extracted(&sample_zip(), &dest).unwrap();
        assert!(!staging.exists(), "成功后不应留下临时目录");
        assert_eq!(std::fs::read(dest.join("Vane.exe")).unwrap(), b"exe");
        assert!(dest.join("kernels").join("mihomo.exe").is_file());
    }

    #[test]
    fn complete_install_is_left_untouched() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("install");
        let zip = sample_zip();
        ensure_extracted(&zip, &dest).unwrap();
        std::fs::write(dest.join("Vane.exe"), b"kept").unwrap();
        ensure_extracted(&zip, &dest).unwrap();
        assert_eq!(
            std::fs::read(dest.join("Vane.exe")).unwrap(),
            b"kept",
            "已完成的目录不应被再次覆盖"
        );
    }
}

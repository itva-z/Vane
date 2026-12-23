//! 单文件分发包的自解压外壳。
//!
//! 打包脚本用 `VANE_SFX_PAYLOAD` 指向便携包 zip，构建时整包编译进本程序。
//! 运行后解压到 `%LOCALAPPDATA%\Vane\app\<内容哈希>`，再启动其中的 `Vane.exe`；
//! 同一份包重复运行命中已有目录，不会重复解压。

#![cfg_attr(windows, windows_subsystem = "windows")]

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// 构建期嵌入的便携包；未设置 `VANE_SFX_PAYLOAD` 时为空。
const PAYLOAD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/payload.bin"));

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

fn run() -> anyhow::Result<()> {
    if PAYLOAD.is_empty() {
        message("安装包缺少内嵌数据，请重新下载");
        return Ok(());
    }
    let dest = app_dir().join(content_tag(PAYLOAD));
    let app = dest.join("Vane.exe");
    if !app.is_file() {
        if let Err(error) = extract(PAYLOAD, &dest) {
            message(&format!(
                "解压失败：{error:#}\n目标目录：{}",
                dest.display()
            ));
            return Ok(());
        }
    }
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

    #[test]
    fn rejects_traversal_entries() {
        let mut bytes = Vec::new();
        {
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut bytes));
            writer
                .start_file("../escape.txt", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"x").unwrap();
            writer.finish().unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        assert!(extract(&bytes, dir.path()).is_err());
    }
}

//! 应用自更新：从 GitHub Releases 检查新版本、下载并校验便携包、解压到暂存目录。
//!
//! 替换运行中的 EXE 与重启由 app 层完成；本模块只负责网络与归档，
//! 复用内核更新器的 GitHub 请求、断点续传与 SHA-256 校验。

use crate::updater::{
    checksum_asset, download_with_resume, github_get, parse_assets, parse_checksum, verify_sha256,
};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

pub const REPO: &str = "itva-z/Vane";
const USER_AGENT: &str = "Vane-updater";

#[derive(Debug, Clone)]
pub struct Release {
    pub version: String,
    pub tag: String,
    pub page: Option<String>,
    pub asset_name: String,
    pub asset_url: String,
    pub checksum_url: String,
    pub checksum_sidecar: bool,
}

/// 去掉 tag 前缀（`v0.9.0` → `0.9.0`）。
pub fn normalize_tag(tag: &str) -> String {
    let trimmed = tag.trim();
    trimmed
        .strip_prefix(['v', 'V'])
        .unwrap_or(trimmed)
        .trim()
        .to_string()
}

/// 取版本号里的前三段数字，缺失段按 0 补齐；无法解析时返回 None。
pub fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let mut numbers = text
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse::<u64>().ok());
    let major = numbers.next()?;
    let minor = numbers.next().unwrap_or(0);
    let patch = numbers.next().unwrap_or(0);
    Some((major, minor, patch))
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(latest), Some(current)) => latest > current,
        _ => false,
    }
}

/// 更新请求的路由候选：应用自身代理 → 系统代理 → 直连，去重并保持优先级。
pub fn route_plan(own_port: Option<u16>, system_proxy: Option<String>) -> Vec<String> {
    const DIRECT: &str = "direct";
    let mut routes = Vec::new();
    if let Some(port) = own_port {
        routes.push(format!("http://127.0.0.1:{port}"));
    }
    if let Some(raw) = system_proxy {
        let raw = raw.trim();
        if !raw.is_empty() {
            let url = if raw.contains("://") {
                raw.to_string()
            } else {
                format!("http://{raw}")
            };
            if url != DIRECT && !routes.contains(&url) {
                routes.push(url);
            }
        }
    }
    routes.push(DIRECT.to_string());
    routes
}

/// 从 release 资产中挑选 win-x64 便携包（名称须为 `Vane-<版本>-win-x64-*.zip`）。
pub fn pick_package(assets: &[(String, String)]) -> Result<(String, String)> {
    assets
        .iter()
        .find(|(name, _)| {
            let name = name.to_ascii_lowercase();
            name.starts_with("vane-") && name.contains("win-x64") && name.ends_with(".zip")
        })
        .map(|(name, url)| (name.clone(), url.clone()))
        .ok_or_else(|| {
            anyhow::anyhow!("release 中没有 win-x64 便携包（期望 Vane-<版本>-win-x64-*.zip）")
        })
}

/// 查询最新 release；不比当前版本新时返回 None。
pub async fn latest(http: &reqwest::Client, current: &str) -> Result<Option<Release>> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let payload = github_get(http, &url).await?;
    let tag = payload
        .get("tag_name")
        .and_then(|value| value.as_str())
        .context("最新 release 缺少 tag_name")?
        .to_string();
    let version = normalize_tag(&tag);
    if !is_newer(&version, current) {
        return Ok(None);
    }
    let assets = parse_assets(&payload);
    let (asset_name, asset_url) = pick_package(&assets)?;
    let (checksum_url, checksum_sidecar) = checksum_asset(&assets, &asset_url)?;
    Ok(Some(Release {
        version,
        tag,
        page: payload
            .get("html_url")
            .and_then(|value| value.as_str())
            .map(String::from),
        asset_name,
        asset_url,
        checksum_url: checksum_url.to_string(),
        checksum_sidecar,
    }))
}

/// 下载、校验并解压到 `staging_root/<version>`，返回可直接覆盖安装目录的目录。
pub async fn stage(
    http: &reqwest::Client,
    release: &Release,
    staging_root: &Path,
) -> Result<PathBuf> {
    let target = staging_root.join(&release.version);
    if target.exists() {
        std::fs::remove_dir_all(&target).context("清理旧暂存目录失败")?;
    }
    std::fs::create_dir_all(&target).context("创建暂存目录失败")?;
    let download_dir = staging_root.join(".download");
    tokio::fs::create_dir_all(&download_dir).await?;
    let archive = download_dir.join(&release.asset_name);

    download_with_resume(http, &release.asset_url, &archive, 8).await?;
    let checksum_text = http
        .get(&release.checksum_url)
        .header("User-Agent", USER_AGENT)
        .send()
        .await
        .context("下载 SHA-256 校验文件失败")?
        .error_for_status()
        .context("SHA-256 校验文件响应异常")?
        .text()
        .await
        .context("读取 SHA-256 校验文件失败")?;
    let expected = parse_checksum(
        &checksum_text,
        &release.asset_name,
        release.checksum_sidecar,
    )?;

    let archive_for_blocking = archive.clone();
    let target_for_blocking = target.clone();
    tokio::task::spawn_blocking(move || {
        verify_sha256(&archive_for_blocking, &expected)?;
        extract_package(&archive_for_blocking, &target_for_blocking)?;
        let _ = std::fs::remove_file(&archive_for_blocking);
        if !target_for_blocking.join("Vane.exe").is_file() {
            bail!("更新包缺少 Vane.exe，已拒绝安装");
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .map_err(|error| anyhow::anyhow!("解压更新包任务失败: {error}"))??;
    Ok(target)
}

/// 解压整个便携包到 `dest`；条目路径越界时整包拒绝。
pub fn extract_package(archive: &Path, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(archive).context("打开更新包失败")?;
    let mut zip = zip::ZipArchive::new(file).context("读取更新包失败")?;
    std::fs::create_dir_all(dest).context("创建解压目录失败")?;
    let dest = dest.canonicalize().unwrap_or_else(|_| dest.to_path_buf());
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index)?;
        let Some(relative) = entry.enclosed_name() else {
            bail!("更新包条目路径非法: {}", entry.name());
        };
        let output = dest.join(&relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&output)?;
            continue;
        }
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut writer = std::fs::File::create(&output).context("写入解压文件失败")?;
        std::io::copy(&mut entry, &mut writer).context("解压更新包失败")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn asset(name: &str, url: &str) -> (String, String) {
        (name.to_string(), url.to_string())
    }

    #[test]
    fn version_order_and_tag_normalization() {
        assert_eq!(normalize_tag("v0.9.0"), "0.9.0");
        assert_eq!(normalize_tag("V1.2.3 "), "1.2.3");
        assert_eq!(parse_version("0.8.2"), Some((0, 8, 2)));
        assert_eq!(parse_version("v0.9"), Some((0, 9, 0)));
        assert_eq!(parse_version("no-version"), None);
        assert!(is_newer("0.9.0", "0.8.2"));
        assert!(is_newer("0.8.10", "0.8.9"));
        assert!(!is_newer("0.8.2", "0.8.2"));
        assert!(!is_newer("garbage", "0.8.2"));
    }

    #[test]
    fn route_plan_prefers_own_proxy_then_system_then_direct() {
        assert_eq!(
            route_plan(Some(7890), Some("127.0.0.1:2080".into())),
            vec!["http://127.0.0.1:7890", "http://127.0.0.1:2080", "direct"]
        );
        assert_eq!(
            route_plan(Some(7890), Some("http://127.0.0.1:7890".into())),
            vec!["http://127.0.0.1:7890", "direct"],
            "同一代理不得重复"
        );
        assert_eq!(route_plan(None, None), vec!["direct"]);
        assert_eq!(
            route_plan(None, Some("  127.0.0.1:1080 ".into())),
            vec!["http://127.0.0.1:1080", "direct"]
        );
    }

    #[test]
    fn package_selection_requires_windows_portable_zip() {
        let assets = [
            asset(
                "Vane-0.9.0-win-x64-20261223-101010.zip",
                "https://x/pkg.zip",
            ),
            asset(
                "Vane-0.9.0-win-x64-20261223-101010.zip.sha256",
                "https://x/pkg.sha256",
            ),
        ];
        assert_eq!(
            pick_package(&assets).unwrap().0,
            "Vane-0.9.0-win-x64-20261223-101010.zip"
        );
        assert!(pick_package(&[asset("source.tar.gz", "https://x/src")]).is_err());
        assert!(pick_package(&[]).is_err());
    }

    #[test]
    fn extracts_nested_entries_and_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("pkg.zip");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        let options = SimpleFileOptions::default();
        writer.start_file("Vane.exe", options).unwrap();
        writer.write_all(b"binary").unwrap();
        writer.start_file("kernels/mihomo.exe", options).unwrap();
        writer.write_all(b"kernel").unwrap();
        writer.finish().unwrap();

        let dest = dir.path().join("out");
        extract_package(&archive, &dest).unwrap();
        assert_eq!(std::fs::read(dest.join("Vane.exe")).unwrap(), b"binary");
        assert_eq!(
            std::fs::read(dest.join("kernels").join("mihomo.exe")).unwrap(),
            b"kernel"
        );

        let evil = dir.path().join("evil.zip");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&evil).unwrap());
        writer
            .start_file("../escape.txt", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"x").unwrap();
        writer.finish().unwrap();
        let escaped = dir.path().join("out-evil");
        assert!(extract_package(&evil, &escaped).is_err());
        assert!(!dir.path().join("escape.txt").exists());
    }

    #[tokio::test]
    async fn stages_archive_downloaded_from_http() {
        use sha2::{Digest, Sha256};
        let mut zip_bytes = Vec::new();
        {
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut zip_bytes));
            writer
                .start_file("Vane.exe", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"exe").unwrap();
            writer.finish().unwrap();
        }
        let checksum = format!("{:x}  pkg.zip", Sha256::digest(&zip_bytes));
        let (port, server) = spawn_http(vec![
            ("pkg.zip".to_string(), zip_bytes),
            ("pkg.zip.sha256".to_string(), checksum.into_bytes()),
        ]);
        let release = Release {
            version: "0.0.1".to_string(),
            tag: "v0.0.1".to_string(),
            page: None,
            asset_name: "pkg.zip".to_string(),
            asset_url: format!("http://127.0.0.1:{port}/pkg.zip"),
            checksum_url: format!("http://127.0.0.1:{port}/pkg.zip.sha256"),
            checksum_sidecar: true,
        };
        let dir = tempfile::tempdir().unwrap();
        let staged = stage(&reqwest::Client::new(), &release, dir.path())
            .await
            .expect("下载并解压");
        assert_eq!(std::fs::read(staged.join("Vane.exe")).unwrap(), b"exe");
        assert!(!dir.path().join(".download").join("pkg.zip").exists());
        server.join().unwrap();
    }

    fn spawn_http(files: Vec<(String, Vec<u8>)>) -> (u16, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, BufReader, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for _ in 0..files.len() {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                let path = request.split_whitespace().nth(1).unwrap_or("/");
                let name = path.trim_start_matches('/');
                let body = files
                    .iter()
                    .find(|(file, _)| file == name)
                    .map(|(_, bytes)| bytes.clone())
                    .unwrap_or_default();
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(&body).unwrap();
            }
        });
        (port, handle)
    }

    #[tokio::test]
    #[ignore = "需要网络：下载并解压真实 release"]
    async fn stages_published_release() {
        let http = reqwest::Client::new();
        let release = latest(&http, "0.0.1")
            .await
            .expect("查询最新 release 失败")
            .expect("应发现比 0.0.1 新的版本");
        let dir = tempfile::tempdir().unwrap();
        let staged = stage(&http, &release, dir.path())
            .await
            .expect("下载或解压失败");
        assert!(staged.join("Vane.exe").is_file());
        assert!(staged.join("WebView2Loader.dll").is_file());
    }
}

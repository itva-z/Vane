//! 内核更新器（设计文档 §4.5：内核分发与注册——版本检查、下载、提取、落位）。
//!
//! 当前只支持 mihomo 的 GitHub Releases；下载带断点续传与多轮重试
//! （实证：GitHub 对象存储对本环境有间歇性重置，见 M2 下载记录）。

use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 内核 → GitHub 仓库与资产名模式。
fn repo_and_pattern(kernel_id: &str) -> Result<(&'static str, &'static str, &'static str)> {
    Ok(match kernel_id {
        // (repo, 资产名包含, 期望的可执行文件名)
        "mihomo" => ("MetaCubeX/mihomo", "windows-amd64", "mihomo.exe"),
        _ => bail!("不支持的内核: {kernel_id}"),
    })
}

/// 版本固定（历史决策：sing-box 曾固定在 v1.11 稳定线；现只保留 mihomo，恒不固定）。
fn pinned_version_prefix(_kernel_id: &str) -> Option<&'static str> {
    None
}

/// GitHub API GET + JSON 反序列化（统一 User-Agent / 错误处理）。
pub(crate) async fn github_get(http: &reqwest::Client, url: &str) -> Result<serde_json::Value> {
    let v: serde_json::Value = http
        .get(url)
        .header("User-Agent", "Vane/0.1")
        .send()
        .await
        .context("GitHub API 请求失败")?
        .error_for_status()
        .context("GitHub API 返回异常")?
        .json()
        .await
        .context("GitHub API JSON 解析失败")?;
    Ok(v)
}

/// 列出仓库 release 的 tag（前 100 个，新→旧）。
async fn fetch_release_tags(http: &reqwest::Client, repo: &str) -> Result<Vec<String>> {
    let url = format!("https://api.github.com/repos/{repo}/releases?per_page=100");
    let v: serde_json::Value = github_get(http, &url).await?;
    Ok(v.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|r| r.get("tag_name").and_then(|t| t.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default())
}

/// 拉取指定 tag 的 release 资产列表（name, url）。
async fn fetch_tag_assets(
    http: &reqwest::Client,
    repo: &str,
    tag: &str,
) -> Result<Vec<(String, String)>> {
    let url = format!("https://api.github.com/repos/{repo}/releases/tags/{tag}");
    let v: serde_json::Value = github_get(http, &url).await?;
    Ok(parse_assets(&v))
}

/// 从 release JSON 提取资产 (name, url) 列表。
pub(crate) fn parse_assets(v: &serde_json::Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(arr) = v.get("assets").and_then(|a| a.as_array()) {
        for a in arr {
            if let (Some(name), Some(url)) = (
                a.get("name").and_then(|x| x.as_str()),
                a.get("browser_download_url").and_then(|x| x.as_str()),
            ) {
                out.push((name.to_string(), url.to_string()));
            }
        }
    }
    out
}

/// 从 GitHub API 返回的资产列表中挑选合适的 windows-amd64 资产（纯函数，便于测试）。
pub fn pick_asset(assets: &[(String, String)], kernel_id: &str) -> Option<String> {
    let (_, contains, _) = repo_and_pattern(kernel_id).ok()?;
    let contains = contains.to_ascii_lowercase();
    assets
        .iter()
        .find(|(name, _)| {
            let n = name.to_ascii_lowercase();
            n.contains(&contains)
                && n.ends_with(".zip")
                && !n.contains("arm")
                && !n.contains("386")
                && !(kernel_id == "mihomo" && (n.contains("go120") || n.contains("compatible")))
        })
        .map(|(_, url)| url.clone())
        // mihomo 兜底：compatible 版也可用
        .or_else(|| {
            if kernel_id == "mihomo" {
                assets
                    .iter()
                    .find(|(name, _)| {
                        let n = name.to_ascii_lowercase();
                        n.contains("mihomo-windows-amd64") && n.ends_with(".zip")
                    })
                    .map(|(_, url)| url.clone())
            } else {
                None
            }
        })
}

/// Only checksum assets in the archive's release directory are eligible. A dedicated
/// sidecar takes precedence over a shared manifest; missing checksums fail closed.
pub(crate) fn checksum_asset<'a>(
    assets: &'a [(String, String)],
    archive_url: &str,
) -> Result<(&'a str, bool)> {
    let (archive_name, _) = assets
        .iter()
        .find(|(_, url)| url == archive_url)
        .context("下载资产不在 release 列表中")?;
    let directory = |url: &str| url.rsplit_once('/').map(|(dir, _)| dir.to_owned());
    let same_dir = |url: &str| directory(url) == directory(archive_url);
    for suffix in [".sha256", ".sha256sum"] {
        let name = format!("{archive_name}{suffix}");
        if let Some((_, url)) = assets.iter().find(|(n, u)| n == &name && same_dir(u)) {
            return Ok((url, true));
        }
    }
    for name in [
        "sha256sums",
        "sha256sums.txt",
        "sha256sum.txt",
        "checksums.txt",
        "checksums",
        "sha256sum",
        "checksum.txt",
    ] {
        if let Some((_, url)) = assets
            .iter()
            .find(|(n, u)| n.eq_ignore_ascii_case(name) && same_dir(u))
        {
            return Ok((url, false));
        }
    }
    bail!("release 未提供 {archive_name} 的 SHA-256 校验文件，拒绝安装")
}

/// Supports GNU sha256sum, BSD SHA256 (file) = hash, and bare sidecar hashes.
/// Manifest entries must name the exact archive, never a substring or another file.
pub(crate) fn parse_checksum(text: &str, archive_name: &str, sidecar: bool) -> Result<String> {
    let mut hashes = Vec::new();
    for line in text.trim_start_matches('\u{feff}').lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let entry = if let Some(rest) = line.strip_prefix("SHA256 (") {
            rest.rsplit_once(") = ")
                .map(|(name, hash)| (hash.trim(), Some(name)))
        } else {
            let mut parts = line.splitn(2, char::is_whitespace);
            let hash = parts.next().unwrap_or_default();
            let name = parts.next().map(|n| n.trim().trim_start_matches('*'));
            Some((hash, name))
        };
        if let Some((hash, name)) = entry {
            let matches = match name {
                Some(name) => name.strip_prefix("./").unwrap_or(name) == archive_name,
                None => sidecar,
            };
            if matches {
                if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                    bail!("无效的 SHA-256: {archive_name}");
                }
                hashes.push(hash.to_ascii_lowercase());
            }
        }
    }
    if hashes.len() != 1 {
        bail!("SHA-256 条目缺失或重复: {archive_name}");
    }
    Ok(hashes.remove(0))
}

pub(crate) fn verify_sha256(path: &Path, expected: &str) -> Result<()> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path).context("打开校验文件失败")?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    let actual = format!("{:x}", hash.finalize());
    if actual != expected {
        bail!("SHA-256 校验失败: expected {expected}, actual {actual}");
    }
    Ok(())
}

/// Verify before extraction, then publish a complete, unique directory by rename.
/// Existing installations are never opened for writing, including on Windows.
fn install_verified_archive(
    archive: &Path,
    expected: &str,
    kernel_id: &str,
    dest_dir: &Path,
) -> Result<PathBuf> {
    verify_sha256(archive, expected)?;
    std::fs::create_dir_all(dest_dir)?;
    let stage = tempfile::Builder::new()
        .prefix(".install-")
        .tempdir_in(dest_dir)?;
    let exe = extract_kernel_exe(archive, kernel_id, stage.path())?;
    let filename = exe.file_name().context("内核文件名缺失")?.to_owned();
    // The random staging suffix also prevents concurrent updates from colliding.
    let suffix = stage
        .path()
        .file_name()
        .context("临时目录名缺失")?
        .to_string_lossy();
    let installed = dest_dir.join(format!("{kernel_id}-{}-{suffix}", &expected[..16]));
    std::fs::rename(stage.path(), &installed).context("发布内核目录失败")?;

    // 清理旧版本：保留当前 + 最多 1 个历史版本，其余删除（防磁盘膨胀）。
    cleanup_old_kernel_dirs(dest_dir, kernel_id, &installed);

    Ok(installed.join(filename))
}

/// 保留当前目录和最近 1 个旧版本，删除其余 `{kernel_id}-*` 目录。
fn cleanup_old_kernel_dirs(dest_dir: &Path, kernel_id: &str, current: &Path) {
    let prefix = format!("{kernel_id}-");
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let Ok(entries) = std::fs::read_dir(dest_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(&prefix) {
            continue;
        }
        if path == current {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        dirs.push((modified, path));
    }
    // 按修改时间倒序（最新在前），保留前 1 个
    dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
    for (_, path) in dirs.iter().skip(1) {
        tracing::info!(target: "updater", "清理旧内核目录: {}", path.display());
        let _ = std::fs::remove_dir_all(path);
    }
}

/// 从 release 资产名推断内核可执行文件在 zip 内的候选名。
fn exe_candidates(kernel_id: &str) -> Result<Vec<String>> {
    let (_, _, exe) = repo_and_pattern(kernel_id)?;
    let stem = exe.trim_end_matches(".exe");
    Ok(vec![
        exe.to_string(),
        format!("{stem}-windows-amd64-compatible.exe"),
    ])
}

/// 拉取最新 release 的资产列表（name, url）。
/// 查询内核当前可用的最新版本 tag（考虑稳定线固定策略）。
/// 用于界面「检查更新」：与本地已装版本比较，只查不下载。
pub async fn latest_release_tag(http: &reqwest::Client, kernel_id: &str) -> Result<String> {
    let (repo, _, _) = repo_and_pattern(kernel_id)?;
    if let Some(prefix) = pinned_version_prefix(kernel_id) {
        let tags = fetch_release_tags(http, repo).await?;
        tags.iter()
            .find(|t| t.starts_with(&format!("{prefix}.")) && !t.contains('-'))
            .cloned()
            .ok_or_else(|| anyhow!("稳定线 {prefix} 中没有可用的 {kernel_id} 版本"))
    } else {
        let url = format!("https://api.github.com/repos/{repo}/releases/latest");
        let v: serde_json::Value = github_get(http, &url).await?;
        v.get("tag_name")
            .and_then(|t| t.as_str())
            .map(String::from)
            .ok_or_else(|| anyhow!("最新 release 缺少 tag_name"))
    }
}

pub async fn fetch_latest_assets(
    http: &reqwest::Client,
    repo: &str,
) -> Result<Vec<(String, String)>> {
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let v: serde_json::Value = github_get(http, &url).await?;
    let mut out = Vec::new();
    if let Some(arr) = v.get("assets").and_then(|a| a.as_array()) {
        for a in arr {
            if let (Some(name), Some(url)) = (
                a.get("name").and_then(|x| x.as_str()),
                a.get("browser_download_url").and_then(|x| x.as_str()),
            ) {
                out.push((name.to_string(), url.to_string()));
            }
        }
    }
    Ok(out)
}

/// 下载总时长预算：慢速滴流连接不再无限挂着（多轮重试累计也不能超时；
/// 单轮内的读写空闲超时仍由 HTTP 客户端控制）。超时后部分文件保留，
/// 下一次手动更新从断点续传。
const DOWNLOAD_TOTAL_BUDGET: Duration = Duration::from_secs(600);
/// 归档体积上限：mihomo zip 正常 ~25MB，留足余量挡住异常响应与磁盘塞爆
/// （对齐订阅下载 32MB 上限的防盘思路）。
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

/// 下载到文件：带 Range 断点续传与多轮重试（网络间歇性重置的实证对策）。
///
/// 三重护栏：整体 10 分钟预算、归档体积上限、轮间指数退避——
/// 单轮的 read 超时挡不住「每 59s 来一个字节」的滴流连接。
pub(crate) async fn download_with_resume(
    http: &reqwest::Client,
    url: &str,
    dest: &Path,
    max_rounds: usize,
) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let download_loop = async {
        for round in 0..max_rounds {
            let resume_from: u64 = if round == 0 || !dest.exists() {
                0
            } else {
                tokio::fs::metadata(dest)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0)
            };
            if resume_from > MAX_ARCHIVE_BYTES {
                bail!(
                    "下载目标已达 {} 字节，超过归档体积上限，已中止（请删除后重试）",
                    resume_from
                );
            }
            let file = if resume_from == 0 {
                tokio::fs::File::create(dest)
                    .await
                    .context("创建下载目标失败")?
            } else {
                tokio::fs::OpenOptions::new()
                    .append(true)
                    .open(dest)
                    .await
                    .context("打开下载目标失败")?
            };

            let mut req = http.get(url).header("User-Agent", "Vane/0.1");
            if resume_from > 0 {
                req = req.header("Range", format!("bytes={resume_from}-"));
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(target: "updater", "下载第 {} 轮失败: {e}", round + 1);
                    tokio::time::sleep(backoff(round)).await;
                    continue;
                }
            };
            // 416 = 续传范围越界（服务端不支持 Range 时可能出现），整档重下
            if resp.status().as_u16() == 416 {
                tokio::fs::File::create(dest)
                    .await
                    .context("重置下载目标失败")?;
                continue;
            }
            let resp = resp.error_for_status().context("下载响应异常")?;
            // 声明长度超限直接拒绝，不落盘
            if let Some(len) = resp.content_length() {
                if resume_from + len > MAX_ARCHIVE_BYTES {
                    bail!("归档声明 {len} 字节，超过体积上限，已拒绝下载");
                }
            }
            // A server may ignore Range and return the full archive. Do not append it.
            let file = if resume_from > 0 && resp.status() == reqwest::StatusCode::OK {
                drop(file);
                tokio::fs::File::create(dest)
                    .await
                    .context("重置下载目标失败")?
            } else {
                file
            };

            let mut file = tokio::io::BufWriter::new(file);
            let mut stream = resp.bytes_stream();
            use futures_util::StreamExt;
            let mut written = resume_from;
            let mut ok = true;
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(b) => {
                        written += b.len() as u64;
                        if written > MAX_ARCHIVE_BYTES {
                            ok = false;
                            tracing::warn!(target: "updater", "归档超过体积上限，已中止");
                            break;
                        }
                        if let Err(e) = file.write_all(&b).await {
                            ok = false;
                            tracing::warn!(target: "updater", "写入失败: {e}");
                            break;
                        }
                    }
                    Err(e) => {
                        ok = false;
                        tracing::warn!(target: "updater", "下载中断: {e}（已就绪续传）");
                        break;
                    }
                }
            }
            if ok {
                file.flush().await.context("刷新下载文件失败")?;
                return Ok(());
            }
            file.flush().await.context("刷新部分下载文件失败")?;
            drop(file);
            tokio::time::sleep(backoff(round)).await;
        }
        bail!("下载在 {max_rounds} 轮重试后仍未完成")
    };
    tokio::time::timeout(DOWNLOAD_TOTAL_BUDGET, download_loop)
        .await
        .map_err(|_| {
            anyhow!(
                "下载超过 {} 秒仍未完成，已中断（断点保留，可直接重试续传）",
                DOWNLOAD_TOTAL_BUDGET.as_secs()
            )
        })?
}

/// 轮间指数退避：2s 起步翻倍，封顶 30s。网络间歇性重置时固定 2s 会撞车。
fn backoff(round: usize) -> Duration {
    let secs = 2u64.saturating_pow(round.min(5) as u32).min(30);
    Duration::from_secs(secs)
}

/// 从 zip 中提取内核可执行文件到 dest_dir/<exe>（带 zip-slip 防护）。
pub fn extract_kernel_exe(zip_path: &Path, kernel_id: &str, dest_dir: &Path) -> Result<PathBuf> {
    let candidates = exe_candidates(kernel_id)?;
    let file = std::fs::File::open(zip_path).context("打开 zip 失败")?;
    let mut archive = zip::ZipArchive::new(file).context("读取 zip 失败")?;
    let dest_dir = match dest_dir.canonicalize() {
        Ok(p) => p,
        Err(_) => dest_dir.to_path_buf(),
    };

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name().to_string();
        let base = name.rsplit('/').next().unwrap_or(&name).to_string();
        if !candidates.iter().any(|c| base.eq_ignore_ascii_case(c)) {
            continue;
        }
        std::fs::create_dir_all(&dest_dir)?;
        let dest = dest_dir.join(&base);
        // zip-slip 防护：解析后的目标必须在 dest_dir 内
        let dest = dest.canonicalize().unwrap_or_else(|_| dest.clone());
        if !dest.starts_with(&dest_dir) {
            bail!("zip 条目路径逃逸: {name}");
        }
        let mut out = std::fs::File::create(&dest)?;
        std::io::copy(&mut entry, &mut out).context("提取内核失败")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755)).ok();
        }
        return Ok(dest);
    }
    bail!("zip 中未找到内核可执行文件（候选: {candidates:?}）")
}

/// 安装内核：查询 release → 下载 → 提取 → 返回可执行文件路径。
/// 受 pinned_version_prefix 约束时只在稳定线内挑选版本。
pub async fn install_kernel(
    http: &reqwest::Client,
    kernel_id: &str,
    dest_dir: &Path,
) -> Result<PathBuf> {
    let (repo, _, _) = repo_and_pattern(kernel_id)?;
    let (url, tag, assets) = if let Some(prefix) = pinned_version_prefix(kernel_id) {
        let tags = fetch_release_tags(http, repo).await?;
        let mut found = None;
        for tag in tags
            .iter()
            .filter(|t| t.starts_with(&format!("{prefix}.")) && !t.contains('-'))
        {
            match fetch_tag_assets(http, repo, tag).await {
                Ok(assets) => {
                    if let Some(url) = pick_asset(&assets, kernel_id) {
                        found = Some((url, tag.clone(), assets));
                        break;
                    }
                }
                Err(e) => tracing::debug!(target: "updater", "tag {tag} 资产查询失败: {e:#}"),
            }
        }
        found
            .ok_or_else(|| anyhow!("稳定线 {prefix} 中未找到 {kernel_id} 的 windows-amd64 资产"))?
    } else {
        let assets = fetch_latest_assets(http, repo).await?;
        let url = pick_asset(&assets, kernel_id)
            .ok_or_else(|| anyhow!("最新 release 中未找到 {kernel_id} 的 windows-amd64 资产"))?;
        (url, "latest".to_string(), assets)
    };
    let (checksum_url, sidecar) = checksum_asset(&assets, &url)?;
    let archive_name = &assets.iter().find(|(_, u)| u == &url).unwrap().0;
    let checksum_text = http
        .get(checksum_url)
        .header("User-Agent", "Vane/0.1")
        .send()
        .await
        .context("下载 SHA-256 校验文件失败")?
        .error_for_status()
        .context("SHA-256 校验文件响应异常")?
        .text()
        .await
        .context("读取 SHA-256 校验文件失败")?;
    let expected = parse_checksum(&checksum_text, archive_name, sidecar)?;
    tracing::info!(target: "updater", "下载 {kernel_id} [{tag}]: {url}");
    tokio::fs::create_dir_all(dest_dir).await?;
    let download = tempfile::Builder::new()
        .prefix(".download-")
        .tempdir_in(dest_dir)?;
    let tmp = download.path().join("archive.zip");
    download_with_resume(http, &url, &tmp, 8).await?;
    // 校验 + 解压是纯 CPU/磁盘操作（几十 MB），放到阻塞线程池，别占着 async worker。
    let archive = tmp.clone();
    let kernel_id_owned = kernel_id.to_string();
    let dest = dest_dir.to_path_buf();
    let exe = tokio::task::spawn_blocking(move || {
        install_verified_archive(&archive, &expected, &kernel_id_owned, &dest)
    })
    .await
    .map_err(|e| anyhow!("安装内核任务失败: {e}"))??;
    tracing::info!(target: "updater", "{kernel_id} 安装完成: {}", exe.display());
    Ok(exe)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn backoff_grows_exponentially_and_caps() {
        assert_eq!(backoff(0), Duration::from_secs(1));
        assert_eq!(backoff(1), Duration::from_secs(2));
        assert_eq!(backoff(2), Duration::from_secs(4));
        assert_eq!(backoff(3), Duration::from_secs(8));
        assert_eq!(backoff(4), Duration::from_secs(16));
        assert_eq!(backoff(5), Duration::from_secs(30), "封顶 30s");
        assert_eq!(backoff(50), Duration::from_secs(30), "超长轮次也封顶");
    }

    #[test]
    fn checksum_formats_and_rejections() {
        for text in [
            format!("{ABC_SHA256}  a.zip"),
            format!("{ABC_SHA256} *a.zip\r\n"),
            format!("SHA256 (a.zip) = {}", ABC_SHA256.to_uppercase()),
            format!("# manifest\n{ABC_SHA256}  ./a.zip\n"),
        ] {
            assert_eq!(parse_checksum(&text, "a.zip", false).unwrap(), ABC_SHA256);
        }
        assert_eq!(
            parse_checksum(ABC_SHA256, "a.zip", true).unwrap(),
            ABC_SHA256
        );
        for text in [
            ABC_SHA256.to_string(),
            format!("{ABC_SHA256}  other.zip"),
            format!("{ABC_SHA256}  prefix-a.zip"),
            "bad  a.zip".to_string(),
            format!("{ABC_SHA256}  a.zip\n{ABC_SHA256}  a.zip"),
        ] {
            assert!(parse_checksum(&text, "a.zip", false).is_err(), "{text}");
        }
        assert!(parse_checksum(&format!("{ABC_SHA256}  other.zip"), "a.zip", true).is_err());
    }

    #[test]
    fn checksum_selection_is_same_release_and_sidecar_first() {
        let assets = vec![
            ("a.zip".into(), "https://host/v1/a.zip".into()),
            (
                "checksums.txt".into(),
                "https://host/v1/checksums.txt".into(),
            ),
            (
                "a.zip.sha256sum".into(),
                "https://host/v1/a.zip.sha256sum".into(),
            ),
            ("a.zip.sha256".into(), "https://host/v2/a.zip.sha256".into()),
        ];
        assert_eq!(
            checksum_asset(&assets, &assets[0].1).unwrap(),
            (assets[2].1.as_str(), true)
        );
        assert_eq!(
            checksum_asset(&assets[..2], &assets[0].1).unwrap(),
            (assets[1].1.as_str(), false)
        );
        assert!(checksum_asset(&assets[..1], &assets[0].1).is_err());
        assert!(checksum_asset(&[assets[0].clone(), assets[3].clone()], &assets[0].1).is_err());
        assert_eq!(pinned_version_prefix("mihomo"), None);
    }

    fn digest(path: &Path) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(std::fs::read(path).unwrap()))
    }

    #[test]
    fn known_sha256_vector_and_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        std::fs::write(&path, b"abc").unwrap();
        verify_sha256(&path, ABC_SHA256).unwrap();
        std::fs::write(&path, b"abd").unwrap();
        assert!(verify_sha256(&path, ABC_SHA256)
            .unwrap_err()
            .to_string()
            .contains("SHA-256"));
    }

    #[test]
    fn verified_install_preserves_old_files_and_cleans_failed_staging() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("installed");
        std::fs::create_dir(&dest).unwrap();
        let old = dest.join("mihomo.exe");
        std::fs::write(&old, b"old executable").unwrap();
        let archive = dir.path().join("archive.zip");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        writer
            .start_file(
                "mihomo.exe",
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored),
            )
            .unwrap();
        std::io::Write::write_all(&mut writer, b"new executable").unwrap();
        writer.finish().unwrap();
        let expected = digest(&archive);
        assert!(install_verified_archive(&archive, ABC_SHA256, "mihomo", &dest).is_err());
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 1);
        // Corrupt stored file data while retaining a valid ZIP directory: extraction
        // writes bytes, then fails CRC, exercising cleanup after partial output.
        let original = std::fs::read(&archive).unwrap();
        let mut corrupt = original.clone();
        let position = corrupt
            .windows(14)
            .position(|w| w == b"new executable")
            .unwrap();
        corrupt[position] ^= 1;
        std::fs::write(&archive, corrupt).unwrap();
        assert!(install_verified_archive(&archive, &digest(&archive), "mihomo", &dest).is_err());
        assert_eq!(std::fs::read(&old).unwrap(), b"old executable");
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 1);
        std::fs::write(&archive, &original).unwrap();
        let installed = install_verified_archive(&archive, &expected, "mihomo", &dest).unwrap();
        assert_eq!(std::fs::read(&installed).unwrap(), b"new executable");
        let second = install_verified_archive(&archive, &expected, "mihomo", &dest).unwrap();
        assert_ne!(installed, second);
        assert_eq!(std::fs::read(&installed).unwrap(), b"new executable");
        // 旧内核目录被清理，保留 ≤2（当前 + 1 个历史版本）
        let kernel_dirs: Vec<_> = std::fs::read_dir(&dest)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("mihomo-")
            })
            .collect();
        assert!(
            kernel_dirs.len() <= 2,
            "内核目录数应 ≤2，实际 {}",
            kernel_dirs.len()
        );
        assert!(!std::fs::read_dir(&dest).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".install-")));
    }

    #[test]
    fn asset_picking() {
        let mk = |names: &[&str]| -> Vec<(String, String)> {
            names
                .iter()
                .map(|n| (n.to_string(), format!("https://x/{n}")))
                .collect()
        };

        // mihomo：优先标准版，兜底 compatible
        let std = pick_asset(&mk(&["mihomo-windows-amd64-v1.19.33.zip"]), "mihomo");
        assert!(std.unwrap().contains("v1.19.33.zip"));
        let compat = pick_asset(
            &mk(&["mihomo-windows-amd64-compatible-v1.19.33.zip"]),
            "mihomo",
        );
        assert!(compat.unwrap().contains("compatible"));

        // 排除 arm/386 与其他平台资产
        assert!(pick_asset(&mk(&["mihomo-windows-arm64-v8a.zip"]), "mihomo").is_none());
        assert!(pick_asset(
            &mk(&[
                "mihomo-linux-amd64-v1.19.33.gz",
                "mihomo-windows-386-v1.19.33.zip"
            ]),
            "mihomo"
        )
        .is_none());
    }

    #[test]
    fn extract_and_zipslip() {
        let dir = std::env::temp_dir().join(format!("vane-upd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join("t.zip");
        let out_dir = dir.join("out");

        // 内存构造 zip：正常条目 + zip-slip 条目
        let file = std::fs::File::create(&zip_path).unwrap();
        let mut w = zip::ZipWriter::new(file);
        w.start_file("mihomo.exe", zip::write::SimpleFileOptions::default())
            .unwrap();
        std::io::Write::write_all(&mut w, b"FAKE-EXE").unwrap();
        w.start_file("../evil.exe", zip::write::SimpleFileOptions::default())
            .unwrap();
        std::io::Write::write_all(&mut w, b"evil").unwrap();
        w.finish().unwrap();

        let exe = extract_kernel_exe(&zip_path, "mihomo", &out_dir).unwrap();
        assert_eq!(exe.file_name().unwrap(), "mihomo.exe");
        assert_eq!(std::fs::read(&exe).unwrap(), b"FAKE-EXE");
        assert!(!dir.join("evil.exe").exists(), "zip-slip 不得落盘");
    }
}

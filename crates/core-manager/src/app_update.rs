//! 应用自更新：从 GitHub Releases 检查新版本、下载并校验便携包、解压到暂存目录。
//!
//! 替换运行中的 EXE 与重启由 app 层完成；本模块只负责网络与归档。
//! 下载走流式分块写入，进度经回调上报；超时只约束连接与读空闲，不设整包总截止时间。

use crate::updater::{checksum_asset, github_get, parse_assets, parse_checksum, verify_sha256};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

pub const REPO: &str = "itva-z/Vane";
const USER_AGENT: &str = "Vane-updater";
/// 便携包体积上限：当前约 40MB，留足余量挡住异常响应。
const MAX_PACKAGE_BYTES: u64 = 256 * 1024 * 1024;
const DOWNLOAD_ROUNDS: usize = 4;
/// 进度事件最小间隔，避免每个分块都打一次 IPC。
pub const PROGRESS_MIN_INTERVAL: Duration = Duration::from_millis(200);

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

/// 更新进度阶段：下载 → 校验 → 准备安装。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateStage {
    Downloading,
    Verifying,
    Ready,
}

/// 推给界面的更新进度。`total` / `percent` 在未知总大小时为空。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateProgress {
    pub stage: UpdateStage,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub percent: Option<u8>,
}

impl UpdateProgress {
    pub fn new(stage: UpdateStage, downloaded: u64, total: Option<u64>) -> Self {
        Self {
            stage,
            downloaded,
            total,
            percent: progress_percent(downloaded, total),
        }
    }
}

/// 按已下载字节计算百分比；总大小未知或为 0 时返回 None。
pub fn progress_percent(downloaded: u64, total: Option<u64>) -> Option<u8> {
    let total = total.filter(|value| *value > 0)?;
    Some(((downloaded.min(total).saturating_mul(100)) / total) as u8)
}

/// 进度节流：阶段变化、完成、以及间隔到期时才放行。
#[derive(Debug)]
pub struct ProgressThrottle {
    min_interval: Duration,
    last_emit_at: Option<Instant>,
    last_stage: Option<UpdateStage>,
    last_downloaded: u64,
}

impl ProgressThrottle {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_emit_at: None,
            last_stage: None,
            last_downloaded: 0,
        }
    }

    pub fn should_emit(&mut self, progress: &UpdateProgress) -> bool {
        let stage_changed = self.last_stage != Some(progress.stage);
        let completed = progress.total.is_some_and(|total| {
            total > 0 && progress.downloaded >= total && progress.stage == UpdateStage::Downloading
        }) || matches!(progress.stage, UpdateStage::Verifying | UpdateStage::Ready);
        let interval_elapsed = self
            .last_emit_at
            .map(|at| at.elapsed() >= self.min_interval)
            .unwrap_or(true);
        let advanced = progress.downloaded > self.last_downloaded || stage_changed;
        if !(stage_changed
            || completed
            || (interval_elapsed && advanced)
            || self.last_emit_at.is_none())
        {
            return false;
        }
        self.last_emit_at = Some(Instant::now());
        self.last_stage = Some(progress.stage);
        self.last_downloaded = progress.downloaded;
        true
    }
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

/// 判断本地代理端口是否在监听；连不上就不要把更新请求送进黑洞。
pub async fn proxy_reachable(port: u16) -> bool {
    endpoint_reachable("127.0.0.1", port).await
}

/// 短超时探测主机端口，供系统代理回退前快速跳过失效端点。
pub async fn endpoint_reachable(host: &str, port: u16) -> bool {
    tokio::time::timeout(
        Duration::from_millis(400),
        tokio::net::TcpStream::connect((host, port)),
    )
    .await
    .map(|result| result.is_ok())
    .unwrap_or(false)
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

fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_os_string();
    name.push(".part");
    PathBuf::from(name)
}

fn backoff(round: usize) -> Duration {
    Duration::from_millis(200u64.saturating_mul(1 << round.min(3) as u32))
}

fn is_timeout(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(reqwest::Error::is_timeout)
    })
}

/// 清掉下载半成品（目标文件与 `.part`）。
pub fn cleanup_partial_download(dest: &Path) {
    let _ = std::fs::remove_file(dest);
    let _ = std::fs::remove_file(part_path(dest));
}

/// 流式下载更新包到 `dest`：分块写入 `.part`，完成后原子改名。
///
/// 超时由 HTTP 客户端的 `connect_timeout` 与 `read_timeout`（单次读空闲）约束，
/// 这里不再套整包总时长，避免慢速网络下约 40MB 的包被误杀。
pub async fn download_package(
    http: &reqwest::Client,
    url: &str,
    dest: &Path,
    on_progress: &mut (dyn FnMut(UpdateProgress) + Send),
) -> Result<()> {
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let part = part_path(dest);
    let mut last_error = None;
    for round in 0..DOWNLOAD_ROUNDS {
        match download_package_round(http, url, dest, &part, on_progress).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                tracing::warn!("更新包下载第 {} 轮失败: {error:#}", round + 1);
                let timed_out = is_timeout(&error);
                last_error = Some(error);
                // 超时不再重试，避免把一次连接失败放大成多轮空等。
                if timed_out || round + 1 == DOWNLOAD_ROUNDS {
                    break;
                }
                tokio::time::sleep(backoff(round)).await;
            }
        }
    }
    cleanup_partial_download(dest);
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("更新包下载失败")))
}

async fn download_package_round(
    http: &reqwest::Client,
    url: &str,
    dest: &Path,
    part: &Path,
    on_progress: &mut (dyn FnMut(UpdateProgress) + Send),
) -> Result<()> {
    let resume_from = if part.exists() {
        tokio::fs::metadata(part)
            .await
            .map(|meta| meta.len())
            .unwrap_or(0)
    } else {
        0
    };
    if resume_from > MAX_PACKAGE_BYTES {
        bail!("下载目标已超过体积上限，已中止");
    }

    let mut request = http.get(url).header("User-Agent", USER_AGENT);
    if resume_from > 0 {
        request = request.header("Range", format!("bytes={resume_from}-"));
    }
    let response = request.send().await.context("下载更新包失败")?;
    if response.status().as_u16() == 416 {
        cleanup_partial_download(dest);
        bail!("续传范围越界，将重新下载");
    }
    let mut response = response.error_for_status().context("更新包响应异常")?;
    let content_len = response.content_length();
    if let Some(len) = content_len {
        let declared =
            if resume_from > 0 && response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
                resume_from + len
            } else {
                len
            };
        if declared > MAX_PACKAGE_BYTES {
            bail!("更新包声明 {declared} 字节，超过体积上限，已拒绝下载");
        }
    }

    let restart = resume_from == 0 || response.status() == reqwest::StatusCode::OK;
    let file = if restart {
        tokio::fs::File::create(part)
            .await
            .context("创建下载临时文件失败")?
    } else {
        tokio::fs::OpenOptions::new()
            .append(true)
            .open(part)
            .await
            .context("打开下载临时文件失败")?
    };
    let mut written = if restart { 0 } else { resume_from };
    let total = content_len.map(|len| if restart { len } else { resume_from + len });
    on_progress(UpdateProgress::new(
        UpdateStage::Downloading,
        written,
        total,
    ));

    let mut writer = tokio::io::BufWriter::new(file);
    while let Some(chunk) = response.chunk().await.transpose() {
        let chunk = chunk.context("读取更新包失败")?;
        written += chunk.len() as u64;
        if written > MAX_PACKAGE_BYTES {
            bail!("更新包超过体积上限，已中止下载");
        }
        writer.write_all(&chunk).await.context("写入更新包失败")?;
        on_progress(UpdateProgress::new(
            UpdateStage::Downloading,
            written,
            total,
        ));
    }
    writer.flush().await.context("刷新下载文件失败")?;
    drop(writer);
    tokio::fs::rename(part, dest)
        .await
        .context("提交下载文件失败")?;
    on_progress(UpdateProgress::new(
        UpdateStage::Downloading,
        written,
        total.or(Some(written)),
    ));
    Ok(())
}

/// 下载、校验并解压到 `staging_root/<version>`，返回可直接覆盖安装目录的目录。
pub async fn stage(
    http: &reqwest::Client,
    release: &Release,
    staging_root: &Path,
) -> Result<PathBuf> {
    stage_with_progress(http, release, staging_root, |_| {}).await
}

/// 与 [`stage`] 相同，但在下载 / 校验 / 就绪阶段回调进度。
pub async fn stage_with_progress<F>(
    http: &reqwest::Client,
    release: &Release,
    staging_root: &Path,
    mut on_progress: F,
) -> Result<PathBuf>
where
    F: FnMut(UpdateProgress) + Send,
{
    let mut throttle = ProgressThrottle::new(PROGRESS_MIN_INTERVAL);
    let mut emit = |progress: UpdateProgress| {
        if throttle.should_emit(&progress) {
            on_progress(progress);
        }
    };

    let target = staging_root.join(&release.version);
    if target.exists() {
        std::fs::remove_dir_all(&target).context("清理旧暂存目录失败")?;
    }
    std::fs::create_dir_all(&target).context("创建暂存目录失败")?;
    let download_dir = staging_root.join(".download");
    tokio::fs::create_dir_all(&download_dir).await?;
    let archive = download_dir.join(&release.asset_name);

    let result = stage_inner(http, release, &archive, &target, &mut emit).await;
    if result.is_err() {
        cleanup_partial_download(&archive);
        let _ = std::fs::remove_dir_all(&target);
    }
    result.map(|()| target)
}

async fn stage_inner<F>(
    http: &reqwest::Client,
    release: &Release,
    archive: &Path,
    target: &Path,
    emit: &mut F,
) -> Result<()>
where
    F: FnMut(UpdateProgress) + Send,
{
    emit(UpdateProgress::new(UpdateStage::Downloading, 0, None));
    download_package(http, &release.asset_url, archive, emit).await?;
    let package_len = archive_len(archive);
    emit(UpdateProgress::new(
        UpdateStage::Verifying,
        package_len,
        Some(package_len),
    ));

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

    let archive_for_blocking = archive.to_path_buf();
    let target_for_blocking = target.to_path_buf();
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

    emit(UpdateProgress::new(
        UpdateStage::Ready,
        package_len,
        Some(package_len.max(1)),
    ));
    Ok(())
}

fn archive_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

/// 按客户端列表依次尝试暂存；前一条失败会清掉半成品再换下一条。
pub async fn stage_with_fallback<F>(
    clients: &[reqwest::Client],
    release: &Release,
    staging_root: &Path,
    mut on_progress: F,
) -> Result<PathBuf>
where
    F: FnMut(UpdateProgress) + Send,
{
    let mut last = None;
    for (index, client) in clients.iter().enumerate() {
        match stage_with_progress(client, release, staging_root, &mut on_progress).await {
            Ok(path) => return Ok(path),
            Err(error) => {
                tracing::warn!("更新包经第 {} 条路由失败: {error:#}", index + 1);
                last = Some(error);
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("没有可用的下载路由")))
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
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use zip::write::SimpleFileOptions;

    fn asset(name: &str, url: &str) -> (String, String) {
        (name.to_string(), url.to_string())
    }

    fn sample_zip() -> Vec<u8> {
        let mut zip_bytes = Vec::new();
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut zip_bytes));
        writer
            .start_file("Vane.exe", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"exe").unwrap();
        writer.finish().unwrap();
        zip_bytes
    }

    fn sample_release(port: u16) -> Release {
        Release {
            version: "0.0.1".to_string(),
            tag: "v0.0.1".to_string(),
            page: None,
            asset_name: "pkg.zip".to_string(),
            asset_url: format!("http://127.0.0.1:{port}/pkg.zip"),
            checksum_url: format!("http://127.0.0.1:{port}/pkg.zip.sha256"),
            checksum_sidecar: true,
        }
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
    fn progress_percent_and_throttle() {
        assert_eq!(progress_percent(0, Some(100)), Some(0));
        assert_eq!(progress_percent(50, Some(100)), Some(50));
        assert_eq!(progress_percent(150, Some(100)), Some(100));
        assert_eq!(progress_percent(10, None), None);
        assert_eq!(progress_percent(10, Some(0)), None);

        let mut throttle = ProgressThrottle::new(Duration::from_secs(60));
        let first = UpdateProgress::new(UpdateStage::Downloading, 0, Some(100));
        assert!(throttle.should_emit(&first), "首个事件必须上报");
        let tiny = UpdateProgress::new(UpdateStage::Downloading, 1, Some(100));
        assert!(!throttle.should_emit(&tiny), "间隔未到且阶段未变时不得刷屏");
        let verifying = UpdateProgress::new(UpdateStage::Verifying, 100, Some(100));
        assert!(throttle.should_emit(&verifying), "阶段变化必须上报");
        let ready = UpdateProgress::new(UpdateStage::Ready, 100, Some(100));
        assert!(throttle.should_emit(&ready));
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
        let zip_bytes = sample_zip();
        let checksum = format!("{:x}  pkg.zip", Sha256::digest(&zip_bytes));
        let (port, server) = spawn_http(vec![
            ("pkg.zip".to_string(), zip_bytes),
            ("pkg.zip.sha256".to_string(), checksum.into_bytes()),
        ]);
        let release = sample_release(port);
        let dir = tempfile::tempdir().unwrap();
        let staged = stage(&reqwest::Client::new(), &release, dir.path())
            .await
            .expect("下载并解压");
        assert_eq!(std::fs::read(staged.join("Vane.exe")).unwrap(), b"exe");
        assert!(!dir.path().join(".download").join("pkg.zip").exists());
        server.join().unwrap();
    }

    #[tokio::test]
    async fn streaming_download_reports_throttled_progress() {
        let payload = vec![7u8; 64 * 1024];
        let (port, server) = spawn_chunked_http(payload.clone(), 1024, Duration::from_millis(5));
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("pkg.zip");
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let mut throttle = ProgressThrottle::new(Duration::from_millis(20));
        download_package(
            &reqwest::Client::new(),
            &format!("http://127.0.0.1:{port}/pkg.zip"),
            &dest,
            &mut |progress| {
                if throttle.should_emit(&progress) {
                    sink.lock().unwrap().push(progress);
                }
            },
        )
        .await
        .expect("流式下载");
        server.await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), payload);
        assert!(!part_path(&dest).exists());
        let events = events.lock().unwrap();
        assert!(
            events.len() >= 2,
            "至少应有起始与后续进度: {}",
            events.len()
        );
        assert!(
            events.len() < 64,
            "节流后事件数应明显少于分块数: {}",
            events.len()
        );
        assert_eq!(events[0].stage, UpdateStage::Downloading);
        let last = events.last().unwrap();
        assert_eq!(last.downloaded, payload.len() as u64);
        assert_eq!(last.percent, Some(100));
    }

    #[tokio::test]
    async fn slow_chunked_download_is_not_killed_by_total_timeout() {
        let payload = vec![3u8; 8 * 1024];
        let (port, server) = spawn_chunked_http(payload.clone(), 512, Duration::from_millis(40));
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .read_timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("slow.zip");
        download_package(
            &client,
            &format!("http://127.0.0.1:{port}/pkg.zip"),
            &dest,
            &mut |_| {},
        )
        .await
        .expect("慢速分块下载应完成");
        server.await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), payload);
    }

    #[tokio::test]
    async fn idle_read_timeout_aborts_stalled_download_and_cleans_partial() {
        let (port, server) = spawn_stalled_http();
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .read_timeout(Duration::from_millis(250))
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("stall.zip");
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            download_package(
                &client,
                &format!("http://127.0.0.1:{port}/pkg.zip"),
                &dest,
                &mut |_| {},
            ),
        )
        .await
        .expect("读空闲超时应在数秒内返回，不得一直挂起")
        .expect_err("停滞下载应失败");
        server.abort();
        let message = format!("{error:#}");
        assert!(
            message.contains("读取更新包失败")
                || message.contains("timed out")
                || message.contains("timeout")
                || message.contains("error decoding")
                || message.contains("下载更新包失败"),
            "意外错误: {message}"
        );
        assert!(!dest.exists(), "失败后不得留下目标文件");
        assert!(!part_path(&dest).exists(), "失败后应清理 .part");
    }

    #[tokio::test]
    async fn connect_timeout_fails_unreachable_host() {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(200))
            .read_timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("missing.zip");
        let started = Instant::now();
        let error = download_package(&client, "http://192.0.2.1:9/pkg.zip", &dest, &mut |_| {})
            .await
            .expect_err("不可达地址应失败");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "连接超时不得按整包总时长空等: {:?}",
            started.elapsed()
        );
        let message = format!("{error:#}");
        assert!(
            message.contains("下载更新包失败")
                || message.contains("timed out")
                || message.contains("timeout"),
            "意外错误: {message}"
        );
        assert!(!dest.exists());
        assert!(!part_path(&dest).exists());
    }

    #[tokio::test]
    async fn fallback_uses_second_client_after_first_route_fails() {
        let zip_bytes = sample_zip();
        let checksum = format!("{:x}  pkg.zip", Sha256::digest(&zip_bytes));
        let (port, server) = spawn_http(vec![
            ("pkg.zip".to_string(), zip_bytes),
            ("pkg.zip.sha256".to_string(), checksum.into_bytes()),
        ]);
        let proxy_fail = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all("http://127.0.0.1:1").unwrap())
            .connect_timeout(Duration::from_millis(200))
            .read_timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let direct = reqwest::Client::builder().no_proxy().build().unwrap();
        let release = sample_release(port);
        let dir = tempfile::tempdir().unwrap();
        let staged = stage_with_fallback(&[proxy_fail, direct], &release, dir.path(), |_| {})
            .await
            .expect("直连回退应成功");
        assert_eq!(std::fs::read(staged.join("Vane.exe")).unwrap(), b"exe");
        server.join().unwrap();
    }

    #[tokio::test]
    async fn checksum_mismatch_cleans_partial_staging() {
        let zip_bytes = sample_zip();
        let (port, server) = spawn_http(vec![
            ("pkg.zip".to_string(), zip_bytes),
            (
                "pkg.zip.sha256".to_string(),
                b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  pkg.zip"
                    .to_vec(),
            ),
        ]);
        let release = sample_release(port);
        let dir = tempfile::tempdir().unwrap();
        let error = stage(&reqwest::Client::new(), &release, dir.path())
            .await
            .expect_err("哈希不匹配应拒绝");
        assert!(format!("{error:#}").contains("SHA-256"));
        assert!(!dir.path().join("0.0.1").exists());
        assert!(!dir.path().join(".download").join("pkg.zip").exists());
        assert!(!dir.path().join(".download").join("pkg.zip.part").exists());
        server.join().unwrap();
    }

    #[tokio::test]
    async fn proxy_reachable_detects_listening_port() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(proxy_reachable(port).await);
        drop(listener);
        assert!(!proxy_reachable(port).await);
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

    fn spawn_chunked_http(
        body: Vec<u8>,
        chunk_size: usize,
        delay: Duration,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes()).await.unwrap();
            for chunk in body.chunks(chunk_size) {
                stream.write_all(chunk).await.unwrap();
                tokio::time::sleep(delay).await;
            }
        });
        (port, handle)
    }

    fn spawn_stalled_http() -> (u16, tokio::task::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let handle = tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
            let header = "HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(header.as_bytes()).await;
            // 故意不写响应体，直到客户端因读空闲超时断开。
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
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

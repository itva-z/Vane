//! 内核注册、更新与启动前校验（设计文档 §4.1/§4.5）。
//!
//! `validate_start` 是启动事务的安全门：在不动现有实例的前提下校验内核注册、
//! 二进制路径可信与配置可生成，被 [`super::proxy::start_single_locked`] 调用。

use crate::error::{CommandError, CommandResult};
use crate::state::AppState;
use serde::Serialize;
use vane_core_manager::PortPlan;

#[derive(Serialize)]
pub struct KernelDto {
    pub id: String,
    pub registered: bool,
    pub version: Option<String>,
    pub bin_path: Option<String>,
}

pub(crate) fn kernels_inner(state: &AppState) -> Result<Vec<KernelDto>, String> {
    let repo = vane_storage::kernels::KernelRepository::new(&state.db);
    let mut out = Vec::new();
    for d in state.km.drivers().iter().filter(|d| d.id() == "mihomo") {
        let rec = repo.get(d.id()).map_err(|e| e.to_string())?;
        out.push(KernelDto {
            id: d.id().to_string(),
            registered: rec.is_some(),
            version: rec.as_ref().and_then(|r| r.version.clone()),
            bin_path: rec.as_ref().map(|r| r.bin_path.clone()),
        });
    }
    Ok(out)
}

#[derive(Serialize)]
pub struct KernelUpdateInfo {
    pub id: String,
    pub current: Option<String>,
    pub latest: Option<String>,
    pub update_available: bool,
    pub error: Option<String>,
}

/// 检查内核更新（只查不下载）。
pub(crate) async fn check_kernel_updates_inner(
    state: &AppState,
) -> Result<Vec<KernelUpdateInfo>, String> {
    let kernels = kernels_inner(state)?;
    let mut out = Vec::new();
    for kernel in kernels.into_iter().filter(|k| k.registered) {
        let latest =
            vane_core_manager::updater::latest_release_tag(state.http.client(), &kernel.id).await;
        let info = match latest {
            Ok(latest) => KernelUpdateInfo {
                update_available: kernel
                    .version
                    .as_deref()
                    .map(|current| !version_eq(current, &latest))
                    .unwrap_or(true),
                id: kernel.id,
                current: kernel.version,
                latest: Some(latest),
                error: None,
            },
            Err(error) => KernelUpdateInfo {
                id: kernel.id,
                current: kernel.version,
                latest: None,
                update_available: false,
                error: Some(format!("{error:#}")),
            },
        };
        out.push(info);
    }
    Ok(out)
}

/// 下载并安装内核更新。运行中的 exe 在 Windows 上无法替换，必须先停止代理。
pub(crate) async fn install_kernel_update_inner(
    state: &AppState,
    id: &str,
) -> CommandResult<String> {
    let _lifecycle = state.lifecycle.lock().await;
    if super::proxy_status_inner(state).await?.active {
        return Err(CommandError::new(
            "KERNEL_UPDATE_BLOCKED",
            "代理运行中无法替换内核，请先断开连接",
        ));
    }
    let dest = crate::kernel_path::trusted_roots()
        .into_iter()
        .next()
        .ok_or_else(|| {
            CommandError::new(
                "KERNEL_UPDATE_FAILED",
                "无法定位安装目录下的 kernels/，已拒绝安装",
            )
        })?;
    let bin = vane_core_manager::updater::install_kernel(state.http.client(), id, &dest)
        .await
        .map_err(|e| CommandError::from_anyhow("KERNEL_UPDATE_FAILED", &e))?;
    let record = state
        .km
        .register_kernel(id, &bin)
        .await
        .map_err(|e| CommandError::from_anyhow("KERNEL_UPDATE_FAILED", &e))?;
    Ok(format!(
        "{} 已更新到 {}",
        id,
        record.version.as_deref().unwrap_or("未知版本")
    ))
}

/// 归一化比较两串版本文本（都取第一段 x.y.z 数字序列），避免 `v1.19.0` 与 `Mihomo v1.19.0` 误判。
fn version_eq(current: &str, latest: &str) -> bool {
    fn numbers(text: &str) -> Vec<u32> {
        let mut out = Vec::new();
        let mut buf = String::new();
        for ch in text.chars() {
            if ch.is_ascii_digit() {
                buf.push(ch);
            } else if !buf.is_empty() {
                out.push(buf.parse().unwrap_or(0));
                buf.clear();
                if out.len() == 3 {
                    break;
                }
            }
        }
        if out.len() < 3 && !buf.is_empty() {
            out.push(buf.parse().unwrap_or(0));
        }
        out
    }
    numbers(current) == numbers(latest)
}

/// 注册随包内核。启动时在后台执行，避免阻塞窗口创建（单次 `-v` 探测约 50 ms/内核）。
pub async fn register_bundled_kernels(state: &AppState) -> Vec<String> {
    let mut registered = Vec::new();
    for id in ["mihomo"] {
        let Some(bin) = crate::state::locate_kernel(id) else {
            continue;
        };
        match state.km.register_kernel(id, &bin).await {
            Ok(rec) => {
                tracing::info!(
                    "{id} 已注册: {} ({})",
                    bin.display(),
                    rec.version.as_deref().unwrap_or("?")
                );
                registered.push(id.to_string());
            }
            Err(e) => tracing::warn!("{id} 注册失败: {e:#}"),
        }
    }
    registered
}

// Validate configuration and registration without stopping the existing instance.
pub(crate) async fn validate_start(
    state: &AppState,
    id: &str,
    nodes: &[vane_config_ir::ProxyNode],
    ports: &PortPlan,
) -> Result<vane_config_ir::GenerateOutcome, String> {
    let driver = state.km.driver(id).map_err(|e| e.to_string())?;
    let mut record = vane_storage::kernels::KernelRepository::new(&state.db)
        .get(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("内核未注册: {id}"))?;
    // `kernels` 表可被导入的备份整表替换，bin_path 会被直接执行：
    // 必须落在安装目录的 kernels/ 内，或与本程序自己定位到的内核一致。
    let bin = std::path::PathBuf::from(&record.bin_path);
    let located = crate::state::locate_kernel(id);
    if !crate::kernel_path::is_trusted(
        &bin,
        located.as_deref(),
        &crate::kernel_path::trusted_roots(),
    ) {
        let Some(found) = located else {
            return Err(if bin.is_file() {
                format!(
                    "内核 {id} 的路径不在受信任目录，已拒绝启动：{}",
                    bin.display()
                )
            } else {
                format!("内核 {id} 可执行文件不存在，请重新注册")
            });
        };
        // 典型来源是被替换的备份。用随包内核覆盖记录，避免用户卡在无法连接。
        tracing::warn!(
            target: "kernel",
            "内核路径不可信（{}），改用随包内核 {}",
            bin.display(),
            found.display()
        );
        record = state
            .km
            .register_kernel(id, &found)
            .await
            .map_err(|e| format!("重新注册内核失败: {e:#}"))?;
    }
    if !std::path::Path::new(&record.bin_path).is_file() {
        return Err(format!("内核 {id} 可执行文件不存在，请重新注册"));
    }
    driver
        .generate_config(nodes, ports)
        .await
        .map_err(|e| format!("配置校验失败: {e:#}"))
}

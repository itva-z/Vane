//! 首屏聚合与诊断导出编排（设计文档 §A2）。
//!
//! 锁纪律：快照类读取持 `lifecycle` 锁保证一致性；doctor 探测等外部 I/O
//! 必须在锁外执行。

use crate::state::AppState;
use serde::Serialize;
use vane_storage::nodes::NodeRepository;

use super::kernel::{kernels_inner, KernelDto};
use super::status::{proxy_status_inner, ProxyStatusDto};
use super::sysproxy::{read_system_proxy_cached, SystemProxyDto};

/// 概览页指标（SQL 聚合，不拉全量节点）。
#[derive(Serialize)]
pub struct SummaryDto {
    pub total_nodes: u32,
    pub alive_nodes: u32,
    pub avg_latency_ms: Option<u32>,
    pub subscriptions: u32,
    pub enabled_rules: u32,
    /// 随包 geoip.dat / geosite.dat 是否可用。
    /// 缺失时 geosite/geoip 规则不会生效，界面要把这两种规则类型禁用掉，
    /// 而不是让用户写完发现"规则加了但没用"。
    pub geo_available: bool,
}

#[derive(Serialize)]
pub struct BootstrapDto {
    pub status: ProxyStatusDto,
    pub system_proxy: SystemProxyDto,
    pub kernels: Vec<KernelDto>,
    pub summary: SummaryDto,
    /// 仅包含异常项；为空表示自检全部通过
    pub issues: Vec<crate::doctor::CheckItem>,
    pub autostart: crate::autostart::AutostartStatus,
    pub version: String,
    /// 构建时间（Unix 秒）与构建号（git 短哈希，脏树带 -dirty）。
    ///
    /// `build_ts` 是**运行时**读出来的（见 [`crate::build_stamp::exe_build_ts`]），不是编译期常量；
    /// 原因见该函数的文档——编译期时间戳会让每次改代码都重编整个 lib。
    pub build_ts: i64,
    pub build_rev: String,
}

pub(crate) fn summary_inner(state: &AppState) -> Result<SummaryDto, String> {
    let nodes = NodeRepository::new(&state.db, &*state.secrets)
        .stats()
        .map_err(|e| e.to_string())?;
    let subscriptions = vane_storage::subscriptions::SubscriptionRepository::new(&state.db)
        .count()
        .map_err(|e| e.to_string())?;
    let enabled_rules = vane_storage::rules::RuleRepository::new(&state.db)
        .enabled_count()
        .map_err(|e| e.to_string())?;
    Ok(SummaryDto {
        total_nodes: nodes.total,
        alive_nodes: nodes.alive,
        avg_latency_ms: nodes.avg_latency_ms,
        subscriptions,
        enabled_rules,
        geo_available: crate::state::locate_kernel("mihomo")
            .map(|bin| vane_core_manager::kernel::geo_files_available(&bin))
            .unwrap_or(false),
    })
}

/// 首屏一次性返回运行状态、系统代理、端口、路由模式与内核列表。
pub(crate) async fn bootstrap_snapshot(state: &AppState) -> Result<BootstrapDto, String> {
    let started = std::time::Instant::now();
    // 快照阶段持锁读取状态
    let (status, sp, kernels, summary, autostart) = {
        let _lifecycle = state.lifecycle.lock().await;
        let status = proxy_status_inner(state).await?;
        let sp = read_system_proxy_cached(state)?;
        let kernels = kernels_inner(state)?;
        let summary = summary_inner(state)?;
        let autostart = crate::autostart::status();
        (status, sp, kernels, summary, autostart)
    };
    // doctor 探测（注册表/端口 bind 等外部 I/O）放锁外执行，避免持 lifecycle 锁做慢操作
    let issues = crate::doctor::run(state).await;
    tracing::info!(
        target: "doctor",
        "自检完成，异常 {} 项：{}",
        issues.len(),
        issues
            .iter()
            .map(|item| format!("{}={:?}", item.id, item.status))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let dto = BootstrapDto {
        status,
        system_proxy: SystemProxyDto {
            enable: sp.enable,
            host: sp.host,
            port: sp.port,
            bypass: sp.bypass,
        },
        kernels,
        summary,
        autostart,
        issues,
        version: env!("CARGO_PKG_VERSION").to_string(),
        build_ts: crate::build_stamp::exe_build_ts(),
        build_rev: env!("VANE_BUILD_REV").to_string(),
    };
    tracing::info!(
        target: "bootstrap",
        "首屏聚合完成，耗时 {} ms",
        started.elapsed().as_millis()
    );
    Ok(dto)
}

/// 导出会话诊断文本（已脱敏）到数据目录，返回文件路径。
pub(crate) async fn export_diagnostics_inner(
    state: &AppState,
    min_level: Option<&str>,
) -> Result<String, String> {
    use std::fmt::Write;
    let runtime = {
        let _lifecycle = state.lifecycle.lock().await;
        proxy_status_inner(state).await?
    };
    let entries = state
        .diagnostics
        .entries(min_level.unwrap_or("INFO"), None)?;
    let mut text = String::from("Vane session diagnostics\nURLs and common credential fields are redacted; review before sharing.\nRaw kernel/file logs, node lists, subscriptions and configurations are not included.\nHealth checks describe the current entry/route only (possibly DIRECT).\n\n");
    let _ = writeln!(
        text,
        "mode={} active={} processes_running={} port={} tun_configured={}",
        runtime.mode, runtime.active, runtime.running, runtime.port, runtime.tun
    );
    for kernel in runtime.kernels {
        let _ = writeln!(
            text,
            "kernel={} running={}",
            crate::diagnostics::redact(&kernel.id),
            kernel.running
        );
    }
    let checked_at = runtime
        .health
        .checked_at
        .map(|ts| crate::local_time::format_local(ts as i64))
        .unwrap_or_else(|| "-".to_string());
    let _ = writeln!(text, "health={:?} latency_ms={:?} duration_ms={:?} checked_at={} consecutive_failures={} error={}",
        runtime.health.status, runtime.health.latency_ms, runtime.health.duration_ms, checked_at,
        runtime.health.consecutive_failures, crate::diagnostics::redact(runtime.health.error.as_deref().unwrap_or("")));
    for entry in entries {
        let _ = writeln!(
            text,
            "{} [{}] {}: {}",
            crate::local_time::format_local(entry.timestamp as i64),
            entry.level,
            crate::diagnostics::redact(&entry.target),
            crate::diagnostics::redact(&entry.message)
        );
    }
    let directory = state.data_dir.join("diagnostics");
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(|e| format!("创建诊断目录失败: {e}"))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = directory.join(format!("session-{stamp}.txt"));
    tokio::fs::write(&path, text)
        .await
        .map_err(|e| format!("写入诊断文件失败: {e}"))?;
    Ok(path.to_string_lossy().into_owned())
}

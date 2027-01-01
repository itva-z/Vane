//! 代理运行状态与候选池快照（设计文档 §4.3 / §7）。
//!
//! 状态查询刻意不参与 lifecycle 串行：连接/切换期间前端每 2 秒轮询一次，
//! 持锁会让轮询排队到操作结束。各状态量从独立的锁/缓存读取，允许短暂不一致。

use crate::connections::{TrafficRate, TrafficTotals};
use crate::state::AppState;
use serde::Serialize;

/// 2 秒轮询的聚合快照：一次 IPC 带回原来 4 个命令（proxy_status /
/// get_system_proxy / traffic / traffic_totals）的全部数据。
///
/// 各分量沿用各自的缓存（sysproxy 3s TTL、stale_build 10s TTL），聚合本身
/// 只读独立锁，不参与 lifecycle 串行。
#[derive(Serialize)]
pub struct RuntimeSnapshotDto {
    pub status: ProxyStatusDto,
    pub system_proxy: super::sysproxy::SystemProxyDto,
    pub traffic: TrafficRate,
    pub traffic_totals: TrafficTotals,
    /// 运行中系统代理被改写时的提醒；正常时为空。不触发自动写回。
    pub sysproxy_alert: Option<crate::doctor::CheckItem>,
}

/// 聚合快照组装：状态分量失败时整体失败（前端沿用原有降级语义），
/// 流量分量读内存缓存、永不失败。
pub(crate) async fn runtime_snapshot_inner(state: &AppState) -> Result<RuntimeSnapshotDto, String> {
    let status = proxy_status_inner(state).await?;
    let sp = super::sysproxy::read_system_proxy_cached(state)?;
    // traffic 命令顺带 note_activity()（有流量 ⇒ 巡检提速）——聚合后同样保留。
    let traffic = state.sites.traffic();
    if traffic.down_bps > 0 || traffic.up_bps > 0 {
        state.health.note_activity();
    }
    Ok(RuntimeSnapshotDto {
        status,
        system_proxy: super::sysproxy::SystemProxyDto {
            enable: sp.enable,
            host: sp.host,
            port: sp.port,
            bypass: sp.bypass,
        },
        traffic,
        traffic_totals: state.sites.totals(),
        sysproxy_alert: crate::doctor::runtime_sysproxy_alert(state).await,
    })
}

#[derive(Serialize)]
pub struct ProxyStatusDto {
    pub kernel: Option<String>,
    pub port: u16,
    pub running: bool,
    /// off / single
    pub mode: String,
    pub active: bool,
    pub tun: bool,
    /// smart / global / direct
    pub routing_mode: String,
    pub kernels: Vec<KernelStatusDto>,
    pub health: crate::health::HealthSnapshot,
    /// 当前节点名。未连接时为空。
    pub node_name: Option<String>,
    /// 磁盘上的 exe 比运行中的实例更新（换了构建没重启，单实例只会唤起旧进程）。
    pub stale_build: bool,
    /// 内核崩溃循环统计（S-02）。未连接时为零值。
    pub crash: CrashDto,
    /// 实际出口节点（来自控制器 `GET /proxies/PROXY.now`，后台每 5s 刷新）。
    pub active_node: Option<String>,
    /// 手动目标节点；自动模式为空。
    pub desired_node: Option<String>,
    /// 最近切换记录（原因/时间/延迟差）。
    pub last_switch: Option<crate::connections::SwitchRecord>,
}

#[derive(Serialize)]
pub struct KernelStatusDto {
    pub id: String,
    pub running: bool,
}

#[derive(Serialize)]
pub struct CrashDto {
    pub count: u32,
    pub last_exit_code: Option<i32>,
    pub last_exit_at: Option<i64>,
    pub gave_up: bool,
}

impl From<vane_core_manager::CrashReport> for CrashDto {
    fn from(report: vane_core_manager::CrashReport) -> Self {
        Self {
            count: report.count,
            last_exit_code: report.last_exit_code,
            last_exit_at: report.last_exit_at,
            gave_up: report.gave_up,
        }
    }
}

#[derive(Serialize)]
pub struct CandidatePoolDto {
    /// 池内成员，按生成配置时的顺序（第一个是启动时的当前节点）。
    pub members: Vec<PoolMemberDto>,
    /// 控制器回报的实际出口。
    pub active: Option<String>,
    /// 手动目标节点（自动模式为空）。
    pub desired: Option<String>,
    /// 最近一次切换记录。
    pub last_switch: Option<crate::connections::SwitchRecord>,
    /// 切换时间线（新的在前，最多 20 条）。
    pub history: Vec<crate::connections::SwitchRecord>,
    /// 当前路由模式。
    pub routing_mode: String,
}

/// 候选池成员（只读视图，用于「为什么是这条线路」的解释）。
#[derive(Serialize)]
pub struct PoolMemberDto {
    pub id: i64,
    pub name: String,
    pub latency_ms: Option<u32>,
    /// 节点在库里是否仍然有效（订阅刷新可能已删除它）。
    pub alive: bool,
    /// 是否为当前实际出口。
    pub current: bool,
}

/// 汇总运行状态：active_plan 快照 + 内核进程 + 健康检查 + 崩溃统计。
/// 只读各自独立的锁，不参与 lifecycle 串行。
pub(crate) async fn proxy_status_inner(state: &AppState) -> Result<ProxyStatusDto, String> {
    let plan = state.active_plan.lock().await.clone();
    let statuses = state.km.status().await;
    let mut kernels = statuses
        .iter()
        .map(|(id, running)| KernelStatusDto {
            id: id.clone(),
            running: *running,
        })
        .collect::<Vec<_>>();
    if let Some(plan) = &plan {
        for id in &plan.kernel_ids {
            if !kernels.iter().any(|kernel| &kernel.id == id) {
                kernels.push(KernelStatusDto {
                    id: id.clone(),
                    running: false,
                });
            }
        }
    }
    let active = plan.is_some() || !statuses.is_empty();
    let running = !kernels.is_empty() && kernels.iter().all(|kernel| kernel.running);
    // 一次取快照：切换记录现在带候选明细，避免每 2 秒轮询重复克隆整条时间线。
    let run = state.proxy_state.get();
    Ok(ProxyStatusDto {
        port: match &plan {
            Some(plan) => plan.port,
            None => crate::ports::load(&state.db)?,
        },
        kernel: plan.as_ref().map(|plan| plan.kernel_ids.join(" + ")),
        running,
        mode: if active { "single" } else { "off" }.to_owned(),
        active,
        tun: plan.as_ref().is_some_and(|plan| plan.tun),
        routing_mode: plan
            .as_ref()
            .map(|plan| plan.routing_mode.as_str().to_string())
            .unwrap_or(crate::routing::load(&state.db)?.as_str().to_string()),
        kernels,
        health: state.health.snapshot(),
        node_name: plan.as_ref().and_then(|plan| plan.node_name.clone()),
        stale_build: stale_build(state),
        crash: state.km.crash_report("mihomo").await.into(),
        active_node: run.active_node,
        desired_node: run.desired_node,
        last_switch: run.last_switch,
    })
}

/// 读取候选池：哪几个节点在池里、各自延迟多少、当前用的是谁。
/// 只读、不参与 lifecycle 串行；由诊断页手动刷新，不做轮询。
pub(crate) async fn candidate_pool_inner(state: &AppState) -> Result<CandidatePoolDto, String> {
    let routing_mode = crate::routing::load(&state.db)?.as_str().to_string();
    let Some(plan) = state.active_plan.lock().await.clone() else {
        let snapshot = state.proxy_state.get();
        return Ok(CandidatePoolDto {
            members: Vec::new(),
            active: None,
            desired: None,
            last_switch: snapshot.last_switch,
            history: snapshot.history,
            routing_mode,
        });
    };
    // 只读元数据（不碰钥匙串）：这里只需要延迟与存活状态。
    let db = state.db.clone();
    let secrets = state.secrets.clone();
    let summaries = tokio::task::spawn_blocking(move || {
        vane_storage::nodes::NodeRepository::new(&db, &*secrets).list_node_summaries(None, true)
    })
    .await
    .map_err(|e| format!("读取节点列表失败: {e}"))?
    .map_err(|e| e.to_string())?;
    let active = state.proxy_state.get().active_node.clone();
    let members = plan
        .pool
        .iter()
        .map(|member| {
            let summary = summaries
                .iter()
                .find(|summary| summary.fingerprint == member.fingerprint);
            PoolMemberDto {
                id: member.id,
                name: member.name.clone(),
                latency_ms: summary.and_then(|summary| summary.latency_ms),
                alive: summary.is_some_and(|summary| summary.alive),
                current: active.as_deref() == Some(member.name.as_str())
                    || (active.is_none() && plan.node_id == Some(member.id)),
            }
        })
        .collect();
    Ok(CandidatePoolDto {
        members,
        active,
        desired: state.proxy_state.get().desired_node,
        last_switch: state.proxy_state.get().last_switch,
        history: state.proxy_state.get().history,
        routing_mode,
    })
}

/// 运行中的实例是否已被磁盘上的新 exe 取代。
/// 换了 exe 但没退出托盘时，单实例插件只会唤起旧进程——这正是"改了没生效"的根源。
///
/// 界面每 2 秒轮询一次状态，stat 磁盘文件没有必要这么频繁：
/// 结果缓存 10 秒（换构建后最多 10 秒才提示，用户无感）。
fn stale_build(state: &AppState) -> bool {
    state
        .stale_build_cache
        .get_or_compute(|| Ok::<bool, std::convert::Infallible>(compute_stale_build(state)))
        .unwrap_or(false)
}

fn compute_stale_build(state: &AppState) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Ok(mtime) = std::fs::metadata(exe).and_then(|m| m.modified()) else {
        return false;
    };
    // 1 秒容差：构建脚本落盘与进程启动可能在同一秒内
    mtime > state.started_at + std::time::Duration::from_secs(1)
}

//! 代理会话生命周期：启动事务、替换实例、停止与状态（编排层的最底层事务）。
//!
//! `replace_locked` 是唯一允许「停内核 → 起新内核」的地方，带快照回滚：
//! 新配置启动失败时恢复旧实例，失败叠失败则清理到「代理未运行」的确定态。

use crate::error::{CommandError, CommandResult};
use crate::service::{
    cleanup_runtime_artifacts, clear_owned_system_proxy, start_single_locked, NodePick,
};
use crate::state::{ActivePlan, AppState};
use vane_config_ir::{ProxyNode, RoutingMode};
use vane_core_manager::{PortPlan, StartReport};

pub async fn apply(
    state: &AppState,
    tun: bool,
    routing: RoutingMode,
    pick: NodePick,
) -> CommandResult<String> {
    let _lifecycle = state.lifecycle.lock().await;
    start_single_locked(state, "mihomo", tun, routing, pick)
        .await
        .map_err(crate::error::classify_start)
}

pub(crate) async fn replace_locked(
    state: &AppState,
    nodes: &[ProxyNode],
    ports: &PortPlan,
    plan: ActivePlan,
) -> Result<StartReport, String> {
    crate::service::failover::invalidate_probes();
    let previous = state.active_plan.lock().await.clone();
    let snapshot = state
        .km
        .snapshot("mihomo")
        .await
        .map_err(|e| format!("保存原运行配置失败: {e:#}"))?;
    state.health.stop();
    state.sites.pause();
    state.km.stop().await;
    let started = async {
        let report = state
            .km
            .start_nodes("mihomo", nodes, ports)
            .await
            .map_err(|e| format!("{e:#}"))?;
        confirm_selection(&plan).await?;
        Ok::<_, String>(report)
    }
    .await;
    match started {
        Ok(report) => {
            resume(state, plan).await;
            Ok(report)
        }
        Err(error) => {
            let error = format!("{error:#}");
            if let (Some(snapshot), Some(previous)) = (snapshot, previous) {
                let recovery = async {
                    state
                        .km
                        .restore(snapshot)
                        .await
                        .map_err(|e| format!("{e:#}"))?;
                    confirm_selection(&previous).await
                }
                .await;
                match recovery {
                    Ok(()) => {
                        resume(state, previous).await;
                        return Err(format!("{error}；已恢复原运行配置"));
                    }
                    Err(recovery) => {
                        let cleanup = stop_locked(state).await;
                        return Err(with_cleanup(
                            format!("{error}；恢复原运行配置失败: {recovery}"),
                            cleanup,
                        ));
                    }
                }
            }
            let cleanup = stop_locked(state).await;
            Err(with_cleanup(error, cleanup))
        }
    }
}

async fn confirm_selection(plan: &ActivePlan) -> Result<(), String> {
    if let Some(name) = plan.node_name.as_deref() {
        // 用启动时确定的 api_port，不重算 controller_port——内核运行时
        // bind 探测会返回下一个「空闲」端口（19091），而非实际监听的 19090。
        let port = plan.api_port;
        let secret = &plan.api_secret;
        if crate::connections::proxy_now(port, secret).await?.as_str() != name {
            crate::connections::switch_proxy_confirmed(name, port, secret).await?;
        }
    }
    Ok(())
}

async fn resume(state: &AppState, plan: ActivePlan) {
    state
        .local_proxy_port
        .store(plan.port, std::sync::atomic::Ordering::SeqCst);
    state.proxy_state.set_active_node(plan.node_name.clone());
    if plan.routing_mode != RoutingMode::Direct {
        state
            .health
            .start(std::net::SocketAddr::from(([127, 0, 0, 1], plan.port)));
    }
    state.sites.watch(plan.api_port, plan.api_secret.clone());
    *state.active_plan.lock().await = Some(plan);
}

fn with_cleanup(error: String, cleanup: CommandResult<()>) -> String {
    match cleanup {
        Ok(()) => format!("{error}；代理当前未运行，请重新连接"),
        Err(cleanup) => format!("{error}；恢复系统代理失败: {}", cleanup.message),
    }
}

pub async fn stop(state: &AppState) -> CommandResult<()> {
    let _lifecycle = state.lifecycle.lock().await;
    stop_locked(state).await
}

/// 已持有 `lifecycle`：若启动残留仍待清理，先消费标记再 `stop_locked`。
/// 清理失败只记日志，不阻止后续启动。
pub(crate) async fn finish_startup_cleanup_locked(state: &AppState) {
    if let Err(error) =
        crate::startup_cleanup::run_if_pending(&state.startup_cleanup, || stop_locked(state)).await
    {
        tracing::warn!("清理残留系统代理失败: {}", error.message);
    }
}

/// 后台启动清理：获取 `lifecycle` 后最多执行一次已持锁清理。
pub(crate) async fn run_startup_cleanup(state: &AppState) {
    if !state.startup_cleanup.is_pending() {
        return;
    }
    let _lifecycle = state.lifecycle.lock().await;
    finish_startup_cleanup_locked(state).await;
}

pub(crate) fn session_stamp(plan: &ActivePlan) -> crate::startup_cleanup::SessionStamp {
    crate::startup_cleanup::SessionStamp {
        api_secret: plan.api_secret.clone(),
        port: plan.port,
    }
}

pub(crate) async fn current_session_stamp(
    state: &AppState,
) -> Option<crate::startup_cleanup::SessionStamp> {
    state.active_plan.lock().await.as_ref().map(session_stamp)
}

/// 内核放弃重启后：核对会话仍是旧会话，才停止并恢复系统代理。
///
/// 观察快照必须在获取 `lifecycle` 之前完成，避免持 `active_plan` 再去抢外层锁。
pub(crate) async fn recover_kernel_gave_up(state: &AppState) {
    let observed = current_session_stamp(state).await;
    let _lifecycle = state.lifecycle.lock().await;
    let still_gave_up = state.km.crash_report("mihomo").await.gave_up;
    let current = current_session_stamp(state).await;
    match crate::startup_cleanup::recover_gave_up_session(
        still_gave_up,
        observed,
        current,
        || async { stop_locked(state).await.map_err(|error| error.message) },
    )
    .await
    {
        Ok(true) => tracing::info!("内核放弃重启，已停止会话并恢复系统代理"),
        Ok(false) => tracing::info!("内核放弃重启，但当前已不是旧会话，跳过停止"),
        Err(error) => tracing::warn!("内核放弃重启后恢复系统代理失败: {error}"),
    }
}

pub(crate) async fn stop_locked(state: &AppState) -> CommandResult<()> {
    // 任意停止路径都结束启动清理义务，避免正常连接建立后再被后台任务误杀。
    state.startup_cleanup.mark_done();
    crate::service::failover::invalidate_probes();
    state.health.stop();
    state.sites.pause();
    state.km.stop().await;
    // 内核配置由 km.stop() 按运行实例删除；脱敏运行时配置归应用层，
    // 同一条停止路径（含启动时的残留清理）一并删掉。
    cleanup_runtime_artifacts(state);
    *state.active_plan.lock().await = None;
    state
        .local_proxy_port
        .store(0, std::sync::atomic::Ordering::SeqCst);
    state.proxy_state.set_active_node(None);
    state.proxy_state.set_desired_node(None);
    tracing::info!("代理已停止，入口巡检已取消");
    clear_owned_system_proxy(state)
        .map_err(|e| CommandError::new("SYSTEM_PROXY_FAILED", e).with_retryable(true))
}

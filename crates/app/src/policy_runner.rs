//! 换线策略的后台任务（方案 C 的运行时）。
//!
//! 每 10 秒向内核要一次当前出口的真实 URL 延迟，把结果喂给 [`Policy`]：
//! - 成功：什么也不做（绝不因为“别的节点更快”而切换）；
//! - 连续失败 3 次：在候选池里探测，换到第一个探测成功的节点；
//! - 池内候选全死：扩展候选池（排除刚失败的节点）后重试；
//! - 扩展后仍无可用节点：进入降级慢重试（不再每 30 秒热加载一次配置）；
//! - 预算耗尽后：按退避窗口做低频恢复检查，网络或节点恢复后回到正常换线；
//! - 网络环境变化（换 Wi-Fi / 唤醒）：丢掉旧失败计数与切换预算，尽早重试。
//!
//! 手动模式和直连模式完全不探测、不写入：出口是用户的决定。
//! 恢复检查走既有 `failover_once`：探测在 `lifecycle` 之外，提交用 `try_lock`，
//! 用户的手动切换、断开、重连可以随时抢占。

use crate::policy::{auto_mode_active, Decision, Policy};
use crate::service::failover::{failover_once, probe_alive, FailoverOutcome, FailoverTrigger};
use crate::state::AppState;
use std::time::Duration;
use tauri::Manager;

/// 稳态巡检间隔。
///
/// 3 次失败 = 约 20s；节点刚坏时平均 10s 才第一次探测到，加上候选探测（≤2s/个），
/// 最坏约 32s 换走。比旧的 90s（30s × 3 + 重启）快一个数量级。
/// 一次请求 / 10s 对内核和网络都可忽略，也不再按失败次数在 5s/15s/60s 之间调参。
const PROBE_INTERVAL: Duration = Duration::from_secs(10);
/// 未连接时的等待：只是等一个运行计划，不必占用探测预算。
const IDLE_INTERVAL: Duration = Duration::from_secs(5);

pub async fn run(app: tauri::AppHandle) {
    let mut policy = Policy::new();
    let mut told_degraded = false;
    let mut session: Option<String> = None;
    // 网络切换/系统唤醒由 net_watch 广播：不必等满一个 10 秒巡检周期，
    // 且策略巡检不会和 DoH 优选争抢同一个 Notify 唤醒名额。
    let mut wake = app.state::<AppState>().net_wake.subscribe();
    loop {
        // 先巡检：连接建立后立刻看一次出口，不必空等一个周期。
        let wait = tick(&app, &mut policy, &mut told_degraded, &mut session).await;
        let woken = tokio::select! {
            _ = wake.changed() => true,
            _ = tokio::time::sleep(wait) => false,
        };
        if woken {
            // 网络换了：上一轮的失败计数和切换预算描述的是另一张网，不能拿来
            // 决定“现在还要不要等 / 还能不能换”。换网后立刻进入下一轮巡检。
            policy.on_network_change();
            told_degraded = false;
            app.state::<AppState>().node_health.clear();
        }
    }
}

async fn tick(
    app: &tauri::AppHandle,
    policy: &mut Policy,
    told_degraded: &mut bool,
    session: &mut Option<String>,
) -> Duration {
    let state = app.state::<AppState>();
    let Some(plan) = state.active_plan.lock().await.clone() else {
        policy.reset();
        *told_degraded = false;
        *session = None;
        return IDLE_INTERVAL;
    };
    // `api_port` 可能在重连时复用；`api_secret` 随每次运行实例随机生成，
    // 才是可靠的会话代次。上一会话的失败计数和切换预算不能带过来。
    if crate::policy::session_changed(session.as_deref(), &plan.api_secret) {
        policy.reset();
        *told_degraded = false;
        *session = Some(plan.api_secret.clone());
    }
    if plan.routing_mode == vane_config_ir::RoutingMode::Direct {
        policy.reset();
        *told_degraded = false;
        return PROBE_INTERVAL;
    }
    // 手动模式：用户拥有出口。这里连探测都不做，避免任何“自动”的可能。
    let mode = match crate::selection::load(&state.db) {
        Ok(selection) => selection.mode,
        Err(error) => {
            tracing::warn!("读取节点选择失败: {error}");
            return PROBE_INTERVAL;
        }
    };
    if !auto_mode_active(true, false, &mode) {
        policy.reset();
        *told_degraded = false;
        return PROBE_INTERVAL;
    }

    // 观测点只有一个：内核。控制器不可达时不下任何结论。
    let Ok(current) = crate::connections::proxy_now(plan.api_port, &plan.api_secret).await else {
        return PROBE_INTERVAL;
    };
    // 与候选探测共用同一套尺子：任一目标成功即算活，并在成功后取消其它目标。
    // 控制器不可用与节点出口失败都不在这里直接换线，交给策略连续失败阈值处理。
    let delay = match probe_alive(&current, plan.api_port, &plan.api_secret).await {
        Ok(delay) => Some(delay),
        Err(error @ crate::service::failover::ProbeFailure::NodeUnreachable(_)) => {
            tracing::debug!(target: "connect", "当前出口探测失败: {error}");
            None
        }
        Err(error) => {
            // 控制器/响应层故障不是节点故障，不能计入连续失败或触发换线。
            tracing::warn!(target: "connect", "无法判定当前节点状态: {error}");
            return PROBE_INTERVAL;
        }
    };
    // 把这次真实探测的结果同步给健康快照：自动模式下 health 的定时巡检
    // 看到外部观测很新就不再自己探测，两套巡检合并成一次请求。
    state.health.report_external(delay);
    let ok = delay.is_some();

    // 节点级失败记忆：当前出口反复失败时同步记账，换线后旧节点在窗口内不再进池。
    if let Some(fingerprint) = plan
        .pool
        .iter()
        .find(|member| member.name == current)
        .map(|member| member.fingerprint.as_str())
    {
        if ok {
            state.node_health.record_success(fingerprint);
        } else if state.node_health.record_failure(fingerprint) {
            tracing::info!(
                target: "connect",
                "节点 {current} 连续探测失败，{}s 内不再进入候选池",
                crate::node_health::OPEN_FOR.as_secs()
            );
        }
    }

    let now = crate::switch::unix_now();
    match policy.on_probe(ok, now) {
        Decision::Failover => {
            let trigger =
                FailoverTrigger::current_failed(policy.failure_started_at(), policy.failures());
            match failover_once(&state, &trigger).await {
                Ok(FailoverOutcome::Switched) => {
                    policy.on_switched();
                    *told_degraded = false;
                    crate::emit_notice(app, "当前线路不可用，已自动换线", "success");
                }
                // 出口已经被别人改过（手动切换、订阅刷新、代理停止）：换线任务结束，
                // 当前故障周期作废，下一次探测重新开始计数。
                Ok(FailoverOutcome::Unchanged) => policy.reset(),
                Ok(FailoverOutcome::Unavailable(error)) => {
                    policy.on_switch_unavailable();
                    if !*told_degraded {
                        *told_degraded = true;
                        tracing::warn!("自动换线未完成: {}", crate::diagnostics::redact(&error));
                        crate::emit_notice(app, &error, "error");
                    } else {
                        tracing::debug!("自动换线仍未完成: {}", crate::diagnostics::redact(&error));
                    }
                }
                // 候选池已经扩展过，仍然一条都没探通：不是“稍后重试”，是节点侧不可用。
                // 进降级慢重试，避免本机长期离线时每 30 秒热加载一次内核配置。
                Ok(FailoverOutcome::Exhausted(error)) => {
                    policy.on_switch_failed();
                    if !*told_degraded {
                        *told_degraded = true;
                        tracing::warn!("自动换线未完成: {}", crate::diagnostics::redact(&error));
                        crate::emit_notice(app, &error, "error");
                    } else {
                        tracing::debug!("自动换线仍未完成: {}", crate::diagnostics::redact(&error));
                    }
                }
                Err(error) => {
                    policy.on_switch_failed();
                    if !*told_degraded {
                        *told_degraded = true;
                        tracing::warn!("自动换线未完成: {}", crate::diagnostics::redact(&error));
                        crate::emit_notice(app, &error, "error");
                    } else {
                        tracing::debug!("自动换线仍未完成: {}", crate::diagnostics::redact(&error));
                    }
                }
            }
        }
        Decision::Degraded => {
            if !*told_degraded {
                *told_degraded = true;
                crate::emit_notice(app, "当前线路不可用，请在下方另选一条。", "error");
            }
        }
        _ => {
            if policy.phase() == crate::policy::Phase::Healthy {
                *told_degraded = false;
            }
        }
    }
    PROBE_INTERVAL
}

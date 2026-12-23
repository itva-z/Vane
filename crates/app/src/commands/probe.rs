//! 探活、站点/流量观测命令（设计文档 §7）——薄壳，分流解释编排见 [`crate::service::probe`]。

use crate::error::{CommandError, CommandResult};
use crate::service as svc;
use crate::state::AppState;
use serde::Serialize;
use tauri::State;

pub use svc::probe::{ExitIpDto, RouteExplanationDto, SpeedTestDto};

/// 查询当前出口 IP：经本机代理真实访问，反映用户对外的实际地址。
#[tauri::command]
pub async fn get_exit_ip(state: State<'_, AppState>) -> CommandResult<ExitIpDto> {
    svc::probe::exit_ip_inner(&state)
        .await
        .map_err(|e| CommandError::new("HEALTH_PROBE_FAILED", e))
}

/// 一键带宽测速：经本机代理下载固定体积并折算 Mbps（单次尝试消耗约 10 MB 流量）。
/// 主源被限流（429）时自动换备用源；下载过程中向界面推 `speed-progress` 事件。
#[tauri::command]
pub async fn run_speed_test(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> CommandResult<SpeedTestDto> {
    svc::probe::speed_test_inner(&app, &state)
        .await
        .map_err(|e| CommandError::new("HEALTH_PROBE_FAILED", e))
}

#[tauri::command]
pub async fn url_ping(state: State<'_, AppState>) -> CommandResult<crate::health::HealthSnapshot> {
    state
        .health
        .check()
        .await
        .map_err(|e| CommandError::new("HEALTH_PROBE_FAILED", e))
}

/// 解释 host:port 的分流走向（「这个域名会走哪条规则」）。
#[tauri::command]
pub async fn explain_route(
    state: State<'_, AppState>,
    host: String,
    port: u16,
) -> CommandResult<RouteExplanationDto> {
    svc::probe::explain_route_inner(&state, host, port)
        .await
        .map_err(|e| CommandError::new("ROUTE_EXPLAIN_FAILED", e))
}

#[tauri::command]
pub async fn list_site_log(
    state: State<'_, AppState>,
) -> Result<Vec<crate::connections::SiteHit>, String> {
    let sites = state.sites.clone();
    // 最多 300 条的克隆在阻塞线程池做，别占着 WebView2 的 UI 线程。
    Ok(tokio::task::spawn_blocking(move || sites.list())
        .await
        .unwrap_or_default())
}

/// 实时速率（字节/秒）。内核未运行时返回 0。
#[tauri::command]
pub fn traffic(state: State<'_, AppState>) -> crate::connections::TrafficRate {
    let rate = state.sites.traffic();
    // 有实际流量说明用户正在用：把巡检提速到 20s，节点挂了能更早发现。
    if rate.down_bps > 0 || rate.up_bps > 0 {
        state.health.note_activity();
    }
    rate
}

/// 本次连接累计流量（字节）。断开/未连接时为 0，连接重置后从 0 重新计。
#[tauri::command]
pub fn traffic_totals(state: State<'_, AppState>) -> crate::connections::TrafficTotals {
    state.sites.totals()
}

/// 入口层探活：本地端口能否建立 TCP 连接。
///
/// 与 health 的真实请求分开：端口不通说明内核没起来，真实请求失败说明线路有问题。
#[tauri::command]
pub async fn probe_entry(port: Option<u16>) -> CommandResult<EntryProbe> {
    let port = match port {
        Some(port) => port,
        None => {
            return Err(CommandError::new(
                "ENTRY_PROBE_FAILED",
                "缺少本地端口，无法探测入口",
            ))
        }
    };
    let started = std::time::Instant::now();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let connect = tokio::net::TcpStream::connect(addr);
    match tokio::time::timeout(std::time::Duration::from_millis(1500), connect).await {
        Ok(Ok(_stream)) => Ok(EntryProbe {
            ok: true,
            latency_ms: Some(started.elapsed().as_millis().min(u32::MAX as u128) as u32),
            error: None,
        }),
        Ok(Err(error)) => Ok(EntryProbe {
            ok: false,
            latency_ms: None,
            error: Some(error.to_string()),
        }),
        Err(_) => Ok(EntryProbe {
            ok: false,
            latency_ms: None,
            error: Some("本地端口连接超时".into()),
        }),
    }
}

#[derive(Serialize)]
pub struct EntryProbe {
    pub ok: bool,
    pub latency_ms: Option<u32>,
    pub error: Option<String>,
}

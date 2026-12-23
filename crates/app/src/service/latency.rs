//! 节点测速编排（设计文档 §7）：并发探测 + 分批落库 + 逐条进度事件。
//!
//! 需要 `AppHandle` 发 `latency-progress` / `latency-result` 事件：
//! 长列表下用户按台看到进度，而不是等整轮结束。

use crate::state::AppState;
use serde::Serialize;
use std::sync::OnceLock;
use std::time::Duration;
use tauri::Emitter;
use vane_storage::nodes::NodeRepository;

static LATENCY_PROBE_GATE: OnceLock<crate::probe_gate::ProbeGate<Option<u32>, String>> =
    OnceLock::new();

fn latency_probe_gate() -> &'static crate::probe_gate::ProbeGate<Option<u32>, String> {
    LATENCY_PROBE_GATE.get_or_init(|| {
        crate::probe_gate::ProbeGate::with_budget(
            crate::probe_gate::shared_budget(),
            Duration::from_millis(750),
        )
    })
}

#[derive(Serialize)]
pub struct LatencyDto {
    pub fingerprint: String,
    pub latency_ms: Option<u32>,
}

/// 单台节点的测速结果(事件名 `latency-result`)，用于界面逐条实时刷新。
#[derive(Serialize, Clone, Copy)]
pub struct LatencyResult {
    pub node_id: i64,
    pub latency_ms: Option<u32>,
}

/// 测速进度事件负载(事件名 `latency-progress`)。
#[derive(Serialize, Clone, Copy)]
pub struct LatencyProgress {
    pub done: u32,
    pub total: u32,
}

/// 全量测速：32 路并发 TCP 探测，结果按批落库并逐条推送界面。
pub(crate) async fn run_latency_test(
    app: &tauri::AppHandle,
    state: &AppState,
) -> Result<Vec<LatencyDto>, String> {
    use std::sync::Arc as StdArc;
    use tokio::sync::Semaphore;
    use tokio::task::JoinSet;

    // 只读元数据（不水合凭据）：2000 条订阅也只是 SQL + 反序列化。
    // 老实现会为每条线路读一次 Windows 凭据，超时几乎总是卡在这里。
    let db = state.db.clone();
    let secrets = state.secrets.clone();
    let loading = tokio::task::spawn_blocking(move || {
        NodeRepository::new(&db, &*secrets).list_node_summaries(None, true)
    });
    let records = tokio::time::timeout(std::time::Duration::from_secs(15), loading)
        .await
        .map_err(|_| "读取节点列表超时，请稍后重试".to_string())?
        .map_err(|e| format!("读取节点任务失败: {e}"))?
        .map_err(|e| format!("读取节点失败: {e:#}"))?;

    // 只有真正排入探测队列的节点才计入分母；坏地址和未知协议会被跳过，
    // 不能让进度永远停在 N-1/N。
    let records: Vec<_> = records
        .into_iter()
        .filter(crate::selection::probeable)
        .collect();
    let total = records.len() as u32;
    state
        .latency_cancel
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let _ = app.emit("latency-progress", LatencyProgress { done: 0, total });

    let sem = StdArc::new(Semaphore::new(32));
    let mut set: JoinSet<(i64, String, Option<u32>)> = JoinSet::new();
    for r in records {
        let kind = r.protocol_kind.expect("测速队列已过滤未知协议");
        let permit = StdArc::clone(&sem).acquire_owned().await.unwrap();
        let server = r.server.clone();
        let port = r.port;
        let fp = r.fingerprint.clone();
        let node_id = r.id;
        let gate = latency_probe_gate();
        let probe_key = format!("{fp}:{server}:{port}:{kind:?}");
        set.spawn(async move {
            let result = gate
                .run(&probe_key, async move {
                    Ok(
                        vane_core_manager::latency::probe_endpoint_latency(&server, port, kind)
                            .await,
                    )
                })
                .await
                .and_then(|result| result.ok())
                .flatten();
            drop(permit);
            (node_id, fp, result)
        });
    }

    let mut out = Vec::with_capacity(total as usize);
    let mut done = 0u32;
    // 写库按批提交：逐条提交时 2000 条线路 = 2000 次 WAL 提交 + fsync，
    // 测速尾段会卡在磁盘上。
    let mut pending: Vec<(String, Option<u32>)> = Vec::new();
    // 按完成顺序收结果:长列表下用户马上就能看到进度,而不是等最后一台超时。
    while let Some(joined) = set.join_next().await {
        if state
            .latency_cancel
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            set.abort_all();
            break;
        }
        done += 1;
        if let Ok((node_id, fp, ms)) = joined {
            pending.push((fp.clone(), ms));
            if pending.len() >= 32 {
                flush_latencies(state, &mut pending);
            }
            // 每出一台就推给界面：长列表不必等整轮结束才看到数字。
            let _ = app.emit(
                "latency-result",
                LatencyResult {
                    node_id,
                    latency_ms: ms,
                },
            );
            out.push(LatencyDto {
                fingerprint: fp,
                latency_ms: ms,
            });
        }
        let _ = app.emit("latency-progress", LatencyProgress { done, total });
    }
    flush_latencies(state, &mut pending);
    Ok(out)
}

/// 把攒下的测速结果一次提交写库；失败只记录，不中断整轮测速。
pub(crate) fn flush_latencies(state: &AppState, pending: &mut Vec<(String, Option<u32>)>) {
    if pending.is_empty() {
        return;
    }
    let batch = std::mem::take(pending);
    if let Err(error) = NodeRepository::new(&state.db, &*state.secrets).set_latencies(&batch) {
        tracing::warn!("保存测速结果失败: {error:#}");
    }
}

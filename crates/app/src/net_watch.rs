//! 网络切换与系统唤醒感知（设计文档 §7：运行中不做延迟追逐，但环境变了要立刻复检）。
//!
//! 后台每 [`SCAN_INTERVAL`] 比较一次活动接口指纹，并用时钟跳变识别休眠唤醒。
//! 命中后：连接中先立刻唤醒策略巡检与 DoH 优选，再跑健康检查（否则健康传感器
//! 空闲时要 60 秒才看一次），并通知界面刷新状态。健康检查最长 8 秒，不能挡在
//! `net_wake` 前面，否则换网/唤醒后的复检会被额外推迟。

use crate::net_detect::{
    current_fingerprint, woke_from_sleep, HEALTH_TIMEOUT, SCAN_INTERVAL, SETTLE_DELAY,
};
use crate::state::AppState;
use std::sync::atomic::Ordering;
use std::time::{Instant, SystemTime};
use tauri::{Emitter, Manager};

#[derive(Clone, Copy)]
enum Change {
    Network,
    Wake,
}

impl Change {
    fn label(self) -> &'static str {
        match self {
            Change::Network => "网络变化",
            Change::Wake => "系统唤醒",
        }
    }
}

pub async fn run(app: tauri::AppHandle) {
    let mut fingerprint = current_fingerprint();
    let mut mono = Instant::now();
    let mut wall = SystemTime::now();

    loop {
        tokio::time::sleep(SCAN_INTERVAL).await;
        let now_mono = Instant::now();
        let now_wall = SystemTime::now();
        let next = current_fingerprint();

        let change = if next != fingerprint {
            fingerprint = next;
            Some(Change::Network)
        } else if woke_from_sleep(mono, wall, now_mono, now_wall) {
            Some(Change::Wake)
        } else {
            None
        };
        mono = now_mono;
        wall = now_wall;

        let Some(change) = change else {
            continue;
        };
        // 接口刚出现时地址分配可能还没结束，等一拍再动作；同时把指纹基线更新到最新，
        // 避免 DHCP 完成后的二次变化再触发一轮。
        tokio::time::sleep(SETTLE_DELAY).await;
        fingerprint = current_fingerprint();

        handle_change(&app, change).await;
        // 稳定等待 + 健康检查最长约 10 秒；若不重置基线，下一轮可能把这段耗时
        // 误判成 ≥ 20 秒的轮询缺口（唤醒）。期间若又发生了一次网络变化，下一轮
        // 会重新检测并再触发一次，这里不需要额外状态。
        mono = Instant::now();
        wall = SystemTime::now();
    }
}

async fn handle_change(app: &tauri::AppHandle, change: Change) {
    let state = app.state::<AppState>();
    let connected = state.local_proxy_port.load(Ordering::SeqCst) != 0;
    tracing::info!(
        target: "network",
        "检测到{}，{}",
        change.label(),
        if connected { "立即复检线路" } else { "当前未连接" }
    );

    if connected {
        // 策略巡检与 DoH 优选都要收到同一个事件；watch 序号不会像 notify_one
        // 那样只唤醒其中一个等待者。先发通知再做健康检查：后者最长 8 秒，
        // 不能把换网/唤醒后的策略复检再往后推。此处不持 lifecycle / active_plan /
        // db/health 锁，也不在持锁状态下等待外部 I/O。
        state
            .net_wake
            .send_modify(|generation| *generation = generation.wrapping_add(1));
        // 健康传感器正常时空闲 60 秒才看一次；网络切换/唤醒后必须立刻确认线路还在。
        let _ = tokio::time::timeout(HEALTH_TIMEOUT, state.health.check()).await;
    }

    // 即使未连接也通知界面：入口探活与状态展示需要跟着环境刷新。
    let _ = app.emit(
        "network-changed",
        serde_json::json!({ "reason": change.label() }),
    );
}

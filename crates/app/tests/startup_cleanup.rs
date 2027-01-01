//! 启动残留清理门卫与内核放弃重启后的会话核对。
//! 纯逻辑，不依赖 Tauri / WebView2。
#[allow(dead_code)]
#[path = "../src/startup_cleanup.rs"]
mod startup_cleanup;

use startup_cleanup::{
    recover_gave_up_session, run_if_pending, should_stop_after_gave_up, SessionStamp,
    StartupCleanupGate,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

struct Sim {
    lifecycle: tokio::sync::Mutex<()>,
    gate: StartupCleanupGate,
    cleanup_calls: AtomicUsize,
    connected: AtomicBool,
    leftover: AtomicBool,
    cleanup_fails: AtomicBool,
    order: Mutex<Vec<&'static str>>,
    cleanup_started: Notify,
    hold_cleanup: AtomicBool,
    release_cleanup: Notify,
}

impl Sim {
    fn pending() -> Arc<Self> {
        let gate = StartupCleanupGate::done();
        gate.mark_pending();
        Arc::new(Self {
            lifecycle: tokio::sync::Mutex::new(()),
            gate,
            cleanup_calls: AtomicUsize::new(0),
            connected: AtomicBool::new(false),
            leftover: AtomicBool::new(true),
            cleanup_fails: AtomicBool::new(false),
            order: Mutex::new(Vec::new()),
            cleanup_started: Notify::new(),
            hold_cleanup: AtomicBool::new(false),
            release_cleanup: Notify::new(),
        })
    }

    fn cleanup_calls(&self) -> usize {
        self.cleanup_calls.load(Ordering::SeqCst)
    }

    fn order(&self) -> Vec<&'static str> {
        self.order.lock().unwrap().clone()
    }

    async fn cleanup_locked(&self) -> Result<(), &'static str> {
        self.cleanup_calls.fetch_add(1, Ordering::SeqCst);
        self.order.lock().unwrap().push("cleanup");
        self.cleanup_started.notify_one();
        if self.hold_cleanup.load(Ordering::SeqCst) {
            self.release_cleanup.notified().await;
        }
        self.leftover.store(false, Ordering::SeqCst);
        // 残留清理不得在新连接建立之后再把会话打回未连接。
        if self.connected.load(Ordering::SeqCst) {
            panic!("startup cleanup ran after a connection was established");
        }
        if self.cleanup_fails.load(Ordering::SeqCst) {
            Err("fixture cleanup failure")
        } else {
            Ok(())
        }
    }

    async fn background_cleanup(&self) {
        let _lifecycle = self.lifecycle.lock().await;
        let _ = run_if_pending(&self.gate, || self.cleanup_locked()).await;
        self.order.lock().unwrap().push("background-done");
    }

    async fn first_connect(&self) {
        let _lifecycle = self.lifecycle.lock().await;
        let _ = run_if_pending(&self.gate, || self.cleanup_locked()).await;
        self.order.lock().unwrap().push("connect");
        self.connected.store(true, Ordering::SeqCst);
        self.leftover.store(false, Ordering::SeqCst);
    }

    async fn user_stop(&self) {
        let _lifecycle = self.lifecycle.lock().await;
        self.gate.mark_done();
        let _ = self.cleanup_locked().await;
        self.connected.store(false, Ordering::SeqCst);
        self.order.lock().unwrap().push("user-stop");
    }
}

#[test]
fn default_gate_is_done_so_tests_do_not_clean() {
    let gate = StartupCleanupGate::default();
    assert!(!gate.is_pending());
    assert!(!gate.take_pending());
}

#[test]
fn pending_gate_is_consumed_only_once() {
    let gate = StartupCleanupGate::done();
    gate.mark_pending();
    assert!(gate.is_pending());
    assert!(gate.take_pending());
    assert!(!gate.is_pending());
    assert!(!gate.take_pending());
}

#[tokio::test]
async fn background_cleanup_first_runs_once_then_connect_skips() {
    let sim = Sim::pending();
    sim.background_cleanup().await;
    sim.first_connect().await;
    assert_eq!(sim.cleanup_calls(), 1);
    assert!(sim.connected.load(Ordering::SeqCst));
    assert!(!sim.gate.is_pending());
    assert_eq!(sim.order(), vec!["cleanup", "background-done", "connect"]);
}

#[tokio::test]
async fn first_connect_cleans_once_then_background_is_noop() {
    let sim = Sim::pending();
    sim.first_connect().await;
    sim.background_cleanup().await;
    assert_eq!(sim.cleanup_calls(), 1);
    assert!(sim.connected.load(Ordering::SeqCst));
    assert!(!sim.leftover.load(Ordering::SeqCst));
    assert!(!sim.gate.is_pending());
    assert_eq!(sim.order(), vec!["cleanup", "connect", "background-done"]);
}

#[tokio::test]
async fn concurrent_race_cleans_exactly_once_before_connect() {
    let sim = Sim::pending();
    sim.hold_cleanup.store(true, Ordering::SeqCst);
    let cleanup_started = sim.cleanup_started.notified();

    let background = {
        let sim = sim.clone();
        tokio::spawn(async move { sim.background_cleanup().await })
    };
    let connect = {
        let sim = sim.clone();
        tokio::spawn(async move { sim.first_connect().await })
    };

    cleanup_started.await;
    // 无论谁先拿到 lifecycle，连接都必须排在这次清理之后。
    assert!(!sim.connected.load(Ordering::SeqCst));
    sim.hold_cleanup.store(false, Ordering::SeqCst);
    sim.release_cleanup.notify_one();

    background.await.unwrap();
    connect.await.unwrap();

    assert_eq!(sim.cleanup_calls(), 1);
    assert!(sim.connected.load(Ordering::SeqCst));
    assert!(!sim.gate.is_pending());
    let order = sim.order();
    let cleanup_at = order.iter().position(|step| *step == "cleanup").unwrap();
    let connect_at = order.iter().position(|step| *step == "connect").unwrap();
    assert!(
        cleanup_at < connect_at,
        "cleanup must happen before connect, got {order:?}"
    );
}

#[tokio::test]
async fn cleanup_error_still_consumes_gate_and_does_not_block_connect() {
    let sim = Sim::pending();
    sim.cleanup_fails.store(true, Ordering::SeqCst);
    sim.background_cleanup().await;
    assert_eq!(sim.cleanup_calls(), 1);
    assert!(!sim.gate.is_pending());

    sim.cleanup_fails.store(false, Ordering::SeqCst);
    sim.first_connect().await;
    assert_eq!(
        sim.cleanup_calls(),
        1,
        "failed cleanup must not retry on connect"
    );
    assert!(sim.connected.load(Ordering::SeqCst));
}

#[tokio::test]
async fn user_stop_consumes_gate_so_later_background_cannot_kill_reconnect() {
    let sim = Sim::pending();
    sim.user_stop().await;
    assert!(!sim.gate.is_pending());
    sim.first_connect().await;
    sim.background_cleanup().await;
    assert_eq!(sim.cleanup_calls(), 1, "only the user stop should clean");
    assert!(sim.connected.load(Ordering::SeqCst));
}

fn stamp(secret: &str, port: u16) -> SessionStamp {
    SessionStamp {
        api_secret: secret.into(),
        port,
    }
}

#[test]
fn gave_up_stops_only_the_observed_session() {
    let old = stamp("old-secret", 7890);
    let new = stamp("new-secret", 7890);
    assert!(should_stop_after_gave_up(true, Some(&old), Some(&old)));
    assert!(should_stop_after_gave_up(true, Some(&old), None));
    assert!(should_stop_after_gave_up(true, None, None));
    assert!(!should_stop_after_gave_up(true, Some(&old), Some(&new)));
    assert!(!should_stop_after_gave_up(true, None, Some(&new)));
    assert!(!should_stop_after_gave_up(false, Some(&old), Some(&old)));
}

#[tokio::test]
async fn recover_gave_up_stops_same_session_and_skips_replaced_session() {
    let stops = AtomicUsize::new(0);
    let old = stamp("old-secret", 7890);
    let stopped = recover_gave_up_session(true, Some(old.clone()), Some(old.clone()), || async {
        stops.fetch_add(1, Ordering::SeqCst);
        Ok::<(), &'static str>(())
    })
    .await
    .unwrap();
    assert!(stopped);
    assert_eq!(stops.load(Ordering::SeqCst), 1);

    let skipped =
        recover_gave_up_session(true, Some(old), Some(stamp("new-secret", 7890)), || async {
            stops.fetch_add(1, Ordering::SeqCst);
            Ok::<(), &'static str>(())
        })
        .await
        .unwrap();
    assert!(!skipped);
    assert_eq!(stops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn recover_gave_up_propagates_stop_error_without_retry() {
    let error = recover_gave_up_session(
        true,
        Some(stamp("old-secret", 7890)),
        Some(stamp("old-secret", 7890)),
        || async { Err::<(), _>("restore failed") },
    )
    .await
    .unwrap_err();
    assert_eq!(error, "restore failed");
}

#[tokio::test]
async fn recover_gave_up_skips_stop_after_user_reconnect_clears_flag() {
    let stops = AtomicUsize::new(0);
    let old = stamp("old-secret", 7890);
    let skipped = recover_gave_up_session(false, Some(old.clone()), Some(old), || async {
        stops.fetch_add(1, Ordering::SeqCst);
        Ok::<(), &'static str>(())
    })
    .await
    .unwrap();
    assert!(!skipped);
    assert_eq!(stops.load(Ordering::SeqCst), 0);
}

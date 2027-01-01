//! 锁顺序确定性回归：`lifecycle > active_plan > db/health`。
//! 只使用与生产相同的锁类型，不拉起 Tauri / WebView2。
//!
//! 本文件验证相同锁类型按文档顺序在争用下可完成。构造生产 `AppState` 需要
//! `state::init` 的真实数据库、凭据后端与内核管理器，且 `vane-app` 的 lib 测试
//! 在 Windows 上会加载 WebView2，因此这里保持独立锁夹具。
//! 生产 `session::apply` / `session::stop` 的锁顺序由
//! `session.rs` 的 `documented_lock_order_survives_failed_apply_and_concurrent_stop` 覆盖。

use std::sync::{Arc, Mutex};
use std::time::Duration;

async fn acquire_in_documented_order(
    lifecycle: Arc<tokio::sync::Mutex<()>>,
    active_plan: Arc<tokio::sync::Mutex<Option<u8>>>,
    db: Arc<Mutex<u8>>,
    health: Arc<Mutex<u8>>,
) {
    let _lifecycle = lifecycle.lock().await;
    let _plan = active_plan.lock().await;
    {
        let _db = db.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    }
    {
        let _health = health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
    tokio::task::yield_now().await;
}

#[tokio::test]
async fn documented_lock_order_completes_under_contention() {
    let lifecycle = Arc::new(tokio::sync::Mutex::new(()));
    let active_plan = Arc::new(tokio::sync::Mutex::new(Some(1)));
    let db = Arc::new(Mutex::new(0));
    let health = Arc::new(Mutex::new(0));

    let first = acquire_in_documented_order(
        lifecycle.clone(),
        active_plan.clone(),
        db.clone(),
        health.clone(),
    );
    let second = acquire_in_documented_order(lifecycle, active_plan, db, health);
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(first, second);
    })
    .await
    .expect("documented lock order must not deadlock");
}

#[tokio::test]
async fn inner_lock_holders_do_not_need_lifecycle_to_finish() {
    let lifecycle = Arc::new(tokio::sync::Mutex::new(()));
    let active_plan = Arc::new(tokio::sync::Mutex::new(Some(1)));
    let health = Arc::new(Mutex::new(0));

    let reader = {
        let active_plan = active_plan.clone();
        let health = health.clone();
        tokio::spawn(async move {
            let plan = active_plan.lock().await;
            let _health = health
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *plan
        })
    };

    let writer = {
        let lifecycle = lifecycle.clone();
        tokio::spawn(async move {
            let _lifecycle = lifecycle.lock().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        })
    };

    let plan = tokio::time::timeout(Duration::from_secs(5), reader)
        .await
        .expect("plan/health reader must not wait forever")
        .expect("reader task");
    tokio::time::timeout(Duration::from_secs(5), writer)
        .await
        .expect("lifecycle holder must not deadlock")
        .expect("writer task");
    assert_eq!(plan, Some(1));
}

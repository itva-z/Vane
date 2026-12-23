//! 订阅定时自动更新（设计文档 §6.1 步骤 6：可配间隔的定时自动更新）。

use crate::subscription_manager::{refresh_subscription, FetchRoute};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use vane_storage::subscriptions::SubscriptionRepository;
use vane_storage::{Database, SecretBackend};

/// 检查周期：每 60 秒扫一遍到期订阅。
const TICK: Duration = Duration::from_secs(60);

/// 取当前可用的本地代理端口（None = 代理未运行）。
/// 由应用层注入：core-manager 不持有界面运行状态。
pub type ProxyPortFn = Arc<dyn Fn() -> Option<u16> + Send + Sync>;

/// 并发刷新上限：同时刷新的订阅数（避免网络/DB 过载）。
const MAX_CONCURRENT_REFRESHES: usize = 4;

/// 判断订阅是否到期（纯函数，便于测试）。
pub fn is_due(last_updated_at: Option<i64>, update_interval_min: i64, now: i64) -> bool {
    if update_interval_min <= 0 {
        return false;
    }
    match last_updated_at {
        // 从未成功更新过 → 立即更新
        None => true,
        Some(t) => t + update_interval_min * 60 <= now,
    }
}

/// 连续失败达到该次数后，自动更新开始退避。
///
/// 失败前几次照旧重试（网络抖动、机场临时抽风都能自愈）；
/// 连续失败到阈值后才逐步拉长重试间隔，避免坏订阅被每 60 秒扫一次。
pub const FAILURE_BACKOFF_THRESHOLD: i64 = 3;
/// 退避起始间隔（分钟）。
pub const BACKOFF_BASE_MIN: i64 = 30;
/// 退避上限（分钟）。
pub const BACKOFF_MAX_MIN: i64 = 360;

/// 连续失败 `failures` 次时的重试间隔（分钟）；0 表示不额外退避。
///
/// 序列：0,0,0,30,60,120,240,360,360…（失败 3 次起进入退避）。
pub fn failure_backoff_min(failures: i64) -> i64 {
    if failures < FAILURE_BACKOFF_THRESHOLD {
        return 0;
    }
    let step = (failures - FAILURE_BACKOFF_THRESHOLD).min(4) as u32;
    (BACKOFF_BASE_MIN * 2i64.pow(step)).min(BACKOFF_MAX_MIN)
}

/// 退避中的下一次允许尝试时间（Unix 秒）；None 表示当前不在退避期。
pub fn next_attempt_at(sub: &vane_storage::SubscriptionRecord) -> Option<i64> {
    let backoff = failure_backoff_min(sub.consecutive_failures);
    if backoff <= 0 {
        return None;
    }
    let failed_at = sub.last_failure_at?;
    Some(failed_at + backoff * 60)
}

/// 订阅当前是否该自动更新（含失败退避判断）。
pub fn is_due_record(sub: &vane_storage::SubscriptionRecord, now: i64) -> bool {
    if !sub.enabled {
        return false;
    }
    // 失败退避：连续失败到阈值后，等退避窗口过去再试。
    if let Some(next) = next_attempt_at(sub) {
        if next > now {
            return false;
        }
    }
    is_due(sub.last_updated_at, sub.update_interval_min, now)
}

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 本轮应当自动更新的订阅：只挑「已启用 + 已到期 + 不在失败退避期」的。
///
/// 被禁用的订阅是用户主动停掉的（例如机场临时不可用），
/// 自动更新必须尊重这个选择，否则禁用形同虚设。
///
/// 连续失败的订阅按退避规则跳过（见 `failure_backoff_min`）：
/// 失败前几次照常重试，失败到阈值后重试间隔逐级拉长。
pub fn due_subscriptions(
    subs: Vec<vane_storage::SubscriptionRecord>,
    now: i64,
) -> Vec<vane_storage::SubscriptionRecord> {
    subs.into_iter()
        .filter(|sub| is_due_record(sub, now))
        .collect()
}

/// 在当前 tokio 运行时中启动调度任务（需已处于运行时上下文内）。
pub fn spawn(
    db: Arc<Database>,
    secrets: Arc<dyn SecretBackend>,
    http: Arc<crate::SubscriptionManager>,
    proxy_port: ProxyPortFn,
) {
    tokio::spawn(run_loop(db, secrets, http, proxy_port));
}

/// 调度主循环：独立 async fn，便于 tauri::async_runtime::spawn 在无运行时上下文时启动。
pub async fn run_loop(
    db: Arc<Database>,
    secrets: Arc<dyn SecretBackend>,
    http: Arc<crate::SubscriptionManager>,
    proxy_port: ProxyPortFn,
) {
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        // 同步 SQLite 调用放到阻塞线程池：DB 繁忙时 busy_timeout 会等最多 5 秒，
        // 那段时间里调度循环整个卡住。
        let db_for_list = db.clone();
        let subs = match tokio::task::spawn_blocking(move || {
            SubscriptionRepository::new(&db_for_list).list()
        })
        .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                tracing::warn!(target: "scheduler", "读取订阅列表失败: {e:#}");
                continue;
            }
            Err(e) => {
                tracing::warn!(target: "scheduler", "读取订阅列表的任务失败: {e}");
                continue;
            }
        };
        let now = unix_now();
        let due = due_subscriptions(subs, now);
        if due.is_empty() {
            continue;
        }
        // 并发刷新：Semaphore 限并发，JoinSet 汇总；失败各自记录、不阻塞其它订阅。
        let sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_REFRESHES));
        let mut set = tokio::task::JoinSet::new();
        for sub in due {
            let db = db.clone();
            let secrets = secrets.clone();
            let http = http.clone();
            let sem = sem.clone();
            let route = FetchRoute::new(sub.via_proxy, proxy_port());
            set.spawn(async move {
                let _permit = match sem.acquire_owned().await {
                    Ok(p) => p,
                    Err(_) => return, // Semaphore closed
                };
                let name = sub.name.clone();
                match refresh_subscription(&db, secrets.clone(), &http, &sub, route).await {
                    Ok(r) => {
                        tracing::info!(
                            target: "scheduler",
                            "订阅 [{}] 定时更新完成：+{} ~{} -{}",
                            name, r.added, r.updated, r.removed
                        )
                    }
                    Err(e) => {
                        // 错误链里带完整订阅地址（token 在 query 里）：脱敏后再落盘。
                        tracing::warn!(
                            target: "scheduler",
                            "订阅 [{}] 定时更新失败: {}",
                            name,
                            vane_storage::redact::redact_url_query(&format!("{e:#}"))
                        )
                    }
                }
            });
        }
        // 等待本轮全部完成（错误已各自记录，不影响其它订阅）
        while set.join_next().await.is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub(
        id: i64,
        enabled: bool,
        interval: i64,
        last: Option<i64>,
    ) -> vane_storage::SubscriptionRecord {
        vane_storage::SubscriptionRecord {
            id,
            name: format!("s{id}"),
            url: "https://example.com/s".into(),
            user_agent: None,
            update_interval_min: interval,
            enabled,
            via_proxy: false,
            config_revision: 0,
            last_updated_at: last,
            upload_bytes: 0,
            download_bytes: 0,
            total_bytes: 0,
            expire_at: None,
            consecutive_failures: 0,
            last_failure_at: None,
            last_error: None,
            clash_mode: "rewrite".into(),
            clash_groups: None,
            clash_rules: None,
            clash_providers: 0,
        }
    }

    #[test]
    fn due_logic() {
        // 间隔为 0：不自动更新
        assert!(!is_due(None, 0, 1000));
        // 从未更新：立即到期
        assert!(is_due(None, 360, 1000));
        // 未到期
        assert!(!is_due(Some(0), 360, 359 * 60));
        // 到期
        assert!(is_due(Some(0), 360, 360 * 60));
    }

    #[test]
    fn disabled_subscriptions_are_not_auto_refreshed() {
        let now = 10_000;
        let due = due_subscriptions(
            vec![
                sub(1, true, 60, None),      // 启用且到期
                sub(2, false, 60, None),     // 禁用：跳过
                sub(3, true, 0, None),       // 不自动更新
                sub(4, true, 60, Some(now)), // 未到期
            ],
            now,
        );
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, 1);
    }

    #[test]
    fn backoff_grows_with_consecutive_failures() {
        // 前几次失败不额外退避（网络抖动还能自愈）
        assert_eq!(failure_backoff_min(0), 0);
        assert_eq!(failure_backoff_min(1), 0);
        assert_eq!(failure_backoff_min(2), 0);
        // 达到阈值后逐级拉长，并封顶
        assert_eq!(failure_backoff_min(3), 30);
        assert_eq!(failure_backoff_min(4), 60);
        assert_eq!(failure_backoff_min(5), 120);
        assert_eq!(failure_backoff_min(6), 240);
        assert_eq!(failure_backoff_min(7), 360);
        assert_eq!(failure_backoff_min(50), 360);
    }

    #[test]
    fn failed_subscription_is_not_retried_every_minute() {
        let now = 100_000;
        let mut failing = sub(1, true, 60, None);
        failing.consecutive_failures = 3;
        failing.last_failure_at = Some(now);
        // 失败后立刻又到期，但正在退避窗口内 → 本轮不更新
        assert!(!is_due_record(&failing, now));
        assert!(!is_due_record(&failing, now + 29 * 60));
        // 退避窗口过去 → 允许再试一次
        assert!(is_due_record(&failing, now + 30 * 60));

        // 退避随失败次数继续拉长
        failing.consecutive_failures = 5;
        assert!(!is_due_record(&failing, now + 30 * 60));
        assert!(is_due_record(&failing, now + 120 * 60));

        // 失败次数没到阈值时仍按原节奏重试
        let mut early = sub(2, true, 60, None);
        early.consecutive_failures = 2;
        early.last_failure_at = Some(now);
        assert!(is_due_record(&early, now));

        // 成功一次（失败计数清零）后不再退避
        let mut recovered = sub(3, true, 60, Some(now - 3600));
        recovered.consecutive_failures = 0;
        recovered.last_failure_at = None;
        assert!(is_due_record(&recovered, now));
    }

    #[test]
    fn next_attempt_at_reports_backoff_window() {
        let mut failing = sub(1, true, 60, None);
        failing.consecutive_failures = 4;
        failing.last_failure_at = Some(1_000);
        assert_eq!(next_attempt_at(&failing), Some(1_000 + 60 * 60));

        // 未达阈值：不在退避期
        failing.consecutive_failures = 2;
        assert_eq!(next_attempt_at(&failing), None);
    }
}

//! 启动残留清理门卫，以及内核放弃重启后的会话核对。
//!
//! 不依赖 Tauri：真实应用启动路径把标记设为待清理，测试构造与其它路径默认已完成。
//! 清理必须在已持有 `lifecycle` 的前提下执行，且最多一次。

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};

/// 一次性启动清理标记。`true` 表示仍待清理。
#[derive(Debug)]
pub struct StartupCleanupGate {
    pending: AtomicBool,
}

impl Default for StartupCleanupGate {
    fn default() -> Self {
        Self::done()
    }
}

impl StartupCleanupGate {
    /// 测试构造与非启动路径：视为已经清理过。
    pub fn done() -> Self {
        Self {
            pending: AtomicBool::new(false),
        }
    }

    /// 仅真实启动路径调用：把标记设为待清理。
    pub fn mark_pending(&self) {
        self.pending.store(true, Ordering::SeqCst);
    }

    /// 任意已执行 `stop_locked` 的路径调用：启动清理义务结束。
    pub fn mark_done(&self) {
        self.pending.store(false, Ordering::SeqCst);
    }

    pub fn is_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }

    /// 消费待清理标记。返回 `true` 表示本次调用赢得了唯一一次清理权。
    pub fn take_pending(&self) -> bool {
        self.pending.swap(false, Ordering::SeqCst)
    }
}

/// 已持有 `lifecycle` 时调用：若标记仍待清理，先消费再执行 `cleanup`。
///
/// 清理失败时标记保持已消费，避免后续连接被卡住；错误交由调用方记录。
/// 返回 `true` 表示本次确实执行了清理。
pub async fn run_if_pending<F, Fut, E>(gate: &StartupCleanupGate, cleanup: F) -> Result<bool, E>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), E>>,
{
    if !gate.take_pending() {
        return Ok(false);
    }
    cleanup().await?;
    Ok(true)
}

/// 一次代理会话的身份：启动时写入的控制器密钥与本地端口。
///
/// `api_secret` 每次启动重新生成，足以区分放弃重启时的旧会话与用户随后拉起的新会话。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionStamp {
    pub api_secret: String,
    pub port: u16,
}

/// 内核放弃重启后，是否仍应停止当前会话并恢复系统代理。
///
/// - 守护已重新拉起（`still_gave_up == false`）：用户或启动路径已经换上新内核，不能停。
/// - 当前会话身份与观察到放弃时不同：这是新会话，不能停。
/// - 观察到放弃时没有会话、现在却有会话：同样视为新会话。
/// - 仍是旧会话，或会话已经消失：需要停止并恢复系统代理。
pub fn should_stop_after_gave_up(
    still_gave_up: bool,
    observed: Option<&SessionStamp>,
    current: Option<&SessionStamp>,
) -> bool {
    if !still_gave_up {
        return false;
    }
    match (observed, current) {
        (_, None) => true,
        (None, Some(_)) => false,
        (Some(observed), Some(current)) => observed == current,
    }
}

/// 已持有 `lifecycle` 时调用：仅当仍是放弃重启时的旧会话才执行停止。
///
/// 返回 `true` 表示本次执行了停止。会话已切换时返回 `false` 且不调用 `stop`。
pub async fn recover_gave_up_session<F, Fut, E>(
    still_gave_up: bool,
    observed: Option<SessionStamp>,
    current: Option<SessionStamp>,
    stop: F,
) -> Result<bool, E>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), E>>,
{
    if !should_stop_after_gave_up(still_gave_up, observed.as_ref(), current.as_ref()) {
        return Ok(false);
    }
    stop().await?;
    Ok(true)
}

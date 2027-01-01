//! 内核子进程守护（设计文档 §4.1：拉起、日志采集、崩溃指数退避重启、优雅停止）。
//!
//! 进程可以由本模块直接拉起（普通模式），也可以交给 [`ProcessHost`] 托管
//! （TUN 模式：管理员权限的助手进程持有内核，本进程只负责决策）。

use crate::host::ProcessHost;
use crate::process_guard::ProcessGuard;
use anyhow::Result;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Child;
use tokio::sync::{oneshot, Mutex, Notify};

const MAX_BACKOFF: Duration = Duration::from_secs(30);
const BASE_BACKOFF: Duration = Duration::from_secs(1);
/// 连续快速退出达到该次数后停止自动重启（防崩溃循环）。
const CRASH_LIMIT: u32 = 5;
/// 运行超过该时长视为稳定，重置崩溃计数与退避。
const STABLE_AFTER: Duration = Duration::from_secs(60);
/// 进程拉起后到「确认存活」的最长等待时间。
const READY_TIMEOUT: Duration = Duration::from_secs(8);
/// 拉起阶段的最长等待时间：TUN 模式要等用户点 UAC 弹窗，单独放宽。
const HOST_START_TIMEOUT: Duration = Duration::from_secs(120);

/// 本地拉起的子进程及其生命周期保护。
struct LocalKernel {
    child: Child,
    /// 应用进程退出时一并结束内核（防强杀/崩溃后残留）。
    _guard: ProcessGuard,
}

/// 当前内核进程的持有方式。
enum Runtime {
    /// 本进程的子进程。Box 掉：Child 体积远大于另一种形态。
    Local(Box<LocalKernel>),
    /// 由提权助手托管。
    Host(Arc<dyn ProcessHost>),
}

/// 崩溃统计快照（S-02：让界面能说清「为什么不再重启」）。
#[derive(Clone, Copy, Debug, Default)]
pub struct CrashReport {
    /// 当前这一轮连续快速退出次数（稳定运行 60s 后清零）。
    pub count: u32,
    /// 最近一次异常退出的退出码；由提权助手托管时无法获取。
    pub last_exit_code: Option<i32>,
    /// 最近一次异常退出的 Unix 秒。
    pub last_exit_at: Option<i64>,
    /// 是否已放弃自动重启（连续崩溃达到上限）。
    pub gave_up: bool,
}

struct Shared {
    stop: AtomicBool,
    runtime: Mutex<Option<Runtime>>,
    /// 崩溃统计：只在临界区短暂持锁，不跨 await。
    crash: std::sync::Mutex<CrashReport>,
    /// 停止信号：打断退避睡眠，让 stop() 不必等满整个退避窗口。
    stop_notify: Notify,
    /// 当前内核 PID：普通模式来自子进程，TUN 模式来自提权助手回传。0 表示未知。
    pid: AtomicU32,
}

/// 启动握手信号：分两段反馈，避免 UAC 交互吃掉「就绪」超时预算。
struct StartSignals {
    /// 内核进程已被拉起（提权宿主返回 pid，或本地子进程已 spawn）。
    spawned: Option<oneshot::Sender<Result<(), String>>>,
    /// 内核已确认存活（就绪）。
    ready: Option<oneshot::Sender<Result<(), String>>>,
}

impl StartSignals {
    /// 首次握手尚未完成（调用方还在等「已拉起 / 就绪」）。
    fn pending(&self) -> bool {
        self.ready.is_some()
    }

    /// 把同一错误同时通知两个阶段：拉起失败时「已拉起」与「就绪」都算失败。
    fn fail(&mut self, error: String) {
        if let Some(tx) = self.spawned.take() {
            let _ = tx.send(Err(error.clone()));
        }
        if let Some(tx) = self.ready.take() {
            let _ = tx.send(Err(error));
        }
    }
}

/// 进程退出信息。
struct ExitInfo {
    detail: String,
    code: Option<i32>,
}

impl Shared {
    fn crash_snapshot(&self) -> CrashReport {
        *self
            .crash
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn update_crash(&self, f: impl FnOnce(&mut CrashReport)) {
        let mut guard = self
            .crash
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&mut guard);
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 守护单个内核进程。
///
/// 用法：`let sup = Arc::new(Supervisor::new(bin, cfg, args)); sup.start().await?; ... sup.stop().await;`
pub struct Supervisor {
    bin_path: PathBuf,
    config_path: PathBuf,
    args: Vec<String>,
    /// None = 直接作为子进程拉起；Some = 交给宿主（提权助手）。
    host: Option<Arc<dyn ProcessHost>>,
    shared: Arc<Shared>,
}

impl Supervisor {
    pub fn new(bin_path: PathBuf, config_path: PathBuf, args: Vec<String>) -> Self {
        Self::with_host(bin_path, config_path, args, None)
    }

    pub fn with_host(
        bin_path: PathBuf,
        config_path: PathBuf,
        args: Vec<String>,
        host: Option<Arc<dyn ProcessHost>>,
    ) -> Self {
        Self {
            bin_path,
            config_path: config_path.clone(),
            args,
            host,
            shared: Arc::new(Shared {
                stop: AtomicBool::new(false),
                runtime: Mutex::new(None),
                crash: std::sync::Mutex::new(CrashReport::default()),
                stop_notify: Notify::new(),
                pid: AtomicU32::new(0),
            }),
        }
    }

    /// 崩溃统计快照（S-02）。
    pub fn crash_report(&self) -> CrashReport {
        self.shared.crash_snapshot()
    }

    /// 启动命令等待内核首次成功拉起，避免 UI 提前报告成功。
    ///
    /// 分两个阶段等待，避免把 UAC 交互算进「就绪」预算：
    /// 1. 拉起阶段（含 UAC 弹窗等待）：最长 [`HOST_START_TIMEOUT`]；
    /// 2. 就绪阶段（确认进程存活）：最长 [`READY_TIMEOUT`]。
    pub async fn start(self: &Arc<Self>) -> Result<()> {
        if !self.bin_path.is_file() {
            anyhow::bail!("内核二进制不存在: {}", self.bin_path.display());
        }
        if !self.config_path.is_file() {
            anyhow::bail!("内核配置不存在: {}", self.config_path.display());
        }
        self.shared.stop.store(false, Ordering::SeqCst);
        // 用户主动重连：清掉「已放弃」标记，允许重新计一轮崩溃。
        self.shared.update_crash(|report| report.gave_up = false);
        let (spawn_tx, spawn_rx) = oneshot::channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let this = Arc::clone(self);
        tokio::spawn(async move {
            this.run_loop(Some(StartSignals {
                spawned: Some(spawn_tx),
                ready: Some(ready_tx),
            }))
            .await;
        });
        // 阶段一：进程被拉起（TUN 模式要等用户确认 UAC，预算单独放宽）。
        match tokio::time::timeout(HOST_START_TIMEOUT, spawn_rx).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(error))) => anyhow::bail!("{error}"),
            Ok(Err(_)) => anyhow::bail!("内核守护任务在拉起前退出"),
            Err(_) => {
                self.stop().await;
                anyhow::bail!(
                    "等待内核拉起超时（{} 秒），请检查提权授权、配置、端口占用及内核日志",
                    HOST_START_TIMEOUT.as_secs()
                );
            }
        }
        // 阶段二：确认进程存活。
        match tokio::time::timeout(READY_TIMEOUT, ready_rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(error))) => anyhow::bail!("{error}"),
            Ok(Err(_)) => anyhow::bail!("内核守护任务在就绪前退出"),
            Err(_) => {
                self.stop().await;
                anyhow::bail!(
                    "等待内核启动超时（{} 秒），请检查配置、端口占用及内核日志",
                    READY_TIMEOUT.as_secs()
                );
            }
        }
    }

    /// 请求停止并强杀当前进程（幂等）。
    pub async fn stop(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        // 唤醒退避中的守护循环：否则 stop() 要等满整个退避窗口才生效。
        self.shared.stop_notify.notify_waiters();
        self.shared.stop_notify.notify_one();
        // 先取出 runtime、锁立即释放，再执行停止——避免停止期间卡住 is_running/wait。
        let runtime = self.shared.runtime.lock().await.take();
        if let Some(runtime) = runtime {
            stop_runtime(runtime).await;
        }
        self.shared.pid.store(0, Ordering::SeqCst);
    }

    /// 探测当前进程是否存活（用于状态展示）。
    pub async fn is_running(&self) -> bool {
        let host = {
            let mut guard = self.shared.runtime.lock().await;
            match guard.as_mut() {
                Some(Runtime::Local(kernel)) => return matches!(kernel.child.try_wait(), Ok(None)),
                Some(Runtime::Host(host)) => Arc::clone(host),
                None => return false,
            }
        };
        host.running().await
    }

    /// 当前内核 PID。TUN 模式下来自助手协议，拿不到时返回 None，调用方不得据此误杀启动。
    pub fn pid(&self) -> Option<u32> {
        let pid = self.shared.pid.load(Ordering::SeqCst);
        (pid != 0).then_some(pid)
    }

    /// 拉起一次进程：本地子进程（采集日志）或交给宿主。
    async fn open(&self) -> Result<Runtime> {
        if let Some(host) = &self.host {
            let pid = host.start(&self.bin_path, &self.args).await?;
            self.shared.pid.store(pid, Ordering::SeqCst);
            tracing::info!(target: "supervisor", "内核已交由提权助手托管（pid {pid}）");
            return Ok(Runtime::Host(Arc::clone(host)));
        }
        let mut child = crate::proc_util::quiet_command(&self.bin_path)
            .args(&self.args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| anyhow::anyhow!("无法启动 {}: {e}", self.bin_path.display()))?;
        // 应用被强杀时 Child 不会析构，kill_on_drop 失效；Job Object 由系统兜底。
        if let Some(pid) = child.id() {
            self.shared.pid.store(pid, Ordering::SeqCst);
        }
        let guard = child.id().map(ProcessGuard::attach).unwrap_or_default();
        // 日志采集：stdout/stderr → tracing（设计文档 §7 日志中心）
        if let Some(out) = child.stdout.take() {
            tokio::spawn(drain(out));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(drain(err));
        }
        Ok(Runtime::Local(Box::new(LocalKernel {
            child,
            _guard: guard,
        })))
    }

    async fn run_loop(self: Arc<Self>, mut signals: Option<StartSignals>) {
        let mut backoff = BASE_BACKOFF;
        let mut crash_streak: u32 = 0;
        loop {
            if self.shared.stop.load(Ordering::SeqCst) {
                break;
            }
            if crash_streak >= CRASH_LIMIT {
                // 记录「已放弃」：界面据此展示持续故障 banner，而不是无限等下去。
                self.shared.update_crash(|report| {
                    report.count = crash_streak;
                    report.gave_up = true;
                });
                tracing::error!(
                    target: "supervisor",
                    "内核连续 {crash_streak} 次快速退出，已停止自动重启；请检查内核配置或手动重新启动"
                );
                break;
            }
            let started = std::time::Instant::now();
            let runtime = match self.open().await {
                Ok(runtime) => runtime,
                Err(error) => {
                    // 首次握手未完成：直接把错误报给调用方并结束守护。
                    if let Some(signals) = signals.as_mut() {
                        if signals.pending() {
                            signals.fail(format!("{error}"));
                            break;
                        }
                    }
                    // 运行期拉起失败：按崩溃处理，指数退避后重试。
                    crash_streak += 1;
                    self.shared.update_crash(|report| {
                        report.count = crash_streak;
                        report.last_exit_at = Some(now_unix());
                    });
                    tracing::error!(target: "supervisor", "内核启动失败（{crash_streak}/{CRASH_LIMIT}）: {error}");
                    if self.sleep_or_stop(backoff).await {
                        break;
                    }
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
            };
            // 拉起期间可能被 stop() 取消（例如用户取消连接、或等待 UAC 超时）：
            // 此时 runtime 还没登记，stop() 无从下手，必须在这里回收刚开的进程，
            // 否则会留下孤儿内核长期占住入站端口（7890/2080）。
            if self.shared.stop.load(Ordering::SeqCst) {
                stop_runtime(runtime).await;
                if let Some(signals) = signals.as_mut() {
                    signals.fail("内核启动已取消".to_string());
                }
                break;
            }
            *self.shared.runtime.lock().await = Some(runtime);
            // 阶段一信号：进程已拉起。
            if let Some(signals) = signals.as_mut() {
                if let Some(tx) = signals.spawned.take() {
                    let _ = tx.send(Ok(()));
                }
            }
            // 首次启动观察短时间，捕获配置错误/端口冲突等立即退出。
            if let Some(signals) = signals.as_mut() {
                // 观察窗口同样可被 stop() 打断，避免停止时还要干等。
                // 用「分级探活」而不是固定等 800ms：内核正常起来时
                // 120ms + 160ms 两次探活即可确认，把连接延迟省下 ~0.5 秒；
                // 真出问题时进程早就退了，探活会立刻发现。
                // 观察窗之后的退出由崩溃重启逻辑与入站就绪探测兜底。
                let mut cancelled = false;
                let mut exited = false;
                for wait in [Duration::from_millis(120), Duration::from_millis(160)] {
                    if self.sleep_or_stop(wait).await {
                        cancelled = true;
                        break;
                    }
                    if !self.is_running().await {
                        exited = true;
                        break;
                    }
                }
                if cancelled {
                    if let Some(tx) = signals.ready.take() {
                        let _ = tx.send(Err("内核启动已取消".to_string()));
                    }
                    break;
                }
                if exited {
                    self.shared.stop.store(true, Ordering::SeqCst);
                    if let Some(tx) = signals.ready.take() {
                        let _ = tx.send(Err(format!(
                            "内核启动后立即退出，请检查配置 {}、端口占用及内核日志",
                            self.config_path.display()
                        )));
                    }
                    break;
                }
                if let Some(tx) = signals.ready.take() {
                    let _ = tx.send(Ok(()));
                }
            }

            let exit = self.wait().await;
            if self.shared.stop.load(Ordering::SeqCst) {
                tracing::info!(target: "supervisor", "内核守护循环退出（主动停止）");
                break;
            }
            if started.elapsed() >= STABLE_AFTER {
                // 稳定运行过再退出视为一次性故障，重置计数与退避
                crash_streak = 0;
                backoff = BASE_BACKOFF;
                self.shared.update_crash(|report| {
                    report.count = 0;
                    report.gave_up = false;
                });
            } else {
                crash_streak += 1;
                self.shared.update_crash(|report| {
                    report.count = crash_streak;
                    report.last_exit_code = exit.code;
                    report.last_exit_at = Some(now_unix());
                });
            }
            tracing::warn!(target: "supervisor", "内核意外退出（{}），{backoff:?} 后重启", exit.detail);
            if self.sleep_or_stop(backoff).await {
                break;
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    /// 可被 stop() 打断的睡眠；返回 true 表示收到了停止请求。
    async fn sleep_or_stop(&self, dur: Duration) -> bool {
        tokio::select! {
            _ = self.shared.stop_notify.notified() => true,
            _ = tokio::time::sleep(dur) => false,
        }
    }

    /// 等待进程退出；期间响应 stop() 的强制停止。
    async fn wait(&self) -> ExitInfo {
        loop {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let host = {
                let mut guard = self.shared.runtime.lock().await;
                match guard.as_mut() {
                    Some(Runtime::Local(kernel)) => match kernel.child.try_wait() {
                        Ok(Some(status)) => {
                            guard.take();
                            self.shared.pid.store(0, Ordering::SeqCst);
                            return ExitInfo {
                                detail: format!("exit={status}"),
                                code: status.code(),
                            };
                        }
                        Ok(None) => None,
                        Err(_) => {
                            guard.take();
                            return ExitInfo {
                                detail: "wait-error".into(),
                                code: None,
                            };
                        }
                    },
                    Some(Runtime::Host(host)) => Some(Arc::clone(host)),
                    None => {
                        return ExitInfo {
                            detail: "spawn-lost".into(),
                            code: None,
                        }
                    }
                }
            };
            if let Some(host) = host {
                if !host.running().await {
                    self.shared.runtime.lock().await.take();
                    self.shared.pid.store(0, Ordering::SeqCst);
                    return ExitInfo {
                        detail: "host-exit".into(),
                        code: None,
                    };
                }
            }
        }
    }
}

async fn drain<R>(r: R)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut lines = BufReader::new(r).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        tracing::info!(target: "kernel", "{line}");
    }
}

/// 回收一个内核运行时：本地子进程直接强杀，提权托管则交回宿主停止。
async fn stop_runtime(runtime: Runtime) {
    match runtime {
        Runtime::Local(mut kernel) => {
            let _ = kernel.child.kill().await;
            tracing::info!(target: "supervisor", "内核已请求停止并强杀");
        }
        Runtime::Host(host) => {
            host.stop().await;
            tracing::info!(target: "supervisor", "内核已请求停止（提权助手托管）");
        }
    }
}

// 真实内核的启停验证见应用层集成测试（tests/）。

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;

    /// 模拟提权助手：拉起时阻塞（等价于用户在 UAC 弹窗上犹豫）。
    struct BlockingHost {
        started: AtomicBool,
        release: tokio::sync::Notify,
        stopped: AtomicUsize,
    }

    impl Default for BlockingHost {
        fn default() -> Self {
            Self {
                started: AtomicBool::new(false),
                release: tokio::sync::Notify::new(),
                stopped: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl ProcessHost for BlockingHost {
        async fn start(&self, _bin: &Path, _args: &[String]) -> Result<u32> {
            self.started.store(true, Ordering::SeqCst);
            self.release.notified().await;
            Ok(4242)
        }

        async fn stop(&self) {
            self.stopped.fetch_add(1, Ordering::SeqCst);
        }

        async fn running(&self) -> bool {
            true
        }
    }

    fn stub_files(tag: &str) -> (PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("vane-supervisor-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("创建测试目录");
        let bin = dir.join("mihomo.exe");
        let config = dir.join("config.yaml");
        std::fs::write(&bin, b"stub").expect("写入测试二进制");
        std::fs::write(&config, b"{}").expect("写入测试配置");
        (bin, config)
    }

    /// 拉起过程中被 stop() 取消时，刚开的进程必须被回收——
    /// 否则会留下孤儿内核长期占住入站端口（7890/2080）。
    #[tokio::test]
    async fn stop_during_start_reclaims_the_process() {
        let (bin, config) = stub_files("orphan");
        let host = Arc::new(BlockingHost::default());
        let sup = Arc::new(Supervisor::with_host(
            bin,
            config,
            vec![],
            Some(host.clone() as Arc<dyn ProcessHost>),
        ));
        let starter = {
            let sup = sup.clone();
            tokio::spawn(async move { sup.start().await })
        };
        // 等宿主进入阻塞（等价于等待用户确认 UAC）。
        while !host.started.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        sup.stop().await;
        // 用户此时才确认 UAC：进程此时才真正被拉起。
        host.release.notify_one();
        let started = starter.await.expect("启动任务应结束");
        assert!(started.is_err(), "被取消的启动应返回错误");
        assert_eq!(
            host.stopped.load(Ordering::SeqCst),
            1,
            "被取消的内核进程必须被回收，不能变成孤儿"
        );
    }

    /// 退避睡眠必须能被 stop() 打断：否则停止操作最长要等 30 秒才生效。
    #[tokio::test]
    async fn stop_interrupts_backoff_sleep() {
        let sup = Arc::new(Supervisor::new(
            PathBuf::from("stub"),
            PathBuf::from("stub"),
            vec![],
        ));
        let sleeper = {
            let sup = sup.clone();
            tokio::spawn(async move { sup.sleep_or_stop(Duration::from_secs(30)).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        sup.stop().await;
        let interrupted = tokio::time::timeout(Duration::from_secs(2), sleeper)
            .await
            .expect("退避睡眠应被 stop() 打断");
        assert!(interrupted.unwrap(), "睡眠应返回「收到停止请求」");
    }
}

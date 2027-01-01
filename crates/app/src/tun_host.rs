//! TUN 提权助手：内核需要管理员权限时，由独立的高完整性进程托管内核，
//! 界面进程保持在普通权限 —— 用户授权后界面不重启，连接状态也不丢。
//!
//! # 通道
//!
//! 界面进程在 `127.0.0.1` 上监听一个随机端口，提权助手带随机口令连上来；
//! 双方用「一行一条 JSON」的帧协议通信。用回环 TCP 而不是命名管道，是因为
//! Windows 管道在「客户端极快应答」时会丢读唤醒（读取永远挂着），TCP 没有这个坑。
//!
//! 随机口令不进命令行：界面进程把它写到仅当前用户可读写的临时文件，命令行只传
//! `--token-file=`。助手读出后立刻删除该文件，避免任务管理器或 WMI 看到明文口令。
//!
//! # 生命周期
//!
//! 助手只在需要时通过 UAC 拉起，随界面进程一起结束：连接读到 EOF 就杀掉托管的
//! 内核并退出，不留孤儿 mihomo 占着端口或虚拟网卡。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, Mutex};
use vane_core_manager::ProcessHost;

/// 启动内核（含内核自身 ~800ms 观察期）的超时。
const START_TIMEOUT: Duration = Duration::from_secs(20);
const STOP_TIMEOUT: Duration = Duration::from_secs(8);
/// 状态查询要快：`proxy_status` 每 2 秒轮询一次，不能把界面拖住。
const STATUS_TIMEOUT: Duration = Duration::from_secs(3);
/// 等待助手连上通道的上限（UAC 弹窗已经点完了，正常是几十毫秒）。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 单条连接完成握手的上限。超时只丢弃该连接，不阻塞 accept 循环。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// 握手单行上限。合法 hello 只有几十个字节；超长行直接丢弃，避免恶意连接撑爆内存。
const HANDSHAKE_LINE_MAX: usize = 4096;
/// 尚未通过口令校验的并发握手上限。超限立即拒绝，不排队，避免占满后堵住合法助手。
const MAX_UNAUTH_HANDSHAKES: usize = 8;

/// 未认证握手名额：离开作用域（含 handshake 被取消/panic）时自动归还。
struct UnauthGuard<'a> {
    host: &'a TunHost,
}

impl Drop for UnauthGuard<'_> {
    fn drop(&mut self) {
        self.host.unauth_handshakes.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 通道上的一帧消息：请求（有 `cmd`）、应答（有 `id` + `ok`）或事件（有 `event`）。
#[derive(Serialize, Deserialize, Default)]
struct Frame {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cmd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    running: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hello: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    line: Option<String>,
}

// ---------- 界面进程侧 ----------

/// TUN 提权助手客户端（界面进程持有）。
pub struct TunHost {
    port: u16,
    token: String,
    /// 未开始监听前由这里持有；`start_server` 之后交给 tokio。
    listener: StdMutex<Option<std::net::TcpListener>>,
    connected: AtomicBool,
    server_started: AtomicBool,
    unauth_handshakes: AtomicUsize,
    next_id: AtomicU64,
    writer: Mutex<Option<OwnedWriteHalf>>,
    pending: StdMutex<HashMap<u64, oneshot::Sender<Frame>>>,
    /// 串行化 UAC：连点两次开关不应弹两个授权框。
    spawn_lock: Mutex<()>,
}

impl TunHost {
    pub fn new() -> Arc<Self> {
        // 端口随进程生命周期持有：先绑定再拉助手，避免"授权完了端口没起来"。
        let (listener, port) = match std::net::TcpListener::bind(("127.0.0.1", 0)) {
            Ok(listener) => {
                let port = listener.local_addr().map(|addr| addr.port()).unwrap_or(0);
                (Some(listener), port)
            }
            Err(error) => {
                tracing::error!("创建 TUN 提权通道失败: {error}");
                (None, 0)
            }
        };
        Arc::new(Self {
            port,
            token: format!("{}{}", nonce(), nonce()),
            listener: StdMutex::new(listener),
            connected: AtomicBool::new(false),
            server_started: AtomicBool::new(false),
            unauth_handshakes: AtomicUsize::new(0),
            next_id: AtomicU64::new(1),
            writer: Mutex::new(None),
            pending: StdMutex::new(HashMap::new()),
            spawn_lock: Mutex::new(()),
        })
    }

    /// 助手是否已就绪（已连上且未断开）。
    pub fn is_ready(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    /// 确保护手就绪：没连上就弹一次 UAC 拉起助手，已连上直接返回。
    ///
    /// 用户取消授权时返回可读错误，调用方据此提示；不会留下半开状态。
    pub async fn ensure_ready(self: &Arc<Self>) -> Result<(), String> {
        if self.is_ready() {
            return Ok(());
        }
        let _guard = self.spawn_lock.lock().await;
        if self.is_ready() {
            return Ok(());
        }
        if !self.server_started.load(Ordering::SeqCst) {
            self.start_server()?;
        }
        let exe = std::env::current_exe().map_err(|e| format!("无法定位程序路径: {e}"))?;
        let exe = exe.to_string_lossy().into_owned();
        let token_file = write_token_file(&self.token)?;
        let args = helper_command_line(self.port, &token_file);
        // UAC 是阻塞调用：放到阻塞线程池，别占住异步工作线程。
        let launched =
            tokio::task::spawn_blocking(move || crate::native_integrity::run_as_admin(&exe, &args))
                .await
                .map_err(|e| format!("提权任务失败: {e}"))??;
        if !launched {
            let _ = std::fs::remove_file(&token_file);
            return Err("已取消管理员授权，虚拟网卡未开启".into());
        }
        let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
        while tokio::time::Instant::now() < deadline {
            if self.is_ready() {
                let _ = std::fs::remove_file(&token_file);
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let _ = std::fs::remove_file(&token_file);
        Err("管理员授权已通过，但提权通道没有建立；请重试".into())
    }

    /// 通知助手退出（应用关闭时调用；连接断开也会触发同样的清理）。
    pub async fn shutdown(&self) {
        if self.is_ready() {
            let _ = self.call("quit", STOP_TIMEOUT, |_| {}).await;
        }
    }

    fn start_server(self: &Arc<Self>) -> Result<(), String> {
        let listener = self
            .listener
            .lock()
            .map_err(|_| "提权通道状态异常".to_string())?
            .take()
            .ok_or_else(|| "提权通道未初始化，请重启应用".to_string())?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("初始化提权通道失败: {e}"))?;
        let listener =
            TcpListener::from_std(listener).map_err(|e| format!("初始化提权通道失败: {e}"))?;
        self.server_started.store(true, Ordering::SeqCst);
        let host = Arc::clone(self);
        tokio::spawn(async move { host.serve(listener).await });
        Ok(())
    }

    /// 监听循环：接受连接后立刻回到 accept，握手在独立任务里做。
    ///
    /// 本机其他进程也能连到 `127.0.0.1`。若在 accept 循环里同步等握手，一条不发
    /// 口令的停滞连接就能把合法助手挡在门外最多 [`HANDSHAKE_TIMEOUT`]。
    async fn serve(self: Arc<Self>, listener: TcpListener) {
        loop {
            let stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(error) => {
                    tracing::warn!("接受提权助手连接失败: {error}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            };
            let host = Arc::clone(&self);
            tokio::spawn(async move { host.handle_incoming(stream).await });
        }
    }

    fn try_begin_unauth(&self) -> Option<UnauthGuard<'_>> {
        loop {
            let current = self.unauth_handshakes.load(Ordering::SeqCst);
            if current >= MAX_UNAUTH_HANDSHAKES {
                return None;
            }
            if self
                .unauth_handshakes
                .compare_exchange(current, current + 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Some(UnauthGuard { host: self });
            }
        }
    }

    async fn handle_incoming(&self, stream: tokio::net::TcpStream) {
        let handshake_result = {
            let Some(_guard) = self.try_begin_unauth() else {
                tracing::warn!("未认证握手并发已达上限，拒绝连接");
                return;
            };
            handshake(stream, &self.token).await
        };
        let Some((write_half, lines)) = handshake_result else {
            tracing::warn!("忽略无法识别的本地连接");
            return;
        };
        if self
            .connected
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            tracing::warn!("提权助手已连接，忽略额外连接");
            return;
        }
        *self.writer.lock().await = Some(write_half);
        tracing::info!("TUN 提权助手已就绪");
        self.read_frames(lines).await;
        self.connected.store(false, Ordering::SeqCst);
        *self.writer.lock().await = None;
        self.fail_pending("提权助手已断开");
        tracing::warn!("TUN 提权助手连接已断开");
    }

    async fn read_frames(
        &self,
        mut lines: tokio::io::Lines<BufReader<tokio::net::tcp::OwnedReadHalf>>,
    ) {
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(frame) = serde_json::from_str::<Frame>(&line) else {
                tracing::debug!("无法解析提权助手消息: {line}");
                continue;
            };
            if let Some(id) = frame.id {
                let waiter = self
                    .pending
                    .lock()
                    .map(|mut map| map.remove(&id))
                    .ok()
                    .flatten();
                if let Some(tx) = waiter {
                    let _ = tx.send(frame);
                }
                continue;
            }
            match frame.event.as_deref() {
                // 内核输出转发到主程序日志，排障时与普通模式一致。
                Some("log") => {
                    tracing::info!(target: "kernel", "{}", frame.line.unwrap_or_default())
                }
                Some(other) => tracing::info!(target: "tun-host", "{other}"),
                None => {}
            }
        }
    }

    fn fail_pending(&self, reason: &str) {
        let Ok(mut map) = self.pending.lock() else {
            return;
        };
        for (_, tx) in map.drain() {
            let _ = tx.send(Frame {
                ok: Some(false),
                error: Some(reason.to_string()),
                ..Default::default()
            });
        }
    }

    async fn call(
        &self,
        cmd: &str,
        timeout: Duration,
        fill: impl FnOnce(&mut Frame),
    ) -> Result<Frame, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        if let Ok(mut map) = self.pending.lock() {
            map.insert(id, tx);
        }
        let write = async {
            let mut frame = Frame {
                id: Some(id),
                cmd: Some(cmd.to_string()),
                ..Default::default()
            };
            fill(&mut frame);
            let mut line = serde_json::to_string(&frame).map_err(|e| e.to_string())?;
            line.push('\n');
            let mut guard = self.writer.lock().await;
            let Some(writer) = guard.as_mut() else {
                return Err("提权助手未连接".to_string());
            };
            writer
                .write_all(line.as_bytes())
                .await
                .map_err(|e| format!("发送命令失败: {e}"))?;
            writer
                .flush()
                .await
                .map_err(|e| format!("发送命令失败: {e}"))?;
            Ok(())
        };
        if let Err(error) = write.await {
            if let Ok(mut map) = self.pending.lock() {
                map.remove(&id);
            }
            return Err(error);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(frame)) => {
                if frame.ok == Some(true) {
                    Ok(frame)
                } else {
                    Err(frame
                        .error
                        .unwrap_or_else(|| "提权助手返回失败".to_string()))
                }
            }
            Ok(Err(_)) => Err("提权助手已断开".to_string()),
            Err(_) => {
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&id);
                }
                Err(format!("提权助手无响应（{cmd}）"))
            }
        }
    }
}

#[async_trait::async_trait]
impl ProcessHost for TunHost {
    async fn start(&self, bin: &Path, args: &[String]) -> anyhow::Result<u32> {
        let bin = bin.to_string_lossy().into_owned();
        let args = args.to_vec();
        let frame = self
            .call("start", START_TIMEOUT, move |f| {
                f.bin = Some(bin);
                f.args = Some(args);
            })
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        frame
            .pid
            .ok_or_else(|| anyhow::anyhow!("提权助手没有返回进程号"))
    }

    async fn stop(&self) {
        if !self.is_ready() {
            return;
        }
        if let Err(error) = self.call("stop", STOP_TIMEOUT, |_| {}).await {
            tracing::warn!("停止托管内核失败: {error}");
        }
    }

    async fn running(&self) -> bool {
        if !self.is_ready() {
            return false;
        }
        matches!(
            self.call("status", STATUS_TIMEOUT, |_| {}).await,
            Ok(frame) if frame.running == Some(true)
        )
    }
}

async fn handshake(
    stream: tokio::net::TcpStream,
    token: &str,
) -> Option<(
    OwnedWriteHalf,
    tokio::io::Lines<BufReader<tokio::net::tcp::OwnedReadHalf>>,
)> {
    let _ = stream.set_nodelay(true);
    let (read_half, write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let hello = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        read_limited_line(&mut reader, HANDSHAKE_LINE_MAX),
    )
    .await;
    match hello {
        Ok(Ok(Some(line))) if handshake_ok(&line, token) => Some((write_half, reader.lines())),
        _ => None,
    }
}

async fn read_limited_line<R>(reader: &mut R, max: usize) -> std::io::Result<Option<String>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return if buf.is_empty() {
                Ok(None)
            } else {
                String::from_utf8(buf)
                    .map(Some)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
            };
        }
        if let Some(pos) = available.iter().position(|&byte| byte == b'\n') {
            if buf.len() + pos > max {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "握手行超过长度上限",
                ));
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return String::from_utf8(buf)
                .map(Some)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error));
        }
        if buf.len() + available.len() > max {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "握手行超过长度上限",
            ));
        }
        buf.extend_from_slice(available);
        let consumed = available.len();
        reader.consume(consumed);
    }
}

fn handshake_ok(line: &str, token: &str) -> bool {
    if line.len() > HANDSHAKE_LINE_MAX {
        return false;
    }
    serde_json::from_str::<Frame>(line)
        .map(|frame| {
            frame
                .hello
                .as_deref()
                .is_some_and(|hello| tokens_equal(hello, token))
        })
        .unwrap_or(false)
}

fn tokens_equal(left: &str, right: &str) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.bytes()
        .zip(right.bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

fn nonce() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::getrandom(&mut bytes).is_err() {
        // CSPRNG 失败时仍生成不可预测性较弱的口令，避免助手完全无法启动。
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or_default();
        let pid = std::process::id() as u64;
        bytes[..8].copy_from_slice(&nanos.to_le_bytes());
        bytes[8..].copy_from_slice(&pid.to_le_bytes());
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn helper_command_line(port: u16, token_file: &Path) -> String {
    format!(
        "--tun-host --port={port} --token-file={}",
        quote_arg(&token_file.to_string_lossy())
    )
}

fn quote_arg(value: &str) -> String {
    if value.is_empty()
        || value
            .chars()
            .any(|ch| ch.is_whitespace() || ch == '"' || ch == '\'')
    {
        format!("\"{}\"", value.replace('"', "\\\""))
    } else {
        value.to_string()
    }
}

fn write_token_file(token: &str) -> Result<PathBuf, String> {
    let path =
        std::env::temp_dir().join(format!("vane-tun-{}-{}.token", std::process::id(), nonce()));
    std::fs::write(&path, token.as_bytes()).map_err(|e| format!("写入提权口令文件失败: {e}"))?;
    restrict_token_file(&path)?;
    Ok(path)
}

fn restrict_token_file(path: &Path) -> Result<(), String> {
    vane_core_manager::restrict_to_owner(path).map_err(|e| format!("限制提权口令文件权限失败: {e}"))
}

fn read_token_file(path: &Path) -> Result<String, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("读取提权口令文件失败: {e}"))?;
    let _ = std::fs::remove_file(path);
    let token = raw.trim().to_string();
    if token.is_empty() {
        Err("提权口令文件为空".into())
    } else {
        Ok(token)
    }
}

// ---------- 提权助手进程侧 ----------

/// 若命令行要求作为提权助手运行，则跑完助手循环并返回 true（调用方直接退出）。
pub fn run_helper_if_requested() -> bool {
    let args: Vec<String> = std::env::args().collect();
    if !args.iter().any(|arg| arg == "--tun-host") {
        return false;
    }
    match parse_helper_args(&args) {
        Ok((port, token)) => {
            if let Err(error) = helper_main(port, &token) {
                eprintln!("Vane 提权助手退出: {error}");
            }
        }
        Err(error) => eprintln!("{error}"),
    }
    true
}

fn parse_helper_args(args: &[String]) -> Result<(u16, String), String> {
    if args.iter().any(|arg| arg.starts_with("--token=")) {
        return Err("Vane 提权助手拒绝从命令行读取 --token，请使用 --token-file".into());
    }
    let port = args
        .iter()
        .find_map(|arg| arg.strip_prefix("--port="))
        .and_then(|value| value.parse::<u16>().ok());
    let token_file = args
        .iter()
        .find_map(|arg| arg.strip_prefix("--token-file="))
        .map(|value| value.trim_matches('"').to_string());
    let (Some(port), Some(token_file)) = (port, token_file) else {
        return Err("Vane 提权助手缺少 --port / --token-file 参数".into());
    };
    let token = read_token_file(Path::new(&token_file))?;
    Ok((port, token))
}

/// 助手主循环：阻塞式读写连接（此处没有 tokio 运行时，也不需要）。
fn helper_main(port: u16, token: &str) -> Result<(), String> {
    let stream = connect(port)?;
    let _ = stream.set_nodelay(true);
    let read_stream = stream
        .try_clone()
        .map_err(|e| format!("复制连接句柄失败: {e}"))?;
    let writer = Arc::new(StdMutex::new(stream));
    {
        let hello = serde_json::to_string(&Frame {
            hello: Some(token.to_string()),
            ..Default::default()
        })
        .map_err(|e| e.to_string())?;
        let mut handle = writer.lock().map_err(|_| "连接状态异常".to_string())?;
        handle
            .write_all(format!("{hello}\n").as_bytes())
            .and_then(|()| handle.flush())
            .map_err(|e| format!("握手失败: {e}"))?;
    }

    let (tx, rx) = std::sync::mpsc::channel::<Frame>();
    let sink = Arc::clone(&writer);
    std::thread::spawn(move || {
        for frame in rx {
            let Ok(mut line) = serde_json::to_string(&frame) else {
                continue;
            };
            line.push('\n');
            let Ok(mut handle) = sink.lock() else { break };
            if handle
                .write_all(line.as_bytes())
                .and_then(|()| handle.flush())
                .is_err()
            {
                break;
            }
        }
    });

    let mut child: Option<std::process::Child> = None;
    let mut lines = std::io::BufReader::new(read_stream).lines();
    // 读到 EOF（界面进程退出 / 连接断开）或读失败就收尾，不留孤儿内核。
    while let Some(Ok(line)) = lines.next() {
        let Ok(frame) = serde_json::from_str::<Frame>(&line) else {
            continue;
        };
        let id = frame.id.unwrap_or_default();
        match frame.cmd.as_deref() {
            Some("start") => {
                kill(&mut child);
                match spawn_kernel(&frame, &tx) {
                    Ok((spawned, pid)) => {
                        child = Some(spawned);
                        let _ = tx.send(Frame {
                            id: Some(id),
                            ok: Some(true),
                            pid: Some(pid),
                            ..Default::default()
                        });
                    }
                    Err(error) => {
                        let _ = tx.send(Frame {
                            id: Some(id),
                            ok: Some(false),
                            error: Some(error),
                            ..Default::default()
                        });
                    }
                }
            }
            Some("stop") => {
                kill(&mut child);
                let _ = tx.send(Frame {
                    id: Some(id),
                    ok: Some(true),
                    ..Default::default()
                });
            }
            Some("status") => {
                let running = match child.as_mut() {
                    Some(process) => matches!(process.try_wait(), Ok(None)),
                    None => false,
                };
                let _ = tx.send(Frame {
                    id: Some(id),
                    ok: Some(true),
                    running: Some(running),
                    ..Default::default()
                });
            }
            Some("quit") => {
                let _ = tx.send(Frame {
                    id: Some(id),
                    ok: Some(true),
                    ..Default::default()
                });
                break;
            }
            _ => {}
        }
    }
    kill(&mut child);
    Ok(())
}

fn connect(port: u16) -> Result<std::net::TcpStream, String> {
    let mut last = String::new();
    for _ in 0..50 {
        match std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)) {
            Ok(stream) => return Ok(stream),
            Err(error) => {
                last = error.to_string();
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    Err(format!("连接 Vane 主程序失败（{last}）"))
}

fn kill(child: &mut Option<std::process::Child>) {
    if let Some(mut process) = child.take() {
        let _ = process.kill();
        let _ = process.wait();
    }
}

fn spawn_kernel(
    frame: &Frame,
    tx: &std::sync::mpsc::Sender<Frame>,
) -> Result<(std::process::Child, u32), String> {
    let bin = frame.bin.clone().ok_or("缺少内核路径")?;
    let path = PathBuf::from(&bin);
    // 助手是提权进程，只能当内核宿主，不能被当成任意程序启动器。
    if !trusted_kernel(&path) {
        return Err(format!("拒绝启动非内核程序: {bin}"));
    }
    let mut cmd = std::process::Command::new(&path);
    cmd.args(frame.args.clone().unwrap_or_default());
    // 与主程序保持一致：工作目录固定到内核目录，避免从用户可写目录加载同名 DLL。
    if let Some(dir) = path.parent() {
        if dir.is_dir() {
            cmd.current_dir(dir);
        }
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| format!("启动内核失败: {e}"))?;
    let pid = child.id();
    if let Some(out) = child.stdout.take() {
        forward_logs(out, tx.clone());
    }
    if let Some(err) = child.stderr.take() {
        forward_logs(err, tx.clone());
    }
    Ok((child, pid))
}

/// 助手进程信任的内核根目录：安装目录同级 `kernels/`，以及开发态仓库根 `kernels/`。
///
/// 与 [`crate::kernel_path`] 一致，按路径分量判断，不把任意祖先目录下的
/// `kernels/mihomo.exe` 当成可信内核。
fn helper_kernel_roots() -> Vec<PathBuf> {
    let mut roots = crate::kernel_path::trusted_roots();
    roots.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../kernels"));
    roots
}

/// 只允许文件名为 `mihomo.exe`，且规范化后落在受信任根目录内的内核。
fn trusted_kernel(path: &Path) -> bool {
    trusted_kernel_in(path, None, &helper_kernel_roots())
}

fn trusted_kernel_in(path: &Path, located: Option<&Path>, roots: &[PathBuf]) -> bool {
    if !path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("mihomo.exe"))
    {
        return false;
    }
    crate::kernel_path::is_trusted(path, located, roots)
}

fn forward_logs<R>(reader: R, tx: std::sync::mpsc::Sender<Frame>)
where
    R: std::io::Read + Send + 'static,
{
    std::thread::spawn(move || {
        let lines = std::io::BufReader::new(reader).lines();
        for line in lines {
            let Ok(line) = line else { break };
            let frame = Frame {
                event: Some("log".into()),
                line: Some(line),
                ..Default::default()
            };
            if tx.send(frame).is_err() {
                break;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn sandbox(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vane-tun-host-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn helper_command_line_keeps_token_off_argv() {
        let token = "super-secret-token-value";
        let path = PathBuf::from(r"C:\Users\me\AppData\Local\Temp\vane-tun.token");
        let line = helper_command_line(17890, &path);
        assert!(line.contains("--tun-host"));
        assert!(line.contains("--port=17890"));
        assert!(line.contains("--token-file="));
        assert!(!line.contains(token), "命令行不得包含握手口令: {line}");
        assert!(!line.contains("--token="), "不得再使用 --token= : {line}");
    }

    #[test]
    fn token_file_roundtrip_and_is_consumed() {
        let token = format!("{}{}", nonce(), nonce());
        let path = write_token_file(&token).unwrap();
        assert!(path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "口令文件在 Unix 上应为 0600");
        }
        let loaded = read_token_file(&path).unwrap();
        assert_eq!(loaded, token);
        assert!(!path.exists(), "读出口令后应删除临时文件");
    }

    #[cfg(windows)]
    #[test]
    fn token_file_windows_acl_keeps_owner_readable() {
        let token = format!("{}{}", nonce(), nonce());
        let path = write_token_file(&token).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), token);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn parse_helper_args_reads_token_file_and_rejects_cli_token() {
        let token = "abc123token";
        let path = write_token_file(token).unwrap();
        let args = vec![
            "Vane.exe".into(),
            "--tun-host".into(),
            "--port=19001".into(),
            format!("--token-file={}", path.display()),
        ];
        let (port, loaded) = parse_helper_args(&args).unwrap();
        assert_eq!(port, 19001);
        assert_eq!(loaded, token);

        let rejected = parse_helper_args(&[
            "Vane.exe".into(),
            "--tun-host".into(),
            "--port=19001".into(),
            "--token=leaked".into(),
        ]);
        assert!(rejected.is_err());
    }

    #[test]
    fn handshake_accepts_matching_token_only() {
        let token = "deadbeef";
        let ok = serde_json::to_string(&Frame {
            hello: Some(token.into()),
            ..Default::default()
        })
        .unwrap();
        assert!(handshake_ok(&ok, token));
        assert!(!handshake_ok(&ok, "other"));
        assert!(!handshake_ok("not-json", token));
    }

    #[test]
    fn trusted_kernel_rejects_ancestor_and_sibling_prefix() {
        let root = sandbox("kernel");
        let ancestor_kernels = root.join("kernels");
        fs::create_dir_all(&ancestor_kernels).unwrap();
        let ancestor_bin = ancestor_kernels.join("mihomo.exe");
        fs::write(&ancestor_bin, b"x").unwrap();

        let exe_dir = root.join("nested").join("app");
        let install = exe_dir.join("kernels");
        fs::create_dir_all(&install).unwrap();
        let packaged = install.join("mihomo.exe");
        fs::write(&packaged, b"x").unwrap();

        let sibling = exe_dir.join("kernels-evil");
        fs::create_dir_all(&sibling).unwrap();
        let sibling_bin = sibling.join("mihomo.exe");
        fs::write(&sibling_bin, b"x").unwrap();

        let roots = vec![install.clone()];
        assert!(trusted_kernel_in(&packaged, None, &roots));
        assert!(
            !trusted_kernel_in(&ancestor_bin, None, &roots),
            "祖先目录下的 kernels/mihomo.exe 不可信"
        );
        assert!(
            !trusted_kernel_in(&sibling_bin, None, &roots),
            "同名前缀兄弟目录不可信"
        );
        let other = install.join("other.exe");
        fs::write(&other, b"x").unwrap();
        assert!(!trusted_kernel_in(&other, None, &roots));
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn stalled_unauthenticated_connection_does_not_block_helper() {
        let host = TunHost::new();
        host.start_server().expect("提权通道应能启动");
        let port = host.port;
        assert_ne!(port, 0);

        let _stalled = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        let mut helper = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let hello = serde_json::to_string(&Frame {
            hello: Some(host.token.clone()),
            ..Default::default()
        })
        .unwrap();
        helper
            .write_all(format!("{hello}\n").as_bytes())
            .await
            .unwrap();
        helper.flush().await.unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while tokio::time::Instant::now() < deadline {
            if host.is_ready() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("合法助手被未认证的停滞连接堵住，未能在 1 秒内完成握手");
    }

    #[tokio::test]
    async fn oversized_handshake_line_is_rejected() {
        let host = TunHost::new();
        host.start_server().expect("提权通道应能启动");
        let port = host.port;

        let mut attacker = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let mut payload = vec![b'a'; HANDSHAKE_LINE_MAX + 8];
        payload.push(b'\n');
        attacker.write_all(&payload).await.unwrap();
        attacker.flush().await.unwrap();

        let mut buf = [0u8; 8];
        let closed = tokio::time::timeout(Duration::from_secs(1), attacker.read(&mut buf)).await;
        assert!(
            matches!(closed, Ok(Ok(0)) | Ok(Err(_))),
            "超长握手行应被丢弃并关闭连接: {closed:?}"
        );
        assert!(!host.is_ready(), "超长行不得完成握手");

        let mut helper = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let hello = serde_json::to_string(&Frame {
            hello: Some(host.token.clone()),
            ..Default::default()
        })
        .unwrap();
        helper
            .write_all(format!("{hello}\n").as_bytes())
            .await
            .unwrap();
        helper.flush().await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while tokio::time::Instant::now() < deadline {
            if host.is_ready() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("超长握手行之后合法助手仍应能完成握手");
    }

    async fn wait_until_ready(host: &TunHost) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while tokio::time::Instant::now() < deadline {
            if host.is_ready() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    async fn helper_hello(port: u16, token: &str) -> tokio::net::TcpStream {
        let mut helper = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let hello = serde_json::to_string(&Frame {
            hello: Some(token.to_string()),
            ..Default::default()
        })
        .unwrap();
        helper
            .write_all(format!("{hello}\n").as_bytes())
            .await
            .unwrap();
        helper.flush().await.unwrap();
        helper
    }

    #[tokio::test]
    async fn unauth_handshake_limit_rejects_excess_without_blocking_helper() {
        let host = TunHost::new();
        host.start_server().expect("提权通道应能启动");
        let port = host.port;

        let mut stalled = Vec::new();
        for _ in 0..MAX_UNAUTH_HANDSHAKES {
            stalled.push(std::net::TcpStream::connect(("127.0.0.1", port)).unwrap());
        }
        tokio::time::sleep(Duration::from_millis(80)).await;

        let mut extra = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        extra.write_all(b"{}\n").await.ok();
        let mut buf = [0u8; 8];
        let closed = tokio::time::timeout(Duration::from_millis(500), extra.read(&mut buf)).await;
        assert!(
            matches!(closed, Ok(Ok(0)) | Ok(Err(_))),
            "超过未认证并发上限的连接应被立即拒绝: {closed:?}"
        );
        assert!(!host.is_ready());

        // 腾出一个未认证名额后，合法助手必须仍能在短时间内完成握手。
        drop(stalled.pop());
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _helper = helper_hello(port, &host.token).await;
        assert!(
            wait_until_ready(&host).await,
            "超限拒绝之后，合法助手不得被未认证连接堵住"
        );
        drop(stalled);
    }

    #[tokio::test]
    async fn stalled_handshakes_below_limit_do_not_block_helper() {
        let host = TunHost::new();
        host.start_server().expect("提权通道应能启动");
        let port = host.port;
        let mut stalled = Vec::new();
        for _ in 0..(MAX_UNAUTH_HANDSHAKES - 1) {
            stalled.push(std::net::TcpStream::connect(("127.0.0.1", port)).unwrap());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _helper = helper_hello(port, &host.token).await;
        assert!(
            wait_until_ready(&host).await,
            "未认证连接未达上限时，合法助手应立即完成握手"
        );
        drop(stalled);
    }
}

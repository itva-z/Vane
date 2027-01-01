//! 应用状态与初始化（设计文档 §3：GUI → core-manager/storage 的装配点）。
//!
//! # 锁层级（禁止反向获取，防 AB-BA 死锁）
//!
//! ```text
//! lifecycle > active_plan > db/health
//! ```
//!
//! - **lifecycle**：最外层，串行化启停/模式切换。
//! - **active_plan**：次外层，读写运行计划。
//! - **db/health**：最内层，短暂互斥访问。
//!
//! 任何持锁代码块内禁止 await 外部 I/O（doctor 探测、网络请求等）。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use vane_core_manager::{KernelManager, SubscriptionManager};
use vane_storage::{CachedSecretBackend, Database, SecretBackend};

/// 一次启动请求的参数指纹：用于识别重复点击/自动连接与手动连接撞车。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartIntent {
    pub tun: bool,
    pub routing: vane_config_ir::RoutingMode,
    pub probe: bool,
    pub preferred: Option<i64>,
    pub exclude: Vec<i64>,
}

/// 最近一次成功启动：短窗口内同参数请求直接复用结果，不再重启内核。
pub struct StartStamp {
    pub intent: StartIntent,
    pub at: Instant,
    pub message: String,
}

#[derive(Clone)]
pub struct ActivePlan {
    pub kernel_ids: Vec<String>,
    pub tun: bool,
    pub port: u16,
    /// 控制器端口（启动时由 `controller_port` 确定，之后不得重算——内核运行时 bind 探测会返回错误值）。
    pub api_port: u16,
    /// 控制器密钥（启动时生成，之后不得重算——`controller_secret()` 每次返回新随机值）。
    pub api_secret: String,
    /// 生效中的路由模式
    pub routing_mode: vane_config_ir::RoutingMode,
    /// 当前实际使用的节点。
    pub node_id: Option<i64>,
    pub node_name: Option<String>,
    /// 当前节点所属的订阅（订阅原样模式要用它的策略组与规则）。
    pub subscription_id: Option<i64>,
    pub pool: Vec<PoolMember>,
}

#[derive(Clone)]
pub struct PoolMember {
    pub id: i64,
    pub fingerprint: String,
    pub name: String,
}

pub struct AppState {
    pub active_plan: tokio::sync::Mutex<Option<ActivePlan>>,
    pub db: Arc<Database>,
    pub secrets: Arc<dyn SecretBackend>,
    pub km: Arc<KernelManager>,
    /// TUN 提权助手（内核需要管理员权限时由它托管进程）。
    pub tun_host: Arc<crate::tun_host::TunHost>,
    pub http: Arc<SubscriptionManager>,
    pub data_dir: PathBuf,
    pub health: Arc<crate::health::HealthMonitor>,
    pub diagnostics: crate::diagnostics::DiagnosticLog,
    /// 串行化启停/模式切换。
    pub lifecycle: tokio::sync::Mutex<()>,
    /// 串行化换线尝试（failover_once）：策略巡检与订阅刷新触发的换线并发到达时
    /// 在这里排队，避免两个换线的 HTTP 与提交交错。独立于 lifecycle——换线
    /// 内部只在提交阶段短持 lifecycle，等 gate 不会拖住用户的连接/断开。
    pub failover_gate: tokio::sync::Mutex<()>,
    /// 串行化「连接」请求：重复点击/自动连接与手动连接撞车时，后到者
    /// 在短窗口内复用上一次成功结果，而不是再停一次内核。
    pub start_gate: tokio::sync::Mutex<()>,
    pub last_start: tokio::sync::Mutex<Option<StartStamp>>,
    /// 节点级失败记忆：候选探测连续失败的节点在窗口内不再进池。
    pub node_health: crate::node_health::NodeHealthRegistry,
    pub sites: crate::connections::SiteLog,
    /// 进程启动时刻：与磁盘上 exe 的 mtime 对比，判断运行的是否为旧构建。
    pub started_at: std::time::SystemTime,
    /// 测速取消标志:前端点「取消」时置位,正在运行的测速循环尽快收尾。
    pub latency_cancel: std::sync::atomic::AtomicBool,
    /// 当前运行中的本地代理端口（0 = 未连接）。
    /// 后台任务（定时刷新订阅）拿不到 `active_plan` 的 async 锁，用这个原子量取快照。
    pub local_proxy_port: Arc<std::sync::atomic::AtomicU16>,
    /// 代理运行状态缓存（active_node / desired_node / last_switch）。
    /// 由后台任务每 5s 从控制器刷新；`proxy_status` 读缓存避免每次都打 HTTP。
    pub proxy_state: crate::connections::ProxyStateCache,
    /// DoH 优选状态机（SM-4）：后台 6h 探测刷新，reload_config 读取主备落地。
    pub doh: Arc<tokio::sync::Mutex<vane_core_manager::DohSelector>>,
    /// 网络切换/系统唤醒事件序号。策略巡检和 DoH 各自订阅，保证同一事件
    /// 不会因其中一个消费者先收到而让另一个消费者永久漏掉。
    pub net_wake: Arc<tokio::sync::watch::Sender<u64>>,
    /// 系统凭据管理器是否可用（启动时探测，用户修复后可重新探测）。
    /// 不可用时线路仍能显示，但连接会因读不到凭据而失败——必须在界面上说清楚。
    pub secrets_available: std::sync::atomic::AtomicBool,
    /// 系统代理快照缓存（注册表读每 2 秒一次太频繁）。
    pub sysproxy_cache: crate::ttl_cache::TtlCache<sysproxy::Sysproxy>,
    /// 上一轮 5 秒巡检是否发现系统代理被外部改写；只用于避免重复打日志。
    pub sysproxy_hijacked: std::sync::atomic::AtomicBool,
    /// 内核配置代次：每次成功热加载一份新配置就 +1。
    ///
    /// 换线的热加载发生在 `lifecycle` 之外，提交 `active_plan` 在锁内；光凭
    /// `api_secret` 无法区分「同一会话里配置已被另一次热加载换掉」。提交前比对
    /// 代次，能拦住「内核跑的是 A、计划记的是 B」的错位。
    pub config_epoch: std::sync::atomic::AtomicU64,
    /// 「磁盘上的 exe 更新了吗」的缓存（stat 每 2 秒一次太频繁）。
    pub stale_build_cache: crate::ttl_cache::TtlCache<bool>,
    /// 启动残留清理的一次性门卫。`init` 默认为已完成；仅真实启动路径标为待清理。
    pub startup_cleanup: crate::startup_cleanup::StartupCleanupGate,
}

/// 数据目录：%APPDATA%\Vane（设计文档 §6.3），旧版目录在启动时并入。
pub use crate::legacy_layout::data_root;

pub fn init(diagnostics: crate::diagnostics::DiagnosticLog) -> Result<AppState, String> {
    let data_dir = data_root();
    std::fs::create_dir_all(&data_dir).map_err(|e| e.to_string())?;
    match crate::runtime_files::prepare_kernel_cache(&data_dir) {
        Ok(Some(path)) => tracing::warn!(
            target: "kernel",
            "隔离不可写的内核缓存，启动时重新创建: {}",
            path.display()
        ),
        Ok(None) => {}
        Err(error) => tracing::warn!(target: "kernel", "内核缓存不可写，保留原文件: {error}"),
    }
    let db_path = crate::legacy_layout::db_path(&data_dir);
    let db = match Database::open(&db_path.to_string_lossy()) {
        Ok(db) => Arc::new(db),
        Err(error) => {
            // 库文件损坏（掉电、磁盘满、WAL 半写）不该让应用永久起不来：
            // 把旧库改名留底后重建，用户最多丢一次订阅记录，旧库仍可事后取回。
            if !vane_storage::is_corrupt_database(&error) {
                return Err(format!("打开数据库失败: {error:#}"));
            }
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let quarantine = data_dir.join(format!("vane.corrupt-{stamp}.db"));
            tracing::error!(
                "数据库文件损坏，已留底到 {} 并重建: {error:#}",
                quarantine.display()
            );
            // WAL / SHM 也必须一起挪走：残留的 WAL 会把新库再次写坏。
            for suffix in ["-wal", "-shm"] {
                let sidecar = std::path::PathBuf::from(format!("{}{suffix}", db_path.display()));
                let _ = std::fs::remove_file(sidecar);
            }
            if let Err(rename_error) = std::fs::rename(&db_path, &quarantine) {
                return Err(format!(
                    "数据库文件损坏且无法留底（{}）: {rename_error}",
                    quarantine.display()
                ));
            }
            let db = Database::open(&db_path.to_string_lossy())
                .map_err(|e| format!("重建数据库失败: {e:#}"))?;
            Arc::new(db)
        }
    };
    // 读穿缓存：连接/换线对同一批池成员的重复 DPAPI 读收敛为进程内首读（TTL 60s）。
    // set/delete 写穿失效，订阅刷新改写凭据后立即可见。
    //
    // 后端本身不再走系统凭据管理器：有些机器上 CredWrite 会持续失败
    // （Win32 error 8）而 CredRead 正常，表现为「线路能连、订阅刷新写不进、
    // doctor 误报凭据不可用」。改用 DPAPI 加密文件后读写都不经 VaultSvc。
    let secrets: Arc<dyn SecretBackend> = Arc::new(CachedSecretBackend::new(
        vane_storage::platform_secret_backend(&data_dir)
            .map_err(|error| format!("初始化凭据存储失败: {error:#}"))?,
    ));
    // 凭据存储是否真的可用：不可用时线路连不上，必须让界面知道。
    let secrets_available = match secrets.probe() {
        Ok(()) => true,
        Err(error) => {
            tracing::error!("凭据存储不可用，线路凭据将无法读取: {error:#}");
            false
        }
    };
    // 既有凭据还在系统凭据管理器里（那里读书是好的）：一次性搬进新后端，
    // 否则换后端等于把现有线路的密码/UUID 全部弄丢。幂等，成功后不删旧条目。
    #[cfg(windows)]
    match vane_storage::migrate_from_credential_manager(&db, &*secrets) {
        Ok(0) => {}
        Ok(n) => tracing::info!("已把 {n} 条凭据从系统凭据管理器迁移到 DPAPI 文件后端"),
        Err(error) => tracing::warn!("迁移系统凭据管理器里的凭据失败: {error:#}"),
    }
    // 历史版本把 WireGuard 私钥等写成了明文；启动时迁进 Keyring（幂等）。
    match vane_storage::migrate_plaintext_secrets(&db, &*secrets) {
        Ok(0) => {}
        Ok(n) => tracing::info!("已迁移 {n} 个明文敏感字段到系统凭据管理器"),
        Err(error) => tracing::warn!("迁移明文敏感字段失败: {error:#}"),
    }
    // 旧指纹算法（DefaultHasher 16 hex）→ 新指纹（SHA-256 32 hex），同步改写 Keyring 键名。
    match vane_storage::migrate_fingerprints(&db, &*secrets) {
        Ok(0) => {}
        Ok(n) => tracing::info!("已迁移 {n} 个节点指纹到 SHA-256 算法"),
        Err(error) => tracing::warn!("迁移节点指纹失败: {error:#}"),
    }
    let tun_host = crate::tun_host::TunHost::new();
    let host: Arc<dyn vane_core_manager::ProcessHost> = tun_host.clone();
    let km = Arc::new(KernelManager::new(
        db.clone(),
        data_dir.join("configs"),
        Some(host),
    ));
    let http =
        Arc::new(SubscriptionManager::new().map_err(|e| format!("初始化 HTTP 客户端失败: {e:#}"))?);
    Ok(AppState {
        active_plan: tokio::sync::Mutex::new(None),
        db,
        secrets,
        km,
        tun_host,
        http,
        data_dir,
        health: crate::health::HealthMonitor::new(),
        diagnostics,
        lifecycle: tokio::sync::Mutex::new(()),
        failover_gate: tokio::sync::Mutex::new(()),
        start_gate: tokio::sync::Mutex::new(()),
        last_start: tokio::sync::Mutex::new(None),
        node_health: crate::node_health::NodeHealthRegistry::default(),
        sites: crate::connections::SiteLog::new(),
        started_at: std::time::SystemTime::now(),
        latency_cancel: std::sync::atomic::AtomicBool::new(false),
        local_proxy_port: Arc::new(std::sync::atomic::AtomicU16::new(0)),
        proxy_state: crate::connections::ProxyStateCache::default(),
        doh: Arc::new(tokio::sync::Mutex::new(
            vane_core_manager::DohSelector::new(vane_core_manager::scheduler::unix_now()),
        )),
        net_wake: Arc::new(tokio::sync::watch::channel(0u64).0),
        secrets_available: std::sync::atomic::AtomicBool::new(secrets_available),
        sysproxy_cache: crate::ttl_cache::TtlCache::new(std::time::Duration::from_secs(3)),
        sysproxy_hijacked: std::sync::atomic::AtomicBool::new(false),
        config_epoch: std::sync::atomic::AtomicU64::new(0),
        stale_build_cache: crate::ttl_cache::TtlCache::new(std::time::Duration::from_secs(10)),
        startup_cleanup: crate::startup_cleanup::StartupCleanupGate::done(),
    })
}

/// 查找内核二进制（kernels/<目录>/<二进制名>，见设计文档 §4.5/§9）：
/// 1) 可执行文件同级的 kernels/（安装布局）
/// 2) 仓库 kernels/（开发布局，CARGO_MANIFEST_DIR 相对路径）
pub fn locate_kernel(kernel_id: &str) -> Option<PathBuf> {
    if kernel_id != "mihomo" {
        return None;
    }
    let exe_name = "mihomo.exe";
    let mut roots = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            roots.push(dir.join("kernels"));
        }
    }
    roots.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../kernels"));
    for root in roots {
        // 布局 1：kernels/<二进制>（zip 直接解压）；布局 2：kernels/<版本目录>/<二进制>
        let direct = root.join(exe_name);
        if direct.is_file() {
            return Some(direct);
        }
        if let Ok(entries) = std::fs::read_dir(&root) {
            for e in entries.flatten() {
                let exe = e.path().join(exe_name);
                if exe.is_file() {
                    return Some(exe);
                }
            }
        }
    }
    None
}

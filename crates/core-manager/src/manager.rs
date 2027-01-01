//! KernelManager（设计文档 §4：内核注册、单活模式启停、能力矩阵过滤）。

use crate::host::ProcessHost;
use crate::kernel::{config_file_name, KernelDriver, PortPlan};
use crate::supervisor::Supervisor;
use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;
use vane_config_ir::ProxyNode;
use vane_storage::kernels::KernelRepository;
use vane_storage::models::KernelRecord;
use vane_storage::Database;

pub struct KernelManager {
    db: Arc<Database>,
    drivers: Vec<Arc<dyn KernelDriver>>,
    data_dir: PathBuf,
    /// 提权内核宿主（TUN 模式必须由此托管；None = 只能直接作为子进程拉起）。
    host: Option<Arc<dyn ProcessHost>>,
    /// 当前运行中的内核实例（当前单活，用列表便于统一启停与回滚）。
    running: Mutex<Vec<RunningKernel>>,
}

/// 当前运行中的内核实例。
pub struct RunningKernel {
    pub kernel_id: String,
    pub supervisor: Arc<Supervisor>,
    pub config_path: PathBuf,
    /// 已成功使用的启动信息；回滚不得重新查询注册表或凭据。
    bin_path: PathBuf,
    args: Vec<String>,
    ports: PortPlan,
    host: Option<Arc<dyn ProcessHost>>,
}

/// 已生效内核的回滚凭据，仅供同一管理器的生命周期事务使用。
///
/// 含配置明文及宿主引用，刻意不实现 Debug / Serialize，也不公开字段。
/// 调用方须在同一应用级 lifecycle 锁内完成 snapshot → stop → start / restore；
/// 快照读取失败时应保留旧实例，不进入停止流程。
pub struct KernelSnapshot {
    kernel_id: String,
    config_bytes: Vec<u8>,
    config_path: PathBuf,
    bin_path: PathBuf,
    args: Vec<String>,
    ports: PortPlan,
    host: Option<Arc<dyn ProcessHost>>,
}

#[derive(Debug, Default)]
pub struct StartReport {
    /// 启动配置中包含的节点数。
    pub included: usize,
    /// 因能力矩阵不支持而被跳过的节点数（§4.2）。
    pub skipped: usize,
    /// 启动各阶段耗时（P-04 的后三段：config / spawn / listen）。
    pub timing: StartPhaseTiming,
}

/// 内核启动阶段的分段耗时。
///
/// geo 规则启动失败会走重试循环，各段是**累加值**而不是最后一次的耗时——
/// 否则「六段之和」会比实际总时长短一截，对不上账。
#[derive(Debug, Clone, Copy, Default)]
pub struct StartPhaseTiming {
    /// 生成配置 + 落盘。
    pub config_ms: u64,
    /// 拉起进程（含重试前的退避睡眠）。
    pub spawn_ms: u64,
    /// 等待入站就绪。
    pub listen_ms: u64,
    /// 实际启动轮数，1 表示一次成功。
    pub attempts: u32,
}

impl KernelManager {
    pub fn new(db: Arc<Database>, data_dir: PathBuf, host: Option<Arc<dyn ProcessHost>>) -> Self {
        Self {
            db,
            drivers: crate::kernel::default_drivers(),
            data_dir,
            host,
            running: Mutex::new(Vec::new()),
        }
    }

    pub fn drivers(&self) -> &[Arc<dyn KernelDriver>] {
        &self.drivers
    }

    pub fn driver(&self, id: &str) -> Result<Arc<dyn KernelDriver>> {
        self.drivers
            .iter()
            .find(|d| d.id() == id)
            .cloned()
            .ok_or_else(|| anyhow!("未知内核: {id}"))
    }

    /// 注册内核：探测版本并写入注册表（§4.5；下载器属 M2/M4 更新器）。
    pub async fn register_kernel(&self, id: &str, bin: &Path) -> Result<KernelRecord> {
        let driver = self.driver(id)?;
        let version = driver.detect_version(bin).await?;
        let rec = KernelRecord {
            id: id.to_string(),
            version: Some(version),
            bin_path: bin.to_string_lossy().into_owned(),
            enabled: false,
        };
        KernelRepository::new(&self.db).upsert(&rec)?;
        tracing::info!(target: "manager", "内核 {id} 注册成功，版本 {}", rec.version.as_deref().unwrap_or("?"));
        Ok(rec)
    }

    /// 只读保存当前实例的原始配置及已使用的启动信息；没有实例时返回 None。
    /// 不停止内核、不重新生成配置、不查询数据库或 Keyring。
    pub async fn snapshot(&self, kernel_id: &str) -> Result<Option<KernelSnapshot>> {
        // 先在锁内取快照再释放：锁不跨 await，避免文件 I/O 期间堵住状态查询。
        let (config_path, bin_path, args, ports, host) = {
            let guard = self.running.lock().await;
            let Some(kernel) = guard.iter().find(|k| k.kernel_id == kernel_id) else {
                return Ok(None);
            };
            (
                kernel.config_path.clone(),
                kernel.bin_path.clone(),
                kernel.args.clone(),
                kernel.ports.clone(),
                kernel.host.clone(),
            )
        };
        let config_bytes = tokio::fs::read(&config_path)
            .await
            .with_context(|| format!("读取内核 {kernel_id} 的回滚配置失败"))?;
        Ok(Some(KernelSnapshot {
            kernel_id: kernel_id.to_string(),
            config_bytes,
            config_path,
            bin_path,
            args,
            ports,
            host,
        }))
    }

    /// 消费快照，精确写回原路径并用全新的守护器恢复。
    /// 先幂等停止现存实例；不走配置生成、路径 fallback、geo 同步或凭据读取。
    /// 仅当入站就绪后登记 running，任何失败均停止新实例并删除失败配置。
    pub async fn restore(&self, snapshot: KernelSnapshot) -> Result<()> {
        self.stop().await;
        let KernelSnapshot {
            kernel_id,
            config_bytes,
            config_path,
            bin_path,
            args,
            ports,
            host,
        } = snapshot;
        // 不能复用旧 Supervisor：其旧守护循环可能尚在退避/退出中。
        let sup = Arc::new(Supervisor::with_host(
            bin_path.clone(),
            config_path.clone(),
            args.clone(),
            host.clone(),
        ));
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], ports.mixed_in_port));
        let result: Result<()> = async {
            write_protected_config(&config_path, &config_bytes)
                .await
                .context("写回内核回滚配置失败")?;
            // 同普通启动一样，避免把其他代理的 SOCKS5 入站误判为恢复成功。
            let probe = tokio::net::TcpListener::bind(addr)
                .await
                .with_context(|| format!("恢复入站端口 {addr} 不可用"))?;
            drop(probe);
            sup.start().await?;
            wait_inbound(&sup, addr).await?;
            crate::port_guard::verify_listener(ports.mixed_in_port, sup.pid()).await
        }
        .await;
        if let Err(error) = result {
            sup.stop().await;
            // 宿主 start 返回错误时可能尚未登记到 Supervisor.runtime。
            if let Some(host) = &host {
                host.stop().await;
            }
            if let Err(cleanup) = tokio::fs::remove_file(&config_path).await {
                if cleanup.kind() != std::io::ErrorKind::NotFound {
                    return Err(error.context(format!(
                        "内核 {kernel_id} 恢复失败，且清理失败配置失败: {cleanup}"
                    )));
                }
            }
            return Err(error.context(format!("内核 {kernel_id} 快照恢复失败")));
        }
        self.running.lock().await.push(RunningKernel {
            kernel_id,
            supervisor: sup,
            config_path,
            bin_path,
            args,
            ports,
            host,
        });
        Ok(())
    }

    /// 单活模式启动（§4.3 默认模式）：
    /// IR 过滤 → 生成配置 → 落盘 → 停止旧实例 → 守护启动新内核。
    pub async fn start_nodes(
        &self,
        kernel_id: &str,
        nodes: &[ProxyNode],
        ports: &PortPlan,
    ) -> Result<StartReport> {
        let driver = self.driver(kernel_id)?;
        // TUN 需要管理员权限：只能由提权宿主托管，否则内核起得来但建不出虚拟网卡。
        let host = if ports.tun {
            Some(
                self.host
                    .clone()
                    .ok_or_else(|| anyhow!("TUN 需要管理员授权：请重新开启虚拟网卡"))?,
            )
        } else {
            None
        };
        let kernel_rec = KernelRepository::new(&self.db)
            .get(kernel_id)?
            .ok_or_else(|| anyhow!("内核未注册: {kernel_id}，请先调用 register_kernel"))?;
        let bin_path = PathBuf::from(&kernel_rec.bin_path);

        let mut included = Vec::new();
        let mut skipped = 0usize;
        for n in nodes {
            if driver.capabilities().supports(n.protocol) {
                included.push(n.clone());
            } else {
                skipped += 1;
                tracing::warn!(
                    target: "manager",
                    "节点 [{}] 协议 {} 不被内核 {kernel_id} 支持，已跳过（能力矩阵 §4.2）",
                    n.name,
                    n.protocol.name()
                );
            }
        }

        // 智能分流依赖内核目录里的 geo 数据；缺失或不可用时退化为私有网段直连。
        let mut ports = ports.clone();
        let geo_source = crate::kernel::geo_files_available(&bin_path);
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], ports.mixed_in_port));

        // mihomo 的 GEOIP/GEOSITE 规则从内核工作目录（-d）读 GeoIP.dat / GeoSite.dat，
        // 缺失时会联网下载；下载失败（离线、只读、被安全软件拦截）会让配置解析 fatal 退出。
        // 因此先同步随包 geo 数据；若仍启动失败，再退回不含 geo 规则的基础配置重试一次，
        // 保证"分流精度降级"而不是"代理连不上"。
        let mut use_geo = geo_source;
        let mut timing = StartPhaseTiming::default();
        let (cfg_path, args, sup) = loop {
            timing.attempts += 1;
            ports.geo_available = use_geo;
            let started = std::time::Instant::now();
            let outcome = driver
                .generate_config(&included, &ports)
                .await
                .with_context(|| format!("为内核 {kernel_id} 生成配置失败"))?;
            if !outcome.skipped.is_empty() {
                tracing::warn!(
                    target: "manager",
                    "内核 {kernel_id} 候选池中 {} 个节点配置非法已剔除: {:?}",
                    outcome.skipped.len(),
                    outcome.skipped
                );
            }
            let cfg = outcome.config;
            let cfg_path = self
                .write_config(kernel_id, &serde_json::to_vec_pretty(&cfg)?)
                .await?;
            timing.config_ms += started.elapsed().as_millis() as u64;

            if use_geo && kernel_id == "mihomo" {
                let config_dir = cfg_path
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| self.data_dir.clone());
                // 源是内核目录里的 geo 文件，注意不是可执行文件本身
                let kernel_dir = bin_path
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| self.data_dir.clone());
                // geo 数据 30~40 MB，复制是同步磁盘 I/O：放到阻塞线程池，
                // 别把「连接」这条关键路径卡在 tokio worker 上。
                let geo =
                    tokio::task::spawn_blocking(move || sync_geo_assets(&kernel_dir, &config_dir))
                        .await;
                match geo {
                    Ok(Ok(copied)) if !copied.is_empty() => tracing::info!(
                        target: "manager",
                        "已同步 geo 数据到内核工作目录: {}",
                        copied.join(", ")
                    ),
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(target: "manager", "同步 geo 数据失败，改用基础规则: {error:#}");
                        use_geo = false;
                        continue;
                    }
                    Err(error) => {
                        tracing::warn!(target: "manager", "同步 geo 数据的任务失败，改用基础规则: {error}");
                        use_geo = false;
                        continue;
                    }
                }
            }

            // 同 id 旧实例先停（§4.3 单活切换语义）
            // 取出旧实例后立即释放锁：stop() 在 TUN 模式是提权助手往返（最长 8s），
            // 持锁等待会把状态查询、崩溃统计一起堵住。
            let old = {
                let mut guard = self.running.lock().await;
                guard
                    .iter()
                    .position(|k| k.kernel_id == kernel_id)
                    .map(|pos| guard.remove(pos))
            };
            if let Some(old) = old {
                old.supervisor.stop().await;
            }
            // 启动前确认端口未被其他进程占用，避免连到其他代理误判就绪。
            match tokio::net::TcpListener::bind(addr).await {
                Ok(probe) => drop(probe),
                Err(error) => {
                    let _ = tokio::fs::remove_file(&cfg_path).await;
                    return Err(anyhow!("入站端口 {addr} 不可用: {error}"));
                }
            }
            let args = driver.run_args(&cfg_path);
            let sup = Arc::new(Supervisor::with_host(
                bin_path.clone(),
                cfg_path.clone(),
                args.clone(),
                host.clone(),
            ));
            let started = std::time::Instant::now();
            if let Err(error) = sup.start().await {
                sup.stop().await;
                if let Some(host) = &host {
                    host.stop().await;
                }
                let _ = tokio::fs::remove_file(&cfg_path).await;
                return Err(error);
            }
            timing.spawn_ms += started.elapsed().as_millis() as u64;
            let started = std::time::Instant::now();
            match wait_inbound(&sup, addr).await {
                Ok(()) => {
                    if let Err(error) =
                        crate::port_guard::verify_listener(ports.mixed_in_port, sup.pid()).await
                    {
                        sup.stop().await;
                        if let Some(host) = &host {
                            host.stop().await;
                        }
                        let _ = tokio::fs::remove_file(&cfg_path).await;
                        return Err(error);
                    }
                    timing.listen_ms += started.elapsed().as_millis() as u64;
                    break (cfg_path, args, sup);
                }
                Err(error) => {
                    timing.listen_ms += started.elapsed().as_millis() as u64;
                    sup.stop().await;
                    if use_geo {
                        tracing::warn!(
                            target: "manager",
                            "内核 {kernel_id} 带 geo 规则启动失败（{error}），改用基础规则重试"
                        );
                        use_geo = false;
                        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                        // 退避睡眠是重试的真实成本，算进 spawn 段，避免六段之和对不上总时长。
                        timing.spawn_ms += 300;
                        continue;
                    }
                    let _ = tokio::fs::remove_file(&cfg_path).await;
                    return Err(anyhow!("内核 {kernel_id} 启动失败（{addr}）: {error}"));
                }
            }
        };

        self.running.lock().await.push(RunningKernel {
            kernel_id: kernel_id.to_string(),
            supervisor: sup,
            config_path: cfg_path,
            bin_path,
            args,
            ports,
            host,
        });
        tracing::info!(target: "manager", "内核 {kernel_id} 已启动（{} 节点，{} 跳过）", included.len(), skipped);
        Ok(StartReport {
            included: included.len(),
            skipped,
            timing,
        })
    }
    /// 写入内核配置（含节点密码/UUID/私钥明文）。
    ///
    /// 只允许写数据目录。历史实现会在目录不可写时回退到系统临时目录和程序目录：
    /// 那些位置既不在停止代理的清理范围内，也没有受控 ACL，进程被强杀后凭据会
    /// 长期留在磁盘上。目录不可写时宁可连接失败（自检页有对应修复项）。
    async fn write_config(&self, kernel_id: &str, bytes: &[u8]) -> Result<PathBuf> {
        let file_name = config_file_name(kernel_id);
        let dir = self.data_dir.clone();
        tokio::fs::create_dir_all(&dir)
            .await
            .with_context(|| format!("创建内核配置目录 {} 失败", dir.display()))?;
        let path = dir.join(&file_name);
        // 自愈：旧配置可能被历史 ACL 收紧锁死（Access denied）。
        // 删除走父目录的 FILE_DELETE_CHILD 权限，通常比改写文件可行。
        // 生产路径禁止 OpenOptions 写打开，因此用删除探测代替可写性探测。
        if path.exists() {
            if let Err(error) = tokio::fs::remove_file(&path).await {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        target: "manager",
                        "旧配置文件不可写，尝试删除后重建: {}",
                        path.display()
                    );
                    #[cfg(windows)]
                    {
                        // 先尝试清掉可能的只读属性与遗留 ACL 锁。
                        // 用 quiet_command：GUI 宿主下不要弹黑色控制台窗口；
                        // 同步子进程放到阻塞线程池，别占住 async worker。
                        let target = path.display().to_string();
                        let _ = tokio::task::spawn_blocking(move || {
                            crate::proc_util::quiet_command(std::path::Path::new("icacls"))
                                .args([target.as_str(), "/reset"])
                                .output()
                        })
                        .await;
                    }
                    if let Err(error) = tokio::fs::remove_file(&path).await {
                        tracing::warn!(
                            target: "manager",
                            "删除旧配置文件失败: {}: {error}",
                            path.display()
                        );
                    }
                }
            }
        }
        write_protected_config(&path, bytes)
            .await
            .with_context(|| {
                format!(
                    "无法写入内核配置 {}（数据目录需可写，可在自检页修复）",
                    path.display()
                )
            })?;
        Ok(path)
    }

    /// 停止全部运行中的内核。
    pub async fn stop(&self) {
        let cur = self.running.lock().await.drain(..).collect::<Vec<_>>();
        for k in cur {
            k.supervisor.stop().await;
            // 清理生成的配置文件（含凭据明文）；下次启动会重新生成。
            let _ = tokio::fs::remove_file(&k.config_path).await;
        }
        // 进程被强杀/崩溃时 running 为空，上面逐个删除不会执行；按文件名兜底扫描。
        let removed = cleanup_stale_configs(&self.data_dir);
        if removed > 0 {
            tracing::info!(target: "manager", "清理了 {removed} 份上次运行残留的内核配置");
        }
    }

    /// 全部运行实例状态：(内核 id, 是否存活)。
    pub async fn status(&self) -> Vec<(String, bool)> {
        // 锁内只取引用，存活探测在锁外做（TUN 下是提权助手往返，不能持锁等待）。
        let list: Vec<(String, Arc<Supervisor>)> = {
            let guard = self.running.lock().await;
            guard
                .iter()
                .map(|k| (k.kernel_id.clone(), Arc::clone(&k.supervisor)))
                .collect()
        };
        let mut out = Vec::with_capacity(list.len());
        for (kernel_id, supervisor) in list {
            out.push((kernel_id, supervisor.is_running().await));
        }
        out
    }

    /// 指定内核的崩溃统计（S-02）。已停止/未启动时返回默认值。
    pub async fn crash_report(&self, kernel_id: &str) -> crate::supervisor::CrashReport {
        let guard = self.running.lock().await;
        guard
            .iter()
            .find(|k| k.kernel_id == kernel_id)
            .map(|k| k.supervisor.crash_report())
            .unwrap_or_default()
    }
}

/// 等待内核 SOCKS5 入站就绪（最多 5 秒）。
async fn wait_inbound(sup: &Supervisor, addr: std::net::SocketAddr) -> Result<()> {
    let ready = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            if !sup.is_running().await {
                anyhow::bail!(
                    "内核在入站就绪前退出（配置被拒绝、geo 数据不可用或端口冲突，详见内核日志）"
                );
            }
            if let Ok(mut stream) = tokio::net::TcpStream::connect(addr).await {
                stream.write_all(&[5, 1, 0]).await?;
                let mut reply = [0; 2];
                stream.read_exact(&mut reply).await?;
                if reply == [5, 0] {
                    return Ok::<(), anyhow::Error>(());
                }
                anyhow::bail!("内核 SOCKS5 握手失败: {reply:?}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await;
    match ready {
        Ok(result) => result,
        Err(_) => Err(anyhow!("等待 SOCKS5 入站就绪超时")),
    }
}

/// 随包 geo 数据文件名：源（位于内核目录）→ 内核工作目录中的名字。
const GEO_ASSETS: [(&str, &str); 3] = [
    ("geoip.dat", "GeoIP.dat"),
    ("geosite.dat", "GeoSite.dat"),
    ("Country.mmdb", "Country.mmdb"),
];

/// 把内核目录里的 geo 数据复制到内核工作目录（mihomo 的 `-d`）。
///
/// mihomo 在 geodata-mode 下从工作目录读取 `GeoIP.dat` / `GeoSite.dat`；
/// 缺失时会联网下载，下载失败（离线、只读、被安全软件拦截）就直接 fatal 退出。
/// 返回本次实际复制的文件名；源不存在或目标已是最新时跳过。
fn sync_geo_assets(
    kernel_dir: &std::path::Path,
    config_dir: &std::path::Path,
) -> Result<Vec<String>> {
    std::fs::create_dir_all(config_dir)
        .with_context(|| format!("创建内核工作目录失败: {}", config_dir.display()))?;
    let mut copied = Vec::new();
    for (src_name, dst_name) in GEO_ASSETS {
        let src = kernel_dir.join(src_name);
        if !src.is_file() {
            continue;
        }
        let dst = config_dir.join(dst_name);
        // 大小相同即跳过（速度优先）：不比较 mtime，偶尔会多拷一次（无害）。
        let up_to_date = match (std::fs::metadata(&src), std::fs::metadata(&dst)) {
            (Ok(a), Ok(b)) => a.len() == b.len(),
            _ => false,
        };
        if up_to_date {
            continue;
        }
        std::fs::copy(&src, &dst)
            .with_context(|| format!("复制 {} 到 {}", src.display(), dst.display()))?;
        copied.push(dst_name.to_string());
    }
    Ok(copied)
}

/// 写入运行期明文配置：独占创建空文件、收紧 ACL，再写入内容。
///
/// `write_config` 与 `restore` 都必须走这里：回滚路径如果只 `fs::write`，
/// 停止阶段删掉的受保护文件会被重建成继承默认 ACL 的明文副本。
async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<()> {
    let path_buf = path.to_path_buf();
    let payload = bytes.to_vec();
    tokio::task::spawn_blocking(move || crate::file_acl::write_owner_only(&path_buf, &payload))
        .await
        .context("写入受保护配置任务失败")?
        .with_context(|| format!("写入受保护配置失败: {}", path.display()))?;
    Ok(())
}

/// 收紧内核配置文件权限：Windows 上写保护 DACL（当前用户 + SYSTEM + Administrators，
/// 剥离继承），Unix 上改为 `0600`。
///
/// 生产写入走 [`write_protected_config`] / [`crate::file_acl::write_owner_only`]，
/// 本函数留给单测覆盖「收紧后所有者仍可改写」。
#[cfg(test)]
fn tighten_config_acl(path: &std::path::Path) {
    if let Err(error) = crate::file_acl::restrict_to_owner(path) {
        tracing::warn!(
            target: "manager",
            "收紧配置文件 ACL 失败: {}: {error}",
            path.display()
        );
    }
}

/// 清理上次运行残留的内核配置（崩溃/强杀后下次启动兜底）。
///
/// 只删除本应用生成的 `<kernel>-current.json`：这些文件含节点密码/UUID/私钥明文。
/// 正常停止时由 `RunningKernel` 逐个删除；进程被强杀时 `running` 为空，
/// 只能按文件名扫描目录。其他文件（geo 数据、应用层写的脱敏运行时配置）不动。
pub(crate) fn cleanup_stale_configs(config_dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(config_dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with("-current.json") || !path.is_file() {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(target: "manager", "清理残留内核配置 {} 失败: {error}", path.display());
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::MIHOMO;
    use vane_config_ir::{ProtocolKind, ProxyNode};

    fn vless() -> ProxyNode {
        ProxyNode {
            name: "v".into(),
            protocol: ProtocolKind::Vless,
            server: "1.2.3.4".into(),
            port: 443,
            uuid: Some("u".into()),
            ..Default::default()
        }
    }

    fn ssr() -> ProxyNode {
        ProxyNode {
            name: "r".into(),
            protocol: ProtocolKind::ShadowsocksR,
            server: "1.2.3.4".into(),
            port: 443,
            ..Default::default()
        }
    }

    #[test]
    fn geo_assets_copied_to_kernel_work_dir() {
        let root = std::env::temp_dir().join("vane-geo-test");
        let _ = std::fs::remove_dir_all(&root);
        let kernel_dir = root.join("kernels");
        let config_dir = root.join("configs");
        std::fs::create_dir_all(&kernel_dir).unwrap();
        std::fs::write(kernel_dir.join("geoip.dat"), b"ip-data").unwrap();
        std::fs::write(kernel_dir.join("geosite.dat"), b"site-data").unwrap();

        let copied = super::sync_geo_assets(&kernel_dir, &config_dir).unwrap();
        assert!(copied.contains(&"GeoIP.dat".to_string()), "{copied:?}");
        assert!(config_dir.join("GeoIP.dat").is_file());
        assert!(config_dir.join("GeoSite.dat").is_file());

        // 第二次大小一致，不重复复制
        assert!(super::sync_geo_assets(&kernel_dir, &config_dir)
            .unwrap()
            .is_empty());

        // 源缺失时跳过，不报错也不创建目标
        std::fs::remove_file(kernel_dir.join("geoip.dat")).unwrap();
        std::fs::remove_file(config_dir.join("GeoIP.dat")).unwrap();
        assert!(super::sync_geo_assets(&kernel_dir, &config_dir)
            .unwrap()
            .is_empty());
        assert!(!config_dir.join("GeoIP.dat").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tighten_config_acl_keeps_owner_writable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mihomo-current.json");
        std::fs::write(&path, b"{\"password\":\"secret\"}").unwrap();
        super::tighten_config_acl(&path);
        std::fs::write(&path, b"{\"password\":\"rotated\"}").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"password\":\"rotated\"}"
        );
    }

    #[test]
    fn cleanup_stale_configs_only_removes_kernel_configs() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str| std::fs::write(dir.path().join(name), b"x").unwrap();
        write("mihomo-current.json");
        write("clash-current.json");
        write("runtime-config.yaml");
        write("geoip.dat");
        write("notes.json");

        assert_eq!(super::cleanup_stale_configs(dir.path()), 2);
        assert!(!dir.path().join("mihomo-current.json").exists());
        assert!(!dir.path().join("clash-current.json").exists());
        // 只处理本应用生成的内核配置，其他文件（含脱敏运行时配置）不动。
        assert!(dir.path().join("runtime-config.yaml").exists());
        assert!(dir.path().join("geoip.dat").exists());
        assert!(dir.path().join("notes.json").exists());

        // 目录不存在时不报错。
        assert_eq!(super::cleanup_stale_configs(&dir.path().join("missing")), 0);
    }

    #[test]
    fn capability_filter_matches_matrix() {
        // 与能力矩阵一致性冒烟（§4.2）
        assert!(MIHOMO.supports(ProtocolKind::Vless));
        assert!(MIHOMO.supports(ProtocolKind::ShadowsocksR));
        let _ = (vless(), ssr());
    }

    #[tokio::test]
    async fn start_requires_registered_kernel() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mgr = KernelManager::new(db, std::env::temp_dir().join("vane-mgr-test"), None);
        let err = mgr
            .start_nodes("mihomo", &[vless()], &PortPlan::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("未注册"));
    }

    struct RestoreHost {
        port: u16,
        started: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl crate::host::ProcessHost for RestoreHost {
        async fn start(&self, _bin: &Path, _args: &[String]) -> anyhow::Result<u32> {
            // restore() 会先探测入站端口空闲，因此 SOCKS 桩只能在宿主 start 之后再听。
            if !self.started.swap(true, std::sync::atomic::Ordering::SeqCst) {
                spawn_socks_stub(self.port).await;
            }
            Ok(std::process::id())
        }
        async fn stop(&self) {}
        async fn running(&self) -> bool {
            true
        }
    }

    async fn spawn_socks_stub(port: u16) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 3];
                    if stream.read_exact(&mut buf).await.is_ok() {
                        let _ = stream.write_all(&[5, 0]).await;
                    }
                });
            }
        });
    }

    /// 回滚会先 stop() 删掉旧文件再写回明文；写回后必须重新收紧 ACL。
    #[tokio::test]
    async fn restore_reapplies_config_acl() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("mihomo.exe");
        std::fs::write(&bin, b"stub").unwrap();
        let config_path = dir.path().join("mihomo-current.json");
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let db = Arc::new(Database::open_in_memory().unwrap());
        let host = Arc::new(RestoreHost {
            port,
            started: std::sync::atomic::AtomicBool::new(false),
        });
        let host_trait: Arc<dyn crate::host::ProcessHost> = host.clone();
        let mgr = KernelManager::new(db, dir.path().to_path_buf(), Some(host_trait.clone()));
        let snapshot = KernelSnapshot {
            kernel_id: "mihomo".into(),
            config_bytes: br#"{"password":"rollback-secret"}"#.to_vec(),
            config_path: config_path.clone(),
            bin_path: bin,
            args: Vec::new(),
            ports: PortPlan {
                mixed_in_port: port,
                ..PortPlan::default()
            },
            host: Some(host_trait),
        };

        mgr.restore(snapshot).await.expect("回滚应成功写回配置");
        assert_eq!(
            std::fs::read(&config_path).unwrap(),
            br#"{"password":"rollback-secret"}"#
        );
        crate::file_acl::assert_restricted(&config_path);
        mgr.stop().await;
        assert!(!config_path.exists(), "停止后应删除回滚写回的明文配置");
    }

    struct FailHost;

    #[async_trait::async_trait]
    impl crate::host::ProcessHost for FailHost {
        async fn start(&self, _bin: &Path, _args: &[String]) -> anyhow::Result<u32> {
            Err(anyhow::anyhow!("fixture host start failure"))
        }
        async fn stop(&self) {}
        async fn running(&self) -> bool {
            false
        }
    }

    fn restore_fixture(
        dir: &tempfile::TempDir,
        host: Arc<dyn crate::host::ProcessHost>,
        port: u16,
    ) -> (KernelManager, KernelSnapshot, PathBuf) {
        let bin = dir.path().join("mihomo.exe");
        std::fs::write(&bin, b"stub").unwrap();
        let config_path = dir.path().join("mihomo-current.json");
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mgr = KernelManager::new(db, dir.path().to_path_buf(), Some(host.clone()));
        let snapshot = KernelSnapshot {
            kernel_id: "mihomo".into(),
            config_bytes: br#"{"password":"rollback-secret"}"#.to_vec(),
            config_path: config_path.clone(),
            bin_path: bin,
            args: Vec::new(),
            ports: PortPlan {
                mixed_in_port: port,
                ..PortPlan::default()
            },
            host: Some(host),
        };
        (mgr, snapshot, config_path)
    }

    /// 恢复失败必须清掉刚写回的明文配置，且不得把失败实例登记进 running。
    #[tokio::test]
    async fn restore_failure_cleans_config_and_leaves_kernel_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let host: Arc<dyn crate::host::ProcessHost> = Arc::new(FailHost);
        let (mgr, snapshot, config_path) = restore_fixture(&dir, host, port);

        let error = tokio::time::timeout(std::time::Duration::from_secs(5), mgr.restore(snapshot))
            .await
            .expect("restore failure path must not deadlock")
            .unwrap_err();
        assert!(
            error.to_string().contains("快照恢复失败")
                || error.to_string().contains("fixture host start failure"),
            "{error:#}"
        );
        assert!(!config_path.exists(), "恢复失败后不得留下明文内核配置");
        assert!(mgr.status().await.is_empty(), "恢复失败后不得留下运行实例");
        tokio::time::timeout(std::time::Duration::from_secs(5), mgr.stop())
            .await
            .expect("stop after failed restore must not deadlock");
    }

    /// snapshot 与 stop 并发时不得互相卡住；结束后配置与运行表都回到停止态。
    #[tokio::test]
    async fn concurrent_snapshot_and_stop_do_not_deadlock() {
        let dir = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let host = Arc::new(RestoreHost {
            port,
            started: std::sync::atomic::AtomicBool::new(false),
        });
        let host_trait: Arc<dyn crate::host::ProcessHost> = host.clone();
        let (mgr, snapshot, config_path) = restore_fixture(&dir, host_trait, port);
        mgr.restore(snapshot).await.expect("先恢复出运行实例");
        let mgr = Arc::new(mgr);

        let snapshot_task = {
            let mgr = mgr.clone();
            tokio::spawn(async move { mgr.snapshot("mihomo").await })
        };
        let stop_task = {
            let mgr = mgr.clone();
            tokio::spawn(async move { mgr.stop().await })
        };
        let joined = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let snapshot = snapshot_task.await.expect("snapshot task");
            stop_task.await.expect("stop task");
            snapshot
        })
        .await
        .expect("concurrent snapshot/stop must not deadlock");
        match joined {
            Ok(Some(_)) | Ok(None) => {}
            Err(error) => {
                // 停止可能抢先删掉配置，快照读失败是允许的；死锁才失败。
                let message = error.to_string();
                assert!(
                    message.contains("回滚配置失败") || message.contains("No such file"),
                    "{error:#}"
                );
            }
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), mgr.stop())
            .await
            .expect("final stop must not deadlock");
        assert!(mgr.status().await.is_empty());
        assert!(!config_path.exists(), "并发停止后应删除内核配置");
    }
}

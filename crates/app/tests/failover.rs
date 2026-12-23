//! Failover 换线的锁纪律与状态机测试。
//!
//! 只镜像真实逻辑（`service/failover.rs`、`selection.rs`、`service/enhance.rs`），
//! 其余依赖（state / connections / proxy / prefs / rules / sysproxy）用可编程 fake：
//! 被测对象是换线编排本身——锁的持有范围、会话代次校验、计划提交——而不是
//! 控制器 HTTP 客户端（后者由 tests/connections.rs 覆盖）。
//!
//! 重点回归（批2 重构）：换线的探测/热加载阶段**不得持有 `lifecycle`**，
//! 否则自动换线会拖住用户的连接/断开十几秒。
//!
//! 控制器脚本放在进程级 static 里（fake 函数签名固定、无法带状态参数）；
//! 各测试用 `SERIAL` 全局锁串行运行，避免并发测试互踩脚本。

#[allow(dead_code)]
#[path = "../src/service/enhance.rs"]
mod enhance;
#[allow(dead_code)]
#[path = "../src/service/failover.rs"]
mod failover;
#[allow(dead_code)]
#[path = "../src/node_health.rs"]
mod node_health;
#[allow(dead_code)]
#[path = "../src/probe_gate.rs"]
mod probe_gate;
#[allow(dead_code)]
#[path = "../src/selection.rs"]
mod selection;
#[allow(dead_code)]
#[path = "../src/switch.rs"]
mod switch;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use vane_config_ir::{CustomRule, ProtocolKind, ProxyNode, RoutingMode};
use vane_core_manager::KernelDriver;
use vane_storage::nodes::NodeRepository;
use vane_storage::subscriptions::SubscriptionRepository;
use vane_storage::{Database, MemorySecretBackend, SecretBackend};

// ─── fake：state ────────────────────────────────────────────────────────────

mod state {
    use super::*;

    #[derive(Clone, Debug, PartialEq)]
    pub struct ActivePlan {
        pub kernel_ids: Vec<String>,
        pub tun: bool,
        pub port: u16,
        pub api_port: u16,
        pub api_secret: String,
        pub routing_mode: RoutingMode,
        pub node_id: Option<i64>,
        pub node_name: Option<String>,
        pub subscription_id: Option<i64>,
        pub pool: Vec<PoolMember>,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub struct PoolMember {
        pub id: i64,
        pub fingerprint: String,
        pub name: String,
    }

    /// failover.rs 只需要 driver() 能给出真实内核驱动（generate_config 是纯 CPU）。
    #[derive(Default)]
    pub struct FakeKm;

    impl FakeKm {
        pub fn driver(&self, id: &str) -> anyhow::Result<Arc<dyn KernelDriver>> {
            vane_core_manager::kernel::default_drivers()
                .into_iter()
                .find(|d| d.id() == id)
                .ok_or_else(|| anyhow::anyhow!("未知内核: {id}"))
        }
    }

    pub struct AppState {
        pub active_plan: tokio::sync::Mutex<Option<ActivePlan>>,
        pub lifecycle: tokio::sync::Mutex<()>,
        pub failover_gate: tokio::sync::Mutex<()>,
        pub db: Arc<Database>,
        pub secrets: Arc<dyn SecretBackend>,
        pub km: FakeKm,
        pub proxy_state: crate::connections::ProxyStateCache,
        pub node_health: crate::node_health::NodeHealthRegistry,
        pub data_dir: PathBuf,
        /// 与真实 `AppState` 对齐：热加载成功后自增，换线提交前比对。
        pub config_epoch: std::sync::atomic::AtomicU64,
    }

    /// 测试环境里没有内核二进制；geo 探测走 `unwrap_or(true)` 兜底。
    pub fn locate_kernel(_kernel_id: &str) -> Option<PathBuf> {
        None
    }
}

// ─── fake：connections（可编程控制器） ──────────────────────────────────────

mod connections {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ProxyGroup {
        pub now: String,
        pub all: Vec<String>,
    }

    /// 换线假内核的运行状态缓存：只实现 failover.rs 用到的方法，签名与真实一致。
    #[derive(Clone, Default)]
    pub struct ProxyStateCache {
        inner: Arc<Mutex<CacheInner>>,
    }

    #[derive(Default)]
    struct CacheInner {
        active_node: Option<String>,
        switches: Vec<crate::switch::SwitchRecord>,
    }

    impl ProxyStateCache {
        pub fn record_switch(&self, event: crate::switch::SwitchEvent) {
            let mut inner = self.inner.lock().unwrap();
            let record = event.into_record(crate::switch::unix_now());
            inner.active_node = record.to.clone();
            inner.switches.push(record);
        }
        pub fn active_node(&self) -> Option<String> {
            self.inner.lock().unwrap().active_node.clone()
        }
        pub fn switch_reasons(&self) -> Vec<String> {
            self.inner
                .lock()
                .unwrap()
                .switches
                .iter()
                .map(|record| record.reason.clone())
                .collect()
        }
        pub fn switch_records(&self) -> Vec<crate::switch::SwitchRecord> {
            self.inner.lock().unwrap().switches.clone()
        }
    }

    // 进程级脚本（测试经 SERIAL 串行，静态可安全共享）。
    pub static NOW: Mutex<String> = Mutex::new(String::new());
    pub static GROUP_ALL: Mutex<Vec<String>> = Mutex::new(Vec::new());
    /// 节点名 → 允许探通的 URL（空 = 任何 URL 都通）。
    ///
    /// 候选探测对每个节点并发请求两个目标，任一成功即算活；这里按 URL 限定
    /// 是为了能构造「主目标被挡、备用目标可用」这种真实情况。
    pub static DELAYS: Mutex<Vec<(String, Vec<String>)>> = Mutex::new(Vec::new());
    pub static SWITCHES: Mutex<Vec<String>> = Mutex::new(Vec::new());
    pub static HOT_RELOADS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    // I/O 门：测试预先锁住 HOLD 即「armed」；被测代码到达 I/O 入口时先置 ENTERED
    // 再等锁——测试观察到 ENTERED 后即可断言此时 lifecycle 空闲，再解锁放行。
    // （tokio Mutex 不能用于 static 常量初始化，经 OnceLock 惰性安装。）
    pub static HOT_RELOAD_HOLD: std::sync::OnceLock<tokio::sync::Mutex<()>> =
        std::sync::OnceLock::new();
    pub static HOT_RELOAD_ENTERED: AtomicBool = AtomicBool::new(false);
    pub static DELAY_HOLD: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    pub static DELAY_ENTERED: AtomicBool = AtomicBool::new(false);

    pub fn hold_mutex(
        gate: &'static std::sync::OnceLock<tokio::sync::Mutex<()>>,
    ) -> &'static tokio::sync::Mutex<()> {
        gate.get_or_init(tokio::sync::Mutex::default)
    }

    pub async fn proxy_group(port: u16, secret: &str) -> Result<ProxyGroup, String> {
        let _ = (port, secret);
        Ok(ProxyGroup {
            now: NOW.lock().unwrap().clone(),
            all: GROUP_ALL.lock().unwrap().clone(),
        })
    }

    pub async fn proxy_now(port: u16, secret: &str) -> Result<String, String> {
        let _ = (port, secret);
        Ok(NOW.lock().unwrap().clone())
    }

    pub async fn switch_proxy_confirmed(name: &str, port: u16, secret: &str) -> Result<(), String> {
        let _ = (port, secret);
        SWITCHES.lock().unwrap().push(name.to_string());
        *NOW.lock().unwrap() = name.to_string();
        Ok(())
    }

    /// AI 组同步桩：failover 在目标非香港时调用；测试不关心 AI 组细节，直接成功。
    pub async fn switch_ai(name: &str, port: u16, secret: &str) -> Result<(), String> {
        let _ = (name, port, secret);
        Ok(())
    }

    pub async fn proxy_delay(
        name: &str,
        url: &str,
        timeout_ms: u32,
        port: u16,
        secret: &str,
    ) -> Result<u32, String> {
        let _ = (timeout_ms, port, secret);
        eprintln!("[fake] proxy_delay {name} enter ({url})");
        // 测试预锁 DELAY_HOLD 即「armed」：到达入口先置 ENTERED 再等放行；
        // 未武装时立即通过。同一节点可能并发两个目标，两个都会依次放行。
        let gate = hold_mutex(&DELAY_HOLD);
        if gate.try_lock().is_ok() {
            // 未武装：直接查脚本
        } else {
            DELAY_ENTERED.store(true, Ordering::SeqCst);
            let _guard = gate.lock().await;
        }
        let delays = DELAYS.lock().unwrap();
        let r = match delays.iter().find(|(n, _)| n == name) {
            Some((_, urls)) if urls.is_empty() || urls.iter().any(|u| u == url) => Ok(50),
            Some((_, _)) => Err(format!("node_unreachable: 探测失败（该目标）: {name}")),
            None => Err(format!("node_unreachable: 无脚本: {name}")),
        };
        eprintln!("[fake] proxy_delay {name} -> {r:?}");
        r
    }

    pub async fn hot_reload(payload: &str, port: u16, secret: &str) -> Result<(), String> {
        let _ = (port, secret);
        eprintln!("[fake] hot_reload enter (payload {} bytes)", payload.len());
        HOT_RELOADS.lock().unwrap().push(payload.to_string());
        let gate = hold_mutex(&HOT_RELOAD_HOLD);
        if gate.try_lock().is_ok() {
            // 未武装：直接通过
        } else {
            HOT_RELOAD_ENTERED.store(true, Ordering::SeqCst);
            let _guard = gate.lock().await;
        }
        eprintln!("[fake] hot_reload released");
        Ok(())
    }
}

// 便于测试操作的脚本入口（与 connections::statics 同一份数据）。
fn set_group(now: &str, all: &[&str]) {
    *connections::NOW.lock().unwrap() = now.to_string();
    *connections::GROUP_ALL.lock().unwrap() = all.iter().map(|s| s.to_string()).collect();
}

fn set_delays(alive: &[&str]) {
    // 未列出的名字一律探测失败；列出的两个目标都算通（除非用 set_delay_urls 限定）。
    *connections::DELAYS.lock().unwrap() = alive
        .iter()
        .map(|n| ((*n).to_string(), Vec::new()))
        .collect();
}

/// 只让指定节点在指定 URL 上探通：用于验证「主目标被挡、备用目标可用」。
fn set_delay_urls(name: &str, urls: &[&str]) {
    let mut delays = connections::DELAYS.lock().unwrap();
    let urls: Vec<String> = urls.iter().map(|u| (*u).to_string()).collect();
    match delays.iter_mut().find(|(n, _)| n == name) {
        Some((_, slot)) => *slot = urls,
        None => delays.push((name.to_string(), urls)),
    }
}

fn switches() -> Vec<String> {
    connections::SWITCHES.lock().unwrap().clone()
}

fn hot_reloads() -> Vec<String> {
    connections::HOT_RELOADS.lock().unwrap().clone()
}

fn reset_script(now: &str, group_all: &[&str], alive: &[&str]) {
    // 探测门是进程级共享的（750ms 缓存）：每个用例换脚本时必须清掉，
    // 否则上一个用例的结果会漏进下一个。
    failover::invalidate_probes();
    set_group(now, group_all);
    set_delays(alive);
    connections::SWITCHES.lock().unwrap().clear();
    connections::HOT_RELOADS.lock().unwrap().clear();
    connections::HOT_RELOAD_ENTERED.store(false, Ordering::SeqCst);
    connections::DELAY_ENTERED.store(false, Ordering::SeqCst);
}

async fn wait_flag(flag: &AtomicBool) {
    // 上限 10s：被测代码提前失败（例如选池为空）时 ENTERED 永远不会置位，
    // 让测试带着清晰断言失败，而不是无限等待。
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !flag.load(Ordering::SeqCst) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "等待被测代码到达 I/O 门超时——它可能提前返回了错误"
        );
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
}

// ─── fake：service 层的其余依赖 ─────────────────────────────────────────────

mod proxy {
    use super::state::AppState;
    pub(crate) async fn current_doh(_state: &AppState) -> vane_config_ir::mihomo::DohNameservers {
        Default::default()
    }
}

mod prefs {
    use super::Database;
    pub(crate) fn strict_route_enabled(_db: &Database) -> bool {
        false
    }
}

mod rules {
    use super::{CustomRule, Database};
    pub(crate) fn load_custom_rules(_db: &Database) -> Vec<CustomRule> {
        Vec::new()
    }
}

mod sysproxy {
    pub(crate) const BYPASS: &str = "localhost;127.*;<local>";
}

// ─── 测试环境 ───────────────────────────────────────────────────────────────

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Env {
    state: Arc<state::AppState>,
    db_path: PathBuf,
    /// 节点名 → (id, fingerprint)，按 seed 顺序 A B C D E。
    nodes: Vec<(String, i64, String)>,
}

/// 建库并 seed 一个订阅 + `count` 个节点（名称 节点A…，server 各异，SS 协议）。
fn setup(count: usize) -> Env {
    // 用 Cargo 的集成测试临时目录（target/tmp），不用全局 %TEMP%：
    // 构建产物可能带 Low Mandatory Level 标签（见 README「普通权限启动修复」），
    // 低完整性进程写用户 %TEMP% 会「拒绝访问」，而 target/ 与测试 exe 同级可写。
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "vane-failover-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("configs")).unwrap();
    let db_path = dir.join("test.db");
    let db = Arc::new(Database::open(&db_path.to_string_lossy()).unwrap());
    let secrets: Arc<dyn SecretBackend> = Arc::new(MemorySecretBackend::default());

    let sub_id = SubscriptionRepository::new(&db)
        .insert("测试订阅", "https://sub.example.com/api", None, 0, false)
        .unwrap();
    let nodes: Vec<ProxyNode> = ('A'..='Z')
        .take(count)
        .enumerate()
        .map(|(i, letter)| ProxyNode {
            name: format!("节点{letter}"),
            protocol: ProtocolKind::Shadowsocks,
            server: format!("{}.test", letter.to_ascii_lowercase()),
            port: 10_000 + i as u16,
            password: Some("pw".into()),
            method: Some("aes-256-gcm".into()),
            ..ProxyNode::default()
        })
        .collect();
    NodeRepository::new(&db, &*secrets)
        .replace_subscription_nodes(sub_id, &nodes)
        .unwrap();
    // 自动模式选路只考虑「已测得延迟」的节点（UDP 协议除外，见 selection::choose）：
    // seed 时给每个节点落一个延迟值，按序号递增保证 rank 确定性。
    for (i, node) in nodes.iter().enumerate() {
        NodeRepository::new(&db, &*secrets)
            .set_latency(&node.fingerprint(), Some(100 + i as u32))
            .unwrap();
    }

    // 成员身份以 DB 里的真实指纹为准（选路按 fingerprint 匹配候选）。
    let repo = NodeRepository::new(&db, &*secrets);
    let summaries = repo.list_node_summaries(None, true).unwrap();
    let nodes: Vec<(String, i64, String)> = summaries
        .iter()
        .map(|s| (s.name.clone(), s.id, s.fingerprint.clone()))
        .collect();

    let names: Vec<&str> = summaries.iter().map(|s| s.name.as_str()).collect();
    // 默认脚本：出口=A，组成员=全部节点，所有探测失败（按需覆盖）。
    reset_script(names[0], &names, &[]);

    // 运行计划：池=全部节点，当前=A。
    let plan = state::ActivePlan {
        kernel_ids: vec!["mihomo".into()],
        tun: false,
        port: 7890,
        api_port: 9090,
        api_secret: "s1".into(),
        routing_mode: RoutingMode::Smart,
        node_id: Some(nodes[0].1),
        node_name: Some(nodes[0].0.clone()),
        subscription_id: Some(sub_id),
        pool: nodes
            .iter()
            .map(|(name, id, fp)| state::PoolMember {
                id: *id,
                fingerprint: fp.clone(),
                name: name.clone(),
            })
            .collect(),
    };
    selection::save(
        &db,
        &selection::Selection {
            mode: "auto".into(),
            node_id: None,
        },
    )
    .unwrap();

    let state = Arc::new(state::AppState {
        active_plan: tokio::sync::Mutex::new(Some(plan)),
        lifecycle: tokio::sync::Mutex::new(()),
        failover_gate: tokio::sync::Mutex::new(()),
        db,
        secrets,
        km: state::FakeKm,
        proxy_state: connections::ProxyStateCache::default(),
        node_health: crate::node_health::NodeHealthRegistry::default(),
        data_dir: dir.clone(),
        config_epoch: std::sync::atomic::AtomicU64::new(0),
    });
    Env {
        state,
        db_path,
        nodes,
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.db_path);
        let _ = std::fs::remove_file(self.db_path.with_extension("db-wal"));
        let _ = std::fs::remove_file(self.db_path.with_extension("db-shm"));
    }
}

// ─── 测试 ───────────────────────────────────────────────────────────────────

/// 锁纪律核心断言：热加载与逐候选探测期间，`lifecycle` 必须是空闲的。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_pool_does_not_hold_lifecycle_during_io() {
    let _serial = SERIAL.lock().await;
    let env = setup(4);
    reset_script("节点A", &["节点A", "节点B", "节点C", "节点D"], &["节点C"]);

    // 预锁两道门：热加载与探测都会停在里面，等待测试放行。
    let hr_guard = connections::hold_mutex(&connections::HOT_RELOAD_HOLD)
        .lock()
        .await;
    let delay_guard = connections::hold_mutex(&connections::DELAY_HOLD)
        .lock()
        .await;

    let st = Arc::clone(&env.state);
    let task = tokio::spawn(async move {
        failover::refresh_pool_for_failover(&st, &[], &failover::FailoverTrigger::default()).await
    });

    // 热加载入口：此时 lifecycle 必须空闲（旧实现整个函数持锁，这里会失败）。
    wait_flag(&connections::HOT_RELOAD_ENTERED).await;
    assert!(
        env.state.lifecycle.try_lock().is_ok(),
        "热加载阶段不得持有 lifecycle"
    );
    drop(hr_guard); // 放行热加载

    // 探测入口：同样必须空闲。
    wait_flag(&connections::DELAY_ENTERED).await;
    assert!(
        env.state.lifecycle.try_lock().is_ok(),
        "候选探测阶段不得持有 lifecycle"
    );
    drop(delay_guard); // 放行探测

    let result = task.await.unwrap();
    assert_eq!(
        result.as_deref().ok(),
        Some("节点C"),
        "应换到唯一探测成功的候选: {result:?}"
    );
    assert_eq!(switches(), vec!["节点C".to_string()]);
    assert_eq!(hot_reloads().len(), 1);

    let plan = env.state.active_plan.lock().await.clone().unwrap();
    assert_eq!(plan.node_name.as_deref(), Some("节点C"));
    assert_eq!(plan.pool.len(), 3, "池应同步成内核刚加载的新池");
    assert_eq!(
        plan.pool
            .iter()
            .map(|m| m.name.as_str())
            .collect::<Vec<_>>(),
        vec!["节点B", "节点C", "节点D"]
    );
    assert_eq!(
        env.state.proxy_state.active_node().as_deref(),
        Some("节点C")
    );
    let record = env.state.proxy_state.switch_records().pop().unwrap();
    assert_eq!(record.reason, "pool-exhausted");
    assert_eq!(record.from.as_deref(), Some("节点A"));
    assert_eq!(record.to.as_deref(), Some("节点C"));
    assert_eq!(
        record.candidates.len(),
        2,
        "只记录实际尝试过的候选（探测到 C 成功后不再试 D）"
    );
    assert!(
        record
            .candidates
            .iter()
            .any(|probe| probe.latency_ms == Some(50)),
        "探测成功的候选要带延迟: {:?}",
        record.candidates
    );
}

/// 重连竞态：热加载期间运行实例被替换（api_secret 变化），提交必须放弃，
/// 且不得覆盖新会话的运行计划。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_pool_aborts_when_session_replaced() {
    let _serial = SERIAL.lock().await;
    let env = setup(4);
    reset_script("节点A", &["节点A", "节点B", "节点C", "节点D"], &["节点C"]);

    let hr_guard = connections::hold_mutex(&connections::HOT_RELOAD_HOLD)
        .lock()
        .await;
    let st = Arc::clone(&env.state);
    let task = tokio::spawn(async move {
        failover::refresh_pool_for_failover(&st, &[], &failover::FailoverTrigger::default()).await
    });

    wait_flag(&connections::HOT_RELOAD_ENTERED).await;
    // 模拟用户重连：同端口、新会话密钥。
    let replaced = {
        let mut guard = env.state.active_plan.lock().await;
        let mut next = guard.clone().unwrap();
        next.api_secret = "s2".into();
        *guard = Some(next.clone());
        next
    };
    drop(hr_guard);

    let result = task.await.unwrap();
    assert!(
        matches!(&result, Err(failover::PoolRefreshError::Aborted(msg)) if msg.contains("重连")),
        "会话被替换后换线必须作废，实际: {result:?}"
    );
    assert!(
        switches().contains(&"节点C".to_string()),
        "内核侧切换已发生（无法撤回），但状态不得提交"
    );
    let plan = env.state.active_plan.lock().await.clone().unwrap();
    assert_eq!(plan, replaced, "新会话的运行计划不得被旧换线覆盖");
}

/// 所有候选都在 30 分钟熔断窗口内：不再热加载一份同样坏的池，直接等半开。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_pool_refuses_when_all_candidates_are_open() {
    let _serial = SERIAL.lock().await;
    let env = setup(4);
    reset_script("节点A", &["节点A", "节点B", "节点C", "节点D"], &[]);
    for (_, _, fingerprint) in env.nodes.iter().skip(1) {
        for _ in 0..crate::node_health::FAILURE_THRESHOLD {
            env.state.node_health.record_failure(fingerprint);
        }
    }

    let result =
        failover::refresh_pool_for_failover(&env.state, &[], &failover::FailoverTrigger::default())
            .await;
    assert!(
        matches!(result, Err(failover::PoolRefreshError::Exhausted(_))),
        "全在熔断窗口内应返回 Exhausted，实际: {result:?}"
    );
    assert_eq!(hot_reloads().len(), 0, "不得热加载同样坏的池");
}

/// 全部候选探测失败：出口停留在组内第一个成员，但新池必须同步进计划，
/// 避免「旧池 + 新配置」组合反复触发热加载。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_pool_all_candidates_dead_still_syncs_pool() {
    let _serial = SERIAL.lock().await;
    let env = setup(4);
    reset_script("节点A", &["节点A", "节点B", "节点C", "节点D"], &[]);

    let result =
        failover::refresh_pool_for_failover(&env.state, &[], &failover::FailoverTrigger::default())
            .await;
    assert!(
        matches!(result, Err(failover::PoolRefreshError::Exhausted(_))),
        "新池全死应归为「节点侧不可用」而不是技术性失败，实际: {result:?}"
    );

    let plan = env.state.active_plan.lock().await.clone().unwrap();
    assert_eq!(
        plan.node_name.as_deref(),
        Some("节点B"),
        "出口回退到组内第一个成员"
    );
    assert_eq!(plan.pool.len(), 3, "新池必须同步进计划");
    assert_eq!(switches(), Vec::<String>::new(), "没有候选可用时不得写出口");
    let record = env.state.proxy_state.switch_records().pop().unwrap();
    assert_eq!(record.reason, "pool-exhausted");
    assert_eq!(record.to.as_deref(), Some("节点B"), "记录实际停留的成员");
    assert_eq!(record.candidates.len(), 3);
    assert!(
        record.candidates.iter().all(|probe| probe.error.is_some()),
        "全失败时每个候选都要有失败分类: {:?}",
        record.candidates
    );
}

/// 池内候选全死时必须升级：换一份新池并排除刚失败的节点。
///
/// 这是用户看到的「所有有效候选延迟探测均失败，未切换」的直接原因：
/// 旧实现只把「候选结构上为空」当成要扩池，「探测全失败」只是稍后重试，
/// 于是每 30 秒重试同样那 3 个死节点，永远碰不到订阅里其余健康节点。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dead_candidates_escalate_and_exclude_them() {
    let _serial = SERIAL.lock().await;
    let env = setup(6);
    // 出口=A；池只保留 A B C D；只有池外的 E 是活的。
    reset_script(
        "节点A",
        &["节点A", "节点B", "节点C", "节点D", "节点E", "节点F"],
        &["节点E"],
    );
    {
        let mut plan = env.state.active_plan.lock().await.clone().unwrap();
        plan.pool.truncate(4);
        *env.state.active_plan.lock().await = Some(plan);
    }

    let outcome = failover::failover_once(&env.state, &failover::FailoverTrigger::default()).await;
    assert!(
        matches!(outcome, Ok(failover::FailoverOutcome::Switched)),
        "池内全死时应扩展候选池并换到池外节点，实际: {outcome:?}"
    );
    assert_eq!(hot_reloads().len(), 1, "应热加载一份新池");
    assert_eq!(switches(), vec!["节点E".to_string()]);

    let plan = env.state.active_plan.lock().await.clone().unwrap();
    assert_eq!(plan.node_name.as_deref(), Some("节点E"));
    let names: Vec<&str> = plan.pool.iter().map(|m| m.name.as_str()).collect();
    assert!(
        !names.contains(&"节点C") && !names.contains(&"节点D"),
        "刚探测失败的候选必须从新池里排除: {names:?}"
    );
}

/// 主目标被挡（403/被防火墙拦）但备用目标可用：节点必须判为活。
///
/// 单一探测目标时，这种情况会被误判成「节点全挂」，用户看到的就是
/// 「所有有效候选延迟探测均失败」。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fallback_probe_target_keeps_candidate_usable() {
    let _serial = SERIAL.lock().await;
    let env = setup(3);
    reset_script("节点A", &["节点A", "节点B", "节点C"], &[]);
    set_delay_urls("节点B", &[failover::CANDIDATE_PROBE_FALLBACK_URL]);

    let result =
        failover::failover_to_candidate(&env.state, &failover::FailoverTrigger::default()).await;
    assert_eq!(
        result,
        Ok(Some("节点B".to_string())),
        "主目标不通、备用目标通时仍应换过去"
    );
    assert_eq!(switches(), vec!["节点B".to_string()]);
}

/// failover_to_candidate：换到第一个探测成功的候选，PID 不变。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failover_to_candidate_switches_to_first_alive() {
    let _serial = SERIAL.lock().await;
    let env = setup(3);
    reset_script("节点A", &["节点A", "节点B", "节点C"], &["节点C"]);

    let trigger = failover::FailoverTrigger::current_failed(Some(1_700_000_000), 3);
    let result = failover::failover_to_candidate(&env.state, &trigger).await;
    assert_eq!(result, Ok(Some("节点C".to_string())));
    assert_eq!(switches(), vec!["节点C".to_string()]);

    let plan = env.state.active_plan.lock().await.clone().unwrap();
    assert_eq!(plan.node_name.as_deref(), Some("节点C"));
    assert_eq!(
        env.state.proxy_state.active_node().as_deref(),
        Some("节点C")
    );
    assert_eq!(
        env.state.proxy_state.switch_reasons(),
        vec!["failover".to_string()]
    );
    let record = env.state.proxy_state.switch_records().pop().unwrap();
    assert_eq!(record.reason, "failover");
    assert_eq!(record.from.as_deref(), Some("节点A"));
    assert_eq!(record.to.as_deref(), Some("节点C"));
    assert_eq!(record.failure_started_at, Some(1_700_000_000));
    assert_eq!(record.failures, 3);
    assert!(
        record
            .candidates
            .iter()
            .any(|probe| probe.name == "节点C" && probe.latency_ms == Some(50)),
        "候选结果里要有最终选中的节点: {:?}",
        record.candidates
    );
}

/// 出口已被别人改过（手动切换/订阅刷新）：不得覆盖，也不得写出口。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failover_to_candidate_does_not_stomp_changed_exit() {
    let _serial = SERIAL.lock().await;
    let env = setup(3);
    reset_script("节点A", &["节点A", "节点B", "节点C"], &["节点B"]);

    // 探测期间有人改了出口。
    let hold = connections::hold_mutex(&connections::DELAY_HOLD)
        .lock()
        .await;
    let st = Arc::clone(&env.state);
    let task = tokio::spawn(async move {
        failover::failover_to_candidate(&st, &failover::FailoverTrigger::default()).await
    });
    wait_flag(&connections::DELAY_ENTERED).await;
    set_group("别的出口", &["节点A", "节点B", "节点C"]);
    drop(hold);

    let result = task.await.unwrap();
    assert_eq!(result, Ok(None), "出口已变化时本次不写");
    assert!(switches().is_empty(), "不得覆盖别人的切换");
    let plan = env.state.active_plan.lock().await.clone().unwrap();
    assert_eq!(plan.node_name.as_deref(), Some("节点A"), "计划保持原样");
}

/// 有连接/断开正在进行（lifecycle 被占）：换线让路，本轮放弃、绝不排队。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failover_to_candidate_yields_when_lifecycle_busy() {
    let _serial = SERIAL.lock().await;
    let env = setup(3);
    reset_script("节点A", &["节点A", "节点B", "节点C"], &["节点B"]);

    let _busy = env.state.lifecycle.lock().await;
    let result =
        failover::failover_to_candidate(&env.state, &failover::FailoverTrigger::default()).await;
    drop(_busy);
    assert_eq!(result, Ok(None), "lifecycle 被占时让路");
    assert!(switches().is_empty());
}

/// 节点级熔断：窗口内的候选不应被选中，换线直接落到下一个可用节点。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failover_skips_circuit_open_candidate() {
    let _serial = SERIAL.lock().await;
    let env = setup(3);
    // 两个候选都探通；B 的延迟更低，正常情况下会先选 B。
    reset_script("节点A", &["节点A", "节点B", "节点C"], &["节点B", "节点C"]);
    let fingerprint_b = env.nodes[1].2.clone();
    for _ in 0..crate::node_health::FAILURE_THRESHOLD {
        env.state.node_health.record_failure(&fingerprint_b);
    }
    assert!(env.state.node_health.is_open(&fingerprint_b));

    let result =
        failover::failover_to_candidate(&env.state, &failover::FailoverTrigger::default()).await;
    assert_eq!(result, Ok(Some("节点C".into())), "应跳过熔断中的节点B");
    assert_eq!(switches(), vec!["节点C".to_string()]);
    let plan = env.state.active_plan.lock().await.clone().unwrap();
    assert_eq!(plan.node_name.as_deref(), Some("节点C"));
}

/// 手动模式零动作（连探测都不做）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failover_once_noop_in_manual_mode() {
    let _serial = SERIAL.lock().await;
    let env = setup(3);
    reset_script("节点A", &["节点A", "节点B", "节点C"], &["节点B"]);
    selection::save(
        &env.state.db,
        &selection::Selection {
            mode: "manual".into(),
            node_id: Some(env.nodes[0].1),
        },
    )
    .unwrap();

    let outcome = failover::failover_once(&env.state, &failover::FailoverTrigger::default()).await;
    assert!(matches!(outcome, Ok(failover::FailoverOutcome::Unchanged)));
    assert!(switches().is_empty());
    assert_eq!(hot_reloads().len(), 0);
}

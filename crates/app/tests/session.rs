//! Session orchestration tests, not real-kernel restore tests (those live in core-manager).
//! Only session and the controller HTTP client are real: no Tauri, system proxy, or keyring.

#[allow(dead_code)]
#[path = "../src/connections.rs"]
mod real_connections;
#[allow(dead_code)]
#[path = "../src/service/session.rs"]
mod session;
#[allow(dead_code)]
#[path = "../src/startup_cleanup.rs"]
mod startup_cleanup;
#[allow(dead_code)]
#[path = "../src/switch.rs"]
mod switch;

use std::collections::VecDeque;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use vane_config_ir::{CustomRule, ProxyNode, RoutingMode};
use vane_core_manager::{PortPlan, StartPhaseTiming, StartReport};

const OLD_NAME: &str = "旧节点 #2";
const NEW_NAME: &str = "新节点 \"东京\"";
const OLD_BYTES: &[u8] =
    b"# original bytes, not regenerated\r\nproxies: [old, pool-only]\r\n# preserve spaces   \r\n";
const NEW_BYTES: &[u8] = b"# replacement overwrote the original configuration\n";
const SECRET: &str = "session-test-controller-secret";

// Port discovery and random secrets are outside this test's scope. Each plan uses its own
// OS-assigned loopback port as the controller address; no fixed port or global env mutation.
mod connections {
    pub use crate::real_connections::{proxy_now, switch_proxy_confirmed};

    pub fn controller_port(mixed: u16) -> u16 {
        mixed
    }

    #[allow(dead_code)]
    pub fn controller_secret() -> String {
        crate::SECRET.into()
    }
}

mod error {
    pub type CommandResult<T> = Result<T, CommandError>;

    #[derive(Debug)]
    pub struct CommandError {
        pub code: &'static str,
        pub message: String,
        pub retryable: bool,
    }

    impl CommandError {
        pub fn new(code: &'static str, message: impl Into<String>) -> Self {
            Self {
                code,
                message: message.into(),
                retryable: false,
            }
        }

        pub fn with_retryable(mut self, retryable: bool) -> Self {
            self.retryable = retryable;
            self
        }
    }

    pub fn classify_start(message: String) -> CommandError {
        CommandError::new("PROXY_START_FAILED", message)
    }
}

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
        pub pool: Vec<PoolMember>,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub struct PoolMember {
        pub id: i64,
        pub fingerprint: String,
        pub name: String,
    }

    pub struct AppState {
        pub lifecycle: tokio::sync::Mutex<()>,
        pub active_plan: tokio::sync::Mutex<Option<ActivePlan>>,
        pub km: FakeKernelManager,
        pub health: Health,
        pub sites: Sites,
        pub proxy_state: Cache,
        pub local_proxy_port: AtomicU16,
        pub system_proxy: Mutex<SystemProxy>,
        pub proposals: Mutex<VecDeque<Proposal>>,
        pub apply_calls: Mutex<Vec<ApplyCall>>,
        pub events: Events,
        pub startup_cleanup: crate::startup_cleanup::StartupCleanupGate,
    }
}

mod service {
    use super::*;

    /// 会话镜像只调用启停事务；探测协调器在真实 service 里是空实现依赖。
    pub mod failover {
        pub fn invalidate_probes() {}
    }

    #[derive(Clone, Debug, PartialEq)]
    pub struct NodePick {
        pub probe: bool,
        pub preferred: Option<i64>,
        pub exclude: Vec<i64>,
    }

    impl Default for NodePick {
        fn default() -> Self {
            Self {
                probe: true,
                preferred: None,
                exclude: Vec::new(),
            }
        }
    }

    pub async fn start_single_locked(
        state: &state::AppState,
        kernel_id: &str,
        tun: bool,
        routing: RoutingMode,
        pick: NodePick,
    ) -> Result<String, String> {
        assert!(
            state.lifecycle.try_lock().is_err(),
            "apply must hold lifecycle"
        );
        state.events.push("command.start");
        state.apply_calls.lock().unwrap().push(ApplyCall {
            kernel_id: kernel_id.into(),
            tun,
            routing,
            pick,
        });
        // Substitute only selection/config preparation; execute the real transaction.
        let proposal = state
            .proposals
            .lock()
            .unwrap()
            .pop_front()
            .expect("prepared proposal");
        assert_eq!(tun, proposal.plan.tun);
        assert_eq!(routing, proposal.plan.routing_mode);
        let result =
            crate::session::replace_locked(state, &proposal.nodes, &proposal.ports, proposal.plan)
                .await;
        state.events.push("command.done");
        result.map(|_| "started".into())
    }

    pub fn clear_owned_system_proxy(state: &state::AppState) -> Result<(), String> {
        state.events.push("sysproxy.clear_owned");
        let mut proxy = state.system_proxy.lock().unwrap();
        proxy.clear_calls += 1;
        if proxy.owned {
            if proxy.fail {
                return Err("fixture system proxy cleanup failure".into());
            }
            proxy.enabled = false;
            proxy.owned = false;
        }
        Ok(())
    }

    /// 运行时文件清理不属于本事务的语义（由 `runtime_files` 单测覆盖），
    /// 这里只满足调用面，不写入事件序列，避免把文件清理耦合进编排顺序断言。
    pub fn cleanup_runtime_artifacts(_state: &state::AppState) {}
}

use state::{ActivePlan, AppState, PoolMember};

#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<String>>>);

impl Events {
    fn push(&self, event: impl Into<String>) {
        self.0.lock().unwrap().push(event.into());
    }

    fn get(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    fn assert(&self, expected: &[&str]) {
        assert_eq!(self.get(), expected);
    }
}

struct Health {
    address: Mutex<Option<SocketAddr>>,
    events: Events,
}

impl Health {
    fn stop(&self) {
        self.events.push("health.stop");
        *self.address.lock().unwrap() = None;
    }

    fn start(&self, address: SocketAddr) {
        self.events.push("health.start");
        *self.address.lock().unwrap() = Some(address);
    }
}

struct Sites {
    watching: Mutex<Option<(u16, String)>>,
    events: Events,
}

impl Sites {
    fn pause(&self) {
        self.events.push("sites.pause");
        *self.watching.lock().unwrap() = None;
    }

    fn watch(&self, port: u16, secret: String) {
        self.events.push("sites.watch");
        *self.watching.lock().unwrap() = Some((port, secret));
    }
}

struct Cache {
    inner: real_connections::ProxyStateCache,
    events: Events,
}

impl Cache {
    fn set_active_node(&self, name: Option<String>) {
        self.events.push("cache.active");
        self.inner.set_active_node(name);
    }

    fn set_desired_node(&self, name: Option<String>) {
        self.events.push("cache.desired");
        self.inner.set_desired_node(name);
    }
}

struct SystemProxy {
    owned: bool,
    enabled: bool,
    fail: bool,
    clear_calls: usize,
}

#[derive(Clone)]
struct Proposal {
    nodes: Vec<ProxyNode>,
    ports: PortPlan,
    plan: ActivePlan,
}

#[derive(Debug, PartialEq)]
struct ApplyCall {
    kernel_id: String,
    tun: bool,
    routing: RoutingMode,
    pick: service::NodePick,
}

#[derive(Clone, Debug)]
struct Snapshot {
    kernel_id: String,
    config_bytes: Vec<u8>,
    config_path: PathBuf,
    bin_path: PathBuf,
    args: Vec<String>,
    ports: PortPlan,
}

struct StartCall {
    kernel_id: String,
    nodes: Vec<ProxyNode>,
    ports: PortPlan,
}

#[derive(Default)]
struct KernelState {
    runtime: Option<Snapshot>,
    snapshots: Vec<Option<Snapshot>>,
    starts: Vec<StartCall>,
    restores: Vec<Snapshot>,
    snapshot_error: bool,
    start_error: bool,
    restore_error: bool,
    gave_up: bool,
    snapshot_gate: Option<Arc<Notify>>,
    start_gate: Option<Arc<Notify>>,
    stop_gate: Option<Arc<Notify>>,
    restore_gate: Option<Arc<Notify>>,
}

#[derive(Clone, Copy, Debug, Default)]
struct CrashReport {
    gave_up: bool,
}

struct FakeKernelManager {
    inner: Mutex<KernelState>,
    events: Events,
}

impl FakeKernelManager {
    async fn snapshot(&self, kernel_id: &str) -> anyhow::Result<Option<Snapshot>> {
        self.events.push(format!("snapshot:{kernel_id}"));
        let (snapshot, fail, gate) = {
            let mut inner = self.inner.lock().unwrap();
            let snapshot = inner.runtime.clone();
            inner.snapshots.push(snapshot.clone());
            (snapshot, inner.snapshot_error, inner.snapshot_gate.take())
        };
        wait_gate(gate).await;
        anyhow::ensure!(!fail, "fixture snapshot read failure");
        Ok(snapshot)
    }

    async fn stop(&self) {
        self.events.push("km.stop");
        let gate = self.inner.lock().unwrap().stop_gate.take();
        wait_gate(gate).await;
        self.inner.lock().unwrap().runtime = None;
    }

    async fn crash_report(&self, _kernel_id: &str) -> CrashReport {
        CrashReport {
            gave_up: self.inner.lock().unwrap().gave_up,
        }
    }

    async fn start_nodes(
        &self,
        kernel_id: &str,
        nodes: &[ProxyNode],
        ports: &PortPlan,
    ) -> anyhow::Result<StartReport> {
        self.events.push(format!("start:{kernel_id}"));
        let (fail, gate) = {
            let mut inner = self.inner.lock().unwrap();
            inner.starts.push(StartCall {
                kernel_id: kernel_id.into(),
                nodes: nodes.to_vec(),
                ports: ports.clone(),
            });
            // Even failed starts may have overwritten config / left partial runtime state.
            // Restore must consume the captured bytes, never start_nodes(old nodes).
            inner.runtime = Some(Snapshot {
                kernel_id: kernel_id.into(),
                config_bytes: NEW_BYTES.to_vec(),
                config_path: PathBuf::from("/session-fixture/current.yaml"),
                bin_path: PathBuf::from("/session-fixture/new-mihomo"),
                args: vec!["--new-runtime".into()],
                ports: ports.clone(),
            });
            (inner.start_error, inner.start_gate.take())
        };
        wait_gate(gate).await;
        anyhow::ensure!(!fail, "fixture new start failure");
        Ok(StartReport {
            included: nodes.len(),
            skipped: 7,
            timing: StartPhaseTiming {
                config_ms: 11,
                spawn_ms: 13,
                listen_ms: 17,
                attempts: 2,
            },
        })
    }

    async fn restore(&self, snapshot: Snapshot) -> anyhow::Result<()> {
        self.events.push(format!("restore:{}", snapshot.kernel_id));
        let (fail, gate) = {
            let mut inner = self.inner.lock().unwrap();
            inner.restores.push(snapshot.clone());
            inner.runtime = Some(snapshot);
            (inner.restore_error, inner.restore_gate.take())
        };
        wait_gate(gate).await;
        anyhow::ensure!(!fail, "fixture restore failure");
        Ok(())
    }
}

async fn wait_gate(gate: Option<Arc<Notify>>) {
    if let Some(gate) = gate {
        gate.notified().await;
    }
}

async fn bounded<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("session/controller operation must not deadlock")
}

// Poll exactly once, rather than sleeping and hoping the competing operation was scheduled.
async fn assert_pending<F: Future>(mut future: Pin<&mut F>) {
    std::future::poll_fn(|cx| {
        assert!(
            future.as_mut().poll(cx).is_pending(),
            "expected a blocked operation"
        );
        Poll::Ready(())
    })
    .await;
}

struct Reply {
    method: &'static str,
    request_body: Option<serde_json::Value>,
    status: &'static str,
    body: String,
}

impl Reply {
    fn now(name: &str) -> Self {
        Self {
            method: "GET",
            request_body: None,
            status: "200 OK",
            body: serde_json::json!({"now": name, "all": [OLD_NAME, NEW_NAME, "default"]})
                .to_string(),
        }
    }

    fn switch(name: &str) -> Self {
        Self {
            method: "PUT",
            request_body: Some(serde_json::json!({"name": name})),
            status: "204 No Content",
            body: String::new(),
        }
    }

    fn unavailable() -> Self {
        Self {
            status: "503 Service Unavailable",
            ..Self::now("default")
        }
    }
}

struct Controller {
    port: u16,
    script: Arc<Mutex<VecDeque<Reply>>>,
    task: Option<JoinHandle<()>>,
}

impl Controller {
    async fn start(label: &'static str, events: Events, replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let script = Arc::new(Mutex::new(VecDeque::from(replies)));
        let remaining = script.clone();
        let task = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (header, body) = bounded(read_request(&mut stream)).await;
                let reply = remaining
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("unexpected controller request");
                assert_eq!(
                    header.lines().next().unwrap(),
                    format!("{} /proxies/PROXY HTTP/1.1", reply.method)
                );
                assert!(header
                    .lines()
                    .any(|line| line == format!("Authorization: Bearer {SECRET}")));
                match reply.request_body {
                    Some(expected) => assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                        expected
                    ),
                    None => assert!(body.is_empty()),
                }
                events.push(format!("{label}:{}", reply.method));
                let response = format!(
                    "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.status,
                    reply.body.len(),
                    reply.body,
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });
        Self {
            port,
            script,
            task: Some(task),
        }
    }

    async fn finish(mut self) {
        let task = self.task.take().unwrap();
        task.abort();
        match bounded(task).await {
            Err(error) if error.is_cancelled() => {}
            other => panic!("controller exited unexpectedly: {other:?}"),
        }
        assert!(
            self.script.lock().unwrap().is_empty(),
            "missing controller requests"
        );
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

async fn read_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
    let mut bytes = Vec::new();
    loop {
        if let Some(index) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let header = String::from_utf8(bytes[..index].to_vec()).unwrap();
            let length = header
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("Content-Length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if bytes.len() >= index + 4 + length {
                return (header, bytes[index + 4..index + 4 + length].to_vec());
            }
        }
        let mut chunk = [0; 1024];
        let count = stream.read(&mut chunk).await.unwrap();
        assert_ne!(count, 0, "truncated controller request");
        bytes.extend_from_slice(&chunk[..count]);
        assert!(
            bytes.len() <= 16 * 1024,
            "unexpectedly large controller request"
        );
    }
}

fn plan(port: u16, old: bool) -> ActivePlan {
    let (id, name) = if old { (42, OLD_NAME) } else { (84, NEW_NAME) };
    let api_port = connections::controller_port(port);
    ActivePlan {
        kernel_ids: vec!["mihomo".into()],
        tun: !old,
        port,
        api_port,
        api_secret: SECRET.into(),
        routing_mode: if old {
            RoutingMode::Smart
        } else {
            RoutingMode::Global
        },
        node_id: Some(id),
        node_name: Some(name.into()),
        pool: vec![
            PoolMember {
                id,
                fingerprint: format!("fingerprint-{id}"),
                name: name.into(),
            },
            PoolMember {
                id: id + 1,
                fingerprint: format!("fingerprint-{}", id + 1),
                name: "pool-only".into(),
            },
        ],
    }
}

fn ports(plan: &ActivePlan) -> PortPlan {
    PortPlan {
        mixed_in_port: plan.port,
        clash_api_port: Some(plan.api_port),
        clash_api_secret: Some(SECRET.into()),
        tun: plan.tun,
        mode: plan.routing_mode,
        geo_available: !plan.tun,
        rules: vec![CustomRule::parse(
            "domain_suffix",
            if plan.tun { "new.test" } else { "old.test" },
            "DIRECT",
        )
        .unwrap()],
        strict_route: false,
        doh: Default::default(),
        ..Default::default()
    }
}

fn assert_ports(actual: &PortPlan, expected: &PortPlan) {
    assert_eq!(actual.mixed_in_port, expected.mixed_in_port);
    assert_eq!(actual.clash_api_port, expected.clash_api_port);
    assert_eq!(actual.clash_api_secret, expected.clash_api_secret);
    assert_eq!(actual.tun, expected.tun);
    assert_eq!(actual.mode, expected.mode);
    assert_eq!(actual.geo_available, expected.geo_available);
    assert_eq!(actual.rules, expected.rules);
}

fn assert_snapshot(actual: &Snapshot, expected: &Snapshot) {
    assert_eq!(actual.kernel_id, expected.kernel_id);
    assert_eq!(actual.config_bytes, expected.config_bytes);
    assert_eq!(actual.config_path, expected.config_path);
    assert_eq!(actual.bin_path, expected.bin_path);
    assert_eq!(actual.args, expected.args);
    assert_ports(&actual.ports, &expected.ports);
}

struct Rig {
    state: AppState,
    previous: ActivePlan,
    original: Snapshot,
    proposal: Proposal,
    old_controller: Controller,
    new_controller: Controller,
}

impl Rig {
    async fn new(old_replies: Vec<Reply>, new_replies: Vec<Reply>) -> Self {
        let events = Events::default();
        let old_controller = Controller::start("old", events.clone(), old_replies).await;
        let new_controller = Controller::start("new", events.clone(), new_replies).await;
        let previous = plan(old_controller.port, true);
        let next = plan(new_controller.port, false);
        assert_ne!(previous.port, next.port);
        let original = Snapshot {
            kernel_id: "mihomo".into(),
            config_bytes: OLD_BYTES.to_vec(),
            config_path: PathBuf::from("/session-fixture/current.yaml"),
            bin_path: PathBuf::from("/session-fixture/old-mihomo"),
            args: vec![
                "-d".into(),
                "/session-fixture".into(),
                "-f".into(),
                "/session-fixture/current.yaml".into(),
            ],
            ports: ports(&previous),
        };
        let proposal = Proposal {
            nodes: vec![
                ProxyNode {
                    name: NEW_NAME.into(),
                    server: "new.test".into(),
                    port: 443,
                    password: Some("fixture-password".into()),
                    ..ProxyNode::default()
                },
                ProxyNode {
                    name: "second candidate".into(),
                    server: "candidate.test".into(),
                    port: 8443,
                    ..ProxyNode::default()
                },
            ],
            ports: ports(&next),
            plan: next,
        };
        let cache = real_connections::ProxyStateCache::default();
        cache.set_active_node(previous.node_name.clone());
        cache.set_desired_node(previous.node_name.clone());
        cache.record_switch(
            crate::switch::SwitchEvent::new(
                "existing manual selection",
                None,
                previous.node_name.clone().unwrap_or_default(),
            )
            .latency_delta(Some(-9)),
        );
        let state = AppState {
            lifecycle: tokio::sync::Mutex::new(()),
            active_plan: tokio::sync::Mutex::new(Some(previous.clone())),
            km: FakeKernelManager {
                inner: Mutex::new(KernelState {
                    runtime: Some(original.clone()),
                    ..KernelState::default()
                }),
                events: events.clone(),
            },
            health: Health {
                address: Mutex::new(Some(SocketAddr::from(([127, 0, 0, 1], previous.port)))),
                events: events.clone(),
            },
            sites: Sites {
                watching: Mutex::new(Some((previous.port, SECRET.into()))),
                events: events.clone(),
            },
            proxy_state: Cache {
                inner: cache,
                events: events.clone(),
            },
            local_proxy_port: AtomicU16::new(previous.port),
            system_proxy: Mutex::new(SystemProxy {
                owned: true,
                enabled: true,
                fail: false,
                clear_calls: 0,
            }),
            proposals: Mutex::new(VecDeque::new()),
            apply_calls: Mutex::new(Vec::new()),
            events,
            startup_cleanup: crate::startup_cleanup::StartupCleanupGate::done(),
        };
        Self {
            state,
            previous,
            original,
            proposal,
            old_controller,
            new_controller,
        }
    }

    async fn replace(&self) -> Result<StartReport, String> {
        bounded(async {
            let _lifecycle = self.state.lifecycle.lock().await;
            session::replace_locked(
                &self.state,
                &self.proposal.nodes,
                &self.proposal.ports,
                self.proposal.plan.clone(),
            )
            .await
        })
        .await
    }

    fn prepare_apply(&self) {
        self.state
            .proposals
            .lock()
            .unwrap()
            .push_back(self.proposal.clone());
    }

    async fn assert_running(&self, expected: &ActivePlan) {
        self.assert_running_with_desired(expected, self.previous.node_name.as_deref())
            .await;
    }

    async fn assert_running_with_desired(&self, expected: &ActivePlan, desired: Option<&str>) {
        assert_eq!(
            *bounded(self.state.active_plan.lock()).await,
            Some(expected.clone())
        );
        assert_eq!(
            self.state.local_proxy_port.load(Ordering::SeqCst),
            expected.port
        );
        let address = (expected.routing_mode != RoutingMode::Direct)
            .then(|| SocketAddr::from(([127, 0, 0, 1], expected.port)));
        assert_eq!(*self.state.health.address.lock().unwrap(), address);
        assert_eq!(
            *self.state.sites.watching.lock().unwrap(),
            Some((expected.port, SECRET.into()))
        );
        let cache = self.state.proxy_state.inner.get();
        assert_eq!(cache.active_node, expected.node_name);
        assert_eq!(
            cache.desired_node.as_deref(),
            desired,
            "session must not rewrite selection intent"
        );
        let switch = cache.last_switch.unwrap();
        assert_eq!(switch.reason, "existing manual selection");
        assert_eq!(switch.latency_delta_ms, Some(-9));
    }

    async fn assert_restored(&self) {
        self.assert_running(&self.previous).await;
        let km = self.state.km.inner.lock().unwrap();
        assert_snapshot(km.runtime.as_ref().unwrap(), &self.original);
        assert_eq!(km.starts.len(), 1, "rollback must not regenerate old nodes");
        assert_eq!(km.snapshots.len(), 1);
        assert_snapshot(km.snapshots[0].as_ref().unwrap(), &self.original);
        assert_eq!(km.restores.len(), 1);
        assert_snapshot(&km.restores[0], &self.original);
        let proxy = self.state.system_proxy.lock().unwrap();
        assert!(proxy.owned && proxy.enabled);
        assert_eq!(proxy.clear_calls, 0);
    }

    async fn assert_stopped(&self) {
        assert!(bounded(self.state.active_plan.lock()).await.is_none());
        assert_eq!(self.state.local_proxy_port.load(Ordering::SeqCst), 0);
        assert!(self.state.km.inner.lock().unwrap().runtime.is_none());
        assert!(self.state.health.address.lock().unwrap().is_none());
        assert!(self.state.sites.watching.lock().unwrap().is_none());
        let cache = self.state.proxy_state.inner.get();
        assert!(cache.active_node.is_none());
        assert!(cache.desired_node.is_none());
        assert_eq!(self.state.system_proxy.lock().unwrap().clear_calls, 1);
    }

    fn assert_proxy_cleared(&self) {
        let proxy = self.state.system_proxy.lock().unwrap();
        assert!(!proxy.owned && !proxy.enabled);
    }

    async fn finish(self) {
        self.old_controller.finish().await;
        self.new_controller.finish().await;
    }
}

fn confirm_old() -> Vec<Reply> {
    vec![
        Reply::now("default"),
        Reply::switch(OLD_NAME),
        Reply::now(OLD_NAME),
    ]
}

#[tokio::test]
async fn failed_new_start_restores_original_bytes_plan_ports_health_and_cache() {
    let rig = Rig::new(confirm_old(), vec![]).await;
    rig.state.km.inner.lock().unwrap().start_error = true;
    let error = rig.replace().await.unwrap_err();
    assert!(error.contains("fixture new start failure"), "{error}");
    assert!(error.contains("已恢复原运行配置"), "{error}");
    rig.assert_restored().await;
    rig.state.events.assert(&[
        "snapshot:mihomo",
        "health.stop",
        "sites.pause",
        "km.stop",
        "start:mihomo",
        "restore:mihomo",
        "old:GET",
        "old:PUT",
        "old:GET",
        "cache.active",
        "health.start",
        "sites.watch",
    ]);
    rig.finish().await;
}

#[tokio::test]
async fn new_controller_read_or_confirmation_failure_rolls_back_after_start() {
    for replies in [
        vec![Reply::unavailable()],
        vec![
            Reply::now("default"),
            Reply::switch(NEW_NAME),
            Reply::now("still wrong"),
        ],
    ] {
        let mismatch = replies.len() > 1;
        let rig = Rig::new(confirm_old(), replies).await;
        let error = rig.replace().await.unwrap_err();
        assert!(
            error.contains(if mismatch {
                "切换确认失败"
            } else {
                "503"
            }),
            "{error}"
        );
        assert!(error.contains("已恢复原运行配置"), "{error}");
        rig.assert_restored().await;
        let mut expected = vec![
            "snapshot:mihomo",
            "health.stop",
            "sites.pause",
            "km.stop",
            "start:mihomo",
            "new:GET",
        ];
        if mismatch {
            expected.extend(["new:PUT", "new:GET"]);
        }
        expected.extend([
            "restore:mihomo",
            "old:GET",
            "old:PUT",
            "old:GET",
            "cache.active",
            "health.start",
            "sites.watch",
        ]);
        rig.state.events.assert(&expected);
        rig.finish().await;
    }
}

#[tokio::test]
async fn snapshot_failure_does_not_stop_or_modify_the_previous_session() {
    let rig = Rig::new(vec![], vec![]).await;
    rig.state.km.inner.lock().unwrap().snapshot_error = true;
    let error = rig.replace().await.unwrap_err();
    assert!(error.contains("保存原运行配置失败"), "{error}");
    assert!(error.contains("fixture snapshot read failure"), "{error}");
    rig.assert_running(&rig.previous).await;
    {
        let km = rig.state.km.inner.lock().unwrap();
        assert_snapshot(km.runtime.as_ref().unwrap(), &rig.original);
        assert!(km.starts.is_empty());
        assert!(km.restores.is_empty());
        let proxy = rig.state.system_proxy.lock().unwrap();
        assert_eq!(proxy.clear_calls, 0);
        assert!(proxy.owned && proxy.enabled);
    }
    rig.state.events.assert(&["snapshot:mihomo"]);
    rig.finish().await;
}

#[tokio::test]
async fn missing_old_plan_or_runtime_cleans_up_instead_of_attempting_restore() {
    for (has_plan, has_runtime) in [(false, false), (false, true), (true, false)] {
        let rig = Rig::new(vec![], vec![]).await;
        if !has_plan {
            *rig.state.active_plan.lock().await = None;
        }
        {
            let mut km = rig.state.km.inner.lock().unwrap();
            if !has_runtime {
                km.runtime = None;
            }
            km.start_error = true;
        }
        let error = rig.replace().await.unwrap_err();
        assert!(error.contains("fixture new start failure"), "{error}");
        assert!(error.contains("代理当前未运行"), "{error}");
        assert!(!error.contains("已恢复原运行配置"), "{error}");
        rig.assert_stopped().await;
        rig.assert_proxy_cleared();
        assert!(rig.state.km.inner.lock().unwrap().restores.is_empty());
        rig.state.events.assert(&[
            "snapshot:mihomo",
            "health.stop",
            "sites.pause",
            "km.stop",
            "start:mihomo",
            "health.stop",
            "sites.pause",
            "km.stop",
            "cache.active",
            "cache.desired",
            "sysproxy.clear_owned",
        ]);
        rig.finish().await;
    }
}

#[tokio::test]
async fn double_failure_stops_partial_runtime_and_reports_proxy_cleanup_failure() {
    for cleanup_fails in [false, true] {
        let rig = Rig::new(vec![], vec![]).await;
        {
            let mut km = rig.state.km.inner.lock().unwrap();
            km.start_error = true;
            km.restore_error = true;
        }
        rig.state.system_proxy.lock().unwrap().fail = cleanup_fails;
        let error = rig.replace().await.unwrap_err();
        assert!(error.contains("fixture new start failure"), "{error}");
        assert!(error.contains("恢复原运行配置失败"), "{error}");
        assert!(error.contains("fixture restore failure"), "{error}");
        rig.assert_stopped().await;
        assert_snapshot(
            &rig.state.km.inner.lock().unwrap().restores[0],
            &rig.original,
        );
        if cleanup_fails {
            assert!(error.contains("恢复系统代理失败"), "{error}");
            assert!(
                error.contains("fixture system proxy cleanup failure"),
                "{error}"
            );
            let proxy = rig.state.system_proxy.lock().unwrap();
            assert!(
                proxy.owned && proxy.enabled,
                "retain ownership for a later cleanup retry"
            );
        } else {
            assert!(error.contains("代理当前未运行"), "{error}");
            rig.assert_proxy_cleared();
        }
        rig.state.events.assert(&[
            "snapshot:mihomo",
            "health.stop",
            "sites.pause",
            "km.stop",
            "start:mihomo",
            "restore:mihomo",
            "health.stop",
            "sites.pause",
            "km.stop",
            "cache.active",
            "cache.desired",
            "sysproxy.clear_owned",
        ]);
        rig.finish().await;
    }
}

#[tokio::test]
async fn restored_runtime_is_not_resumed_until_old_selection_is_confirmed() {
    let rig = Rig::new(
        vec![
            Reply::now("default"),
            Reply::switch(OLD_NAME),
            Reply::now("wrong old selection"),
        ],
        vec![],
    )
    .await;
    rig.state.km.inner.lock().unwrap().start_error = true;
    let error = rig.replace().await.unwrap_err();
    assert!(error.contains("恢复原运行配置失败"), "{error}");
    assert!(error.contains("切换确认失败"), "{error}");
    rig.assert_stopped().await;
    rig.assert_proxy_cleared();
    rig.state.events.assert(&[
        "snapshot:mihomo",
        "health.stop",
        "sites.pause",
        "km.stop",
        "start:mihomo",
        "restore:mihomo",
        "old:GET",
        "old:PUT",
        "old:GET",
        "health.stop",
        "sites.pause",
        "km.stop",
        "cache.active",
        "cache.desired",
        "sysproxy.clear_owned",
    ]);
    rig.finish().await;
}

#[tokio::test]
async fn success_forwards_real_port_plan_nodes_and_report_then_resumes_new_plan() {
    let rig = Rig::new(
        vec![],
        vec![
            Reply::now("default"),
            Reply::switch(NEW_NAME),
            Reply::now(NEW_NAME),
        ],
    )
    .await;
    let report: StartReport = rig.replace().await.unwrap();
    assert_eq!(report.included, rig.proposal.nodes.len());
    assert_eq!(report.skipped, 7);
    assert_eq!(
        (
            report.timing.config_ms,
            report.timing.spawn_ms,
            report.timing.listen_ms,
            report.timing.attempts
        ),
        (11, 13, 17, 2)
    );
    rig.assert_running(&rig.proposal.plan).await;
    {
        let km = rig.state.km.inner.lock().unwrap();
        assert_eq!(km.starts.len(), 1);
        assert_eq!(km.starts[0].kernel_id, "mihomo");
        assert_eq!(km.starts[0].nodes, rig.proposal.nodes);
        assert_ports(&km.starts[0].ports, &rig.proposal.ports);
        assert_eq!(km.runtime.as_ref().unwrap().config_bytes, NEW_BYTES);
        assert!(km.restores.is_empty());
    }
    assert_eq!(rig.state.system_proxy.lock().unwrap().clear_calls, 0);
    rig.state.events.assert(&[
        "snapshot:mihomo",
        "health.stop",
        "sites.pause",
        "km.stop",
        "start:mihomo",
        "new:GET",
        "new:PUT",
        "new:GET",
        "cache.active",
        "health.start",
        "sites.watch",
    ]);
    rig.finish().await;
}

#[tokio::test]
async fn already_selected_node_needs_no_put() {
    let rig = Rig::new(vec![], vec![Reply::now(NEW_NAME)]).await;
    rig.replace().await.unwrap();
    rig.assert_running(&rig.proposal.plan).await;
    rig.state.events.assert(&[
        "snapshot:mihomo",
        "health.stop",
        "sites.pause",
        "km.stop",
        "start:mihomo",
        "new:GET",
        "cache.active",
        "health.start",
        "sites.watch",
    ]);
    rig.finish().await;
}

fn make_direct(proposal: &mut Proposal) {
    proposal.plan.routing_mode = RoutingMode::Direct;
    proposal.plan.node_id = None;
    proposal.plan.node_name = None;
    proposal.plan.pool.clear();
    proposal.ports.mode = RoutingMode::Direct;
}

#[tokio::test]
async fn direct_without_a_selected_node_skips_controller_confirmation_and_health() {
    let mut rig = Rig::new(vec![], vec![]).await;
    make_direct(&mut rig.proposal);
    rig.replace().await.unwrap();
    rig.assert_running(&rig.proposal.plan).await;
    rig.state.events.assert(&[
        "snapshot:mihomo",
        "health.stop",
        "sites.pause",
        "km.stop",
        "start:mihomo",
        "cache.active",
        "sites.watch",
    ]);
    rig.finish().await;
}

#[tokio::test]
async fn stop_clears_session_even_when_owned_system_proxy_cleanup_fails() {
    let rig = Rig::new(vec![], vec![]).await;
    rig.state.system_proxy.lock().unwrap().fail = true;
    let error = bounded(session::stop(&rig.state)).await.unwrap_err();
    assert_eq!(error.code, "SYSTEM_PROXY_FAILED");
    assert!(error.retryable);
    assert!(error
        .message
        .contains("fixture system proxy cleanup failure"));
    rig.assert_stopped().await;
    rig.state.events.assert(&[
        "health.stop",
        "sites.pause",
        "km.stop",
        "cache.active",
        "cache.desired",
        "sysproxy.clear_owned",
    ]);
    assert!(
        rig.state.lifecycle.try_lock().is_ok(),
        "error must release lifecycle"
    );
    rig.finish().await;
}

#[tokio::test]
async fn stop_does_not_disable_an_unowned_system_proxy() {
    let rig = Rig::new(vec![], vec![]).await;
    rig.state.system_proxy.lock().unwrap().owned = false;
    bounded(session::stop(&rig.state)).await.unwrap();
    rig.assert_stopped().await;
    assert!(rig.state.system_proxy.lock().unwrap().enabled);
    rig.finish().await;
}

#[tokio::test]
async fn stop_waits_for_the_entire_apply_transaction_and_apply_forwards_arguments() {
    let mut rig = Rig::new(vec![], vec![]).await;
    make_direct(&mut rig.proposal);
    rig.prepare_apply();
    let gate = Arc::new(Notify::new());
    rig.state.km.inner.lock().unwrap().start_gate = Some(gate.clone());
    let pick = service::NodePick {
        probe: false,
        preferred: Some(84),
        exclude: vec![42, 43],
    };
    let mut apply = Box::pin(session::apply(
        &rig.state,
        true,
        RoutingMode::Direct,
        pick.clone(),
    ));
    assert_pending(apply.as_mut()).await;
    assert!(rig.state.lifecycle.try_lock().is_err());
    let before_stop = rig.state.events.get();
    let mut stop = Box::pin(session::stop(&rig.state));
    assert_pending(stop.as_mut()).await;
    assert_eq!(
        rig.state.events.get(),
        before_stop,
        "stop cannot enter while start is pending"
    );
    assert_eq!(
        *rig.state.apply_calls.lock().unwrap(),
        vec![ApplyCall {
            kernel_id: "mihomo".into(),
            tun: true,
            routing: RoutingMode::Direct,
            pick
        }]
    );
    gate.notify_one();
    assert_eq!(bounded(apply.as_mut()).await.unwrap(), "started");
    rig.assert_running(&rig.proposal.plan).await;
    bounded(stop.as_mut()).await.unwrap();
    rig.assert_stopped().await;
    rig.assert_proxy_cleared();
    let events = rig.state.events.get();
    let done = events
        .iter()
        .position(|event| event == "command.done")
        .unwrap();
    assert_eq!(
        &events[done + 1..],
        [
            "health.stop",
            "sites.pause",
            "km.stop",
            "cache.active",
            "cache.desired",
            "sysproxy.clear_owned"
        ]
    );
    drop(apply);
    drop(stop);
    rig.finish().await;
}

#[tokio::test]
async fn apply_waits_until_stop_has_finished_owned_proxy_cleanup() {
    let mut rig = Rig::new(vec![], vec![]).await;
    make_direct(&mut rig.proposal);
    rig.prepare_apply();
    let gate = Arc::new(Notify::new());
    rig.state.km.inner.lock().unwrap().stop_gate = Some(gate.clone());
    let mut stop = Box::pin(session::stop(&rig.state));
    assert_pending(stop.as_mut()).await;
    let mut apply = Box::pin(session::apply(
        &rig.state,
        true,
        RoutingMode::Direct,
        service::NodePick::default(),
    ));
    assert_pending(apply.as_mut()).await;
    assert!(rig.state.apply_calls.lock().unwrap().is_empty());
    rig.state
        .events
        .assert(&["health.stop", "sites.pause", "km.stop"]);
    gate.notify_one();
    bounded(stop.as_mut()).await.unwrap();
    assert_eq!(bounded(apply.as_mut()).await.unwrap(), "started");
    rig.assert_running_with_desired(&rig.proposal.plan, None)
        .await;
    let events = rig.state.events.get();
    let cleanup = events
        .iter()
        .position(|event| event == "sysproxy.clear_owned")
        .unwrap();
    let start = events
        .iter()
        .position(|event| event == "command.start")
        .unwrap();
    assert!(cleanup < start);
    drop(stop);
    drop(apply);
    rig.finish().await;
}

#[tokio::test]
async fn active_plan_snapshot_is_short_lived_and_a_reader_can_reenter_lifecycle() {
    let rig = Rig::new(vec![Reply::now(OLD_NAME)], vec![]).await;
    rig.prepare_apply();
    let snapshot_gate = Arc::new(Notify::new());
    let start_gate = Arc::new(Notify::new());
    let restore_gate = Arc::new(Notify::new());
    {
        let mut km = rig.state.km.inner.lock().unwrap();
        km.snapshot_gate = Some(snapshot_gate.clone());
        km.start_gate = Some(start_gate.clone());
        km.restore_gate = Some(restore_gate.clone());
        km.start_error = true;
    }
    let mut apply = Box::pin(session::apply(
        &rig.state,
        true,
        RoutingMode::Global,
        service::NodePick::default(),
    ));
    assert_pending(apply.as_mut()).await;
    // Model a background reader: clone a short snapshot, drop its guard, then request stop.
    let observed = rig
        .state
        .active_plan
        .try_lock()
        .expect("snapshot I/O must not hold active_plan")
        .clone();
    assert_eq!(observed, Some(rig.previous.clone()));
    let mut stop = Box::pin(session::stop(&rig.state));
    assert_pending(stop.as_mut()).await;
    snapshot_gate.notify_one();
    assert_pending(apply.as_mut()).await;
    assert_eq!(
        *rig.state
            .active_plan
            .try_lock()
            .expect("start I/O must not hold active_plan"),
        observed
    );
    start_gate.notify_one();
    assert_pending(apply.as_mut()).await;
    assert_eq!(
        *rig.state
            .active_plan
            .try_lock()
            .expect("restore I/O must not hold active_plan"),
        observed
    );
    assert!(
        rig.state.lifecycle.try_lock().is_err(),
        "rollback remains inside lifecycle"
    );
    assert_pending(stop.as_mut()).await;
    restore_gate.notify_one();
    let error = bounded(apply.as_mut()).await.unwrap_err();
    assert_eq!(error.code, "PROXY_START_FAILED");
    assert!(error.message.contains("已恢复原运行配置"));
    rig.assert_restored().await;
    bounded(stop.as_mut()).await.unwrap();
    rig.assert_stopped().await;
    rig.assert_proxy_cleared();
    assert!(rig.state.lifecycle.try_lock().is_ok());
    drop(apply);
    drop(stop);
    rig.finish().await;
}

#[tokio::test]
async fn failed_replace_then_stop_releases_locks_and_clears_owned_proxy() {
    let rig = Rig::new(vec![], vec![]).await;
    {
        let mut km = rig.state.km.inner.lock().unwrap();
        km.start_error = true;
        km.restore_error = true;
    }
    let error = bounded(rig.replace()).await.unwrap_err();
    assert!(error.contains("fixture new start failure"), "{error}");
    assert!(error.contains("恢复原运行配置失败"), "{error}");
    rig.assert_stopped().await;
    rig.assert_proxy_cleared();
    assert!(
        rig.state.lifecycle.try_lock().is_ok(),
        "failed replace must release lifecycle"
    );
    assert!(
        rig.state.active_plan.try_lock().is_ok(),
        "failed replace must release active_plan"
    );
    bounded(session::stop(&rig.state)).await.unwrap();
    // 生产 `session::stop` 每次都进入 `stop_locked`，没有“已停止则跳过清理”的短路；
    // `stop_locked` 末尾无条件调用 `clear_owned_system_proxy`。失败替换已经清理一次，
    // 第二次幂等 stop 会再调用一次，因此这里收紧为 clear_calls == 2。
    assert!(bounded(rig.state.active_plan.lock()).await.is_none());
    assert_eq!(rig.state.local_proxy_port.load(Ordering::SeqCst), 0);
    assert!(rig.state.km.inner.lock().unwrap().runtime.is_none());
    assert_eq!(rig.state.system_proxy.lock().unwrap().clear_calls, 2);
    rig.assert_proxy_cleared();
    assert!(
        rig.state.lifecycle.try_lock().is_ok(),
        "second stop must release lifecycle"
    );
    assert!(
        rig.state.active_plan.try_lock().is_ok(),
        "second stop must release active_plan"
    );
    rig.finish().await;
}

#[tokio::test]
async fn documented_lock_order_survives_failed_apply_and_concurrent_stop() {
    let rig = Rig::new(confirm_old(), vec![]).await;
    let start_gate = Arc::new(Notify::new());
    {
        let mut km = rig.state.km.inner.lock().unwrap();
        km.start_gate = Some(start_gate.clone());
        km.start_error = true;
    }
    rig.prepare_apply();
    let mut apply = Box::pin(session::apply(
        &rig.state,
        true,
        RoutingMode::Global,
        service::NodePick::default(),
    ));
    assert_pending(apply.as_mut()).await;
    assert!(
        rig.state.lifecycle.try_lock().is_err(),
        "apply must hold lifecycle while kernel start is pending"
    );
    // Documented order is lifecycle > active_plan > db/health. Readers may take the
    // inner locks only after dropping them quickly; they must not wait on lifecycle.
    {
        let plan = bounded(rig.state.active_plan.lock()).await;
        assert_eq!(plan.as_ref(), Some(&rig.previous));
    }
    {
        let _health = rig.state.health.address.lock().unwrap();
    }
    let mut stop = Box::pin(session::stop(&rig.state));
    assert_pending(stop.as_mut()).await;
    start_gate.notify_one();
    let error = bounded(apply.as_mut()).await.unwrap_err();
    assert_eq!(error.code, "PROXY_START_FAILED");
    assert!(
        error.message.contains("已恢复原运行配置"),
        "{}",
        error.message
    );
    bounded(stop.as_mut()).await.unwrap();
    rig.assert_stopped().await;
    rig.assert_proxy_cleared();
    assert!(rig.state.lifecycle.try_lock().is_ok());
    drop(apply);
    drop(stop);
    rig.finish().await;
}

#[tokio::test]
async fn stop_consumes_pending_startup_cleanup_gate() {
    let rig = Rig::new(vec![], vec![]).await;
    rig.state.startup_cleanup.mark_pending();
    bounded(session::stop(&rig.state)).await.unwrap();
    assert!(
        !rig.state.startup_cleanup.is_pending(),
        "user stop must consume the startup cleanup obligation"
    );
    rig.assert_stopped().await;
    rig.finish().await;
}

#[tokio::test]
async fn recover_kernel_gave_up_stops_the_crashed_session_and_restores_proxy() {
    let rig = Rig::new(vec![], vec![]).await;
    rig.state.km.inner.lock().unwrap().gave_up = true;
    bounded(session::recover_kernel_gave_up(&rig.state)).await;
    rig.assert_stopped().await;
    rig.assert_proxy_cleared();
    assert!(rig.state.lifecycle.try_lock().is_ok());
    rig.finish().await;
}

#[tokio::test]
async fn recover_kernel_gave_up_skips_stop_after_reconnect_clears_gave_up() {
    let rig = Rig::new(vec![], vec![]).await;
    rig.state.km.inner.lock().unwrap().gave_up = false;
    bounded(session::recover_kernel_gave_up(&rig.state)).await;
    rig.assert_running(&rig.previous).await;
    assert_eq!(rig.state.system_proxy.lock().unwrap().clear_calls, 0);
    rig.finish().await;
}

#[tokio::test]
async fn recover_kernel_gave_up_does_not_stop_a_replaced_session() {
    let rig = Rig::new(vec![], vec![]).await;
    rig.state.km.inner.lock().unwrap().gave_up = true;
    {
        let held = bounded(rig.state.lifecycle.lock()).await;
        let recover = session::recover_kernel_gave_up(&rig.state);
        tokio::pin!(recover);
        assert_pending(recover.as_mut()).await;
        {
            let mut plan = bounded(rig.state.active_plan.lock()).await;
            plan.as_mut().unwrap().api_secret = "reconnected-session-secret".into();
        }
        drop(held);
        bounded(recover.as_mut()).await;
        let plan = bounded(rig.state.active_plan.lock()).await;
        assert_eq!(
            plan.as_ref().map(|plan| plan.api_secret.as_str()),
            Some("reconnected-session-secret")
        );
        assert_eq!(rig.state.system_proxy.lock().unwrap().clear_calls, 0);
    }
    rig.finish().await;
}

#[tokio::test]
async fn recover_kernel_gave_up_still_clears_session_when_proxy_restore_fails() {
    let rig = Rig::new(vec![], vec![]).await;
    rig.state.km.inner.lock().unwrap().gave_up = true;
    rig.state.system_proxy.lock().unwrap().fail = true;
    bounded(session::recover_kernel_gave_up(&rig.state)).await;
    rig.assert_stopped().await;
    assert!(rig.state.lifecycle.try_lock().is_ok());
    rig.finish().await;
}

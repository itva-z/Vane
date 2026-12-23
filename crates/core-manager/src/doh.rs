//! DoH 优选（SM-4）：后台探测国内/境外 DoH 解析器，稳定优先选主备并防抖。
//!
//! 国内 DoH 直连探测、境外 DoH 经代理探测；选择只改 DNS，不改出口 IP。
//! 防抖口径（实施方案 §4.4）：
//! - 连续 2 次失败才降级，成功 1 次恢复资格；
//! - 主用驻留 ≥30min；优化性切换 6h 最多 1 次，且须「快 30% 且快 100ms」；
//! - 主用连续失败触发的恢复性切换不受驻留/限次约束（先恢复服务）；
//! - 全部失败保留当前选择并标注降级，绝不静默降级明文 DNS。

use std::time::{Duration, Instant};

/// 境外 DoH 候选池（IP 形式，减少明文 bootstrap 依赖），经代理探测。
/// 主/备仍各 1，其余作为备选参与比较与故障接替。
pub const FOREIGN_CANDIDATES: [&str; 4] = [
    "https://1.1.1.1/dns-query",
    "https://8.8.4.4/dns-query",
    "https://9.9.9.9/dns-query",
    "https://94.140.14.14/dns-query",
];
/// 国内 DoH 候选池，直连探测。
pub const CN_CANDIDATES: [&str; 4] = [
    "https://dns.alidns.com/dns-query",
    "https://doh.pub/dns-query",
    "https://doh.360.cn/dns-query",
    "https://1.12.12.12/dns-query",
];

/// 连续失败达到此值才失去资格。
const FAIL_THRESHOLD: u32 = 2;
/// 主用驻留时长（优化性切换的前提）。
const DWELL_SECS: i64 = 30 * 60;
/// 优化性切换的最小间隔。
const SWITCH_WINDOW_SECS: i64 = 6 * 60 * 60;
/// 单次探测超时。
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// 一轮探测至少有一条候选可用时的常规刷新间隔。
pub const REFRESH_SECS: i64 = 6 * 60 * 60;
/// 一组候选全部失败时的短退避。
///
/// 「尝试过」不等于「探测成功」：把一次网络抖动记成 6 小时成功，会让 DNS 在
/// 旧网络的配置上待半天。
pub const FAILURE_RETRY_SECS: i64 = 5 * 60;

/// 下一次允许探测的时刻。按「本轮是否真的探到可用候选」区分常规刷新与失败重试。
pub fn next_probe_at(now: i64, any_alive: bool) -> i64 {
    now + if any_alive {
        REFRESH_SECS
    } else {
        FAILURE_RETRY_SECS
    }
}
/// RFC 8484 wireformat 兜底查询：`example.com A`（29 字节，base64url 无填充）。
///
/// 部分 DoH 的 `/dns-query` 只接受 `application/dns-message`：AliDNS 对
/// `application/dns-json` 直接返回 400（真机实测），而 JSON 端点是另一个路径
/// `/resolve`。为不把解析器地址拆成「探测地址 / 配置地址」两份，JSON 失败后
/// 统一回退标准 wireformat。
const EXAMPLE_A_QUERY_B64: &str = "AAABAAABAAAAAAAAB2V4YW1wbGUDY29tAAABAAE";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DohGroup {
    Foreign,
    Cn,
}

/// 当前选中的主备 DoH（每组 `[primary, backup]`）。空 Vec 表示沿用配置默认。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct DohEndpoints {
    pub foreign: Vec<String>,
    pub cn: Vec<String>,
}

/// 探测一个 DoH 解析器：优先 `application/dns-json`，失败（如只支持 wireformat
/// 的 AliDNS）再回退 RFC 8484 `application/dns-message`；返回往返毫秒，失败/无应答
/// 返回 None。每次尝试各自受 3s 超时约束。
pub async fn probe(client: &reqwest::Client, url: &str) -> Option<u32> {
    match probe_json(client, url).await {
        Some(ms) => Some(ms),
        None => probe_wire(client, url).await,
    }
}

/// `application/dns-json` 探测。
async fn probe_json(client: &reqwest::Client, url: &str) -> Option<u32> {
    let start = Instant::now();
    let resp = client
        .get(url)
        .query(&[("name", "example.com"), ("type", "A")])
        .header("Accept", "application/dns-json")
        .timeout(PROBE_TIMEOUT)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = resp.text().await.ok()?;
    let value: serde_json::Value = serde_json::from_str(&body).ok()?;
    // 必须带非空 Answer 才算可用：有些 DoH 返回 200 但无应答。
    let has_answer = value
        .get("Answer")
        .and_then(|a| a.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    has_answer.then(|| start.elapsed().as_millis() as u32)
}

/// RFC 8484 `application/dns-message` 探测（GET + base64url 查询）。
async fn probe_wire(client: &reqwest::Client, url: &str) -> Option<u32> {
    let start = Instant::now();
    let resp = client
        .get(url)
        .query(&[("dns", EXAMPLE_A_QUERY_B64)])
        .header("Accept", "application/dns-message")
        .timeout(PROBE_TIMEOUT)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = resp.bytes().await.ok()?;
    // 12 字节 DNS 头，ANCOUNT 在 6..8；有应答才算可用。
    if body.len() < 12 {
        return None;
    }
    let ancount = u16::from_be_bytes([body[6], body[7]]);
    (ancount > 0).then(|| start.elapsed().as_millis() as u32)
}

#[derive(Clone, Debug)]
struct Candidate {
    url: String,
    fails: u32,
    latency: Option<u32>,
}

#[derive(Clone, Debug)]
struct Group {
    candidates: Vec<Candidate>,
    primary: usize,
    primary_since: i64,
    last_switch: i64,
    last_reason: String,
}

impl Group {
    fn new(urls: &[&str], now: i64) -> Self {
        Self {
            candidates: urls
                .iter()
                .map(|u| Candidate {
                    url: (*u).to_string(),
                    fails: 0,
                    latency: None,
                })
                .collect(),
            primary: 0,
            primary_since: now,
            last_switch: now,
            last_reason: String::new(),
        }
    }

    fn observe(&mut self, url: &str, latency: Option<u32>) {
        if let Some(c) = self.candidates.iter_mut().find(|c| c.url == url) {
            match latency {
                Some(ms) => {
                    c.fails = 0;
                    c.latency = Some(ms);
                }
                None => {
                    c.fails = c.fails.saturating_add(1);
                    c.latency = None;
                }
            }
        }
    }

    fn eligible(&self, idx: usize) -> bool {
        self.candidates[idx].fails < FAIL_THRESHOLD
    }

    /// 主用之外最优的可用候选：已探测出延迟的优先（延迟升序），未探测的排后，
    /// 同延迟按候选池顺序。返回 None 表示除主用外全部连续失败。
    fn best_alternative(&self) -> Option<usize> {
        self.candidates
            .iter()
            .enumerate()
            .filter(|(idx, _)| *idx != self.primary && self.eligible(*idx))
            .min_by_key(|(idx, c)| (c.latency.is_none(), c.latency.unwrap_or(u32::MAX), *idx))
            .map(|(idx, _)| idx)
    }

    /// 配置里的「备」：优先最优可用候选；全部不可用时仍按池顺序保留一个，
    /// 保证 nameserver 始终主备成对（全坏由 degrade 标注，不退回明文）。
    fn backup_index(&self) -> usize {
        self.best_alternative()
            .unwrap_or_else(|| (self.primary + 1) % self.candidates.len().max(1))
    }

    /// 应用选择逻辑，返回是否发生主备切换。
    fn refresh(&mut self, now: i64) -> bool {
        let alt = self.best_alternative();
        let reason = if !self.eligible(self.primary) {
            // 恢复性切换：主用坏了就必须换，不受驻留/限次约束；挑当前最优备选。
            alt.map(|_| "主用连续失败，切换备用")
        } else if let Some(alt) = alt {
            let pl = self.candidates[self.primary].latency;
            let bl = self.candidates[alt].latency;
            // 快 30%（b <= 0.7*p）且快 100ms 以上。
            let faster = matches!((pl, bl), (Some(p), Some(b)) if b * 10 <= p * 7 && p.saturating_sub(b) >= 100);
            let dwell_ok = now.saturating_sub(self.primary_since) >= DWELL_SECS;
            let rate_ok = now.saturating_sub(self.last_switch) >= SWITCH_WINDOW_SECS;
            if faster && dwell_ok && rate_ok {
                Some("备用显著更快")
            } else {
                None
            }
        } else {
            None
        };
        if let (Some(reason), Some(alt)) = (reason, alt) {
            self.primary = alt;
            self.primary_since = now;
            self.last_switch = now;
            self.last_reason = reason.to_string();
            true
        } else {
            false
        }
    }

    fn endpoints(&self) -> Vec<String> {
        vec![
            self.candidates[self.primary].url.clone(),
            self.candidates[self.backup_index()].url.clone(),
        ]
    }

    fn status(&self) -> DohGroupStatus {
        let backup = self.backup_index();
        DohGroupStatus {
            primary: self.candidates[self.primary].url.clone(),
            backup: self.candidates[backup].url.clone(),
            primary_latency_ms: self.candidates[self.primary].latency,
            backup_latency_ms: self.candidates[backup].latency,
            degraded: !self.eligible(self.primary),
            last_switch_reason: self.last_reason.clone(),
            last_switch_at: self.last_switch,
        }
    }
}

/// 单组主备状态（只读展示用）。
#[derive(Clone, Debug, serde::Serialize)]
pub struct DohGroupStatus {
    pub primary: String,
    pub backup: String,
    pub primary_latency_ms: Option<u32>,
    pub backup_latency_ms: Option<u32>,
    pub degraded: bool,
    pub last_switch_reason: String,
    pub last_switch_at: i64,
}

/// DoH 优选运行状态（设置/诊断页只读展示）。
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct DohStatus {
    pub foreign: Option<DohGroupStatus>,
    pub cn: Option<DohGroupStatus>,
}

/// 防抖选择状态机。纯逻辑（时间戳由调用方注入），便于单测。
pub struct DohSelector {
    foreign: Group,
    cn: Group,
    started: bool,
}

impl DohSelector {
    pub fn new(now: i64) -> Self {
        Self {
            foreign: Group::new(&FOREIGN_CANDIDATES, now),
            cn: Group::new(&CN_CANDIDATES, now),
            started: false,
        }
    }

    /// 记录一次探测结果（latency=None 表示失败）。
    pub fn observe(&mut self, group: DohGroup, url: &str, latency: Option<u32>) {
        let g = match group {
            DohGroup::Foreign => &mut self.foreign,
            DohGroup::Cn => &mut self.cn,
        };
        g.observe(url, latency);
    }

    /// 应用选择逻辑。返回是否需要热加载：发生主备切换，或首次探测后落地选择。
    pub fn refresh(&mut self, now: i64) -> bool {
        let was_started = self.started;
        let f = self.foreign.refresh(now);
        let c = self.cn.refresh(now);
        self.started = true;
        f || c || !was_started
    }

    /// 未探测过时返回空（沿用配置默认）；探测后返回各组主备。
    pub fn endpoints(&self) -> DohEndpoints {
        if !self.started {
            return DohEndpoints::default();
        }
        DohEndpoints {
            foreign: self.foreign.endpoints(),
            cn: self.cn.endpoints(),
        }
    }

    pub fn status(&self) -> DohStatus {
        if !self.started {
            return DohStatus::default();
        }
        DohStatus {
            foreign: Some(self.foreign.status()),
            cn: Some(self.cn.status()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const F0: &str = FOREIGN_CANDIDATES[0];
    const F1: &str = FOREIGN_CANDIDATES[1];
    const F2: &str = FOREIGN_CANDIDATES[2];
    const F3: &str = FOREIGN_CANDIDATES[3];

    fn selector(now: i64) -> DohSelector {
        DohSelector::new(now)
    }

    #[test]
    fn failed_round_retries_much_sooner_than_a_successful_one() {
        assert_eq!(next_probe_at(1_000, false), 1_000 + FAILURE_RETRY_SECS);
        assert_eq!(next_probe_at(1_000, true), 1_000 + REFRESH_SECS);
        assert!(
            next_probe_at(0, false) < next_probe_at(0, true),
            "全失败的退避必须早于常规刷新"
        );
    }

    #[test]
    fn before_probe_endpoints_are_empty() {
        let s = selector(0);
        assert_eq!(s.endpoints(), DohEndpoints::default());
        assert!(s.status().foreign.is_none());
    }

    #[test]
    fn first_probe_applies_selection_once() {
        let mut s = selector(0);
        s.observe(DohGroup::Foreign, F0, Some(50));
        s.observe(DohGroup::Foreign, F1, Some(60));
        // 首次落地需要热加载。
        assert!(s.refresh(0));
        assert_eq!(s.endpoints().foreign, vec![F0.to_string(), F1.to_string()]);
        // 同样的结果再刷一次不再触发。
        s.observe(DohGroup::Foreign, F0, Some(50));
        s.observe(DohGroup::Foreign, F1, Some(60));
        assert!(!s.refresh(10));
    }

    #[test]
    fn single_failure_does_not_dethrone_primary() {
        let mut s = selector(0);
        s.observe(DohGroup::Foreign, F0, Some(50));
        s.observe(DohGroup::Foreign, F1, Some(60));
        s.refresh(0);
        // 主用失败一次：仍保留。
        s.observe(DohGroup::Foreign, F0, None);
        s.observe(DohGroup::Foreign, F1, Some(60));
        assert!(!s.refresh(100));
        assert_eq!(s.endpoints().foreign[0], F0);
    }

    #[test]
    fn two_failures_swap_to_backup_bypassing_dwell() {
        let mut s = selector(0);
        s.observe(DohGroup::Foreign, F0, Some(50));
        s.observe(DohGroup::Foreign, F1, Some(60));
        s.refresh(0);
        // 主用连续两次失败：即使远未到驻留/限次窗口也恢复性切换。
        s.observe(DohGroup::Foreign, F0, None);
        s.observe(DohGroup::Foreign, F1, Some(60));
        s.refresh(100);
        s.observe(DohGroup::Foreign, F0, None);
        s.observe(DohGroup::Foreign, F1, Some(60));
        assert!(s.refresh(200));
        assert_eq!(s.endpoints().foreign[0], F1);
        assert!(s
            .status()
            .foreign
            .unwrap()
            .last_switch_reason
            .contains("失败"));
    }

    #[test]
    fn success_restores_eligibility() {
        let mut s = selector(0);
        // 先落地一次（首次 refresh 必返回 true）。
        s.observe(DohGroup::Foreign, F0, Some(50));
        s.observe(DohGroup::Foreign, F1, Some(60));
        assert!(s.refresh(0));
        // 候选池全部连续失败 → 不换（全坏），标注降级。
        for url in [F0, F1, F2, F3] {
            s.observe(DohGroup::Foreign, url, None);
            s.observe(DohGroup::Foreign, url, None);
        }
        assert!(!s.refresh(100));
        assert!(s.status().foreign.unwrap().degraded);
        // 主用成功一次恢复资格。
        s.observe(DohGroup::Foreign, F0, Some(40));
        assert!(!s.refresh(200));
        assert!(!s.status().foreign.unwrap().degraded);
    }

    #[test]
    fn optimization_needs_threshold_dwell_and_rate() {
        let mut s = selector(0);
        s.observe(DohGroup::Foreign, F0, Some(300));
        s.observe(DohGroup::Foreign, F1, Some(100));
        s.refresh(0);
        // 备用快 66% 且快 200ms，但驻留不足 → 不换。
        s.observe(DohGroup::Foreign, F0, Some(300));
        s.observe(DohGroup::Foreign, F1, Some(100));
        assert!(!s.refresh(60));
        // 驻留够了但 6h 限次未到（last_switch=0）→ 不换。
        assert!(!s.refresh(DWELL_SECS + 1));
        // 限次窗口过后 → 换。
        assert!(s.refresh(SWITCH_WINDOW_SECS + DWELL_SECS + 1));
        assert_eq!(s.endpoints().foreign[0], F1);
    }

    #[test]
    fn pool_uses_fastest_alternative_and_switches_to_it_on_failure() {
        let mut s = selector(0);
        // 主用 100ms；备选里 F2 最快（40ms），F1/F3 更慢。
        s.observe(DohGroup::Foreign, F0, Some(100));
        s.observe(DohGroup::Foreign, F1, Some(180));
        s.observe(DohGroup::Foreign, F2, Some(40));
        s.observe(DohGroup::Foreign, F3, Some(120));
        s.refresh(0);
        let endpoints = s.endpoints().foreign;
        assert_eq!(endpoints[0], F0);
        assert_eq!(endpoints[1], F2, "备应取池内最快可用候选");
        // 主用连续失败：切到池内最优备选（F2），而不是固定第二项。
        s.observe(DohGroup::Foreign, F0, None);
        s.refresh(100);
        s.observe(DohGroup::Foreign, F0, None);
        assert!(s.refresh(200));
        assert_eq!(s.endpoints().foreign[0], F2);
    }

    /// 真机链路（默认忽略）：国内候选池从本机直连均应有有效应答。
    /// `cargo test -p vane-core-manager doh::tests::probe_public_cn -- --ignored`
    #[tokio::test]
    #[ignore = "需要外网访问真实 DoH，手动在真机运行"]
    async fn probe_public_cn() {
        let client = reqwest::Client::new();
        for url in CN_CANDIDATES {
            // 首次冷启动偶发一次连接失败（DNS/TLS 预热），重试一次再判定。
            if probe(&client, url).await.is_none() {
                assert!(
                    probe(&client, url).await.is_some(),
                    "真实 DoH 探测失败：{url}"
                );
            }
        }
    }

    #[test]
    fn small_latency_gain_does_not_switch() {
        let mut s = selector(0);
        s.observe(DohGroup::Foreign, F0, Some(200));
        s.observe(DohGroup::Foreign, F1, Some(150));
        s.refresh(0);
        // 只快 25%（<30%）且差 50ms（<100）→ 即使窗口都满足也不换。
        s.observe(DohGroup::Foreign, F0, Some(200));
        s.observe(DohGroup::Foreign, F1, Some(150));
        assert!(!s.refresh(SWITCH_WINDOW_SECS + DWELL_SECS + 1));
        assert_eq!(s.endpoints().foreign[0], F0);
    }
}

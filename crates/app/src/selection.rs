//! 节点选路：手动指定 / 自动最低延迟，以及连接前对少量候选的现场测速。
//!
//! 选路只需要「id、是否可用、延迟、协议」，不需要凭据。因此算法写成对
//! [`Candidate`] 泛型：同样的逻辑既能跑在完整记录（`NodeRecord`，已水合）上，
//! 也能跑在元数据摘要（`NodeSummary`，零钥匙串访问）上——两者结果必须一致，
//! 由 `tests/selection.rs` 的差分用例守着。

use serde::{Deserialize, Serialize};
use vane_config_ir::ProtocolKind;
use vane_storage::models::NodeRecord;
use vane_storage::nodes::NodeSummary;
use vane_storage::{settings::SettingsRepository, Database};

#[derive(Debug, Serialize, Deserialize)]
pub struct Selection {
    pub mode: String,
    pub node_id: Option<i64>,
}
impl Selection {
    pub fn validate(&self) -> Result<(), String> {
        match self.mode.as_str() {
            "auto" => Ok(()),
            "manual" if self.node_id.is_some_and(|id| id > 0) => Ok(()),
            "manual" => Err("请选择手动节点".into()),
            _ => Err("未知节点选择模式".into()),
        }
    }
}
pub fn load(db: &Database) -> Result<Selection, String> {
    let selection = match SettingsRepository::new(db)
        .get("proxy.selection")
        .map_err(|e| e.to_string())?
    {
        Some(json) => serde_json::from_str(&json).map_err(|e| format!("节点选择配置无效: {e}"))?,
        None => Selection {
            mode: "auto".into(),
            node_id: None,
        },
    };
    selection.validate()?;
    Ok(selection)
}
pub fn save(db: &Database, selection: &Selection) -> Result<(), String> {
    selection.validate()?;
    SettingsRepository::new(db)
        .set(
            "proxy.selection",
            &serde_json::to_string(selection).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())
}

/// 选路所需的最小面。
///
/// `protocol()` 返回 `Option`：库里协议文本识别不了时不能 panic，也不能当成
/// 「支持」——统一按「不支持」过滤掉，让编译器强制每个调用点处理这一支。
pub(crate) trait Candidate {
    fn id(&self) -> i64;
    fn alive(&self) -> bool;
    fn latency_ms(&self) -> Option<u32>;
    fn protocol(&self) -> Option<ProtocolKind>;
    fn server(&self) -> &str;
    fn port(&self) -> u16;
    /// 所属订阅：候选池按订阅配额取样，避免池里全是同一份订阅。
    fn subscription_id(&self) -> Option<i64>;
    /// 现场测速结果写回。只在内存里，落库由调用方决定。
    fn set_latency(&mut self, latency_ms: u32);
    /// 最近一次主动探测失败（`probed_at` 在窗口内且没有延迟）。
    /// 订阅刷新后的探测会写 `probed_at`，据此把失败节点排在候选末尾或排除。
    fn recently_failed(&self) -> bool {
        false
    }
}

/// 订阅刷新探测失败后的排除窗口。
///
/// 与 `node_health` 的 30 分钟熔断互补：这里依据数据库里的 `probed_at`，
/// 跨进程/跨重启仍然有效；`node_health` 只覆盖进程内连续失败。
pub(crate) const RECENT_FAILURE_WINDOW_SECS: i64 = 30 * 60;

/// 摘要是否在近期主动探测中失败。
pub(crate) fn recently_failed(summary: &NodeSummary) -> bool {
    let now = vane_core_manager::scheduler::unix_now();
    summary.latency_ms.is_none()
        && summary
            .probed_at
            .is_some_and(|at| now.saturating_sub(at) < RECENT_FAILURE_WINDOW_SECS)
}

impl Candidate for NodeSummary {
    fn id(&self) -> i64 {
        self.id
    }
    fn alive(&self) -> bool {
        self.alive
    }
    fn latency_ms(&self) -> Option<u32> {
        self.latency_ms
    }
    fn protocol(&self) -> Option<ProtocolKind> {
        self.protocol_kind
    }
    fn server(&self) -> &str {
        &self.server
    }
    fn port(&self) -> u16 {
        self.port
    }
    fn subscription_id(&self) -> Option<i64> {
        self.subscription_id
    }
    fn set_latency(&mut self, latency_ms: u32) {
        self.latency_ms = Some(latency_ms);
    }
    fn recently_failed(&self) -> bool {
        recently_failed(self)
    }
}

impl Candidate for NodeRecord {
    fn id(&self) -> i64 {
        self.id
    }
    fn alive(&self) -> bool {
        self.alive
    }
    fn latency_ms(&self) -> Option<u32> {
        self.latency_ms
    }
    fn protocol(&self) -> Option<ProtocolKind> {
        Some(self.node.protocol)
    }
    fn server(&self) -> &str {
        &self.node.server
    }
    fn port(&self) -> u16 {
        self.node.port
    }
    fn subscription_id(&self) -> Option<i64> {
        self.subscription_id
    }
    fn set_latency(&mut self, latency_ms: u32) {
        self.latency_ms = Some(latency_ms);
    }
    fn recently_failed(&self) -> bool {
        let now = vane_core_manager::scheduler::unix_now();
        self.latency_ms.is_none()
            && self
                .probed_at
                .is_some_and(|at| now.saturating_sub(at) < RECENT_FAILURE_WINDOW_SECS)
    }
}

/// 该摘要是否具备被探测的最小条件：地址、端口、协议都有效。
///
/// 全量测速的进度分母必须用这个筛选后的数量，否则坏元数据会让进度
/// 永远停在 N-1/N（这些行不探测、也不发进度事件）。
pub(crate) fn probeable(summary: &NodeSummary) -> bool {
    !summary.server.trim().is_empty() && summary.port != 0 && summary.protocol_kind.is_some()
}

/// 只能靠 ICMP 测速的协议（hysteria2 / tuic / wireguard 等）。
fn needs_icmp<T: Candidate>(record: &T) -> bool {
    record
        .protocol()
        .is_some_and(|kind| !vane_core_manager::latency::can_probe_tcp_kind(kind))
}

/// 现场测速里真正测通、且延迟和测前不同的结果。
///
/// 失败的探测会保留原来的缓存，这里不返回：调用方只把变化了的成功结果落库，
/// 不能把「这次没测通」写成清空延迟。
pub(crate) fn fresh_probe_results<T: Candidate>(
    before: &[Option<u32>],
    records: &[T],
    probed: &[usize],
) -> Vec<(usize, u32)> {
    probed
        .iter()
        .filter_map(|&index| {
            let latency = records.get(index)?.latency_ms()?;
            if before.get(index).copied().flatten() == Some(latency) {
                return None;
            }
            Some((index, latency))
        })
        .collect()
}

/// 自动选路的排序键：已知延迟的按延迟升序，未知延迟的排最后。
///
/// 注意这个顺序**只决定「谁先被测」**，不决定「谁被选」：未测过的节点
/// （尤其是只能靠 ICMP 测速的 UDP 协议）靠 `warm_candidates` 的保底名额
/// 拿到测速机会，否则它们会永远排在最后、永远测不到、永远选不上。
fn rank<T: Candidate>(record: &T) -> (u8, u8, u32, i64) {
    // 最近主动探测失败的排最后；其次才是「延迟未知」。
    let failed = u8::from(record.recently_failed());
    match record.latency_ms() {
        Some(ms) => (failed, 0, ms, record.id()),
        None => (failed, 1, 0, record.id()),
    }
}

/// 候选池大小（当前节点 + 7 个候选 = 8）。
///
/// 2026-12 的 7 天真实日志：4 节点池耗尽 7 次，每次都要热加载一份新池；
/// 而连接计时的 hydration 阶段是 0–1ms（凭据已被读穿缓存），小池并没有
/// 省下可观测的时间。扩到 8 后，170 个节点里进入过候选池的比例从约 2%
/// 提升到约 5%，优先降低「池耗尽 → 热加载 → 再换线」的 churn。
pub(crate) const POOL_SIZE: usize = 8;

/// 同一份订阅在池里最多占几个名额。
///
/// 机场常见的形态是「一份订阅几十个节点、另一份备用」。不设配额的话，
/// 延迟最低的 4 个往往来自同一份订阅，那份订阅一挂，整个池同时失效。
const MAX_PER_SUBSCRIPTION: usize = 2;

/// 选出候选池：最佳节点排最前（当前），后跟延迟次低的候选。
///
/// 手动模式只返回单个节点（用户明确指定，不自动扩池）。
///
/// 两条取样偏好（都只影响「谁进池」，不影响「选谁当当前节点」）：
/// - **同入口主机分散**：优先让池里的成员来自不同 `server`。机场常见同入口
///   多端口/多协议，不分散的话池里 4 个可能是同一台机器，故障时等于没有备选。
/// - **同订阅配额**：一份订阅最多 2 个，避免整池绑定在一份订阅上。
///
/// 两条都只是**偏好**，不是硬约束：填不满时按「先放宽订阅配额、再放宽主机分散」
/// 的顺序补位。硬去掉重会走向两个相反的坑——只按 `server:port` 去重时同机多端口
/// 会占满整池；只按 `server` 去重时「全部线路挂同一个域名、靠 SNI/path 区分」的
/// 机场会被压成 1 个节点，池子直接没有备选。
pub(crate) fn choose_pool<'a, T: Candidate>(
    selection: &Selection,
    records: &'a [T],
    supports: impl Fn(ProtocolKind) -> bool,
    preferred: Option<i64>,
    exclude: &[i64],
) -> Result<Vec<&'a T>, String> {
    if selection.mode == "manual" {
        let single = choose(selection, records, &supports, preferred, exclude)?;
        return Ok(vec![single]);
    }
    // 先选最佳节点（含 preferred 优先）
    let best = choose(selection, records, &supports, preferred, exclude)?;
    let best_id = best.id();
    let mut pool = vec![best];
    // 再按 rank 顺序补候选，排除已选与 exclude
    let mut ranked: Vec<&T> = records
        .iter()
        .filter(|r| {
            r.alive()
                && r.id() != best_id
                && !exclude.contains(&r.id())
                && r.protocol().is_some_and(&supports)
                && !r.recently_failed()
        })
        .collect();
    ranked.sort_by_key(|r| rank(*r));

    let mut hosts = std::collections::HashSet::new();
    let mut per_sub: std::collections::HashMap<Option<i64>, usize> =
        std::collections::HashMap::new();
    if let Some(first) = pool.first() {
        hosts.insert(host_key(*first));
        *per_sub.entry(first.subscription_id()).or_insert(0) += 1;
    }
    // 两轮放宽的候选：第一轮被订阅配额挡下，第二轮被主机分散挡下。
    let mut deferred_quota: Vec<&T> = Vec::new();
    let mut deferred_host: Vec<&T> = Vec::new();
    for r in ranked {
        if pool.len() >= POOL_SIZE {
            break;
        }
        if hosts.contains(&host_key(r)) {
            deferred_host.push(r);
            continue;
        }
        // 订阅配额只约束「来自订阅的节点」；手动导入的节点（None）不受限，
        // 否则所有手动节点会被当成同一份订阅、池里最多 2 个。
        let quota = per_sub.get(&r.subscription_id()).copied().unwrap_or(0);
        if r.subscription_id().is_some() && quota >= MAX_PER_SUBSCRIPTION {
            deferred_quota.push(r);
            continue;
        }
        hosts.insert(host_key(r));
        *per_sub.entry(r.subscription_id()).or_insert(0) += 1;
        pool.push(r);
    }
    // 配额限制导致池没填满：先放宽订阅配额（主机分散仍然保留）。
    for r in deferred_quota {
        if pool.len() >= POOL_SIZE {
            break;
        }
        if hosts.contains(&host_key(r)) {
            deferred_host.push(r);
            continue;
        }
        hosts.insert(host_key(r));
        *per_sub.entry(r.subscription_id()).or_insert(0) += 1;
        pool.push(r);
    }
    // 仍然没填满：最后放宽主机分散。宁可池里有同机多端口，也不能只剩 1–2 个
    // 候选——那等于故障时没有备选（本轮「候选全失败」的直接来源之一）。
    for r in deferred_host {
        if pool.len() >= POOL_SIZE {
            break;
        }
        pool.push(r);
    }
    Ok(pool)
}

/// 池分散用的入口键：只取主机名。
///
/// 不看端口，是因为机场同一台机器常用多端口/多协议对外；把它们当成不同备选，
/// 那一台机器挂掉时整个池会同时失效。
fn host_key<T: Candidate>(record: &T) -> String {
    record.server().trim().to_ascii_lowercase()
}

/// `preferred` 优先使用仍有效的指定节点（切换路由时保持当前节点）。
/// `exclude` 用于自动模式跳过刚刚入口失败的节点与凭据缺失的节点。
pub(crate) fn choose<'a, T: Candidate>(
    selection: &Selection,
    records: &'a [T],
    supports: impl Fn(ProtocolKind) -> bool,
    preferred: Option<i64>,
    exclude: &[i64],
) -> Result<&'a T, String> {
    selection.validate()?;
    if selection.mode == "manual" {
        let record = records
            .iter()
            .find(|r| Some(r.id()) == selection.node_id && r.alive())
            .ok_or("手动节点已删除或不再有效，请重新选择节点")?;
        if !record.protocol().is_some_and(&supports) {
            return Err("当前内核不支持手动选择节点的协议".into());
        }
        return Ok(record);
    }
    if let Some(id) = preferred {
        if !exclude.contains(&id) {
            if let Some(record) = records.iter().find(|r| r.id() == id && r.alive()) {
                if record.protocol().is_some_and(&supports) && !record.recently_failed() {
                    return Ok(record);
                }
            }
        }
    }
    records
        .iter()
        // UDP 传输协议走 ICMP 测速；尚未测得延迟的仍可参与选择（排最后）
        .filter(|r| {
            r.alive()
                && !exclude.contains(&r.id())
                && r.protocol().is_some_and(&supports)
                && (r.latency_ms().is_some()
                    || r.protocol().is_some_and(|kind| {
                        // UDP 传输协议的延迟只能靠 ICMP，未知时仍应参与选择。
                        !vane_core_manager::latency::can_probe_tcp_kind(kind)
                    }))
        })
        .min_by_key(|r| rank(*r))
        .ok_or_else(|| "没有当前内核支持且可用的节点，请检查网络或切换手动模式".into())
}

/// 首批现场测速的并发上限，按缓存延迟排序并保留当前节点。
pub(crate) const LIVE_PROBE_LIMIT: usize = 6;
const CONNECT_PROBE_MAX_ATTEMPTS: usize = LIVE_PROBE_LIMIT * 3;
/// 连接路径的测速超时：2 秒还不通的节点不配叫「快」。
pub(crate) const CONNECT_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// 整轮现场测速的硬超时，保留已取得结果及其余节点的缓存。
pub(crate) const CONNECT_PROBE_TOTAL_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(10);

/// 对最快的少量候选现场测速并写回内存。
///
/// 返回已完成探测的下标（供日志/断言）。探测失败的候选保留原缓存延迟：
/// 瞬时失败不该丢掉已知值，也不该让自动模式因为「延迟未知」而拒绝连接。
pub(crate) async fn warm_candidates<T: Candidate>(
    records: &mut [T],
    preferred: Option<i64>,
) -> Result<Vec<usize>, String> {
    warm_candidates_with_probe(
        records,
        preferred,
        CONNECT_PROBE_MAX_ATTEMPTS,
        CONNECT_PROBE_TOTAL_TIMEOUT,
        |server, port, kind| async move {
            if vane_core_manager::latency::can_probe_tcp_kind(kind) {
                vane_core_manager::latency::tcp_ping_timeout(&server, port, CONNECT_PROBE_TIMEOUT)
                    .await
                    .ok()
            } else {
                vane_core_manager::latency::icmp_ping(&server).await.ok()
            }
        },
    )
    .await
}

async fn warm_candidates_with_probe<T, P, F>(
    records: &mut [T],
    preferred: Option<i64>,
    max_attempts: usize,
    total_timeout: std::time::Duration,
    mut probe: P,
) -> Result<Vec<usize>, String>
where
    T: Candidate,
    P: FnMut(String, u16, ProtocolKind) -> F,
    F: std::future::Future<Output = Option<u32>> + Send + 'static,
{
    let mut candidates: Vec<usize> = (0..records.len())
        .filter(|&pos| records[pos].alive() && records[pos].protocol().is_some())
        .collect();
    candidates.sort_by_key(|&index| rank(&records[index]));
    let first_batch_len = candidates.len().min(LIVE_PROBE_LIMIT).min(max_attempts);
    if first_batch_len == 0 {
        return Ok(Vec::new());
    }
    // 首批 = 已知延迟里最好的若干个 + 一个未测过的 UDP 名额。
    //
    // hysteria2 / tuic / wireguard 只能靠 ICMP 拿延迟。没测过就会被 rank 排到最后，
    // 永远进不了首批。名额只看 UDP：前面有一个没测过的 TCP，不能把 UDP 继续挡在外面。
    // 测通的结果由调用方落库，下一轮这个节点自己有延迟，名额让给别的未测 UDP。
    let mut head: Vec<usize> = candidates[..first_batch_len].to_vec();
    let mut rest: Vec<usize> = candidates[first_batch_len..].to_vec();
    // preferred 保底进首批（放在最后一位，保证一定被探测）。
    if let Some(id) = preferred {
        if let Some(index) = head.iter().position(|&pos| records[pos].id() == id) {
            let pos = head.remove(index);
            head.push(pos);
        } else if let Some(index) = rest.iter().position(|&pos| records[pos].id() == id) {
            let pos = rest.remove(index);
            if let Some(displaced) = head.pop() {
                rest.insert(0, displaced);
            }
            head.push(pos);
        }
    }
    // 保底名额只留给「没测过的 UDP 协议」。
    //
    // 不能看「首批里有没有任意未测节点」：一个没测过的 TCP 排在前面，
    // 就会把 hysteria2 / tuic / wireguard 继续挡在首批外面。TCP 还能靠以后的
    // 扩探或全量测速拿到延迟，UDP 没有这条路。
    let reserve = 1;
    let head_has_unprobed_udp = head
        .iter()
        .any(|&pos| records[pos].latency_ms().is_none() && needs_icmp(&records[pos]));
    if !head_has_unprobed_udp {
        let mut unprobed_udp: Vec<usize> = rest
            .iter()
            .copied()
            .filter(|&pos| records[pos].latency_ms().is_none() && needs_icmp(&records[pos]))
            .collect();
        unprobed_udp.sort_by_key(|&pos| records[pos].id());
        for pos in unprobed_udp.into_iter().take(reserve) {
            // 只替换已测过、且不是 preferred 的位置。
            let Some(slot) = head.iter().rposition(|&slot| {
                records[slot].latency_ms().is_some() && preferred != Some(records[slot].id())
            }) else {
                break;
            };
            let displaced = head[slot];
            head[slot] = pos;
            rest.insert(0, displaced);
        }
    }
    let candidates: Vec<usize> = head.into_iter().chain(rest).collect();

    let mut probed = Vec::new();
    let work = async {
        let mut tasks = tokio::task::JoinSet::new();
        let mut succeeded = false;
        for (attempt, &pos) in candidates.iter().take(max_attempts).enumerate() {
            let record = &records[pos];
            let kind = record.protocol().expect("candidate protocol was filtered");
            let pending = probe(record.server().to_string(), record.port(), kind);
            tasks.spawn(async move { (pos, pending.await) });
            // 首批并发，扩探逐个进行，首个成功即停止。
            if attempt + 1 < first_batch_len {
                continue;
            }
            while let Some(joined) = tasks.join_next().await {
                let (pos, latency) = joined.map_err(|e| format!("自动选择测速任务失败: {e}"))?;
                probed.push(pos);
                if let Some(latency) = latency {
                    records[pos].set_latency(latency);
                    succeeded = true;
                }
            }
            if succeeded {
                break;
            }
        }
        Ok::<(), String>(())
    };
    if let Ok(result) = tokio::time::timeout(total_timeout, work).await {
        result?;
    }
    Ok(probed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vane_config_ir::ProxyNode;

    fn record(id: i64, latency: Option<u32>, alive: bool) -> NodeRecord {
        NodeRecord {
            id,
            subscription_id: None,
            fingerprint: id.to_string(),
            node: ProxyNode {
                port: 443,
                ..Default::default()
            },
            latency_ms: latency,
            probed_at: latency.map(|_| 0),
            alive,
        }
    }

    fn summary(id: i64, latency: Option<u32>, alive: bool) -> NodeSummary {
        NodeSummary {
            id,
            subscription_id: None,
            fingerprint: id.to_string(),
            name: format!("n{id}"),
            protocol: "trojan".into(),
            protocol_kind: Some(ProtocolKind::Trojan),
            server: format!("1.1.1.{id}"),
            port: 443,
            latency_ms: latency,
            probed_at: latency.map(|_| 0),
            alive,
        }
    }

    fn auto() -> Selection {
        Selection {
            mode: "auto".into(),
            node_id: None,
        }
    }

    #[test]
    fn automatic_filters_and_selects_lowest_latency() {
        let records = vec![
            record(1, None, true),
            record(2, Some(1), false),
            record(3, Some(40), true),
            record(4, Some(10), true),
        ];
        assert_eq!(
            choose(&auto(), &records, |_| true, None, &[]).unwrap().id,
            4
        );
        assert!(choose(&auto(), &records, |_| false, None, &[]).is_err());
    }

    #[test]
    fn manual_never_silently_falls_back() {
        let records = vec![record(1, None, true), record(2, Some(1), false)];
        let mut selection = Selection {
            mode: "manual".into(),
            node_id: Some(1),
        };
        assert_eq!(
            choose(&selection, &records, |_| true, None, &[])
                .unwrap()
                .id,
            1
        );
        assert!(choose(&selection, &records, |_| false, None, &[]).is_err());
        selection.node_id = Some(2);
        assert!(choose(&selection, &records, |_| true, None, &[]).is_err());
    }

    #[test]
    fn preferred_node_wins_and_excluded_node_is_skipped() {
        let records = vec![record(4, Some(10), true), record(9, Some(80), true)];
        assert_eq!(
            choose(&auto(), &records, |_| true, Some(9), &[])
                .unwrap()
                .id,
            9
        );
        assert_eq!(
            choose(&auto(), &records, |_| true, Some(4), &[4])
                .unwrap()
                .id,
            9
        );
        assert!(choose(&auto(), &records, |_| true, None, &[4, 9]).is_err());
    }

    #[test]
    fn udp_node_without_latency_is_still_selectable() {
        // hysteria/wireguard 等 UDP 协议无法 TCP 测速，延迟为空但应可被自动选中
        let mut wg = record(7, None, true);
        wg.node.protocol = ProtocolKind::WireGuard;
        let records = vec![wg];
        assert_eq!(
            choose(&auto(), &records, |_| true, None, &[]).unwrap().id,
            7
        );
    }

    #[test]
    fn unknown_protocol_is_treated_as_unsupported() {
        let mut records = vec![summary(1, Some(5), true)];
        records[0].protocol_kind = None;
        assert!(choose(&auto(), &records, |_| true, None, &[]).is_err());
    }

    /// 行为等价的核心证据：同一份数据，摘要与完整记录必须选出同一个节点。
    #[test]
    fn summaries_and_records_pick_the_same_node() {
        let rows = [
            (1, None, true, ProtocolKind::Trojan),
            (2, Some(1), false, ProtocolKind::Trojan),
            (3, Some(40), true, ProtocolKind::Vmess),
            (4, Some(10), true, ProtocolKind::WireGuard),
        ];
        let records: Vec<NodeRecord> = rows
            .iter()
            .map(|&(id, latency, alive, protocol)| {
                let mut record = record(id, latency, alive);
                record.node.protocol = protocol;
                record
            })
            .collect();
        let summaries: Vec<NodeSummary> = rows
            .iter()
            .map(|&(id, latency, alive, protocol)| {
                let mut summary = summary(id, latency, alive);
                summary.protocol_kind = Some(protocol);
                summary
            })
            .collect();

        for (mode, node_id, preferred, exclude) in [
            ("auto", None, None, vec![]),
            ("auto", None, Some(3), vec![]),
            ("auto", None, Some(4), vec![4]),
            ("auto", None, None, vec![4]),
            ("manual", Some(3), None, vec![]),
            ("manual", Some(2), None, vec![]),
        ] {
            let selection = Selection {
                mode: mode.into(),
                node_id,
            };
            let by_record = choose(&selection, &records, |_| true, preferred, &exclude);
            let by_summary = choose(&selection, &summaries, |_| true, preferred, &exclude);
            assert_eq!(
                by_record.as_ref().map(|r| r.id()).ok(),
                by_summary.as_ref().map(|r| r.id()).ok(),
                "mode={mode} preferred={preferred:?} exclude={exclude:?}"
            );
        }
    }

    #[tokio::test]
    async fn warm_candidates_prefers_lowest_latency_and_keeps_preferred() {
        let mut records = vec![
            summary(1, Some(200), true),
            summary(2, Some(10), true),
            summary(3, Some(30), true),
            summary(4, Some(30), true),
            summary(5, Some(50), true),
            summary(6, Some(60), true),
            summary(7, Some(70), true),
        ];
        let mut calls = Vec::new();
        let probed = warm_candidates_with_probe(
            &mut records,
            Some(1),
            CONNECT_PROBE_MAX_ATTEMPTS,
            CONNECT_PROBE_TOTAL_TIMEOUT,
            |server, _, _| {
                let latency = (server == "1.1.1.2").then_some(10);
                calls.push(server);
                std::future::ready(latency)
            },
        )
        .await
        .unwrap();
        assert_eq!(probed.len(), LIVE_PROBE_LIMIT);
        assert_eq!(calls, [2, 3, 4, 5, 6, 1].map(|id| format!("1.1.1.{id}")));
        assert!(probed.contains(&0), "preferred 节点必须保底参与测速");
        assert_eq!(records[0].latency_ms, Some(200));
        assert_eq!(records[1].latency_ms, Some(10));
        assert_eq!(
            choose(&auto(), &records, |_| true, Some(1), &[])
                .unwrap()
                .id,
            1
        );
    }

    #[tokio::test]
    async fn warm_candidates_expands_after_first_six_fail() {
        let mut records: Vec<_> = (1..=10).map(|id| summary(id, None, true)).collect();
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(LIVE_PROBE_LIMIT));
        let mut calls = Vec::new();
        let mut probed = warm_candidates_with_probe(
            &mut records,
            None,
            CONNECT_PROBE_MAX_ATTEMPTS,
            CONNECT_PROBE_TOTAL_TIMEOUT,
            |server, _, _| {
                let latency = (server == "1.1.1.7").then_some(12);
                calls.push(server);
                let initial = calls.len() <= LIVE_PROBE_LIMIT;
                let barrier = barrier.clone();
                async move {
                    if initial {
                        barrier.wait().await;
                    }
                    latency
                }
            },
        )
        .await
        .unwrap();
        probed.sort_unstable();
        assert_eq!(probed, (0..7).collect::<Vec<_>>());
        assert_eq!(
            calls,
            (1..=7).map(|id| format!("1.1.1.{id}")).collect::<Vec<_>>()
        );
        assert!(records[..6].iter().all(|r| r.latency_ms.is_none()));
        assert_eq!(
            choose(&auto(), &records, |_| true, None, &[]).unwrap().id,
            7
        );
    }

    #[tokio::test]
    async fn warm_candidates_stops_at_attempt_budget_without_faking_success() {
        let mut records: Vec<_> = (1..=40).map(|id| summary(id, None, true)).collect();
        let mut calls = 0;
        let mut probed = warm_candidates_with_probe(
            &mut records,
            None,
            CONNECT_PROBE_MAX_ATTEMPTS,
            CONNECT_PROBE_TOTAL_TIMEOUT,
            |_, _, _| {
                calls += 1;
                std::future::ready(None)
            },
        )
        .await
        .unwrap();
        probed.sort_unstable();
        assert_eq!(calls, CONNECT_PROBE_MAX_ATTEMPTS);
        assert_eq!(probed, (0..CONNECT_PROBE_MAX_ATTEMPTS).collect::<Vec<_>>());
        assert!(records.iter().all(|r| r.latency_ms.is_none()));
        assert!(choose(&auto(), &records, |_| true, None, &[]).is_err());
    }

    #[tokio::test]
    async fn warm_candidates_expands_past_cached_failures_and_preserves_cache() {
        let mut records: Vec<_> = (1..=8)
            .map(|id| summary(id, (id <= 6).then_some(10), true))
            .collect();
        let probed = warm_candidates_with_probe(
            &mut records,
            Some(8),
            CONNECT_PROBE_MAX_ATTEMPTS,
            CONNECT_PROBE_TOTAL_TIMEOUT,
            |server, _, _| std::future::ready((server == "1.1.1.7").then_some(20)),
        )
        .await
        .unwrap();
        assert_eq!(probed.len(), 8);
        assert!(probed.contains(&5), "被 preferred 挤出的候选仍应参与扩探");
        assert!(records[..6].iter().all(|r| r.latency_ms == Some(10)));
        assert_eq!(records[6].latency_ms, Some(20));
        assert_eq!(records[7].latency_ms, None);
    }

    #[tokio::test]
    async fn warm_candidates_skips_dead_and_unknown_even_when_preferred() {
        for preferred in [Some(1), Some(2)] {
            let mut records: Vec<_> = (1..=9).map(|id| summary(id, None, true)).collect();
            records[0].alive = false;
            records[0].latency_ms = Some(1);
            records[1].protocol_kind = None;
            records[1].latency_ms = Some(2);
            let mut calls = Vec::new();
            let probed = warm_candidates_with_probe(
                &mut records,
                preferred,
                CONNECT_PROBE_MAX_ATTEMPTS,
                CONNECT_PROBE_TOTAL_TIMEOUT,
                |server, _, kind| {
                    assert_eq!(kind, ProtocolKind::Trojan);
                    let latency = (server == "1.1.1.9").then_some(15);
                    calls.push(server);
                    std::future::ready(latency)
                },
            )
            .await
            .unwrap();
            assert_eq!(probed.len(), 7);
            assert_eq!(
                calls,
                (3..=9).map(|id| format!("1.1.1.{id}")).collect::<Vec<_>>()
            );
            assert_eq!(records[0].latency_ms, Some(1));
            assert_eq!(records[1].latency_ms, Some(2));
            assert_eq!(
                choose(&auto(), &records, |_| true, preferred, &[])
                    .unwrap()
                    .id,
                9
            );
        }
    }

    #[tokio::test]
    async fn warm_candidates_preserves_udp_fallback_and_still_expands() {
        for seventh_latency in [None, Some(15)] {
            let mut records: Vec<_> = (1..=7).map(|id| summary(id, None, true)).collect();
            records[0].protocol_kind = Some(ProtocolKind::WireGuard);
            let probed = warm_candidates_with_probe(
                &mut records,
                None,
                CONNECT_PROBE_MAX_ATTEMPTS,
                CONNECT_PROBE_TOTAL_TIMEOUT,
                |server, _, _| {
                    std::future::ready(if server == "1.1.1.7" {
                        seventh_latency
                    } else {
                        None
                    })
                },
            )
            .await
            .unwrap();
            assert_eq!(probed.len(), 7);
            assert_eq!(records[0].latency_ms, None);
            let expected = if seventh_latency.is_some() { 7 } else { 1 };
            assert_eq!(
                choose(&auto(), &records, |_| true, None, &[]).unwrap().id,
                expected
            );
        }
    }

    /// 未测过的 UDP 节点必须进首批：否则它们永远拿不到延迟、永远选不到。
    #[tokio::test]
    async fn warm_candidates_reserves_slots_for_unprobed_udp_nodes() {
        // 前 6 个是已测过的 TCP 节点，后 2 个是没测过的 hysteria2。
        let mut records: Vec<_> = (1..=8)
            .map(|id| summary(id, (id <= 6).then_some(10), true))
            .collect();
        for record in records.iter_mut().skip(6) {
            record.protocol_kind = Some(ProtocolKind::Hysteria2);
        }
        let mut calls = Vec::new();
        let probed = warm_candidates_with_probe(
            &mut records,
            None,
            CONNECT_PROBE_MAX_ATTEMPTS,
            CONNECT_PROBE_TOTAL_TIMEOUT,
            |server, _, _| {
                calls.push(server.clone());
                let latency = (server == "1.1.1.7").then_some(15);
                std::future::ready(latency)
            },
        )
        .await
        .unwrap();
        assert!(
            calls.iter().any(|server| server == "1.1.1.7"),
            "未测过的 UDP 节点必须进首批: {calls:?}"
        );
        assert!(probed.contains(&6), "UDP 节点必须被探测: {probed:?}");
        assert_eq!(records[6].latency_ms, Some(15));
        assert_eq!(
            choose(&auto(), &records, |_| true, None, &[]).unwrap().id,
            1,
            "10ms 的 TCP 节点仍应胜出（保底只影响测速机会，不影响择优）"
        );
    }

    /// 首批里已经有未测的 TCP，也不能把未测的 UDP 继续挡在外面。
    #[tokio::test]
    async fn warm_candidates_reserves_udp_even_when_tcp_is_unprobed() {
        let mut records: Vec<_> = (1..=8)
            .map(|id| summary(id, (id <= 5).then_some(10), true))
            .collect();
        records[6].protocol_kind = Some(ProtocolKind::Hysteria2);
        records[7].protocol_kind = Some(ProtocolKind::Hysteria2);
        let mut calls = Vec::new();
        let probed = warm_candidates_with_probe(
            &mut records,
            None,
            CONNECT_PROBE_MAX_ATTEMPTS,
            CONNECT_PROBE_TOTAL_TIMEOUT,
            |server, _, _| {
                calls.push(server.clone());
                std::future::ready(Some(20))
            },
        )
        .await
        .unwrap();
        assert!(
            calls.iter().any(|server| server == "1.1.1.7"),
            "未测 TCP 不能占掉 UDP 的保底名额: {calls:?}"
        );
        assert!(probed.contains(&6));
    }

    #[test]
    fn fresh_probe_results_keep_failures_and_unchanged_cache() {
        let before = vec![Some(10), None, Some(30)];
        let records = vec![
            summary(1, Some(10), true),
            summary(2, Some(20), true),
            summary(3, None, true),
        ];
        assert_eq!(
            fresh_probe_results(&before, &records, &[0, 1, 2]),
            vec![(1, 20)],
            "没变化的缓存和测失败的节点都不该落库"
        );
    }

    #[tokio::test]
    async fn warm_candidates_total_timeout_keeps_completed_results() {
        let mut records: Vec<_> = (1..=8).map(|id| summary(id, Some(50), true)).collect();
        let mut calls = 0;
        let probed = warm_candidates_with_probe(
            &mut records,
            None,
            CONNECT_PROBE_MAX_ATTEMPTS,
            std::time::Duration::from_millis(20),
            |server, _, _| {
                calls += 1;
                async move {
                    if server == "1.1.1.1" {
                        Some(8)
                    } else {
                        std::future::pending().await
                    }
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(calls, LIVE_PROBE_LIMIT);
        assert_eq!(probed, vec![0]);
        assert_eq!(records[0].latency_ms, Some(8));
        assert!(records[1..].iter().all(|r| r.latency_ms == Some(50)));
    }

    #[tokio::test]
    async fn warm_candidates_total_timeout_stops_expansion() {
        let mut records: Vec<_> = (1..=20).map(|id| summary(id, None, true)).collect();
        let mut calls = 0;
        let probed = warm_candidates_with_probe(
            &mut records,
            None,
            CONNECT_PROBE_MAX_ATTEMPTS,
            std::time::Duration::from_millis(20),
            |_, _, _| {
                calls += 1;
                let initial = calls <= LIVE_PROBE_LIMIT;
                async move {
                    if initial {
                        None
                    } else {
                        std::future::pending().await
                    }
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(calls, LIVE_PROBE_LIMIT + 1);
        assert_eq!(probed.len(), LIVE_PROBE_LIMIT);
        assert!(records.iter().all(|r| r.latency_ms.is_none()));
    }

    #[test]
    fn recently_failed_node_is_excluded_from_pool() {
        let now = vane_core_manager::scheduler::unix_now();
        let records = vec![
            summary(1, Some(50), true),
            NodeSummary {
                latency_ms: None,
                probed_at: Some(now),
                ..summary(2, None, true)
            },
            NodeSummary {
                latency_ms: None,
                probed_at: Some(now - RECENT_FAILURE_WINDOW_SECS - 1),
                ..summary(3, None, true)
            },
        ];
        assert_eq!(
            choose(&auto(), &records, |_| true, None, &[]).unwrap().id,
            1
        );
        let pool = choose_pool(&auto(), &records, |_| true, None, &[]).unwrap();
        let ids: Vec<_> = pool.iter().map(|r| r.id).collect();
        assert!(ids.contains(&3), "失败窗口已过的节点仍可参与: {ids:?}");
        assert!(
            !ids.contains(&2),
            "近期探测失败的节点不得进入候选池: {ids:?}"
        );
    }

    #[test]
    fn pool_still_fills_when_every_node_shares_one_host() {
        // 机场常见形态：全部线路挂在同一个域名上，靠 SNI / path 区分。
        // 按主机硬去重会把池压成 1 个节点——故障时没有任何备选，
        // 于是换线会直接报「候选池已耗尽」。
        let mut records: Vec<NodeSummary> = (1..=10)
            .map(|id| summary(id, Some(id as u32 * 10), true))
            .collect();
        for record in records.iter_mut() {
            record.protocol_kind = Some(ProtocolKind::Trojan);
            record.server = "edge.example.com".into();
            record.port = 10_000 + record.id as u16;
        }
        let pool = choose_pool(&auto(), &records, |_| true, None, &[]).unwrap();
        assert_eq!(pool.len(), POOL_SIZE, "同一个入口主机也要把池填满");
        assert_eq!(pool[0].id, 1, "当前节点仍是延迟最低的");
    }

    #[test]
    fn pool_prefers_distinct_hosts_before_same_host_ports() {
        // 同主机同端口的另一条线路（不同 SNI / path）应让位给不同主机的候选：
        // 整池绑在同一台机器上，机器一挂就是全池失效。
        let mut records: Vec<NodeSummary> = (1..=6)
            .map(|id| summary(id, Some(id as u32 * 10), true))
            .collect();
        for record in records.iter_mut() {
            record.protocol_kind = Some(ProtocolKind::Trojan);
        }
        records[1].server = records[0].server.clone();
        records[1].port = records[0].port;

        let pool = choose_pool(&auto(), &records, |_| true, None, &[]).unwrap();
        let ids: Vec<i64> = pool.iter().map(|r| r.id).collect();
        assert_eq!(ids.first(), Some(&1), "当前节点仍是延迟最低的");
        assert_eq!(
            ids.last(),
            Some(&2),
            "同主机同端口的候选应排到最后: {ids:?}"
        );
        assert_eq!(pool.len(), records.len(), "池没填满时所有可用节点都保留");
    }

    #[test]
    fn selection_persists() {
        let db = Database::open(":memory:").unwrap();
        assert_eq!(load(&db).unwrap().mode, "auto");
        save(
            &db,
            &Selection {
                mode: "manual".into(),
                node_id: Some(42),
            },
        )
        .unwrap();
        assert_eq!(load(&db).unwrap().node_id, Some(42));
        assert!(Selection {
            mode: "manual".into(),
            node_id: None
        }
        .validate()
        .is_err());
    }

    #[test]
    fn broken_metadata_is_not_counted_as_probeable() {
        assert!(probeable(&summary(1, Some(10), true)));
        assert!(!probeable(&NodeSummary {
            server: "   ".into(),
            ..summary(2, Some(10), true)
        }));
        assert!(!probeable(&NodeSummary {
            port: 0,
            ..summary(3, Some(10), true)
        }));
        assert!(!probeable(&NodeSummary {
            protocol_kind: None,
            ..summary(4, Some(10), true)
        }));
    }

    #[test]
    fn pool_has_current_first_then_candidates_by_latency() {
        let mut records: Vec<NodeSummary> = (1..=8)
            .map(|id| summary(id, Some(id as u32 * 10), true))
            .collect();
        for r in &mut records {
            r.protocol_kind = Some(ProtocolKind::Trojan);
        }
        let pool = choose_pool(&auto(), &records, |_| true, None, &[]).unwrap();
        assert_eq!(pool.len(), POOL_SIZE);
        // 最佳节点排最前，候选按延迟升序。
        let ids: Vec<i64> = pool.iter().map(|r| r.id).collect();
        assert_eq!(ids, (1..=8).collect::<Vec<_>>());
    }

    #[test]
    fn pool_manual_mode_returns_single_node() {
        let mut records = vec![summary(1, Some(10), true), summary(2, Some(20), true)];
        for r in &mut records {
            r.protocol_kind = Some(ProtocolKind::Trojan);
        }
        let sel = Selection {
            mode: "manual".into(),
            node_id: Some(2),
        };
        let pool = choose_pool(&sel, &records, |_| true, None, &[]).unwrap();
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].id, 2);
    }

    #[test]
    fn pool_prefers_host_dispersion_then_relaxes_subscription_quota() {
        // 10 个节点：1–3 是同一台服务器的不同端口，1–6 来自订阅 1，7–10 来自订阅 2。
        let mut records: Vec<NodeSummary> = (1..=10)
            .map(|id| summary(id, Some(id as u32 * 10), true))
            .collect();
        for record in records.iter_mut() {
            record.protocol_kind = Some(ProtocolKind::Trojan);
            record.subscription_id = Some(1);
        }
        records[1].server = records[0].server.clone();
        records[2].server = records[0].server.clone();
        for record in records.iter_mut().skip(6) {
            record.subscription_id = Some(2);
        }

        let pool = choose_pool(&auto(), &records, |_| true, None, &[]).unwrap();
        let ids: Vec<i64> = pool.iter().map(|r| r.id).collect();
        assert_eq!(ids[0], 1, "当前节点仍是延迟最低的");
        assert_eq!(
            ids[..4].iter().filter(|id| **id <= 6).count(),
            2,
            "首轮按订阅配额取样: {ids:?}"
        );
        assert_eq!(
            ids[..4].iter().filter(|id| **id >= 7).count(),
            2,
            "另一份订阅也应有 2 个: {ids:?}"
        );
        let servers: Vec<&str> = pool.iter().map(|r| r.server.as_str()).collect();
        let mut unique = servers.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(
            unique.len(),
            servers.len(),
            "同服务器只能留一个: {servers:?}"
        );
        assert!(
            !ids.contains(&2) && !ids.contains(&3),
            "同主机同端口的候选应让位给不同主机: {ids:?}"
        );
        assert_eq!(pool.len(), POOL_SIZE);
    }

    #[test]
    fn pool_relaxes_subscription_quota_when_needed() {
        // 全部来自同一份订阅、但服务器各不相同：配额 2 会让池只剩 2 个，
        // 那等于没有备选，所以要放宽配额把池填满（服务器去重仍然保留）。
        let mut records: Vec<NodeSummary> = (1..=10)
            .map(|id| summary(id, Some(id as u32 * 10), true))
            .collect();
        for record in records.iter_mut() {
            record.protocol_kind = Some(ProtocolKind::Trojan);
            record.subscription_id = Some(7);
        }
        let pool = choose_pool(&auto(), &records, |_| true, None, &[]).unwrap();
        assert_eq!(pool.len(), POOL_SIZE, "同一订阅但服务器不同时，池仍应填满");
    }
}

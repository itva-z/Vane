//! 订阅编排（设计文档 §6.1）：刷新、批量添加、删除/禁用后的换线处置。
//!
//! 删除订阅与禁用订阅共享同一套「节点消失 → 降级选路 → 换线/停机」流程
//! （[`super::proxy::failover_away_from_nodes`]），本模块只负责各自的库操作与文案。

use crate::error::{CommandError, CommandResult};
use crate::state::AppState;
use serde::Serialize;
use vane_core_manager::subscription_manager;
use vane_storage::nodes::NodeRepository;
use vane_storage::subscriptions::SubscriptionRepository;

use super::proxy::{failover_away_from_nodes, reload_config, FailoverAway};

#[derive(Serialize)]
pub struct SubscriptionDto {
    pub id: i64,
    pub name: String,
    pub url: String,
    pub user_agent: Option<String>,
    pub update_interval_min: i64,
    /// 手动启用/禁用（禁用后不参与定时自动更新）。
    pub enabled: bool,
    /// 下载订阅内容时是否经本地代理。
    pub via_proxy: bool,
    pub last_updated_at: Option<i64>,
    /// 连续拉取失败次数（成功一次即清零）。
    pub consecutive_failures: i64,
    /// 最近一次失败时间（Unix 秒）。
    pub last_failure_at: Option<i64>,
    /// 最近一次失败原因（已脱敏、截断）。
    pub last_error: Option<String>,
    /// 失败退避结束时间（Unix 秒）：到点前不再自动更新；None = 不在退避期。
    pub next_attempt_at: Option<i64>,
    pub upload_bytes: u64,
    pub download_bytes: u64,
    pub total_bytes: u64,
    pub expire_at: Option<i64>,
    /// 订阅配置的使用方式：rewrite（应用重写）/ passthrough（原样透传）。
    pub clash_mode: String,
    /// 订阅自带的策略组数量（0 = 该订阅没有策略组）。
    pub clash_groups: usize,
    /// 订阅自带的规则条数。
    pub clash_rules: usize,
    /// 订阅声明的规则集数量（内容需另行下载，本应用只透传数量）。
    pub clash_providers: usize,
    /// 依赖规则集的规则条数（`RULE-SET` / `SUB-RULE`）。
    /// 原样模式下这些规则会被剔除——不透传 `rule-providers` 内核就起不来。
    pub clash_ruleset_rules: usize,
}

#[derive(Serialize)]
pub struct RefreshReportDto {
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    pub parse_errors: Vec<String>,
    /// 本次实际是否经代理下载。
    pub via_proxy: bool,
    /// 回退说明（代理不可用改直连时给出）。
    pub note: Option<String>,
    /// 订阅自带的策略组数量。
    pub clash_groups: usize,
    /// 订阅自带的规则条数。
    pub clash_rules: usize,
    /// 订阅声明的规则集数量。
    pub clash_providers: usize,
}

pub fn to_sub_dto(s: vane_storage::SubscriptionRecord) -> SubscriptionDto {
    // 退避窗口要在字段被移走之前算（借的是整条记录）。
    let next_attempt_at = vane_core_manager::scheduler::next_attempt_at(&s);
    // 策略组/规则条数：库里存的是原文，这里只数条数（界面要的是「有多少」）。
    let clash_groups = s
        .clash_groups
        .as_deref()
        .and_then(|text| serde_json::from_str::<Vec<serde_json::Value>>(text).ok())
        .map(|groups| groups.len())
        .unwrap_or(0);
    let clash_rules = s
        .clash_rules
        .as_deref()
        .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
        .unwrap_or(0);
    // 依赖规则集（rule-providers）的规则条数：原样模式不透传规则集定义，
    // 这些规则会在生成配置时被剔除，界面必须提前告诉用户「有多少条不生效」。
    let clash_ruleset_rules = s
        .clash_rules
        .as_deref()
        .map(vane_config_ir::enhance::count_rule_set_rules)
        .unwrap_or(0);
    SubscriptionDto {
        id: s.id,
        name: s.name,
        url: s.url,
        user_agent: s.user_agent,
        update_interval_min: s.update_interval_min,
        enabled: s.enabled,
        via_proxy: s.via_proxy,
        last_updated_at: s.last_updated_at,
        consecutive_failures: s.consecutive_failures,
        last_failure_at: s.last_failure_at,
        last_error: s.last_error,
        next_attempt_at,
        upload_bytes: s.upload_bytes,
        download_bytes: s.download_bytes,
        total_bytes: s.total_bytes,
        expire_at: s.expire_at,
        clash_mode: s.clash_mode,
        clash_groups,
        clash_rules,
        clash_providers: s.clash_providers.max(0) as usize,
        clash_ruleset_rules,
    }
}

pub fn list_subscriptions_inner(state: &AppState) -> Result<Vec<SubscriptionDto>, String> {
    SubscriptionRepository::new(&state.db)
        .list()
        .map_err(|e| e.to_string())
        .map(|v| v.into_iter().map(to_sub_dto).collect())
}

pub fn add_subscription_inner(
    state: &AppState,
    name: &str,
    url: &str,
    user_agent: Option<&str>,
    update_interval_min: i64,
    via_proxy: bool,
) -> CommandResult<i64> {
    if url.is_empty() {
        return Err(CommandError::new("INVALID_INPUT", "订阅 URL 不能为空"));
    }
    SubscriptionRepository::new(&state.db)
        .insert(name, url, user_agent, update_interval_min, via_proxy)
        .map_err(|e| CommandError::internal("保存订阅失败", e))
}

/// 编辑订阅：改名称/地址/UA/更新间隔/下载路线。
///
/// 只改这几个字段：
/// - 启停状态不动（卡片上的独立开关）；
/// - 失败计数清零（用户显式改过，多半是在修问题，不该继续背退避）；
/// - 节点不动：改完地址后由刷新流程统一作废旧线路、换入新线路。
pub fn update_subscription_inner(
    state: &AppState,
    id: i64,
    name: &str,
    url: &str,
    user_agent: Option<&str>,
    update_interval_min: i64,
    via_proxy: bool,
) -> CommandResult<i64> {
    let url = url.trim();
    if url.is_empty() {
        return Err(CommandError::new("INVALID_INPUT", "订阅 URL 不能为空"));
    }
    let repo = SubscriptionRepository::new(&state.db);
    if repo
        .get(id)
        .map_err(|e| CommandError::internal("读取订阅失败", e))?
        .is_none()
    {
        return Err(CommandError::new(
            "SUBSCRIPTION_NOT_FOUND",
            format!("订阅不存在: {id}"),
        ));
    }
    // 地址冲突先查出来：唯一约束的报错没法直接展示给用户。
    if repo
        .url_taken(url, id)
        .map_err(|e| CommandError::internal("检查订阅地址失败", e))?
    {
        return Err(CommandError::new(
            "SUBSCRIPTION_URL_CONFLICT",
            "该订阅地址已被其它订阅使用",
        ));
    }
    let user_agent = user_agent.map(str::trim).filter(|value| !value.is_empty());
    repo.update(id, name, url, user_agent, update_interval_min, via_proxy)
        .map_err(|e| CommandError::internal("保存订阅失败", e))?;
    Ok(id)
}

/// 切换订阅的配置使用方式（rewrite / passthrough）。
///
/// - `rewrite`（默认）：应用自己生成策略组与分流规则。订阅自带的策略组/规则**不生效**，
///   界面上会明确写出这一点（避免用户以为「导入 Clash 订阅就等于用上了它的规则」）。
/// - `passthrough`：订阅自带的策略组与规则原样写进内核配置。
///
/// 切换后若代理正在运行，立即热加载新配置（不断流）。
pub(crate) async fn set_clash_mode_inner(
    state: &AppState,
    id: i64,
    mode: &str,
) -> CommandResult<String> {
    let repo = SubscriptionRepository::new(&state.db);
    let record = repo
        .get(id)
        .map_err(|e| CommandError::internal("读取订阅失败", e))?
        .ok_or_else(|| CommandError::new("SUBSCRIPTION_NOT_FOUND", format!("订阅不存在: {id}")))?;
    repo.set_clash_mode(id, mode.trim())
        .map_err(|e| CommandError::new("INVALID_INPUT", format!("{e:#}")))?;

    let label = if record.clash_mode == "passthrough" {
        "已切回「应用重写」"
    } else {
        "已切到「订阅原样」"
    };
    // 正在连接时立即生效：配置变了却要用户手动重连，是最常见的「设置没反应」。
    let plan = state.active_plan.lock().await.clone();
    if plan.is_some() {
        let _lifecycle = state.lifecycle.lock().await;
        if let Err(error) = reload_config(state).await {
            tracing::warn!(target: "connect", "切换订阅模式后热加载失败: {error}");
            return Ok(format!("{label}；但热加载失败，请重新连接：{error}"));
        }
        return Ok(format!("{label}，已热加载（连接未中断）"));
    }
    Ok(format!("{label}，下次连接生效"))
}

/// 删除订阅：级联删节点行、清理 Keyring 凭据；当前线路属于该订阅时立即换线，
/// 没有可用线路则停止代理。
pub(crate) async fn delete_subscription_inner(state: &AppState, id: i64) -> Result<(), String> {
    let removed = SubscriptionRepository::new(&state.db)
        .delete(id)
        .map_err(|e| e.to_string())?;

    // 数据库级联只删节点行；凭据需要显式清理——但仅当该指纹已无任何行引用
    // （同一节点可能同时属于其它订阅），否则会连带删掉别人的凭据。
    let nodes = NodeRepository::new(&state.db, &*state.secrets);
    for fingerprint in &removed.fingerprints {
        if let Err(error) = nodes.purge_if_unreferenced_serialized(fingerprint) {
            tracing::warn!("删除订阅后清理节点凭据失败: {error}");
        }
    }
    if removed.ids.is_empty() {
        return Ok(());
    }

    // 手动选择指向被删节点时降级为自动，避免下次连接报「手动节点已删除」。
    demote_manual_selection_if_hidden(state, &removed.ids).await;

    // 正在使用被删订阅的节点：立刻换线；没有可用线路则停止代理。
    if let FailoverAway::Stopped(detail) = failover_away_from_nodes(state, &removed.ids).await {
        tracing::warn!("删除订阅后没有可用线路，代理已停止: {detail}");
    }
    Ok(())
}

/// 启用/禁用订阅。禁用后该订阅的节点立即从节点列表、统计与选路中消失
/// （行保留，重新启用即恢复），也不再参与定时自动更新；若当前线路正属于该订阅，
/// 会立刻换线，没有其它可用线路则停止代理。返回一句可直接展示的结果说明。
pub(crate) async fn set_subscription_enabled_inner(
    state: &AppState,
    id: i64,
    enabled: bool,
) -> Result<String, String> {
    let subs = SubscriptionRepository::new(&state.db);
    let sub = subs
        .get(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("订阅不存在: {id}"))?;
    // 必须在改状态之前取快照：禁用后这些节点就被列表过滤掉了。
    let node_ids = NodeRepository::new(&state.db, &*state.secrets)
        .node_ids_of_subscription(id)
        .map_err(|e| e.to_string())?;
    subs.set_enabled(id, enabled).map_err(|e| e.to_string())?;
    if enabled {
        return Ok(format!("已启用订阅「{}」，线路已回到节点列表", sub.name));
    }

    // 手动选择落在被隐藏的节点上：降级为自动，避免下次连接报「手动节点已删除」。
    let downgraded = demote_manual_selection_if_hidden(state, &node_ids).await;

    match failover_away_from_nodes(state, &node_ids).await {
        FailoverAway::NotActive => Ok(format!(
            "已禁用订阅「{}」，其线路已从列表移除{downgraded}",
            sub.name
        )),
        FailoverAway::Switched(name) => Ok(format!(
            "已禁用订阅「{}」，当前线路已换到 {name}{downgraded}",
            sub.name
        )),
        FailoverAway::Stopped(detail) => Ok(format!(
            "已禁用订阅「{}」{downgraded}；没有其他可用线路，代理已停止：{detail}",
            sub.name
        )),
    }
}

/// 手动选路指向隐藏集合中的节点时降级为自动。
/// 返回降级说明（未降级为空串）。
async fn demote_manual_selection_if_hidden(state: &AppState, hidden: &[i64]) -> String {
    let selection = crate::selection::load(&state.db).ok();
    let manual_hidden = selection.as_ref().is_some_and(|s| {
        s.mode == "manual" && s.node_id.is_some_and(|node_id| hidden.contains(&node_id))
    });
    if !manual_hidden {
        return String::new();
    }
    if let Err(error) = crate::selection::save(
        &state.db,
        &crate::selection::Selection {
            mode: "auto".into(),
            node_id: None,
        },
    ) {
        tracing::warn!("节点消失后降级自动选路失败: {error}");
    }
    "；原手动线路已移除，已改为自动选路".to_string()
}

/// 刷新订阅：拉取线路入库；当前节点被刷新移除时按选路模式自动换线或提示。
pub(crate) async fn refresh_subscription_inner(
    state: &AppState,
    id: i64,
) -> CommandResult<RefreshReportDto> {
    let sub = SubscriptionRepository::new(&state.db)
        .get(id)
        .map_err(|e| CommandError::internal("读取订阅失败", e))?
        .ok_or_else(|| CommandError::new("SUBSCRIPTION_NOT_FOUND", format!("订阅不存在: {id}")))?;
    let route = crate::subscription_route(state, &sub);
    let mut report = match subscription_manager::refresh_subscription(
        &state.db,
        state.secrets.clone(),
        &state.http,
        &sub,
        route,
    )
    .await
    {
        Ok(report) => report,
        Err(error) => {
            let mut failure = CommandError::from_anyhow("SUBSCRIPTION_FETCH_FAILED", &error);
            // 连续失败到阈值后自动更新会退避：告诉用户「别等了 / 手动重试」，
            // 否则界面只报错，用户以为程序在不停重试。
            if let Ok(Some(record)) = SubscriptionRepository::new(&state.db).get(id) {
                let backoff =
                    vane_core_manager::scheduler::failure_backoff_min(record.consecutive_failures);
                if backoff > 0 {
                    failure.hint = Some(format!(
                        "已连续失败 {} 次，{} 分钟内不会自动更新；修复后点「立即更新」可立刻重试",
                        record.consecutive_failures, backoff
                    ));
                }
            }
            return Err(failure);
        }
    };

    // 订阅刷新交互（§4.1）：检测当前节点是否仍存在（按 fingerprint）。
    // 消失时必须 UI 明示「因订阅更新而变更」——出口 IP 在用户不知情下改变是最差体验。
    let plan = state.active_plan.lock().await.clone();
    if let Some(plan) = plan {
        if let Some(node_id) = plan.node_id {
            let still_exists = state
                .db
                .with_conn(|conn| {
                    Ok(conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM nodes WHERE id=?1 AND alive=1)",
                        [node_id],
                        |row| row.get::<_, bool>(0),
                    )?)
                })
                .map_err(|e| CommandError::internal("检查刷新后的节点失败", e))?;
            if !still_exists {
                tracing::warn!(
                    target: "connect",
                    "订阅刷新后当前节点 {} 已消失，需要重新选线",
                    plan.node_name.as_deref().unwrap_or("?")
                );
                let selection = crate::selection::load(&state.db)?;
                let note = if selection.mode == "auto" {
                    use crate::service::failover::{FailoverOutcome, FailoverTrigger};
                    let trigger = FailoverTrigger::subscription_refresh();
                    match crate::service::failover::failover_once(state, &trigger).await {
                        Ok(FailoverOutcome::Switched) => "已自动换到可用线路".to_string(),
                        Ok(FailoverOutcome::Unchanged) => {
                            "当前线路已消失，等待自动换线".to_string()
                        }
                        Ok(FailoverOutcome::Unavailable(error)) => {
                            format!("订阅已更新，但暂时没有可用线路：{error}")
                        }
                        Ok(FailoverOutcome::Exhausted(error)) => {
                            format!("订阅已更新，已扩展候选池仍无可用线路：{error}")
                        }
                        Err(error) => format!("订阅已更新，但自动换线未完成：{error}"),
                    }
                } else {
                    "当前手动线路已从订阅移除，请重新选择线路".to_string()
                };
                if !note.is_empty() {
                    report.note = Some(match report.note {
                        Some(previous) => format!("{previous}；{note}"),
                        None => note,
                    });
                }
            }
        }
    }

    Ok(RefreshReportDto {
        added: report.added,
        updated: report.updated,
        removed: report.removed,
        parse_errors: report.parse_errors,
        via_proxy: report.via_proxy,
        note: report.note,
        clash_groups: report.clash_groups,
        clash_rules: report.clash_rules,
        clash_providers: report.clash_providers,
    })
}

#[derive(Serialize)]
pub struct SubsBatchReportDto {
    /// 识别到的订阅地址总数。
    pub total: usize,
    /// 成功入库的订阅数（同地址重复添加按更新计）。
    pub added: usize,
    /// 添加后成功拉到线路的订阅数。
    pub refreshed: usize,
    /// 逐条失败原因（识别/入库/拉取）。
    pub failed: Vec<String>,
}

/// 批量添加订阅：从粘贴文本中提取订阅地址（支持多条、base64 包裹、无分隔符拼接），
/// 逐条入库并立即拉取线路。任何一条失败不影响其余。
pub(crate) async fn add_subscriptions_from_text_inner(
    state: &AppState,
    text: &str,
    update_interval_min: i64,
    via_proxy: bool,
) -> CommandResult<SubsBatchReportDto> {
    let replaced = crate::preset_import::expand(text);
    let text = replaced.as_deref().unwrap_or(text);
    let urls = vane_config_ir::subscription::extract_subscription_urls(text);
    if urls.is_empty() {
        return Err(CommandError::new(
            "INVALID_INPUT",
            "未识别到订阅地址：请粘贴 http/https 订阅链接（支持多条、base64 形式）",
        ));
    }
    let repo = SubscriptionRepository::new(&state.db);
    let mut report = SubsBatchReportDto {
        total: urls.len(),
        added: 0,
        refreshed: 0,
        failed: Vec::new(),
    };
    let mut ids = Vec::new();
    for url in &urls {
        let label = host_label(url);
        match repo.insert("", url, None, update_interval_min.clamp(0, 1440), via_proxy) {
            Ok(id) => {
                report.added += 1;
                ids.push((id, label));
            }
            Err(error) => report.failed.push(format!("{label} => {error:#}")),
        }
    }
    // 逐条拉取线路：一条失败不影响其余；解析错误只取前 3 条避免刷屏。
    for (id, label) in &ids {
        match refresh_subscription_inner(state, *id).await {
            Ok(r) => {
                if r.added + r.updated > 0 {
                    report.refreshed += 1;
                }
                for error in r.parse_errors.iter().take(3) {
                    report.failed.push(format!("{label} 解析：{error}"));
                }
            }
            Err(e) => report
                .failed
                .push(format!("{label} 拉取失败：{}", e.message)),
        }
    }
    Ok(report)
}

/// 展示用短标签：URL 的主机名部分（解析失败时退回整个 URL 的前 60 字符）。
fn host_label(url: &str) -> String {
    let after_scheme = url.split("://").nth(1).unwrap_or(url);
    let host = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_scheme);
    let host = host.trim_end_matches('@');
    if host.is_empty() {
        url.chars().take(60).collect()
    } else {
        host.to_string()
    }
}

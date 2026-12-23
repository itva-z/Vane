//! 分流规则编排与热生效（设计文档 §4.4）。
//!
//! 规则变更是「数据库写 + 内核热重启」两步：第二步失败必须回滚第一步，
//! 否则界面显示的规则与内核实际执行的规则不一致。

use crate::state::AppState;
use serde::Serialize;

use super::proxy::{start_single_locked, NodePick};

#[derive(Serialize)]
pub struct RuleDto {
    pub id: i64,
    pub kind: String,
    pub value: String,
    pub target: String,
    pub enabled: bool,
}

/// 读取启用的自建分流规则，翻译成内核配置用的 IR。
/// 单活模式直接写进内核配置（mihomo 语法）。
pub(crate) fn load_custom_rules(db: &vane_storage::Database) -> Vec<vane_config_ir::CustomRule> {
    match vane_storage::rules::RuleRepository::new(db).list() {
        Ok(rules) => rules
            .into_iter()
            .filter(|r| r.enabled)
            .filter_map(|r| {
                let rule = vane_config_ir::CustomRule::parse(&r.kind, &r.value, &r.target);
                if rule.is_none() {
                    tracing::warn!(target: "rules", "跳过无法识别的规则: {} {} -> {}", r.kind, r.value, r.target);
                }
                rule
            })
            .collect(),
        Err(error) => {
            tracing::warn!(target: "rules", "读取自建规则失败: {error:#}");
            Vec::new()
        }
    }
}

/// 连接中重新生成配置并热重启内核（规则变更后调用，保持当前节点）。
/// 未连接时返回 Ok(None)——规则将在下次连接时生效。
pub(crate) async fn restart_current(state: &AppState) -> Result<Option<String>, String> {
    let plan = state.active_plan.lock().await.clone();
    let Some(plan) = plan else {
        return Ok(None);
    };
    start_single_locked(
        state,
        &plan.kernel_ids[0],
        plan.tun,
        plan.routing_mode,
        NodePick {
            probe: false,
            preferred: plan.node_id,
            exclude: Vec::new(),
        },
    )
    .await
    .map(Some)
}

/// 新增规则：校验 → 入库 → 热重启；重启失败回滚数据库。
pub(crate) async fn add_rule_inner(
    state: &AppState,
    kind: &str,
    value: &str,
    target: &str,
) -> Result<i64, String> {
    if !vane_storage::rules::RULE_KINDS.contains(&kind) {
        return Err(format!("未知规则类型: {kind}"));
    }
    // target 必须是三档之一：非法值入库后会被 load_custom_rules 静默跳过，规则永不生效。
    if !matches!(target, "DIRECT" | "PROXY" | "REJECT") {
        return Err(format!(
            "未知规则目标: {target}（仅支持 DIRECT / PROXY / REJECT）"
        ));
    }
    let value = if kind == "final" {
        String::new()
    } else {
        value.trim().to_string()
    };
    if kind != "final" && value.is_empty() {
        return Err("规则值不能为空".into());
    }
    if kind != "final" && value.contains(',') {
        // 逗号会把 mihomo 规则行切错位，导致内核配置解析 fatal。
        return Err("规则值不能包含逗号".into());
    }
    if kind == "ip_cidr" && !vane_core_manager::net_util::valid_cidr(&value) {
        return Err(format!(
            "非法 IP 段: {value}（示例：10.0.0.0/8、2001:db8::/32）"
        ));
    }
    let _lifecycle = state.lifecycle.lock().await;
    let id = vane_storage::rules::RuleRepository::new(&state.db)
        .insert(kind, &value, target)
        .map_err(|e| e.to_string())?;
    match restart_current(state).await {
        Ok(Some(msg)) => {
            tracing::info!("规则已添加并热生效: {msg}");
            Ok(id)
        }
        Ok(None) => Ok(id), // 未连接，下次连接时生效
        Err(error) => match vane_storage::rules::RuleRepository::new(&state.db).delete(id) {
            Ok(()) => Err(format!("{error}；数据库规则已回滚")),
            Err(rollback_error) => Err(format!("{error}；数据库规则回滚失败: {rollback_error:#}")),
        },
    }
}

/// 删除规则：先读旧值用于回滚；禁用的规则删除无需热重启。
pub(crate) async fn delete_rule_inner(state: &AppState, id: i64) -> Result<(), String> {
    let _lifecycle = state.lifecycle.lock().await;
    let repo = vane_storage::rules::RuleRepository::new(&state.db);
    // 先读旧数据用于回滚
    let old = repo.get(id).map_err(|e| e.to_string())?;
    let Some(old) = old else {
        return Err(format!("规则 {id} 不存在"));
    };
    repo.delete(id).map_err(|e| e.to_string())?;
    if !old.enabled {
        return Ok(());
    }
    match restart_current(state).await {
        Ok(_) => Ok(()),
        Err(error) => match repo.restore(&old) {
            Ok(()) => Err(format!("{error}；数据库规则已恢复")),
            Err(rollback_error) => Err(format!("{error}；数据库规则回滚失败: {rollback_error:#}")),
        },
    }
}

/// 启用/禁用规则：开关状态翻转后热重启；失败恢复原开关。
pub(crate) async fn set_rule_enabled_inner(
    state: &AppState,
    id: i64,
    enabled: bool,
) -> Result<(), String> {
    let _lifecycle = state.lifecycle.lock().await;
    let repo = vane_storage::rules::RuleRepository::new(&state.db);
    let old = repo.get(id).map_err(|e| e.to_string())?;
    let Some(old) = old else {
        return Err(format!("规则 {id} 不存在"));
    };
    if old.enabled == enabled {
        return Ok(());
    }
    repo.set_enabled(id, enabled).map_err(|e| e.to_string())?;
    match restart_current(state).await {
        Ok(_) => Ok(()),
        Err(error) => match repo.set_enabled(id, old.enabled) {
            Ok(()) => Err(format!("{error}；数据库规则开关已恢复")),
            Err(rollback_error) => Err(format!(
                "{error}；数据库规则开关回滚失败: {rollback_error:#}"
            )),
        },
    }
}

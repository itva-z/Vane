//! 配置增强：订阅原样模式与偏好开关（IPv6 / 系统代理绕过列表）。
//!
//! 这一组能力对应「把内核配置的部分所有权交还用户」：
//! - **订阅原样模式**：订阅切到 `passthrough` 后，订阅自带的策略组与规则会写进内核配置；
//! - **IPv6 实验开关**：允许内核使用 IPv6 出口，默认关闭。
//!
//! 全局 Merge 片段已从界面移除，不再读取、也不再叠加到生成配置。
//! 本模块只吃 `&AppState` / `&Database`，是 service 层的基础件，
//! 被 [`super::proxy`]（组装 PortPlan）与 [`super::sysproxy`]（默认绕过列表）复用。

use crate::state::AppState;
use vane_config_ir::enhance::ClashPassthrough;

/// IPv6 实验开关。
pub const KEY_IPV6: &str = "network.ipv6";
/// 系统代理绕过列表。
pub const KEY_SYSPROXY_BYPASS: &str = "sysproxy.bypass";
/// AI 网站走非香港节点（默认开启）。
pub const KEY_AI_NON_HK: &str = "route.ai_non_hk";
/// DNS 兼容模式（DoH 不可达时回退明文 DNS，默认关闭）。
pub const KEY_DNS_COMPAT: &str = "network.dns_compat";

// ===== 偏好读取 =====

/// 是否允许内核使用 IPv6（实验开关，默认关闭）。
pub fn ipv6_enabled(db: &vane_storage::Database) -> bool {
    vane_storage::settings::SettingsRepository::new(db)
        .get(KEY_IPV6)
        .ok()
        .flatten()
        .map(|value| value == "1")
        .unwrap_or(false)
}

/// 系统代理绕过列表（默认沿用内置列表）。
pub fn sysproxy_bypass(db: &vane_storage::Database) -> String {
    vane_storage::settings::SettingsRepository::new(db)
        .get(KEY_SYSPROXY_BYPASS)
        .ok()
        .flatten()
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| super::sysproxy::BYPASS.to_string())
}

/// DNS 兼容模式是否开启（默认关闭）。
///
/// 开启后 DoH 列表末尾追加明文 DNS 作为兜底，代价是查询可能被内网/运营商看到，
/// 属于「泄漏相关」的风险开关，必须由用户显式决定。
pub fn dns_compat_enabled(db: &vane_storage::Database) -> bool {
    vane_storage::settings::SettingsRepository::new(db)
        .get(KEY_DNS_COMPAT)
        .ok()
        .flatten()
        .map(|value| value == "1")
        .unwrap_or(false)
}

/// AI 网站是否自动走非香港节点（默认开启；缺键视为开启）。
pub fn ai_non_hk_enabled(db: &vane_storage::Database) -> bool {
    vane_storage::settings::SettingsRepository::new(db)
        .get(KEY_AI_NON_HK)
        .ok()
        .flatten()
        .map(|value| value != "0")
        .unwrap_or(true)
}

// ===== 配置组装 =====

/// 订阅自带的策略组与规则（原样模式用）。
///
/// 只有订阅自己切到 `passthrough` 时才透传；默认（rewrite）模式下应用自己
/// 生成策略组与规则，订阅里的那部分不生效——界面会明确告知用户这一点。
pub fn passthrough_for(
    db: &vane_storage::Database,
    subscription_id: Option<i64>,
) -> Option<ClashPassthrough> {
    let subscription_id = subscription_id?;
    let record = vane_storage::subscriptions::SubscriptionRepository::new(db)
        .get(subscription_id)
        .ok()
        .flatten()?;
    if record.clash_mode != "passthrough" {
        return None;
    }
    let groups = record
        .clash_groups
        .as_deref()
        .and_then(|text| serde_json::from_str::<Vec<serde_json::Value>>(text).ok())
        .unwrap_or_default();
    let rules = record
        .clash_rules
        .as_deref()
        .map(|text| {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if groups.is_empty() && rules.is_empty() {
        return None;
    }
    Some(ClashPassthrough { groups, rules })
}

/// 组装配置增强的来源（订阅原样 / IPv6 / AI 分流 / DNS 兼容）。
pub struct Enhancements {
    pub passthrough: Option<ClashPassthrough>,
    pub ipv6: bool,
    pub ai_non_hk: bool,
    pub dns_compat: bool,
}

/// 按当前状态组装配置增强项。
pub fn build_enhancements(state: &AppState, subscription_id: Option<i64>) -> Enhancements {
    Enhancements {
        passthrough: passthrough_for(&state.db, subscription_id),
        ipv6: ipv6_enabled(&state.db),
        ai_non_hk: ai_non_hk_enabled(&state.db),
        dns_compat: dns_compat_enabled(&state.db),
    }
}

/// 记录一份「内核实际会加载的配置」（凭据已脱敏），供诊断页查看。
pub fn write_runtime_config(state: &AppState, config: &serde_json::Value) {
    let redacted = vane_config_ir::enhance::redact_config(config);
    let text = match serde_yaml::to_string(&redacted) {
        Ok(text) => text,
        Err(error) => {
            tracing::warn!("运行时配置序列化失败: {error}");
            return;
        }
    };
    let path = state.data_dir.join("configs").join("runtime-config.yaml");
    if let Some(parent) = path.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            tracing::warn!("创建配置目录失败: {error}");
            return;
        }
    }
    if let Err(error) = std::fs::write(&path, text) {
        tracing::warn!("写运行时配置失败: {error}");
    }
}

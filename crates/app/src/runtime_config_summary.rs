//! 从脱敏后的运行时 YAML 反解诊断页摘要。
//!
//! 纯解析，不碰 Tauri / `AppState`。从 [`crate::commands::bootstrap`] 抽出，
//! 便于 `tests/` 镜像覆盖对应单元测试。

use serde::Serialize;

/// 从 YAML 反解出来的关键事实。
///
/// 用户真正关心的是「端口是多少、DNS 用什么、规则有多少条」，
/// 而不是在几百行 YAML 里自己翻找；解析失败时给出全空的摘要，
/// 原文仍然可用。
#[derive(Serialize, Default)]
pub struct RuntimeConfigSummary {
    pub mixed_port: Option<u16>,
    pub log_level: Option<String>,
    pub allow_lan: Option<bool>,
    pub dns_mode: Option<String>,
    pub dns_nameservers: Vec<String>,
    pub tun_enabled: Option<bool>,
    pub proxy_count: usize,
    pub group_count: usize,
    pub rule_count: usize,
    pub rule_provider_count: usize,
}

pub(crate) fn summarize_runtime_config(yaml: &str) -> RuntimeConfigSummary {
    let Ok(doc) = serde_yaml::from_str::<serde_json::Value>(yaml) else {
        return RuntimeConfigSummary::default();
    };
    let dns = doc.get("dns");
    RuntimeConfigSummary {
        mixed_port: doc
            .get("mixed-port")
            .and_then(serde_json::Value::as_u64)
            .map(|port| port as u16),
        log_level: doc
            .get("log-level")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        allow_lan: doc.get("allow-lan").and_then(serde_json::Value::as_bool),
        dns_mode: dns
            .and_then(|dns| dns.get("enhanced-mode"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        dns_nameservers: dns
            .and_then(|dns| dns.get("nameserver"))
            .map(nameserver_list)
            .unwrap_or_default(),
        tun_enabled: doc
            .get("tun")
            .and_then(|tun| tun.get("enable"))
            .and_then(serde_json::Value::as_bool),
        proxy_count: array_len(doc.get("proxies")),
        group_count: array_len(doc.get("proxy-groups")),
        rule_count: array_len(doc.get("rules")),
        rule_provider_count: doc
            .get("rule-providers")
            .and_then(serde_json::Value::as_object)
            .map_or(0, |map| map.len()),
    }
}

fn array_len(value: Option<&serde_json::Value>) -> usize {
    value
        .and_then(serde_json::Value::as_array)
        .map_or(0, Vec::len)
}

/// nameserver 既可以是字符串，也可以是 `{ address: ... }` 形式的对象。
fn nameserver_list(value: &serde_json::Value) -> Vec<String> {
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            item.as_str().map(str::to_owned).or_else(|| {
                item.get("address")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::summarize_runtime_config;

    const SAMPLE: &str = concat!(
        "mixed-port: 7890\n",
        "allow-lan: false\n",
        "mode: rule\n",
        "log-level: warning\n",
        "dns:\n",
        "  enable: true\n",
        "  enhanced-mode: fake-ip\n",
        "  nameserver:\n",
        "  - https://1.1.1.1/dns-query\n",
        "  - tls://8.8.4.4:853\n",
        "tun:\n",
        "  enable: true\n",
        "proxies:\n",
        "- name: a\n",
        "  type: ss\n",
        "- name: b\n",
        "  type: ss\n",
        "proxy-groups:\n",
        "- name: PROXY\n",
        "  type: select\n",
        "rules:\n",
        "- MATCH,PROXY\n",
        "rule-providers:\n",
        "  p1: {}\n",
    );

    #[test]
    fn summary_reads_key_facts() {
        let summary = summarize_runtime_config(SAMPLE);
        assert_eq!(summary.mixed_port, Some(7890));
        assert_eq!(summary.log_level.as_deref(), Some("warning"));
        assert_eq!(summary.allow_lan, Some(false));
        assert_eq!(summary.dns_mode.as_deref(), Some("fake-ip"));
        assert_eq!(
            summary.dns_nameservers,
            vec!["https://1.1.1.1/dns-query", "tls://8.8.4.4:853"]
        );
        assert_eq!(summary.tun_enabled, Some(true));
        assert_eq!(summary.proxy_count, 2);
        assert_eq!(summary.group_count, 1);
        assert_eq!(summary.rule_count, 1);
        assert_eq!(summary.rule_provider_count, 1);
    }

    /// 旧版本/手工改坏的 YAML 不能让整张卡片报错：摘要为空，原文仍可看。
    #[test]
    fn summary_tolerates_broken_yaml() {
        let summary = summarize_runtime_config("mixed-port: [");
        assert_eq!(summary.mixed_port, None);
        assert!(summary.dns_nameservers.is_empty());
    }
}

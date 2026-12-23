//! 配置增强：订阅原样透传、全局 Merge 片段与配置脱敏。
//!
//! 这一层是「用户可介入内核配置」的最小实现集：
//! - **订阅原样模式**：把订阅自带的 `proxy-groups` / `rules` 写回内核配置，
//!   补上主流 Clash 客户端都有、而本应用此前会丢弃的那部分语义。
//! - **全局 Merge**：用户写一段 YAML 片段，叠加到生成配置的顶层键上（DNS/TUN 等）。
//! - **脱敏**：把生成配置里的凭据换成占位符，供「运行时配置」面板展示。

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Map, Value};

/// 订阅自带的策略组与规则（透传用）。
#[derive(Debug, Clone, Default)]
pub struct ClashPassthrough {
    /// 订阅自带的 `proxy-groups`（原样保存）。
    pub groups: Vec<Value>,
    /// 订阅自带的 `rules`（原样保存）。
    pub rules: Vec<String>,
}

/// 应用自己掌握、不允许被 Merge 片段覆盖的顶层键。
///
/// 这些键决定「应用与内核怎么对话」（端口、控制器密钥、监听地址）与
/// 「节点从哪来」（proxies / proxy-groups / rules）：让用户覆盖会直接破坏
/// 应用对内核的假设（控制器连不上、策略组引用不存在的节点）。
pub const PROTECTED_KEYS: &[&str] = &[
    "mixed-port",
    "port",
    "socks-port",
    "redir-port",
    "tproxy-port",
    "allow-lan",
    "bind-address",
    "mode",
    "external-controller",
    "secret",
    "proxies",
    "proxy-groups",
    "rules",
    "profile",
    "log-level",
    "geodata-mode",
    "geo-auto-update",
    "ipv6",
];

/// 内置出站名：策略组成员里出现这些名字时不做「节点是否存在」校验。
pub const BUILTIN_PROXIES: &[&str] = &[
    "DIRECT",
    "REJECT",
    "REJECT-DROP",
    "PASS",
    "COMPATIBLE",
    "GLOBAL",
];

/// 把 YAML 片段解析成 JSON 值（供 Merge 使用）。
pub fn parse_yaml_fragment(text: &str) -> Result<Value> {
    if text.trim().is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    let value: Value = serde_yaml::from_str(text).context("片段不是合法的 YAML")?;
    if !value.is_object() {
        return Err(anyhow!("片段必须是一个 YAML 映射（键值对）"));
    }
    Ok(value)
}

/// 深合并：对象递归合并，数组与标量整体替换。
fn merge_into(base: &mut Value, overlay: &Value) {
    match (base, overlay) {
        (Value::Object(base_map), Value::Object(overlay_map)) => {
            for (key, value) in overlay_map {
                match base_map.get_mut(key) {
                    Some(existing) => merge_into(existing, value),
                    None => {
                        base_map.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (base_slot, overlay_value) => *base_slot = overlay_value.clone(),
    }
}

/// 把用户 Merge 片段叠加到生成配置上。
///
/// 受保护的顶层键会被跳过并在返回值里列出（界面据此提示「这些键不会被覆盖」）。
pub fn apply_merge(cfg: &mut Value, merge_yaml: &str) -> Result<Vec<String>> {
    let overlay = parse_yaml_fragment(merge_yaml)?;
    let Value::Object(overlay_map) = &overlay else {
        return Ok(Vec::new());
    };
    let mut skipped = Vec::new();
    for key in overlay_map.keys() {
        if PROTECTED_KEYS.contains(&key.as_str()) {
            skipped.push(key.clone());
        }
    }
    let filtered = Value::Object(
        overlay_map
            .iter()
            .filter(|(key, _)| !PROTECTED_KEYS.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    );
    merge_into(cfg, &filtered);
    Ok(skipped)
}

/// 策略组成员过滤：只保留内核认识的成员（存在的节点、内置出站、同级策略组）。
///
/// 订阅里的策略组可能引用解析失败的节点；直接写进配置会让内核启动失败
/// （unknown proxy），把整个代理连不上的问题暴露给用户。
pub fn filter_group_members(groups: &[Value], known_nodes: &[String]) -> (Vec<Value>, Vec<String>) {
    let group_names: Vec<String> = groups
        .iter()
        .filter_map(|group| group.get("name").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    for group in groups {
        let mut group = group.clone();
        if let Some(members) = group.get_mut("proxies").and_then(Value::as_array_mut) {
            let before = members.len();
            members.retain(|member| {
                let Some(name) = member.as_str() else {
                    return false;
                };
                if BUILTIN_PROXIES.contains(&name)
                    || known_nodes.iter().any(|node| node == name)
                    || group_names.iter().any(|group| group == name)
                {
                    true
                } else {
                    dropped.push(name.to_string());
                    false
                }
            });
            if members.len() != before {
                eprintln!("策略组成员已剔除 {} 个不存在的节点", before - members.len());
            }
        }
        kept.push(group);
    }
    (kept, dropped)
}

/// 规则行里的目标出站改名（最后一个逗号后的字段）。
fn rename_rule_target(rule: &str, renames: &[(String, String)]) -> String {
    let Some((head, target)) = rule.rsplit_once(',') else {
        return rule.to_string();
    };
    for (from, to) in renames {
        if target.trim() == from {
            return format!("{head},{to}");
        }
    }
    rule.to_string()
}

/// 给策略组改名（与订阅里的同名组冲突时用），并同步改写引用。
pub fn rename_groups(groups: &mut [Value], rules: &mut [String], renames: &[(String, String)]) {
    if renames.is_empty() {
        return;
    }
    for group in groups.iter_mut() {
        if let Some(members) = group.get_mut("proxies").and_then(Value::as_array_mut) {
            for member in members.iter_mut() {
                if let Some(name) = member.as_str() {
                    for (from, to) in renames {
                        if name == from {
                            *member = Value::String(to.clone());
                            break;
                        }
                    }
                }
            }
        }
    }
    for rule in rules.iter_mut() {
        *rule = rename_rule_target(rule, renames);
    }
}

/// 把选中节点排到策略组最前（mihomo 默认选组内第一个成员）。
///
/// 只对 `select` 组有意义：`url-test` / `fallback` / `load-balance` 由内核自己挑。
pub fn promote_selected_node(groups: &mut [Value], selected: &str) {
    if selected.is_empty() {
        return;
    }
    for group in groups.iter_mut() {
        let is_select = group
            .get("type")
            .and_then(Value::as_str)
            .map(|kind| kind.eq_ignore_ascii_case("select"))
            .unwrap_or(false);
        if !is_select {
            continue;
        }
        let Some(members) = group.get_mut("proxies").and_then(Value::as_array_mut) else {
            continue;
        };
        let Some(position) = members
            .iter()
            .position(|member| member.as_str() == Some(selected))
        else {
            continue;
        };
        if position == 0 {
            continue;
        }
        let picked = members.remove(position);
        members.insert(0, picked);
    }
}

/// 订阅规则转成内核规则行：过滤空行与注释，保留其余原样。
pub fn sanitize_subscription_rules(rules: &[String]) -> Vec<String> {
    rules
        .iter()
        .map(|rule| rule.trim().to_string())
        .filter(|rule| !rule.is_empty() && !rule.starts_with('#'))
        .collect()
}

/// 依赖规则集定义的规则类型（大小写不敏感）。
///
/// `RULE-SET` 引用 `rule-providers` 里的具名规则集，`SUB-RULE` 引用 `sub-rules`；
/// 两者都要求配置里存在对应定义。本应用不透传 `rule-providers`（见
/// [`crate::subscription`] 的解析侧注释），所以这两类规则必须一起剔除，
/// 否则内核会因「rule-set not found」拒绝启动**整份**配置——用户看到的是
/// 「连不上」，却很难猜到是一条规则缺了定义。
const RULE_SET_KINDS: [&str; 2] = ["RULE-SET", "SUB-RULE"];

/// 这条规则是否依赖规则集定义（`RULE-SET` / `SUB-RULE`）。
///
/// 判定按逗号切分后的第一段做精确比较（trim + 大小写不敏感），不做模糊匹配：
/// 宁可漏判一条规则（内核会拒绝启动，问题可见），也不要误删用户的有效规则。
/// 界面侧统计「有多少条规则会因规则集不支持而失效」也用这个判定，保持一致。
pub fn is_rule_set_rule(rule: &str) -> bool {
    let kind = rule.split(',').next().unwrap_or_default().trim();
    RULE_SET_KINDS
        .iter()
        .any(|known| kind.eq_ignore_ascii_case(known))
}

/// 剔除依赖规则集定义的规则（`RULE-SET` / `SUB-RULE`），返回（保留的规则, 剔除条数）。
pub fn drop_rules_using_rule_sets(rules: Vec<String>) -> (Vec<String>, usize) {
    let mut dropped = 0usize;
    let kept = rules
        .into_iter()
        .filter(|rule| {
            let matched = is_rule_set_rule(rule);
            if matched {
                dropped += 1;
            }
            !matched
        })
        .collect();
    (kept, dropped)
}

/// 统计一段订阅规则原文里有多少条依赖规则集（界面提示用，忽略空行与注释）。
pub fn count_rule_set_rules(rules_text: &str) -> usize {
    rules_text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter(|line| is_rule_set_rule(line))
        .count()
}

/// 剔除「指向已失效出站」的规则。
///
/// 订阅里的规则可能指向某个被删掉的节点、或指向一个成员全被剔除后不存在的策略组；
/// 这类规则会让内核直接报「rule target not found」而拒绝启动——用户看到的是
/// 「连不上」，却很难猜到是一条规则引用了不存在的节点。
///
/// 判定方式保守：把规则按逗号切分，只要有一段**完整等于**失效出站名就丢掉整条规则。
/// 宁可少一条订阅规则，也不能让整份配置起不来。
pub fn drop_rules_targeting(rules: Vec<String>, dead_targets: &[String]) -> Vec<String> {
    if dead_targets.is_empty() {
        return rules;
    }
    rules
        .into_iter()
        .filter(|rule| {
            !rule
                .split(',')
                .any(|field| dead_targets.iter().any(|dead| field.trim() == dead))
        })
        .collect()
}

/// 配置脱敏：把凭据类字段换成占位符，供界面展示运行时配置。
///
/// 只展示结构，不展示能直接连上节点的秘密：配置里含 uuid/密码/私钥明文。
pub fn redact_config(cfg: &Value) -> Value {
    const SENSITIVE_KEYS: &[&str] = &[
        "password",
        "uuid",
        "private-key",
        "public-key",
        // mihomo 生成的 WireGuard PSK 键名是 "preshared-key"（mihomo.rs proxy_value），
        // 不是 YAML 里常见的 "pre-shared-key" 写法——键名错位会导致 PSK 明文漏脱敏。
        "preshared-key",
        "pre-shared-key",
        "auth-str",
        "obfs-password",
        "username",
        "client-fingerprint",
        "short-id",
        "secret",
        "token",
        "client-secret",
    ];
    fn walk(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for (key, child) in map.iter_mut() {
                    if SENSITIVE_KEYS.contains(&key.as_str()) && !child.is_null() {
                        *child = json!("***");
                        continue;
                    }
                    if key == "reality-opts" {
                        if let Some(inner) = child.as_object_mut() {
                            for inner_key in ["public-key", "short-id"] {
                                if let Some(slot) = inner.get_mut(inner_key) {
                                    *slot = json!("***");
                                }
                            }
                        }
                        continue;
                    }
                    walk(child);
                }
            }
            Value::Array(items) => {
                for item in items.iter_mut() {
                    walk(item);
                }
            }
            _ => {}
        }
    }
    let mut cloned = cfg.clone();
    walk(&mut cloned);
    cloned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_skips_protected_keys() {
        let mut cfg = json!({"mixed-port": 7890, "dns": {"enable": true}});
        let skipped = apply_merge(
            &mut cfg,
            "mixed-port: 1080\ndns:\n  nameserver: [1.1.1.1]\nsniffer:\n  enable: true\n",
        )
        .unwrap();
        assert_eq!(skipped, vec!["mixed-port".to_string()]);
        assert_eq!(cfg["mixed-port"], json!(7890), "受保护键不能被覆盖");
        assert_eq!(cfg["dns"]["nameserver"], json!(["1.1.1.1"]));
        assert_eq!(cfg["dns"]["enable"], json!(true), "同键其它字段要保留");
        assert_eq!(cfg["sniffer"]["enable"], json!(true));
    }

    #[test]
    fn merge_rejects_non_mapping_fragment() {
        let mut cfg = json!({});
        assert!(apply_merge(&mut cfg, "- a\n- b\n").is_err());
        assert!(apply_merge(&mut cfg, "a: [1\n").is_err());
        assert!(apply_merge(&mut cfg, "").is_ok());
    }

    #[test]
    fn group_members_filter_unknown_nodes() {
        let groups = vec![json!({
            "name": "节点选择",
            "type": "select",
            "proxies": ["香港 01", "不存在", "DIRECT"],
        })];
        let (kept, dropped) = filter_group_members(&groups, &["香港 01".to_string()]);
        assert_eq!(dropped, vec!["不存在".to_string()]);
        assert_eq!(kept[0]["proxies"], json!(["香港 01", "DIRECT"]));
    }

    #[test]
    fn selected_node_is_promoted_in_select_groups_only() {
        let mut groups = vec![
            json!({"name": "a", "type": "select", "proxies": ["x", "y"]}),
            json!({"name": "b", "type": "url-test", "proxies": ["x", "y"]}),
        ];
        promote_selected_node(&mut groups, "y");
        assert_eq!(groups[0]["proxies"], json!(["y", "x"]));
        assert_eq!(groups[1]["proxies"], json!(["x", "y"]), "自动组不调整");
    }

    #[test]
    fn rename_updates_group_members_and_rule_targets() {
        let mut groups = vec![json!({
            "name": "PROXY",
            "type": "select",
            "proxies": ["DIRECT", "PROXY"],
        })];
        let mut rules = vec!["DOMAIN-SUFFIX,a.com,PROXY".to_string()];
        rename_groups(
            &mut groups,
            &mut rules,
            &[("PROXY".to_string(), "PROXY-1".to_string())],
        );
        assert_eq!(groups[0]["proxies"], json!(["DIRECT", "PROXY-1"]));
        assert_eq!(rules[0], "DOMAIN-SUFFIX,a.com,PROXY-1");
    }

    #[test]
    fn redact_masks_secrets() {
        let cfg = json!({
            "proxies": [{
                "name": "n",
                "password": "p@ss",
                "uuid": "u-u-i-d",
                "reality-opts": {"public-key": "pk", "short-id": "ab"},
                "server": "1.2.3.4",
            }],
            "secret": "controller-secret",
        });
        let redacted = redact_config(&cfg);
        assert_eq!(redacted["proxies"][0]["password"], json!("***"));
        assert_eq!(redacted["proxies"][0]["uuid"], json!("***"));
        assert_eq!(
            redacted["proxies"][0]["reality-opts"]["public-key"],
            json!("***")
        );
        assert_eq!(redacted["secret"], json!("***"));
        assert_eq!(redacted["proxies"][0]["server"], json!("1.2.3.4"));
    }

    #[test]
    fn redact_masks_wireguard_preshared_key() {
        // mihomo 生成 WireGuard 节点时写的是 "preshared-key"（无连字符），
        // 脱敏键表必须覆盖这个拼法，否则 PSK 明文会进运行时配置展示。
        let cfg = json!({
            "proxies": [{
                "name": "wg",
                "type": "wireguard",
                "preshared-key": "PSK-PLAINTEXT",
                "private-key": "PRIV-PLAINTEXT",
            }],
        });
        let redacted = redact_config(&cfg);
        assert_eq!(redacted["proxies"][0]["preshared-key"], json!("***"));
        assert_eq!(redacted["proxies"][0]["private-key"], json!("***"));
    }

    #[test]
    fn sanitize_rules_drops_blanks_and_comments() {
        let rules = vec![
            "  ".to_string(),
            "# comment".to_string(),
            "MATCH,PROXY".to_string(),
        ];
        assert_eq!(sanitize_subscription_rules(&rules), vec!["MATCH,PROXY"]);
    }

    #[test]
    fn rules_pointing_at_dead_targets_are_dropped() {
        let rules = vec![
            "DOMAIN-SUFFIX,a.com,香港 01".to_string(),
            "DOMAIN-SUFFIX,b.com,DIRECT".to_string(),
            "MATCH,香港 01".to_string(),
        ];
        let kept = drop_rules_targeting(rules, &["香港 01".to_string()]);
        assert_eq!(kept, vec!["DOMAIN-SUFFIX,b.com,DIRECT".to_string()]);
        // 没有失效目标时原样返回
        let rules = vec!["MATCH,PROXY".to_string()];
        assert_eq!(drop_rules_targeting(rules.clone(), &[]), rules);
    }

    /// 订阅原样模式的核心修复：rule-providers 不透传，引用它的规则必须剔除。
    /// 否则内核会因「rule-set not found」拒绝启动整份配置。
    #[test]
    fn rules_using_rule_sets_are_dropped_and_counted() {
        let rules = vec![
            "DOMAIN-SUFFIX,corp.example,DIRECT".to_string(),
            "RULE-SET,private,REJECT".to_string(),
            "GEOSITE,openai,PROXY".to_string(),
            "sub-rule,sub1,PROXY".to_string(),
            "  rule-set ,ads,REJECT".to_string(),
            "MATCH,PROXY".to_string(),
        ];
        let (kept, dropped) = drop_rules_using_rule_sets(rules);
        assert_eq!(
            dropped, 3,
            "RULE-SET / SUB-RULE 两种写法、含大小写与空格都要命中"
        );
        assert_eq!(
            kept,
            vec![
                "DOMAIN-SUFFIX,corp.example,DIRECT",
                "GEOSITE,openai,PROXY",
                "MATCH,PROXY",
            ],
            "其余规则顺序不变，MATCH 兜底必须保留"
        );
    }

    #[test]
    fn rules_without_rule_sets_are_untouched() {
        let rules: Vec<String> = vec![
            "DOMAIN-KEYWORD,google,PROXY",
            "IP-CIDR,10.0.0.0/8,DIRECT,no-resolve",
            "MATCH,DIRECT",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let (kept, dropped) = drop_rules_using_rule_sets(rules.clone());
        assert_eq!(dropped, 0);
        assert_eq!(kept, rules, "没有规则集时零剔除、原样返回");
    }

    /// 只有「第一段完全等于」才剔除：误导性的前缀（如 RULE-SET-EXTRA）不能被误删。
    #[test]
    fn rule_set_matching_is_exact_on_first_field() {
        let rules: Vec<String> = vec![
            "RULE-SET-EXTRA,ads,REJECT".to_string(),
            "DOMAIN-SUFFIX,rule-set.example,DIRECT".to_string(),
        ];
        let (kept, dropped) = drop_rules_using_rule_sets(rules.clone());
        assert_eq!(dropped, 0);
        assert_eq!(kept, rules);
    }

    /// 界面提示用的统计口径：与剔除逻辑必须一致，且忽略空行与注释。
    #[test]
    fn count_rule_set_rules_matches_drop_behaviour() {
        let text = "\
# 订阅规则
RULE-SET,private,REJECT
DOMAIN-SUFFIX,a.com,DIRECT

SUB-RULE,sub1,PROXY
GEOSITE,openai,PROXY
MATCH,PROXY
";
        assert_eq!(count_rule_set_rules(text), 2);

        // 与剔除结果同一口径：统计值 == 剔除条数
        let rules: Vec<String> = text.lines().map(str::to_owned).collect();
        let (_, dropped) = drop_rules_using_rule_sets(rules);
        assert_eq!(dropped, count_rule_set_rules(text));

        assert_eq!(count_rule_set_rules(""), 0);
        assert_eq!(count_rule_set_rules("# 只有注释\n"), 0);
    }
}

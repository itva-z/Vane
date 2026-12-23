//! mihomo（Clash.Meta）配置翻译器（设计文档 §4.1：IR → Clash 配置；M2 里程碑）。
//!
//! 输出 JSON（mihomo 兼容 JSON/YAML 配置）；协议覆盖最广（含 SSR）。

use crate::mode::RoutingMode;
use crate::node::*;
use crate::rule::{CustomRule, CustomRuleKind, CustomTarget};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// 生成单个 mihomo proxies 条目（与 subscription.rs 的 Clash 解析字段互为镜像）。
pub fn proxy_value(node: &ProxyNode) -> Result<Value> {
    let mut p = json!({
        "name": node.name,
        "server": node.server,
        "port": node.port,
    });
    let set_sni_tls = |p: &mut Value| {
        if node.insecure {
            p["skip-cert-verify"] = json!(true);
        }
        if let Some(sni) = node.sni.as_deref().filter(|s| !s.is_empty()) {
            p["servername"] = json!(sni);
        }
        if !node.alpn.is_empty() {
            p["alpn"] = json!(node.alpn);
        }
    };
    match node.protocol {
        ProtocolKind::Shadowsocks => {
            p["type"] = json!("ss");
            p["cipher"] = json!(node
                .method
                .clone()
                .ok_or_else(|| anyhow!("ss 节点 [{}] 缺少加密方式", node.name))?);
            p["password"] = json!(node.password.clone().unwrap_or_default());
        }
        ProtocolKind::ShadowsocksR => {
            p["type"] = json!("ssr");
            p["cipher"] = json!(node.method.clone().unwrap_or_default());
            p["password"] = json!(node.password.clone().unwrap_or_default());
            if let Some(v) = &node.ssr_protocol {
                p["protocol"] = json!(v);
            }
            if let Some(v) = &node.ssr_obfs {
                p["obfs"] = json!(v);
            }
            if let Some(v) = &node.ssr_protocol_param {
                p["protocol-param"] = json!(v);
            }
            if let Some(v) = &node.ssr_obfs_param {
                p["obfs-param"] = json!(v);
            }
        }
        ProtocolKind::Vmess => {
            p["type"] = json!("vmess");
            p["uuid"] = json!(node
                .uuid
                .clone()
                .ok_or_else(|| anyhow!("vmess 节点 [{}] 缺少 uuid", node.name))?);
            p["alterId"] = json!(node.alter_id);
            p["cipher"] = json!(node.vmess_security);
            if node.security != Security::None {
                p["tls"] = json!(true);
            }
            set_sni_tls(&mut p);
        }
        ProtocolKind::Vless => {
            p["type"] = json!("vless");
            p["uuid"] = json!(node
                .uuid
                .clone()
                .ok_or_else(|| anyhow!("vless 节点 [{}] 缺少 uuid", node.name))?);
            if let Some(f) = node.flow.as_deref().filter(|s| !s.is_empty()) {
                p["flow"] = json!(f);
            }
            if node.security != Security::None {
                p["tls"] = json!(true);
            }
            set_sni_tls(&mut p);
            if node.security == Security::Reality {
                let r = node
                    .reality
                    .as_ref()
                    .ok_or_else(|| anyhow!("REALITY 节点 [{}] 缺少 reality 参数", node.name))?;
                p["reality-opts"] = json!({"public-key": r.public_key, "short-id": r.short_id});
                p["client-fingerprint"] = json!(r.fingerprint);
            }
        }
        ProtocolKind::Trojan => {
            p["type"] = json!("trojan");
            p["password"] = json!(node
                .password
                .clone()
                .ok_or_else(|| anyhow!("trojan 节点 [{}] 缺少认证凭据", node.name))?);
            set_sni_tls(&mut p);
        }
        ProtocolKind::Hysteria2 => {
            p["type"] = json!("hysteria2");
            p["password"] = json!(node.password.clone().unwrap_or_default());
            set_sni_tls(&mut p);
            if node.obfs_password.is_some() {
                p["obfs"] = json!("salamander");
                p["obfs-password"] = json!(node.obfs_password.clone().unwrap_or_default());
            }
        }
        ProtocolKind::Socks5 => {
            p["type"] = json!("socks5");
            if let Some(u) = node.username.as_deref().filter(|s| !s.is_empty()) {
                p["username"] = json!(u);
            }
            if let Some(pw) = node.password.as_deref().filter(|s| !s.is_empty()) {
                p["password"] = json!(pw);
            }
            if node.security != Security::None {
                p["tls"] = json!(true);
                set_sni_tls(&mut p);
            }
            p["udp"] = json!(true);
        }
        ProtocolKind::AnyTls => {
            p["type"] = json!("anytls");
            p["password"] = json!(node.password.clone().unwrap_or_default());
            set_sni_tls(&mut p);
            p["udp"] = json!(true);
        }
        ProtocolKind::Hysteria => {
            p["type"] = json!("hysteria");
            if let Some(a) = node.password.as_deref().filter(|s| !s.is_empty()) {
                p["auth-str"] = json!(a);
            }
            // hysteria v1 的带宽参数决定拥塞控制，缺失时给保守默认值
            p["up"] = json!(node.up_mbps.unwrap_or(50));
            p["down"] = json!(node.down_mbps.unwrap_or(100));
            if let Some(o) = node.obfs.as_deref().filter(|s| !s.is_empty()) {
                p["obfs"] = json!(o);
            }
            p["protocol"] = json!("udp");
            set_sni_tls(&mut p);
        }
        ProtocolKind::WireGuard => {
            p["type"] = json!("wireguard");
            p["private-key"] = json!(node
                .private_key
                .clone()
                .ok_or_else(|| anyhow!("wireguard 节点 [{}] 缺少 private-key", node.name))?);
            p["public-key"] = json!(node
                .public_key
                .clone()
                .ok_or_else(|| anyhow!("wireguard 节点 [{}] 缺少 public-key", node.name))?);
            if let Some(psk) = node.preshared_key.as_deref().filter(|s| !s.is_empty()) {
                p["preshared-key"] = json!(psk);
            }
            let ipv4 = node.addresses.iter().find(|a| !a.contains(':'));
            let ipv6 = node.addresses.iter().find(|a| a.contains(':'));
            if let Some(v4) = ipv4 {
                p["ip"] = json!(v4);
            }
            if let Some(v6) = ipv6 {
                p["ipv6"] = json!(v6);
            }
            if let Some(mtu) = node.mtu {
                p["mtu"] = json!(mtu);
            }
            if !node.reserved.is_empty() {
                p["reserved"] = json!(node.reserved);
            }
            p["udp"] = json!(true);
        }
        ProtocolKind::Tuic => {
            p["type"] = json!("tuic");
            p["uuid"] = json!(node
                .uuid
                .clone()
                .ok_or_else(|| anyhow!("tuic 节点 [{}] 缺少 uuid", node.name))?);
            p["password"] = json!(node.password.clone().unwrap_or_default());
            set_sni_tls(&mut p);
            if let Some(c) = node.congestion_control.as_deref().filter(|s| !s.is_empty()) {
                p["congestion-controller"] = json!(c);
            }
            if let Some(u) = node.udp_relay_mode.as_deref().filter(|s| !s.is_empty()) {
                p["udp-relay-mode"] = json!(u);
            }
        }
    }
    // 传输层（与 subscription.rs 的 clash_transport 解析互为镜像）
    let tr = &node.transport;
    match tr.kind {
        TransportKind::Ws | TransportKind::HttpUpgrade => {
            p["network"] = json!(if tr.kind == TransportKind::Ws {
                "ws"
            } else {
                "httpupgrade"
            });
            let mut opts = json!({});
            if let Some(path) = &tr.path {
                opts["path"] = json!(path);
            }
            if let Some(h) = &tr.host {
                opts["headers"] = json!({"Host": h});
            }
            let key = if tr.kind == TransportKind::Ws {
                "ws-opts"
            } else {
                "httpupgrade-opts"
            };
            p[key] = opts;
        }
        TransportKind::Grpc => {
            p["network"] = json!("grpc");
            if let Some(s) = &tr.service_name {
                p["grpc-opts"] = json!({"grpc-service-name": s});
            }
        }
        TransportKind::Http1 => {
            p["network"] = json!("http");
            let mut opts = json!({});
            if let Some(path) = &tr.path {
                opts["path"] = json!(path);
            }
            if let Some(h) = &tr.host {
                opts["headers"] = json!({"Host": h});
            }
            p["http-opts"] = opts;
        }
        TransportKind::Http2 => {
            p["network"] = json!("h2");
            let mut opts = json!({});
            if let Some(path) = &tr.path {
                opts["path"] = json!(path);
            }
            if let Some(h) = &tr.host {
                opts["host"] = json!([h]);
            }
            p["h2-opts"] = opts;
        }
        TransportKind::Raw => {}
    }
    Ok(p)
}

/// 生成完整 mihomo 配置（mixed 入站 + PROXY 选择组 + 按路由模式生成的规则）。
///
/// `nodes[0]` 是当前节点（排在 select 组最前面），其余为候选池成员。
/// 单个节点 `proxy_value` 失败只剔除该节点并计数，不失败整份配置；
/// 全部剔除时报错——不静默回退 DIRECT，避免 IP 泄漏。
pub fn generate_config(nodes: &[ProxyNode], ports: &MihomoPorts) -> Result<GenerateOutcome> {
    let mut nodes = nodes.to_vec();
    uniquify_tags(&mut nodes);
    // 逐节点生成 proxies；单个非法只剔除该节点
    let mut proxies = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut skipped = Vec::new();
    for n in &nodes {
        match proxy_value(n) {
            Ok(p) => {
                names.push(n.name.clone());
                proxies.push(p);
            }
            Err(e) => {
                eprintln!("节点 [{}] 配置非法，已从候选池剔除: {e}", n.name);
                skipped.push(n.name.clone());
            }
        }
    }
    if names.is_empty() {
        return Err(anyhow!(
            "当前没有可用线路：所有候选节点的配置都不合法或凭据缺失"
        ));
    }
    // select 组：当前节点排最前（mihomo 默认选第一个），DIRECT 作为手动可选项。
    // interrupt-exist-connections:false —— 切组后已有连接自然结束，长下载不断流。
    let mut group_proxies: Vec<Value> = names.iter().map(|n| json!(n)).collect();
    group_proxies.push(json!("DIRECT"));
    let our_group = json!({
        "name": "PROXY",
        "type": "select",
        "proxies": group_proxies,
        "interrupt-exist-connections": false,
    });
    // AI 网站走非香港节点：全部香港节点时整组会变成空组（内核拒绝启动），
    // 必须在生成端守卫——直接不注入，AI 流量回落到普通 PROXY 分流。
    let ai_enabled = ports.ai_non_hk
        && ports.passthrough.is_none()
        && ports.mode != RoutingMode::Direct
        && names.iter().any(|name| !name_is_hk(name));
    let mut groups = vec![our_group];
    if ai_enabled {
        // 成员 = 非香港节点，顺序即优先级：当前节点非香港时排第一，
        // 让 AI 与 PROXY 同出口；否则用池里第一个非香港节点兜底。
        let mut ai_members: Vec<String> = names
            .iter()
            .filter(|name| !name_is_hk(name))
            .cloned()
            .collect();
        if let Some(current) = names.first() {
            if !name_is_hk(current) {
                if let Some(position) = ai_members.iter().position(|name| name == current) {
                    let picked = ai_members.remove(position);
                    ai_members.insert(0, picked);
                }
            }
        }
        groups.push(ai_group(&ai_members));
    }
    let mut cfg = json!({
        "mixed-port": ports.mixed_port,
        "allow-lan": false,
        "mode": "rule",
        // 内核只记 warning 以上：info 级别会把「每一条 TCP 连接」都写进日志
        // （实测占内核日志的六成、全天日志的三成），而连接明细应用自己已经从
        // /connections 采集并在界面展示，这里重复记录只是把故障信息淹没。
        "log-level": "warning",
        "ipv6": ports.ipv6,
        // 只用随包的 geoip.dat/geosite.dat：避免启动时联网下载 mmdb（实测省 2.4s，且离线可用）
        "geodata-mode": true,
        "geo-auto-update": false,
        "proxies": proxies,
        // Clash/mihomo 语法：策略组必须位于 proxy-groups，混入 proxies 会解析失败。
        // 应用的 PROXY 组必须排在第一个：上层按 proxy-groups[0] 取当前节点。
        "proxy-groups": groups,
        // 内核的 profile 缓存要落盘到 cache.db：
        // - store-selected 是多余的：选中的节点由应用自己持久化，生成配置时排在
        //   策略组第一位（mihomo 默认选第一个），不需要内核再存一份；
        // - store-fake-ip 只在 TUN 模式有意义（内核接管 DNS，浏览器会拿到 fake IP，
        //   映射丢了浏览器缓存的域名就指向错的对象）。系统代理模式下浏览器自己
        //   解析 DNS，用不到 fake-ip 持久化。
        // 有些环境（安全软件拦内核写 AppData）根本写不了 cache.db，每启一次内核
        // 就刷一条 "[CacheFile] can't open cache file" 告警——非 TUN 模式干脆别开。
        "profile": {
            "store-selected": false,
            "store-fake-ip": ports.tun,
        },
        "rules": rules_for(ports.mode, ports.geo_available, &ports.rules, ports.webrtc_mitigate, ports.webrtc_strict, ai_enabled),
    });
    if let (Some(api_port), Some(secret)) = (ports.api_port, ports.api_secret.as_deref()) {
        if !secret.is_empty() {
            cfg["external-controller"] = json!(format!("127.0.0.1:{api_port}"));
            cfg["secret"] = json!(secret);
        }
    }
    // ---- 订阅原样模式：透传订阅自带的策略组与规则 ----
    // 默认（rewrite）模式不会走到这里：应用自己生成策略组与规则。
    let mut rule_set_rules_dropped = 0usize;
    if let Some(passthrough) = &ports.passthrough {
        rule_set_rules_dropped = apply_passthrough(&mut cfg, passthrough, &names, ports);
    }
    apply_smart_tuning(&mut cfg, ports);
    if ports.tun {
        // TUN 模式（设计文档 §7）：mihomo 原生支持，需管理员权限
        let mut tun = json!({
            "enable": true,
            "stack": "mixed",
            "auto-route": true,
            "auto-detect-interface": true,
        });
        if ports.mode == RoutingMode::Smart {
            // 智能模式接管 53 端口，让系统 DNS 也走下面的分流解析。
            tun["dns-hijack"] = json!(["any:53"]);
        }
        if ports.strict_route {
            // SM-4：严格路由由 mihomo 内核强制（Windows 写防火墙规则阻止多宿主 DNS 泄漏）。
            // 默认关闭，可能影响 VirtualBox/其它 VPN 共存，须用户显式开启。
            tun["strict-route"] = json!(true);
        }
        cfg["tun"] = tun;
    }
    // ---- 用户 Merge 片段（DNS/TUN 等）----
    // 放在最后：用户改 DNS 才不会被智能模式的默认 DNS 覆盖回去。
    // 受保护的键（端口/模式/策略组/规则…）仍然不会被覆盖；tun.enable 由应用决定。
    if let Some(merge) = ports
        .merge
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        match crate::enhance::apply_merge(&mut cfg, merge) {
            Ok(skipped) => {
                if !skipped.is_empty() {
                    eprintln!("Merge 片段中的受保护键未生效: {}", skipped.join(", "));
                }
            }
            Err(error) => {
                // Merge 片段写坏了不该让整个代理起不来：退回应用默认配置并留下日志。
                eprintln!("Merge 片段解析失败，本次未应用: {error:#}");
            }
        }
        if let Some(tun) = cfg.get_mut("tun") {
            // TUN 的开关属于应用状态（界面上的开关），Merge 只能改它的参数。
            tun["enable"] = json!(ports.tun);
        }
    }
    Ok(GenerateOutcome {
        config: cfg,
        skipped,
        rule_set_rules_dropped,
    })
}

/// 配置生成结果（§4.1 候选池：单节点非法只剔除，不失败整份配置）。
#[derive(Debug)]
pub struct GenerateOutcome {
    pub config: Value,
    /// 因 proxy_value 失败而被剔除的节点名（诊断/日志用）。
    pub skipped: Vec<String>,
    /// 订阅原样模式下，因 `rule-providers` 不透传而被剔除的
    /// `RULE-SET` / `SUB-RULE` 规则条数（rewrite 模式恒为 0）。
    pub rule_set_rules_dropped: usize,
}

/// 订阅原样模式：把订阅自带的策略组与规则写进配置。
///
/// 步骤：
/// 1. 剔除策略组里指向「本应用没解析出来的节点」的成员（否则内核启动失败）；
/// 2. 订阅里也有 `PROXY` 组时给它改名，保留应用 `PROXY` 的约定（上层按名字取组）；
/// 3. 当前节点排到 `select` 组最前（mihomo 默认选第一个成员）；
/// 4. 规则：局域网直连 → WebRTC 缓解 → 用户自建规则 → 订阅规则 → 兜底。
fn apply_passthrough(
    cfg: &mut Value,
    passthrough: &crate::enhance::ClashPassthrough,
    node_names: &[String],
    ports: &MihomoPorts,
) -> usize {
    let (mut groups, dropped_members) =
        crate::enhance::filter_group_members(&passthrough.groups, node_names);
    let mut rules = crate::enhance::sanitize_subscription_rules(&passthrough.rules);
    // 订阅的 rule-providers 定义不透传，引用它的 RULE-SET / SUB-RULE 规则必须剔除：
    // 内核找不到规则集会拒绝启动整份配置（不是静默忽略），这是「连不上」的常见来源。
    // 剔除条数返回给调用方，供订阅卡片明确告知用户「这些规则没有生效」。
    let (kept_rules, rule_set_rules_dropped) = crate::enhance::drop_rules_using_rule_sets(rules);
    rules = kept_rules;

    // 成员被剔空的策略组直接丢掉：内核不接受没有成员的组，
    // 引用它的规则随后也会被 drop_rules_targeting 一并剔除。
    let mut dead_targets: Vec<String> = dropped_members;
    groups.retain(|group| {
        let empty = group
            .get("proxies")
            .and_then(Value::as_array)
            .map(|members| members.is_empty())
            .unwrap_or(false);
        if empty {
            if let Some(name) = group.get("name").and_then(Value::as_str) {
                dead_targets.push(name.to_string());
            }
        }
        !empty
    });

    // 同名冲突：订阅里的 PROXY 组改名，应用自己的 PROXY 组保持不动。
    let mut renames: Vec<(String, String)> = Vec::new();
    if groups
        .iter()
        .any(|group| group.get("name").and_then(Value::as_str) == Some("PROXY"))
    {
        let mut candidate = "PROXY-2".to_string();
        let mut index = 2;
        while groups
            .iter()
            .any(|group| group.get("name").and_then(Value::as_str) == Some(candidate.as_str()))
        {
            index += 1;
            candidate = format!("PROXY-{index}");
        }
        for group in groups.iter_mut() {
            if group.get("name").and_then(Value::as_str) == Some("PROXY") {
                group["name"] = json!(candidate.clone());
            }
        }
        renames.push(("PROXY".to_string(), candidate));
    }
    crate::enhance::rename_groups(&mut groups, &mut rules, &renames);
    // 指向「被剔除的节点 / 被丢掉的空组」的规则一并丢掉：内核会因为
    // 找不到规则目标而拒绝启动整份配置。
    rules = crate::enhance::drop_rules_targeting(rules, &dead_targets);

    // 当前节点排最前：内核默认选组内第一个成员，这样用户的选线在原样模式下同样生效。
    if let Some(current) = node_names.first() {
        crate::enhance::promote_selected_node(&mut groups, current);
    }

    // 策略组：应用的 PROXY 组保持第一个（上层按 proxy-groups[0] 取当前节点）。
    let mut all_groups: Vec<Value> = Vec::new();
    if let Some(existing) = cfg.get("proxy-groups").and_then(Value::as_array) {
        all_groups.extend(existing.iter().cloned());
    }
    all_groups.extend(groups);
    cfg["proxy-groups"] = Value::Array(all_groups);

    cfg["rules"] = Value::Array(passthrough_rules(
        ports.mode,
        &rules,
        "PROXY",
        &ports.rules,
        ports.webrtc_mitigate,
        ports.webrtc_strict,
    ));
    rule_set_rules_dropped
}

/// 原样模式下的规则列表。
///
/// 与自研规则的差别：订阅规则整段插在用户自建规则之后、兜底之前；
/// 订阅最后一条不是 MATCH 时补一条兜底（否则内核实测找不到出口）。
///
/// 安全边界与 rewrite 路径共用同一套计划原语（`PlannedRule`）：
/// 局域网直连 / `DOMAIN-SUFFIX,local` / WebRTC 缓解 / QUIC 拒绝都来自
/// `rule_plan()` 的同一批构造函数，两个模式不再各自手写端口与顺序。
/// 差异是有意的：原样模式把路由所有权交给订阅——不注入 AI 组、视频域名
/// 与 geosite 分类；兜底目标是订阅策略组（已从 "PROXY" 改名，调用点恒传
/// "PROXY" 作渲染目标）。
fn passthrough_rules(
    mode: RoutingMode,
    subscription_rules: &[String],
    group: &str,
    custom: &[CustomRule],
    webrtc_mitigate: bool,
    webrtc_strict: bool,
) -> Vec<Value> {
    use CustomTarget::{Direct, Proxy, Reject};
    debug_assert_eq!(
        group, "PROXY",
        "订阅同名组在调用点已改名，应用的组保持 PROXY"
    );
    let webrtc_target = |strict: bool| if strict { Reject } else { Proxy };
    let mut plan: Vec<PlannedRule> = Vec::new();
    match mode {
        RoutingMode::Direct => {
            return vec![json!("MATCH,DIRECT")];
        }
        RoutingMode::Global => {
            plan.push(quic_reject_rule());
            if webrtc_mitigate {
                let target = webrtc_target(webrtc_strict);
                for port in [3478u16, 5349, 19302] {
                    plan.push(PlannedRule {
                        label: format!("webrtc:udp/{port}"),
                        matcher: RuleMatch::UdpDstPort(port),
                        target,
                        no_resolve: false,
                    });
                }
            }
            plan.push(PlannedRule {
                label: "final".into(),
                matcher: RuleMatch::Final,
                target: Proxy,
                no_resolve: false,
            });
            let mut out: Vec<Value> = plan.iter().flat_map(plan_to_mihomo_lines).collect();
            // 兜底目标是订阅策略组而不是字面 PROXY —— 全局模式下订阅组名就是出口组。
            if let Some(last) = out.last_mut() {
                *last = json!(format!("MATCH,{group}"));
            }
            return out;
        }
        RoutingMode::Smart => {}
    }
    // 智能：局域网直连 → WebRTC 缓解 → 用户自建规则 → 订阅规则 → 兜底。
    plan.push(PlannedRule {
        label: "domain-suffix:local".into(),
        matcher: RuleMatch::DomainSuffix("local".into()),
        target: Direct,
        no_resolve: false,
    });
    plan.push(PlannedRule {
        label: "ip-cidr:private".into(),
        matcher: RuleMatch::Private,
        target: Direct,
        no_resolve: true,
    });
    if webrtc_mitigate {
        let target = webrtc_target(webrtc_strict);
        for port in [3478u16, 5349, 19302] {
            plan.push(PlannedRule {
                label: format!("webrtc:udp/{port}"),
                matcher: RuleMatch::UdpDstPort(port),
                target,
                no_resolve: false,
            });
        }
    }
    let mut out: Vec<Value> = plan.iter().flat_map(plan_to_mihomo_lines).collect();
    let mut custom_plan: Vec<PlannedRule> = Vec::new();
    push_custom_plan(&mut custom_plan, custom);
    for line in custom_plan.iter().flat_map(plan_to_mihomo_lines) {
        out.push(line);
    }
    for rule in subscription_rules {
        out.push(json!(rule));
    }
    if !subscription_rules
        .iter()
        .any(|rule| rule.trim_start().starts_with("MATCH,"))
    {
        out.push(json!(format!("MATCH,{group}")));
    }
    out
}

#[derive(Debug, Clone)]
pub struct MihomoPorts {
    pub mixed_port: u16,
    /// TUN 模式（需管理员权限，设计文档 §7）
    pub tun: bool,
    /// 路由模式（智能/全局/直连）
    pub mode: RoutingMode,
    /// 同级目录是否带 geoip.dat / geosite.dat；缺失时智能模式退化为"私有网段直连"。
    pub geo_available: bool,
    /// 本机外部控制端口。仅用于读取连接记录。
    pub api_port: Option<u16>,
    pub api_secret: Option<String>,
    /// 用户自建分流规则；空则只用模式模板。
    pub rules: Vec<CustomRule>,
    /// WebRTC 缓解（SM-5）：注入 STUN/TURN UDP 端口规则。默认 true。
    pub webrtc_mitigate: bool,
    /// WebRTC 严格模式：同规则改 REJECT（默认 false，会影响视频/会议）。
    pub webrtc_strict: bool,
    /// TUN 严格路由（SM-4）：由 mihomo 内核强制，阻止多宿主 DNS 泄漏。默认 false。
    pub strict_route: bool,
    /// DoH 优选结果（SM-4）：境外/国内主备 DoH；空则沿用内置默认。
    pub doh: DohNameservers,
    /// 订阅原样模式：透传订阅自带的策略组与规则。None = 应用自己生成（默认）。
    pub passthrough: Option<crate::enhance::ClashPassthrough>,
    /// 用户 Merge 片段（YAML）：叠加到生成配置上（DNS/TUN 等）。
    pub merge: Option<String>,
    /// 是否允许内核使用 IPv6（实验开关，默认关闭）。
    pub ipv6: bool,
    /// AI 网站走非香港节点（默认关闭；应用侧按偏好传入，界面上默认开启）。
    /// 生效前提：rewrite 模式 + smart/global 路由 + 池内存在非香港节点。
    pub ai_non_hk: bool,
    /// DNS 兼容模式（默认关闭）：DoH 不可达时回退明文 DNS。
    /// 会削弱 DNS 防泄漏，只在受限网络（校园网/企业网屏蔽 DoH）由用户显式开启。
    pub dns_compat: bool,
}

impl Default for MihomoPorts {
    fn default() -> Self {
        MihomoPorts {
            mixed_port: 7890,
            tun: false,
            mode: RoutingMode::Smart,
            geo_available: true,
            api_port: None,
            api_secret: None,
            rules: Vec::new(),
            webrtc_mitigate: true,
            webrtc_strict: false,
            strict_route: false,
            doh: DohNameservers::default(),
            passthrough: None,
            merge: None,
            ipv6: false,
            ai_non_hk: false,
            dns_compat: false,
        }
    }
}

/// DoH 优选选中的主备解析器（每组 `[primary, backup]`）。空 Vec 表示沿用配置默认。
#[derive(Debug, Clone, Default)]
pub struct DohNameservers {
    /// 境外 nameserver（走代理）。
    pub foreign: Vec<String>,
    /// 国内 nameserver-policy `geosite:cn`（直连）。
    pub cn: Vec<String>,
}

/// AI 服务静态兜底域名：geosite 分类缺失或滞后时保底（DOMAIN-SUFFIX 不依赖 geo 数据）。
pub const AI_STATIC_DOMAINS: &[&str] = &[
    "chatgpt.com",
    "oaistatic.com",
    "oaiusercontent.com",
    "claude.ai",
    "anthropic.com",
    "gemini.google.com",
];

/// geosite 的 AI 服务分类（随包的 MetaCubeX/meta-rules-dat 长期提供）。
const AI_GEOSITE_CODES: &[&str] = &["openai", "anthropic", "google-gemini", "category-ai-!cn"];

/// 节点名排除香港的正则（mihomo `exclude-filter`，Go RE2 语法）。
pub const HK_EXCLUDE_FILTER: &str = "(?i)港|HK|Hong ?Kong|🇭🇰";

/// Rust 侧同口径的香港节点名判断（生成端空池守卫用；与 [`HK_EXCLUDE_FILTER`] 保持一致）。
pub fn name_is_hk(name: &str) -> bool {
    const HK_FLAG: &str = "🇭🇰";
    let lower = name.to_lowercase();
    lower.contains("港")
        || lower.contains("hk")
        || lower.contains("hong kong")
        || lower.contains("hongkong")
        || name.contains(HK_FLAG)
}

/// AI 组：普通 `select`，成员是候选池里的非香港节点，**由应用决定出口**。
///
/// 为什么不用 `url-test`：本项目对外承诺「出口 IP 稳定优先于最低延迟、运行中不做
/// 延迟追逐」，`url-test` 是全项目唯一还在运行中追延迟的地方（每 300s 把全部节点
/// 探一遍）。而 AI 服务对出口 IP 变化极其敏感——每五分钟换一个出口更容易触发风控
/// 与重新验证，对 AI 流量是负优化。
///
/// 出口选择与 PROXY 同源、只在生成配置时做一次：`names[0]` 是当前节点，若它不是
/// 香港节点就直接排 AI 组第一；否则把池里第一个非香港节点排第一。mihomo 的
/// `select` 组默认选第一个成员，因此**不需要额外的控制器写入**，也就没有「AI 组
/// 从未被赋值」这种不确定状态。
///
/// 调用方保证 `members` 非空（全香港池时整组不注入）。
fn ai_group(members: &[String]) -> Value {
    json!({
        "name": "AI",
        "type": "select",
        "proxies": members,
        "interrupt-exist-connections": false,
    })
}

/// 按路由模式生成 mihomo 规则列表。顺序敏感：私有网段 → 自建规则 → 国内模板 → 兜底。
fn rules_for(
    mode: RoutingMode,
    geo_available: bool,
    custom: &[CustomRule],
    webrtc_mitigate: bool,
    webrtc_strict: bool,
    ai_non_hk: bool,
) -> Vec<Value> {
    rule_plan(
        mode,
        geo_available,
        custom,
        webrtc_mitigate,
        webrtc_strict,
        ai_non_hk,
    )
    .iter()
    .flat_map(plan_to_mihomo_lines)
    .collect()
}

// ===== 规则骨架（mihomo 生成与分流解释的单一事实来源） =====

/// 规则匹配条件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleMatch {
    /// `DOMAIN-SUFFIX,<v>` —— 域名后缀匹配。
    DomainSuffix(String),
    /// `DOMAIN-KEYWORD,<v>` —— 域名关键字匹配。
    DomainKeyword(String),
    /// `GEOSITE,<v>` —— geosite 数据库分类匹配。
    GeoSite(String),
    /// `GEOIP,<v>` —— geoip 数据库分类匹配。
    GeoIp(String),
    /// `IP-CIDR,<v>` —— IP 段匹配。
    IpCidr(String),
    /// 私有网段（mihomo 侧展开为多条 IP-CIDR,no-resolve）。
    Private,
    /// QUIC(UDP/443) 拒绝。
    QuicReject,
    /// UDP 目标端口匹配（WebRTC 缓解 SM-5：STUN/TURN 端口）。
    UdpDstPort(u16),
    /// 进程名匹配（U-05）。
    ProcessName(String),
    /// 兜底 MATCH。
    Final,
}

/// 一条规划好的规则：标签 + 匹配条件 + 目标。
#[derive(Debug, Clone)]
pub struct PlannedRule {
    /// 人类可读标签（解释器展示用），如 `domain-suffix:local`。
    pub label: String,
    pub matcher: RuleMatch,
    pub target: CustomTarget,
    /// IP 类规则是否禁止 DNS 解析（no-resolve 语义）。
    /// `true` = 只匹配字面 IP；`false` = 域名先解析再匹配。
    pub no_resolve: bool,
}

/// 按路由模式生成规则骨架——mihomo 生成与分流解释的**单一事实来源**。
///
/// 顺序敏感；`rules_for()` 遍历本函数输出生成 mihomo 行，`smart::explain` 遍历同一列表做匹配。
pub fn rule_plan(
    mode: RoutingMode,
    geo_available: bool,
    custom: &[CustomRule],
    webrtc_mitigate: bool,
    webrtc_strict: bool,
    ai_non_hk: bool,
) -> Vec<PlannedRule> {
    let final_target = CustomRule::final_target(custom).unwrap_or(match mode {
        RoutingMode::Direct => CustomTarget::Direct,
        _ => CustomTarget::Proxy,
    });
    let mut plan = Vec::new();

    match mode {
        RoutingMode::Direct => {
            // 直连模式不走自建规则，永远 MATCH,DIRECT。
            plan.push(final_rule(CustomTarget::Direct));
            return plan;
        }
        RoutingMode::Global => {
            plan.push(quic_reject_rule());
            // WebRTC 缓解（SM-5）：全局模式同样注入。
            if webrtc_mitigate {
                let target = if webrtc_strict {
                    CustomTarget::Reject
                } else {
                    CustomTarget::Proxy
                };
                for port in [3478u16, 5349, 19302] {
                    plan.push(PlannedRule {
                        label: format!("webrtc:udp/{port}"),
                        matcher: RuleMatch::UdpDstPort(port),
                        target,
                        no_resolve: false,
                    });
                }
            }
            push_custom_plan(&mut plan, custom);
            // AI 服务走非香港节点：静态域名兜底 + geosite 分类；必须先于
            // geosite:google / geosite:cn 等内置分类（gemini.google.com 同时在 google 分类里）。
            if ai_non_hk {
                push_ai_plan(&mut plan, geo_available);
            }
            plan.push(final_rule(final_target));
        }
        RoutingMode::Smart => {
            plan.push(PlannedRule {
                label: "domain-suffix:local".into(),
                matcher: RuleMatch::DomainSuffix("local".into()),
                target: CustomTarget::Direct,
                no_resolve: false,
            });
            plan.push(PlannedRule {
                label: "ip-cidr:private".into(),
                matcher: RuleMatch::Private,
                target: CustomTarget::Direct,
                no_resolve: true,
            });
            plan.push(quic_reject_rule());
            push_custom_plan(&mut plan, custom);
            // WebRTC 缓解（SM-5）：STUN/TURN UDP 端口走代理或拒绝。
            if webrtc_mitigate {
                let target = if webrtc_strict {
                    CustomTarget::Reject
                } else {
                    CustomTarget::Proxy
                };
                for port in [3478u16, 5349, 19302] {
                    plan.push(PlannedRule {
                        label: format!("webrtc:udp/{port}"),
                        matcher: RuleMatch::UdpDstPort(port),
                        target,
                        no_resolve: false,
                    });
                }
            }
            // AI 服务走非香港节点：先于视频域名与 geosite 内置分类
            //（gemini.google.com 同时命中 geosite:google，AI 规则必须排在它前面）。
            if ai_non_hk {
                push_ai_plan(&mut plan, geo_available);
            }
            // 视频域名必须先于广告拦截，否则 googlevideo 可能被丢掉，表现为页面能开、视频不能播。
            for domain in [
                "googlevideo.com",
                "youtube.com",
                "youtu.be",
                "ytimg.com",
                "ggpht.com",
                "youtubei.googleapis.com",
            ] {
                plan.push(PlannedRule {
                    label: format!("domain-suffix:{domain}"),
                    matcher: RuleMatch::DomainSuffix(domain.into()),
                    target: CustomTarget::Proxy,
                    no_resolve: false,
                });
            }
            if geo_available {
                plan.push(PlannedRule {
                    label: "geoip:lan".into(),
                    matcher: RuleMatch::GeoIp("LAN".into()),
                    target: CustomTarget::Direct,
                    no_resolve: true,
                });
                // google 必须先于 ads：同域名双命中时走代理而不是拦截。
                for (code, target) in [
                    ("youtube", CustomTarget::Proxy),
                    ("google", CustomTarget::Proxy),
                    ("category-ads-all", CustomTarget::Reject),
                    ("cn", CustomTarget::Direct),
                ] {
                    plan.push(PlannedRule {
                        label: format!("geosite:{code}"),
                        matcher: RuleMatch::GeoSite(code.into()),
                        target,
                        no_resolve: false,
                    });
                }
                plan.push(PlannedRule {
                    label: "geoip:cn".into(),
                    matcher: RuleMatch::GeoIp("CN".into()),
                    target: CustomTarget::Direct,
                    no_resolve: false,
                });
            }
            plan.push(final_rule(final_target));
        }
    }
    plan
}

/// AI 服务规则骨架：静态域名兜底在前，geosite 分类在后（分类覆盖面广但依赖 geo 数据）。
fn push_ai_plan(plan: &mut Vec<PlannedRule>, geo_available: bool) {
    for domain in AI_STATIC_DOMAINS {
        plan.push(PlannedRule {
            label: format!("domain-suffix:{domain}"),
            matcher: RuleMatch::DomainSuffix((*domain).into()),
            target: CustomTarget::Ai,
            no_resolve: false,
        });
    }
    if geo_available {
        for code in AI_GEOSITE_CODES {
            plan.push(PlannedRule {
                label: format!("geosite:{code}"),
                matcher: RuleMatch::GeoSite((*code).into()),
                target: CustomTarget::Ai,
                no_resolve: false,
            });
        }
    }
}

fn quic_reject_rule() -> PlannedRule {
    PlannedRule {
        label: "quic-reject".into(),
        matcher: RuleMatch::QuicReject,
        target: CustomTarget::Reject,
        no_resolve: false,
    }
}

fn final_rule(target: CustomTarget) -> PlannedRule {
    PlannedRule {
        label: "MATCH".into(),
        matcher: RuleMatch::Final,
        target,
        no_resolve: false,
    }
}

/// 是否存在按进程名匹配的自建规则（决定要不要打开内核的进程扫描）。
///
/// 单独提出来是因为它有副作用：`find-process-mode: off` 时 `PROCESS-NAME` 规则
/// 不会报错、只是永远不命中，属于最难排查的一类"配置看着对但不生效"。
pub fn has_process_rule(rules: &[CustomRule]) -> bool {
    rules
        .iter()
        .any(|rule| rule.kind == CustomRuleKind::ProcessName && !rule.value.trim().is_empty())
}

/// 自建规则 → 骨架条目（final 由调用方作为兜底处理）。
fn push_custom_plan(plan: &mut Vec<PlannedRule>, custom: &[CustomRule]) {
    for rule in custom {
        if rule.value.is_empty() && rule.kind != CustomRuleKind::Final {
            continue;
        }
        let (label_prefix, matcher, no_resolve) = match rule.kind {
            CustomRuleKind::DomainSuffix => (
                "domain-suffix",
                RuleMatch::DomainSuffix(rule.value.clone()),
                false,
            ),
            CustomRuleKind::DomainKeyword => (
                "domain-keyword",
                RuleMatch::DomainKeyword(rule.value.clone()),
                false,
            ),
            CustomRuleKind::IpCidr => ("ip-cidr", RuleMatch::IpCidr(rule.value.clone()), true),
            CustomRuleKind::GeoSite => ("geosite", RuleMatch::GeoSite(rule.value.clone()), false),
            CustomRuleKind::GeoIp => ("geoip", RuleMatch::GeoIp(rule.value.clone()), true),
            CustomRuleKind::ProcessName => (
                "process-name",
                RuleMatch::ProcessName(rule.value.clone()),
                false,
            ),
            CustomRuleKind::Final => continue,
        };
        plan.push(PlannedRule {
            label: format!("{label_prefix}:{}", rule.value),
            matcher,
            target: rule.target,
            no_resolve,
        });
    }
}

/// 私有网段 CIDR 列表（`RuleMatch::Private` 展开用）。
const PRIVATE_CIDRS: &[&str] = &[
    "127.0.0.0/8",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "169.254.0.0/16",
    "100.64.0.0/10",
];

/// 骨架条目 → mihomo 规则行（Private 展开为多条）。
fn plan_to_mihomo_lines(rule: &PlannedRule) -> Vec<Value> {
    let tag = rule.target.as_str();
    match &rule.matcher {
        RuleMatch::DomainSuffix(v) => vec![json!(format!("DOMAIN-SUFFIX,{v},{tag}"))],
        RuleMatch::DomainKeyword(v) => vec![json!(format!("DOMAIN-KEYWORD,{v},{tag}"))],
        RuleMatch::IpCidr(v) => vec![json!(format!("IP-CIDR,{v},{tag},no-resolve"))],
        RuleMatch::GeoSite(v) => vec![json!(format!("GEOSITE,{v},{tag}"))],
        RuleMatch::GeoIp(v) => {
            let nr = if rule.no_resolve { ",no-resolve" } else { "" };
            vec![json!(format!("GEOIP,{v},{tag}{nr}"))]
        }
        RuleMatch::Private => PRIVATE_CIDRS
            .iter()
            .map(|cidr| json!(format!("IP-CIDR,{cidr},{tag},no-resolve")))
            .collect(),
        RuleMatch::QuicReject => vec![json!("AND,((NETWORK,UDP),(DST-PORT,443)),REJECT")],
        RuleMatch::UdpDstPort(port) => vec![json!(format!(
            "AND,((NETWORK,UDP),(DST-PORT,{port})),{tag}"
        ))],
        RuleMatch::ProcessName(name) => vec![json!(format!("PROCESS-NAME,{name},{tag}"))],
        RuleMatch::Final => vec![json!(format!("MATCH,{tag}"))],
    }
}

/// 只在智能模式打开：国内 DNS 直连解析、境外 DNS 走干净线路，并缩短建连等待。
///
/// 调优依据（2026-11-06 配置项 A/B 实测，见 `scripts/bench_config.py`）：
/// - `keep-alive-interval/idle=15`：四目标全改善（X -37ms、linux.do -20ms、Google -12ms）
/// - `tcp-fast-open=true`：YouTube 吞吐 +227KB/s
/// - `unified-delay`/`tcp-concurrent` 保留；DNS 严格默认不使用国内 fallback
/// - sniffer 的 `override-destination` 不能关：smart 模式 GEOSITE/DOMAIN 规则依赖它
///   重写目标域名；只砍 `parse-pure-ip`（纯 IP 连接嗅探，浏览器场景用不到）
fn apply_smart_tuning(cfg: &mut Value, ports: &MihomoPorts) {
    if ports.mode != RoutingMode::Smart {
        return;
    }
    cfg["unified-delay"] = json!(true);
    // 同时尝试可用地址，谁先连上用谁。
    cfg["tcp-concurrent"] = json!(true);
    // 进程扫描只在真的存在 PROCESS-NAME 规则时才打开。
    //
    // 历史实现一律写 "off"（当时智能模式确实没有进程规则）。但用户可以在设置页
    // 添加 `process_name` 自建规则——那时 "off" 会让规则永远匹配不上，而且是静默
    // 失效：界面显示"规则已添加"，流量却完全按默认分流走。没有进程规则时仍然
    // 关掉，避免每次连接多一次全进程扫描。
    cfg["find-process-mode"] = json!(if has_process_rule(&ports.rules) {
        "strict"
    } else {
        "off"
    });
    // 更积极的 TCP 保活：减少建连等待与空闲断连（默认 30s，实测 15s 四目标全改善）。
    cfg["keep-alive-interval"] = json!(15);
    cfg["keep-alive-idle"] = json!(15);
    // TCP Fast Open：减少握手往返，YouTube 吞吐实测 +227KB/s。
    cfg["tcp-fast-open"] = json!(true);
    cfg["sniffer"] = json!({
        "enable": true,
        "force-dns-mapping": true,
        // parse-pure-ip 关闭：纯 IP 连接才需要嗅探真实目标，浏览器走域名（fake-ip）用不到，
        // 而它对每条连接都加开销。override-destination 保留——GEOSITE/DOMAIN 规则靠它。
        "parse-pure-ip": false,
        "override-destination": true,
        "sniff": {
            "HTTP": { "ports": [80, "8080-8880"], "override-destination": true },
            "TLS": { "ports": [443, 8443] }
        }
    });
    cfg["dns"] = smart_dns(ports.geo_available, &ports.doh, ports.dns_compat);
}

fn smart_dns(geo_available: bool, doh: &DohNameservers, dns_compat: bool) -> Value {
    let mut filter = vec![
        json!("*.lan"),
        json!("*.local"),
        json!("localhost"),
        json!("+.stun.*.*"),
        json!("+.stun.*.*.*"),
        json!("stun.*"),
        json!("+.msftconnecttest.com"),
        json!("+.msftncsi.com"),
        json!("time.*.com"),
        json!("time.*.gov"),
        json!("time.*.edu.cn"),
        json!("time.*.apple.com"),
        json!("ntp.*.com"),
        json!("+.pool.ntp.org"),
        json!("+.srv.nintendo.net"),
        json!("+.stun.playstation.net"),
        json!("xbox.*.microsoft.com"),
        json!("+.xboxlive.com"),
    ];
    if geo_available {
        // 国内域名直接要真实地址，才能命中直连，而不是先分配 fake-ip。
        filter.insert(0, json!("geosite:cn"));
    }
    // DoH 优选（SM-4）：有选中主备就用，否则沿用内置境外 DoH 默认。
    let mut nameserver: Vec<Value> = if doh.foreign.is_empty() {
        vec![
            json!("https://1.1.1.1/dns-query"),
            json!("tls://8.8.4.4:853"),
        ]
    } else {
        doh.foreign.iter().map(|item| json!(item)).collect()
    };
    let mut proxy_server_nameserver: Vec<Value> = vec![
        json!("https://dns.alidns.com/dns-query"),
        json!("tls://223.5.5.5:853"),
    ];
    // 兼容模式：把明文 DNS 追加到列表末尾当兜底。
    // 只在 DoH 全部不可达时才轮到它——但足以把「连上了却打不开网页」变成「能上网」。
    // 代价是明文查询会被运营商/内网 DNS 看到，所以默认关闭、由用户显式开启。
    // 节点域名解析（proxy-server-nameserver）必须一起兜底：DoH 不可达时
    // 连代理服务器自己都解析不出来，只改 nameserver 没有意义。
    if dns_compat {
        nameserver.push(json!("223.5.5.5"));
        nameserver.push(json!("119.29.29.29"));
        proxy_server_nameserver.push(json!("223.5.5.5"));
    }
    let mut dns = json!({
        "enable": true,
        "ipv6": false,
        "enhanced-mode": "fake-ip",
        "fake-ip-range": "198.18.0.1/16",
        "fake-ip-filter": filter,
        "respect-rules": true,
        "use-hosts": true,
        // 纯 IP DNS，用来解析下面的 DoH 域名，避免自己套自己。
        "default-nameserver": ["223.5.5.5", "119.29.29.29"],
        // 节点域名用国内 DNS，不把连代理服务器这件事再送进代理。
        // 硬约束：respect-rules:true 时 proxy-server-nameserver 不可为空（实测启动失败）。
        "proxy-server-nameserver": proxy_server_nameserver,
        // DNS 防泄漏（SM-4）：默认 nameserver 用境外 DoH（走代理），国内域名由
        // nameserver-policy 指向国内 DoH——避免国内 DNS 服务器看到全部查询。
        "nameserver": nameserver
    });
    if geo_available {
        let mut cn: Vec<Value> = if doh.cn.is_empty() {
            vec![
                json!("https://dns.alidns.com/dns-query"),
                json!("https://doh.pub/dns-query"),
            ]
        } else {
            doh.cn.iter().map(|item| json!(item)).collect()
        };
        if dns_compat {
            cn.push(json!("223.5.5.5"));
        }
        dns["nameserver-policy"] = json!({ "geosite:cn": cn });
    }
    dns
}

pub fn uniquify_tags(nodes: &mut [ProxyNode]) {
    // 保留名必须预置：名叫 DIRECT 的节点会被 mihomo 的内置出站顶掉（REJECT/PROXY 组名同理）。
    let mut seen: HashSet<String> = ["DIRECT", "REJECT", "PROXY", "GLOBAL", "PASS"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    // 每个基础名各自的下一个后缀序号：同名节点从上次用到的序号接着往后找，
    // 而不是每次都从 `#2` 重新线性探测。订阅里大量节点共用同一个名字时
    // （实测 5000 个同名节点 1.9 s），旧写法退化成 O(n²)；
    // 记计数器后总探测次数与节点数同阶，且省掉每轮 `format!` 的重复分配。
    let mut next_suffix: HashMap<String, usize> = HashMap::new();
    for n in nodes.iter_mut() {
        let base = n.name.clone();
        // 基础名本身没被占用就直接用（绝大多数节点走这条路，零额外分配）。
        if seen.insert(base.clone()) {
            n.name = base;
            continue;
        }
        let mut i = next_suffix.get(&base).copied().unwrap_or(1);
        let candidate = loop {
            i += 1;
            let candidate = format!("{base} #{i}");
            if seen.insert(candidate.clone()) {
                break candidate;
            }
        };
        next_suffix.insert(base, i);
        n.name = candidate;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reality_vless() -> ProxyNode {
        ProxyNode {
            name: "m1".into(),
            protocol: ProtocolKind::Vless,
            server: "1.2.3.4".into(),
            port: 443,
            uuid: Some("u".into()),
            security: Security::Reality,
            sni: Some("www.microsoft.com".into()),
            insecure: true,
            reality: Some(RealitySettings {
                public_key: "pk".into(),
                short_id: "sid".into(),
                fingerprint: "chrome".into(),
            }),
            transport: Transport {
                kind: TransportKind::Ws,
                path: Some("/ws".into()),
                host: Some("cdn.example.com".into()),
                service_name: None,
            },
            ..Default::default()
        }
    }

    #[test]
    fn vless_reality_proxy_value() {
        let p = proxy_value(&reality_vless()).unwrap();
        assert_eq!(p["type"], "vless");
        assert_eq!(p["tls"], true);
        assert_eq!(p["skip-cert-verify"], true);
        assert_eq!(p["reality-opts"]["short-id"], "sid");
        assert_eq!(p["client-fingerprint"], "chrome");
        assert_eq!(p["network"], "ws");
        assert_eq!(p["ws-opts"]["headers"]["Host"], "cdn.example.com");
    }

    /// 造两个节点（名字带空格，接近真实订阅）。
    fn two_nodes() -> Vec<ProxyNode> {
        let mut a = reality_vless();
        a.name = "香港 01".into();
        let mut b = reality_vless();
        b.name = "日本 02".into();
        b.server = "5.6.7.8".into();
        vec![a, b]
    }

    /// 方案 C 的配置契约：PROXY 是纯 `select`，内核永远不会自己改出口。
    ///
    /// 没有 `fallback` / `url-test` / `proxy-providers`：健康检查与换线决策都在应用侧，
    /// 内核只负责按 `PUT /proxies/PROXY` 的指示转发。
    #[test]
    fn proxy_group_is_a_plain_selector_owned_by_the_app() {
        let cfg = generate_config(&two_nodes(), &MihomoPorts::default())
            .unwrap()
            .config;
        let group = &cfg["proxy-groups"][0];
        assert_eq!(group["name"], "PROXY");
        assert_eq!(group["type"], "select");
        assert_eq!(
            group["proxies"],
            json!(["香港 01", "日本 02", "DIRECT"]),
            "当前节点排第一，其余成员 + DIRECT 都是手动可选项"
        );
        assert_eq!(group["interrupt-exist-connections"], json!(false));
        assert!(
            group.get("url").is_none() && group.get("interval").is_none(),
            "select 组不配置健康检查：探测由应用按需发起"
        );
        let groups = cfg["proxy-groups"]
            .as_array()
            .expect("proxy-groups 必须是数组");
        assert!(
            groups.iter().all(|group| !matches!(
                group["type"].as_str(),
                Some("fallback" | "url-test" | "load-balance")
            )),
            "内核不得自行选路：{groups:?}"
        );
        assert!(
            cfg.get("proxy-providers").is_none(),
            "不把健康检查交给 provider"
        );
    }

    /// 「内核不自行选路」的契约测试：全配置不允许出现任何
    /// `fallback` / `url-test` / `load-balance` 组，AI 组也一样——
    /// 它由应用维护成 `select`，出口在生成配置时定死，运行中不追延迟。
    /// 未来若在别处引入自动组，这条会直接失败。
    #[test]
    fn ai_group_is_app_select_not_kernel_auto() {
        let cfg = generate_config(
            &two_nodes(),
            &MihomoPorts {
                ai_non_hk: true,
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        let groups = cfg["proxy-groups"].as_array().unwrap();
        // 内核不得自行选路：全配置不允许出现 fallback / url-test / load-balance，
        // AI 组也必须是应用可控的 select。
        let auto: Vec<&str> = groups
            .iter()
            .filter(|g| {
                matches!(
                    g["type"].as_str(),
                    Some("fallback" | "url-test" | "load-balance")
                )
            })
            .filter_map(|g| g["name"].as_str())
            .collect();
        assert!(
            auto.is_empty(),
            "不允许任何内核自动选路组，实际出现: {auto:?}"
        );
        let ai = groups.iter().find(|g| g["name"] == "AI").unwrap();
        assert_eq!(ai["type"], "select", "AI 组必须由应用选路");
        let members: Vec<&str> = ai["proxies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m.as_str().unwrap())
            .collect();
        assert_eq!(members, vec!["日本 02"], "AI 成员只保留非香港节点");
        assert_eq!(ai["proxies"][0], "日本 02", "首选成员即应用选定的出口");
    }

    #[test]
    fn passthrough_keeps_subscription_groups_and_rules() {
        let passthrough = crate::enhance::ClashPassthrough {
            groups: vec![
                json!({"name": "节点选择", "type": "select", "proxies": ["香港 01", "日本 02", "DIRECT"]}),
                // 指向本应用没解析出来的节点：必须被剔除，否则内核拒绝启动
                json!({"name": "备用", "type": "select", "proxies": ["已失效节点", "DIRECT"]}),
            ],
            rules: vec![
                "DOMAIN-SUFFIX,netflix.com,节点选择".to_string(),
                "MATCH,节点选择".to_string(),
            ],
        };
        let cfg = generate_config(
            &two_nodes(),
            &MihomoPorts {
                mode: RoutingMode::Smart,
                passthrough: Some(passthrough),
                ..Default::default()
            },
        )
        .unwrap()
        .config;

        let groups = cfg["proxy-groups"].as_array().unwrap();
        assert_eq!(groups[0]["name"], "PROXY", "应用自己的组必须排第一");
        assert_eq!(groups.len(), 3, "两个订阅组 + 应用组");
        let backup = groups
            .iter()
            .find(|group| group["name"] == "备用")
            .expect("订阅组要保留");
        assert_eq!(backup["proxies"], json!(["DIRECT"]), "不存在的节点要剔除");

        let rules: Vec<&str> = cfg["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        assert!(
            rules.contains(&"DOMAIN-SUFFIX,netflix.com,节点选择"),
            "订阅规则要保留: {rules:?}"
        );
        assert_eq!(rules.last().copied(), Some("MATCH,节点选择"));
    }

    #[test]
    fn passthrough_renames_colliding_proxy_group() {
        let passthrough = crate::enhance::ClashPassthrough {
            groups: vec![json!({
                "name": "PROXY",
                "type": "select",
                "proxies": ["香港 01", "DIRECT"],
            })],
            rules: vec!["DOMAIN-SUFFIX,a.com,PROXY".to_string()],
        };
        let cfg = generate_config(
            &two_nodes(),
            &MihomoPorts {
                passthrough: Some(passthrough),
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        let groups = cfg["proxy-groups"].as_array().unwrap();
        assert_eq!(groups[0]["name"], "PROXY");
        assert_eq!(groups[1]["name"], "PROXY-2", "同名订阅组要改名");
        let rules: Vec<&str> = cfg["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        assert!(rules.contains(&"DOMAIN-SUFFIX,a.com,PROXY-2"), "{rules:?}");
        assert_eq!(rules.last().copied(), Some("MATCH,PROXY"), "兜底指向应用组");
    }

    #[test]
    fn passthrough_drops_empty_groups_and_their_rules() {
        let passthrough = crate::enhance::ClashPassthrough {
            groups: vec![json!({
                "name": "失效组",
                "type": "select",
                "proxies": ["已失效节点"],
            })],
            rules: vec![
                "DOMAIN-SUFFIX,a.com,失效组".to_string(),
                "MATCH,失效组".to_string(),
            ],
        };
        let cfg = generate_config(
            &two_nodes(),
            &MihomoPorts {
                passthrough: Some(passthrough),
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        let groups = cfg["proxy-groups"].as_array().unwrap();
        assert_eq!(groups.len(), 1, "成员全失效的组要丢掉");
        assert_eq!(groups[0]["name"], "PROXY");
        let rules: Vec<&str> = cfg["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        assert!(
            !rules.iter().any(|rule| rule.contains("失效组")),
            "指向失效组的规则要剔除: {rules:?}"
        );
        assert_eq!(
            rules.last().copied(),
            Some("MATCH,PROXY"),
            "订阅兜底被剔除后要补一条应用兜底"
        );
    }

    /// 订阅含 rule-providers 时，引用规则集的规则既不能进配置（内核会拒绝启动），
    /// 也要把条数如实报给上层，让界面能告诉用户「这些规则没生效」。
    #[test]
    fn passthrough_drops_rule_set_rules_and_reports_count() {
        let passthrough = crate::enhance::ClashPassthrough {
            groups: vec![json!({
                "name": "节点选择",
                "type": "select",
                "proxies": ["香港 01", "DIRECT"],
            })],
            rules: vec![
                "DOMAIN-SUFFIX,netflix.com,节点选择".to_string(),
                "RULE-SET,private,REJECT".to_string(),
                "SUB-RULE,sub1,节点选择".to_string(),
                "GEOSITE,openai,节点选择".to_string(),
                "MATCH,节点选择".to_string(),
            ],
        };
        let outcome = generate_config(
            &two_nodes(),
            &MihomoPorts {
                passthrough: Some(passthrough),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(outcome.rule_set_rules_dropped, 2, "RULE-SET + SUB-RULE");

        let rules: Vec<&str> = outcome.config["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        assert!(
            !rules.iter().any(|rule| {
                let kind = rule.split(',').next().unwrap_or_default().trim();
                kind.eq_ignore_ascii_case("RULE-SET") || kind.eq_ignore_ascii_case("SUB-RULE")
            }),
            "规则集规则必须被剔除，否则内核起不来: {rules:?}"
        );
        assert!(
            rules.contains(&"DOMAIN-SUFFIX,netflix.com,节点选择"),
            "普通订阅规则要保留: {rules:?}"
        );
        assert!(
            rules.contains(&"GEOSITE,openai,节点选择"),
            "GEOSITE 依赖随包 geo 数据、不需要 rule-providers，必须保留: {rules:?}"
        );
        assert_eq!(rules.last().copied(), Some("MATCH,节点选择"), "兜底保留");
    }

    /// 没有规则集的订阅不受影响（防回归：不能把正常订阅的规则也删了）。
    #[test]
    fn passthrough_without_rule_sets_keeps_every_rule() {
        let passthrough = crate::enhance::ClashPassthrough {
            groups: Vec::new(),
            rules: vec![
                "DOMAIN-SUFFIX,a.com,DIRECT".to_string(),
                "IP-CIDR,10.0.0.0/8,DIRECT,no-resolve".to_string(),
                "MATCH,PROXY".to_string(),
            ],
        };
        let outcome = generate_config(
            &two_nodes(),
            &MihomoPorts {
                passthrough: Some(passthrough),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(outcome.rule_set_rules_dropped, 0);
        let rules: Vec<&str> = outcome.config["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        assert!(rules.contains(&"IP-CIDR,10.0.0.0/8,DIRECT,no-resolve"));
    }

    /// rewrite 模式不经过原样路径，计数恒为 0。
    #[test]
    fn rewrite_mode_reports_zero_rule_set_drops() {
        let outcome = generate_config(&two_nodes(), &MihomoPorts::default()).unwrap();
        assert_eq!(outcome.rule_set_rules_dropped, 0);
    }

    #[test]
    fn passthrough_global_and_direct_override_rules() {
        let passthrough = crate::enhance::ClashPassthrough {
            groups: Vec::new(),
            rules: vec!["MATCH,DIRECT".to_string()],
        };
        let global = generate_config(
            &two_nodes(),
            &MihomoPorts {
                mode: RoutingMode::Global,
                passthrough: Some(passthrough.clone()),
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        let rules: Vec<&str> = global["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|rule| rule.as_str().unwrap())
            .collect();
        assert_eq!(
            rules.last().copied(),
            Some("MATCH,PROXY"),
            "全局档忽略订阅规则"
        );

        let direct = generate_config(
            &two_nodes(),
            &MihomoPorts {
                mode: RoutingMode::Direct,
                passthrough: Some(passthrough),
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        assert_eq!(direct["rules"], json!(["MATCH,DIRECT"]));
    }

    /// 原样模式与 rewrite 模式的安全边界必须由同一批计划原语生成：
    /// WebRTC 缓解端口三元组与 QUIC 拒绝串不允许再各自手写。
    /// 对照点（Global 档，最短路径）：两边除目标名外逐行一致。
    #[test]
    fn passthrough_and_rewrite_share_boundary_rules() {
        let global = generate_config(
            &two_nodes(),
            &MihomoPorts {
                mode: RoutingMode::Global,
                webrtc_mitigate: true,
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        let rewrite_rules: Vec<String> = global["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap().to_string())
            .collect();
        let passthrough = crate::enhance::ClashPassthrough {
            groups: Vec::new(),
            rules: vec!["MATCH,DIRECT".to_string()],
        };
        let pt = generate_config(
            &two_nodes(),
            &MihomoPorts {
                mode: RoutingMode::Global,
                webrtc_mitigate: true,
                passthrough: Some(passthrough),
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        let pt_rules: Vec<String> = pt["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap().to_string())
            .collect();

        // WebRTC 三元组逐行一致
        let webrtc_rewrite: Vec<&String> = rewrite_rules
            .iter()
            .filter(|r| {
                r.contains("DST-PORT,3478")
                    || r.contains("DST-PORT,5349")
                    || r.contains("DST-PORT,19302")
            })
            .collect();
        let webrtc_pt: Vec<&String> = pt_rules
            .iter()
            .filter(|r| {
                r.contains("DST-PORT,3478")
                    || r.contains("DST-PORT,5349")
                    || r.contains("DST-PORT,19302")
            })
            .collect();
        assert_eq!(webrtc_rewrite, webrtc_pt, "WebRTC 缓解边界必须同源");
        // QUIC 拒绝同源
        assert!(
            rewrite_rules.iter().any(|r| r.contains("DST-PORT,443")),
            "rewrite 全局档有 QUIC 拒绝"
        );
        assert!(
            pt_rules.iter().any(|r| r.contains("DST-PORT,443")),
            "passthrough 全局档同样有 QUIC 拒绝（同源构造）"
        );
    }

    #[test]
    fn merge_fragment_cannot_override_app_owned_keys() {
        let cfg = generate_config(
            &two_nodes(),
            &MihomoPorts {
                merge: Some(
                    "mixed-port: 1080\nmode: global\ndns:\n  nameserver: [1.1.1.1]\n".into(),
                ),
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        assert_eq!(cfg["mixed-port"], 7890, "端口由应用管理");
        assert_eq!(cfg["mode"], "rule", "模式由应用管理");
        assert_eq!(cfg["dns"]["nameserver"], json!(["1.1.1.1"]), "DNS 可被覆盖");
    }

    #[test]
    fn ipv6_flag_reaches_kernel_config() {
        let cfg = generate_config(
            &two_nodes(),
            &MihomoPorts {
                ipv6: true,
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        assert_eq!(cfg["ipv6"], true);
    }

    #[test]
    fn ssr_supported_on_mihomo() {
        let n = ProxyNode {
            name: "ssr1".into(),
            protocol: ProtocolKind::ShadowsocksR,
            server: "1.1.1.1".into(),
            port: 443,
            method: Some("aes-256-cfb".into()),
            password: Some("pw".into()),
            ssr_protocol: Some("origin".into()),
            ssr_obfs: Some("plain".into()),
            ..Default::default()
        };
        let p = proxy_value(&n).unwrap();
        assert_eq!(p["type"], "ssr");
        assert_eq!(p["protocol"], "origin");
    }

    #[test]
    fn new_protocols_outbound_fields() {
        let s5 = ProxyNode {
            name: "s5".into(),
            protocol: ProtocolKind::Socks5,
            server: "10.0.0.1".into(),
            port: 1080,
            username: Some("u".into()),
            password: Some("p".into()),
            ..Default::default()
        };
        let p = proxy_value(&s5).unwrap();
        assert_eq!(p["type"], "socks5");
        assert_eq!(p["username"], "u");
        assert_eq!(p["password"], "p");

        let any = ProxyNode {
            name: "any".into(),
            protocol: ProtocolKind::AnyTls,
            server: "1.1.1.1".into(),
            port: 8443,
            password: Some("pw".into()),
            sni: Some("a.example.com".into()),
            security: Security::Tls,
            ..Default::default()
        };
        let p = proxy_value(&any).unwrap();
        assert_eq!(p["type"], "anytls");
        assert_eq!(p["password"], "pw");
        assert_eq!(p["servername"], "a.example.com");

        let hy = ProxyNode {
            name: "hy".into(),
            protocol: ProtocolKind::Hysteria,
            server: "2.2.2.2".into(),
            port: 443,
            password: Some("secret".into()),
            up_mbps: Some(30),
            down_mbps: Some(200),
            obfs: Some("salamander".into()),
            security: Security::Tls,
            ..Default::default()
        };
        let p = proxy_value(&hy).unwrap();
        assert_eq!(p["type"], "hysteria");
        assert_eq!(p["auth-str"], "secret");
        assert_eq!(p["up"], 30);
        assert_eq!(p["down"], 200);
        assert_eq!(p["obfs"], "salamander");
        assert_eq!(p["protocol"], "udp");

        let wg = ProxyNode {
            name: "wg".into(),
            protocol: ProtocolKind::WireGuard,
            server: "3.3.3.3".into(),
            port: 2408,
            private_key: Some("PRIV".into()),
            public_key: Some("PUB".into()),
            preshared_key: Some("PSK".into()),
            addresses: vec!["172.16.0.2".into(), "fd01::2".into()],
            reserved: vec![1, 2, 3],
            mtu: Some(1280),
            ..Default::default()
        };
        let p = proxy_value(&wg).unwrap();
        assert_eq!(p["type"], "wireguard");
        assert_eq!(p["private-key"], "PRIV");
        assert_eq!(p["public-key"], "PUB");
        assert_eq!(p["preshared-key"], "PSK");
        assert_eq!(p["ip"], "172.16.0.2");
        assert_eq!(p["ipv6"], "fd01::2");
        assert_eq!(p["reserved"], serde_json::json!([1, 2, 3]));
        assert_eq!(p["mtu"], 1280);
    }

    #[test]
    fn wireguard_requires_keys() {
        let n = ProxyNode {
            name: "wg".into(),
            protocol: ProtocolKind::WireGuard,
            server: "3.3.3.3".into(),
            port: 2408,
            ..Default::default()
        };
        let err = proxy_value(&n).unwrap_err().to_string();
        assert!(err.contains("private-key"), "{err}");
    }

    #[test]
    fn full_config_with_group() {
        let a = reality_vless();
        let mut b = reality_vless();
        b.name = "m1".into();
        let cfg = generate_config(
            &[a, b],
            &MihomoPorts {
                mode: RoutingMode::Global,
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        let proxies = cfg["proxies"].as_array().unwrap();
        assert_eq!(proxies.len(), 2, "proxies 只含节点，组必须在 proxy-groups");
        assert_eq!(proxies[1]["name"], "m1 #2");
        let groups = cfg["proxy-groups"].as_array().unwrap();
        assert_eq!(groups.len(), 1);
        let group = &groups[0];
        assert_eq!(group["name"], "PROXY");
        assert_eq!(group["type"], "select");
        assert_eq!(
            group["proxies"].as_array().unwrap().len(),
            3,
            "2 节点 + DIRECT"
        );
        assert_eq!(cfg["mixed-port"], 7890);
        // 最后一条规则是兜底 MATCH（WebRTC 规则可能排在前面）
        let rules = cfg["rules"].as_array().unwrap();
        assert_eq!(rules.last().unwrap(), "MATCH,PROXY");
    }

    #[test]
    fn empty_nodes_errors_instead_of_direct_fallback() {
        let result = generate_config(
            &[],
            &MihomoPorts {
                ..Default::default()
            },
        );
        assert!(result.is_err(), "空候选池必须报错，不静默回退 DIRECT");
    }

    #[test]
    fn smart_mode_routes_cn_direct_and_rest_proxy() {
        let cfg = generate_config(
            &[reality_vless()],
            &MihomoPorts {
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        let rules: Vec<String> = cfg["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap().to_string())
            .collect();
        assert_eq!(rules.first().unwrap(), "DOMAIN-SUFFIX,local,DIRECT");
        assert!(rules
            .iter()
            .any(|r| r == "IP-CIDR,192.168.0.0/16,DIRECT,no-resolve"));
        assert!(rules.iter().any(|r| r == "GEOSITE,cn,DIRECT"));
        assert!(rules.iter().any(|r| r == "GEOIP,CN,DIRECT"));
        assert_eq!(
            cfg["geodata-mode"], true,
            "必须用本地 geo 数据，禁止启动时下载 mmdb"
        );
        assert_eq!(cfg["geo-auto-update"], false);
        assert_eq!(rules.last().unwrap(), "MATCH,PROXY");
        // 国内规则必须在兜底之前，广告拦截必须在国内直连之前
        let geo = rules.iter().position(|r| r == "GEOIP,CN,DIRECT").unwrap();
        let ads = rules
            .iter()
            .position(|r| r == "GEOSITE,category-ads-all,REJECT")
            .unwrap();
        let video = rules
            .iter()
            .position(|r| r == "DOMAIN-SUFFIX,googlevideo.com,PROXY")
            .unwrap();
        let cn = rules.iter().position(|r| r == "GEOSITE,cn,DIRECT").unwrap();
        assert!(rules
            .iter()
            .any(|r| r == "AND,((NETWORK,UDP),(DST-PORT,443)),REJECT"));
        assert!(video < ads);
        assert!(ads < cn);
        assert!(geo < rules.len() - 1);
        assert_eq!(cfg["dns"]["enhanced-mode"], "fake-ip");
        assert_eq!(cfg["dns"]["respect-rules"], true);
        assert_eq!(cfg["dns"]["ipv6"], false);
        assert_eq!(
            cfg["dns"]["nameserver"],
            json!(["https://1.1.1.1/dns-query", "tls://8.8.4.4:853"]),
            "通用 nameserver 只能使用境外 DNS"
        );
        assert_eq!(
            cfg["dns"]["nameserver-policy"],
            json!({
                "geosite:cn": [
                    "https://dns.alidns.com/dns-query",
                    "https://doh.pub/dns-query"
                ]
            }),
            "国内解析策略只能匹配 geosite:cn"
        );
        assert!(cfg["dns"].get("fallback").is_none());
        assert!(cfg["dns"].get("fallback-filter").is_none());
        assert!(cfg["dns"]["fake-ip-filter"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "geosite:cn"));
        assert_eq!(cfg["tcp-concurrent"], true);
        assert_eq!(cfg["unified-delay"], true);
        assert_eq!(cfg["find-process-mode"], "off");
        assert_eq!(cfg["sniffer"]["enable"], true);
        // 调优（2026-11-06 A/B 实测）：keepalive-15 + TFO 提升吞吐，parse-pure-ip 关。
        assert_eq!(cfg["keep-alive-interval"], 15);
        assert_eq!(cfg["keep-alive-idle"], 15);
        assert_eq!(cfg["tcp-fast-open"], true);
        assert_eq!(cfg["sniffer"]["parse-pure-ip"], false);
        // override-destination 必须保留：GEOSITE/DOMAIN 规则靠它重写目标域名。
        assert_eq!(cfg["sniffer"]["override-destination"], true);
    }

    /// 兼容模式：三段 nameserver 都要在 DoH 之后追加明文兜底。
    /// 只改 nameserver 不改 proxy-server-nameserver 是无效的——DoH 不可达时
    /// 连代理服务器自己的域名都解析不出来。
    #[test]
    fn dns_compat_appends_plain_fallback_to_all_three_lists() {
        let cfg = generate_config(
            &[reality_vless()],
            &MihomoPorts {
                dns_compat: true,
                ..Default::default()
            },
        )
        .unwrap()
        .config;

        assert_eq!(
            cfg["dns"]["nameserver"],
            json!([
                "https://1.1.1.1/dns-query",
                "tls://8.8.4.4:853",
                "223.5.5.5",
                "119.29.29.29"
            ]),
            "境外 DoH 之后追加明文 DNS"
        );
        assert_eq!(
            cfg["dns"]["proxy-server-nameserver"],
            json!([
                "https://dns.alidns.com/dns-query",
                "tls://223.5.5.5:853",
                "223.5.5.5"
            ]),
            "节点域名解析也要能回退"
        );
        assert_eq!(
            cfg["dns"]["nameserver-policy"]["geosite:cn"],
            json!([
                "https://dns.alidns.com/dns-query",
                "https://doh.pub/dns-query",
                "223.5.5.5"
            ]),
            "国内域名策略同样追加兜底"
        );
        // 兼容模式不改变这些核心语义
        assert_eq!(cfg["dns"]["enhanced-mode"], "fake-ip");
        assert_eq!(cfg["dns"]["respect-rules"], true);
        assert!(cfg["dns"]["fake-ip-filter"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "geosite:cn"));
        // 仍然不使用 fallback/fallback-filter（语义不同，容易误配）
        assert!(cfg["dns"].get("fallback").is_none());
        assert!(cfg["dns"].get("fallback-filter").is_none());
    }

    /// 默认必须保持严格（兼容模式只能在用户显式开启时生效）。
    #[test]
    fn dns_compat_is_off_by_default() {
        let cfg = generate_config(&[reality_vless()], &MihomoPorts::default())
            .unwrap()
            .config;
        let ns: Vec<String> = cfg["dns"]["nameserver"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(ns, vec!["https://1.1.1.1/dns-query", "tls://8.8.4.4:853"]);
        assert!(
            !ns.iter().any(|item| item == "223.5.5.5"),
            "默认不得混入明文 DNS"
        );
    }

    /// DoH 优选选中的主备也要被兼容模式正确追加（不是硬编码覆盖）。
    #[test]
    fn dns_compat_appends_after_selected_doh() {
        let cfg = generate_config(
            &[reality_vless()],
            &MihomoPorts {
                dns_compat: true,
                doh: DohNameservers {
                    foreign: vec!["https://dns.google/dns-query".into()],
                    cn: vec!["https://doh.pub/dns-query".into()],
                },
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        assert_eq!(
            cfg["dns"]["nameserver"],
            json!(["https://dns.google/dns-query", "223.5.5.5", "119.29.29.29"])
        );
        assert_eq!(
            cfg["dns"]["nameserver-policy"]["geosite:cn"],
            json!(["https://doh.pub/dns-query", "223.5.5.5"])
        );
    }

    /// 进程规则必须真的能被命中：存在 PROCESS-NAME 规则时打开进程扫描，
    /// 否则规则静默失效（界面显示已添加，流量却完全不按它走）。
    #[test]
    fn process_rule_turns_on_find_process_mode() {
        let without = generate_config(&[reality_vless()], &MihomoPorts::default())
            .unwrap()
            .config;
        assert_eq!(
            without["find-process-mode"], "off",
            "没有进程规则时不应付出扫描开销"
        );

        let with_rule = generate_config(
            &[reality_vless()],
            &MihomoPorts {
                rules: vec![CustomRule::parse("process_name", "chrome.exe", "DIRECT").unwrap()],
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        assert_eq!(with_rule["find-process-mode"], "strict");

        let rules: Vec<String> = with_rule["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap().to_string())
            .collect();
        assert!(
            rules.iter().any(|r| r == "PROCESS-NAME,chrome.exe,DIRECT"),
            "进程规则要进配置: {rules:?}"
        );
    }

    /// 空值的进程规则不算数：不应仅因为存在一条空规则就打开进程扫描。
    #[test]
    fn blank_process_rule_does_not_enable_scanning() {
        let rules = vec![CustomRule::parse("process_name", "   ", "DIRECT").unwrap()];
        assert!(!has_process_rule(&rules));
    }

    #[test]
    fn smart_mode_without_geo_keeps_private_direct_only() {
        let cfg = generate_config(
            &[reality_vless()],
            &MihomoPorts {
                geo_available: false,
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        let rules: Vec<String> = cfg["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap().to_string())
            .collect();
        assert!(rules.iter().any(|r| r.starts_with("IP-CIDR,10.0.0.0/8")));
        assert!(!rules.iter().any(|r| r.starts_with("GEOSITE")));
        assert!(!rules.iter().any(|r| r.starts_with("GEOIP")));
        assert_eq!(rules.last().unwrap(), "MATCH,PROXY");
        assert!(cfg["dns"]["fake-ip-filter"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v != "geosite:cn"));
        assert_eq!(
            cfg["dns"]["nameserver"],
            json!(["https://1.1.1.1/dns-query", "tls://8.8.4.4:853"])
        );
        assert!(cfg["dns"].get("nameserver-policy").is_none());
        assert!(cfg["dns"].get("fallback").is_none());
        assert!(cfg["dns"].get("fallback-filter").is_none());
        assert_eq!(cfg["tcp-concurrent"], true);
    }

    #[test]
    fn global_mode_leaves_dns_to_the_system() {
        let cfg = generate_config(
            &[reality_vless()],
            &MihomoPorts {
                mode: RoutingMode::Global,
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        assert!(cfg.get("dns").is_none());
        assert!(cfg.get("sniffer").is_none());
        assert!(cfg.get("tcp-concurrent").is_none());
    }

    #[test]
    fn direct_mode_bypasses_proxy() {
        let cfg = generate_config(
            &[reality_vless()],
            &MihomoPorts {
                mode: RoutingMode::Direct,
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        assert_eq!(cfg["rules"], serde_json::json!(["MATCH,DIRECT"]));
        assert!(cfg.get("external-controller").is_none());
    }

    #[test]
    fn reserved_names_are_renamed() {
        let mut nodes = vec![reality_vless(), reality_vless()];
        nodes[0].name = "DIRECT".into();
        nodes[1].name = "PROXY".into();
        uniquify_tags(&mut nodes);
        assert_eq!(nodes[0].name, "DIRECT #2");
        assert_eq!(nodes[1].name, "PROXY #2");
    }

    /// 后缀计数器实现的行为锁定：大量同名节点必须拿到互不重复的名字，
    /// 且第一个出现的节点保留原名（订阅里第一个同名节点通常是最想保留的那个）。
    #[test]
    fn many_duplicate_names_get_unique_tags() {
        let mut nodes: Vec<ProxyNode> = (0..200).map(|_| reality_vless()).collect();
        for n in nodes.iter_mut() {
            n.name = "香港 01".into();
        }
        uniquify_tags(&mut nodes);

        assert_eq!(nodes[0].name, "香港 01", "首个同名节点保留原名");
        let names: HashSet<&str> = nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names.len(), 200, "全部节点名字必须互不相同");
        // 序号连续：#2..#200，不应出现空洞或重复。
        for (i, n) in nodes.iter().enumerate().skip(1) {
            assert_eq!(n.name, format!("香港 01 #{}", i + 1));
        }
    }

    /// 不同基础名各自的计数器互不干扰。
    #[test]
    fn duplicate_counters_are_per_base_name() {
        let mut nodes: Vec<ProxyNode> = (0..4).map(|_| reality_vless()).collect();
        nodes[0].name = "A".into();
        nodes[1].name = "B".into();
        nodes[2].name = "A".into();
        nodes[3].name = "B".into();
        uniquify_tags(&mut nodes);
        assert_eq!(nodes[0].name, "A");
        assert_eq!(nodes[1].name, "B");
        assert_eq!(nodes[2].name, "A #2");
        assert_eq!(nodes[3].name, "B #2");
    }

    /// 显式写出的后缀不能与自动生成的名字撞车。
    #[test]
    fn explicit_suffix_does_not_collide() {
        let mut nodes: Vec<ProxyNode> = (0..3).map(|_| reality_vless()).collect();
        nodes[0].name = "节点 #2".into();
        nodes[1].name = "节点".into();
        nodes[2].name = "节点".into();
        uniquify_tags(&mut nodes);
        assert_eq!(nodes[0].name, "节点 #2");
        assert_eq!(nodes[1].name, "节点");
        assert_eq!(nodes[2].name, "节点 #3", "必须跳过已被显式占用的 #2");
    }

    #[test]
    fn api_controller_stays_on_localhost() {
        let cfg = generate_config(
            &[reality_vless()],
            &MihomoPorts {
                api_port: Some(19090),
                api_secret: Some("s3cret".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        assert_eq!(cfg["external-controller"], "127.0.0.1:19090");
        assert_eq!(cfg["secret"], "s3cret");
        assert_eq!(cfg["allow-lan"], false);
    }

    #[test]
    fn custom_rules_precede_template_and_override_final() {
        let rules = vec![
            CustomRule::parse("domain_suffix", "example.com", "PROXY").unwrap(),
            CustomRule::parse("ip_cidr", "10.0.0.0/8", "REJECT").unwrap(),
            CustomRule::parse("final", "", "DIRECT").unwrap(),
        ];
        let generated = rules_for(RoutingMode::Smart, true, &rules, true, false, false);
        let list: Vec<String> = generated
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        let custom = list
            .iter()
            .position(|r| r == "DOMAIN-SUFFIX,example.com,PROXY")
            .expect("自建域名规则应存在");
        let geo = list
            .iter()
            .position(|r| r == "GEOSITE,cn,DIRECT")
            .expect("内置模板应存在");
        assert!(custom < geo, "自建规则应先于内置模板命中");
        assert!(list.contains(&"IP-CIDR,10.0.0.0/8,REJECT,no-resolve".to_string()));
        assert_eq!(list.last().unwrap(), "MATCH,DIRECT");
    }

    #[test]
    fn rule_plan_is_single_source_of_truth() {
        // 金样测试：rule_plan 输出与 rules_for（生成 mihomo 行）严格一致。
        let custom = vec![
            CustomRule::parse("domain_suffix", "internal.corp", "DIRECT").unwrap(),
            CustomRule::parse("domain_keyword", "ads", "REJECT").unwrap(),
            CustomRule::parse("final", "", "DIRECT").unwrap(),
        ];
        for (mode, geo) in [
            (RoutingMode::Smart, true),
            (RoutingMode::Smart, false),
            (RoutingMode::Global, true),
            (RoutingMode::Direct, true),
        ] {
            let plan = rule_plan(mode, geo, &custom, true, false, false);
            let from_plan: Vec<String> = plan
                .iter()
                .flat_map(plan_to_mihomo_lines)
                .map(|v| v.as_str().unwrap().to_string())
                .collect();
            let direct = rules_for(mode, geo, &custom, true, false, false);
            let direct_str: Vec<String> = direct
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect();
            assert_eq!(from_plan, direct_str, "mode={mode:?} geo={geo}");
        }
    }

    #[test]
    fn rule_plan_google_before_ads() {
        let plan = rule_plan(RoutingMode::Smart, true, &[], true, false, false);
        let google = plan
            .iter()
            .position(|r| r.label == "geosite:google")
            .unwrap();
        let ads = plan
            .iter()
            .position(|r| r.label == "geosite:category-ads-all")
            .unwrap();
        assert!(google < ads, "google 应在 ads 之前（同域名双命中时走代理）");
    }

    #[test]
    fn rule_plan_global_applies_custom_before_match() {
        let custom = vec![CustomRule::parse("domain_suffix", "example.com", "DIRECT").unwrap()];
        let plan = rule_plan(RoutingMode::Global, true, &custom, true, false, false);
        let custom_pos = plan
            .iter()
            .position(|r| r.label == "domain-suffix:example.com")
            .unwrap();
        let final_pos = plan
            .iter()
            .position(|r| r.matcher == RuleMatch::Final)
            .unwrap();
        assert!(custom_pos < final_pos, "Global 模式自建规则应在 MATCH 之前");
    }

    // ===== AI 网站走非香港节点 =====

    /// 当前节点本身非香港时，AI 与 PROXY 走同一个出口（一次决策、两个组一致）。
    #[test]
    fn ai_group_prefers_current_node_when_it_is_not_hk() {
        let mut nodes = two_nodes();
        nodes.reverse(); // 日本 02（当前）, 香港 01
        let cfg = generate_config(
            &nodes,
            &MihomoPorts {
                ai_non_hk: true,
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        let groups = cfg["proxy-groups"].as_array().unwrap();
        let ai = groups.iter().find(|g| g["name"] == "AI").unwrap();
        assert_eq!(
            ai["proxies"],
            json!(["日本 02"]),
            "当前节点非香港时，AI 首选必须是它（与 PROXY 同出口）"
        );
        assert_eq!(groups[0]["proxies"][0], "日本 02", "PROXY 当前节点也在最前");
    }

    /// 当前节点是香港时，AI 退到池里第一个非香港节点，绝不选香港。
    #[test]
    fn ai_group_never_selects_hk_when_current_is_hk() {
        let cfg = generate_config(
            &two_nodes(),
            &MihomoPorts {
                ai_non_hk: true,
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        let ai = cfg["proxy-groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["name"] == "AI")
            .unwrap();
        let members: Vec<&str> = ai["proxies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m.as_str().unwrap())
            .collect();
        assert!(
            !members.iter().any(|name| name_is_hk(name)),
            "AI 成员不得包含香港节点: {members:?}"
        );
        assert_eq!(members.first().copied(), Some("日本 02"));
    }

    #[test]
    fn ai_group_and_rules_injected_when_enabled() {
        // two_nodes() = 香港 01 + 日本 02：存在非香港节点，应注入
        let cfg = generate_config(
            &two_nodes(),
            &MihomoPorts {
                ai_non_hk: true,
                ..Default::default()
            },
        )
        .unwrap()
        .config;

        let groups = cfg["proxy-groups"].as_array().unwrap();
        assert_eq!(
            groups[0]["name"], "PROXY",
            "PROXY 必须保持第一（上层按 [0] 取当前节点）"
        );
        assert_eq!(groups.len(), 2, "PROXY + AI");
        assert_eq!(groups[1]["name"], "AI");
        assert_eq!(groups[1]["type"], "select");
        assert_eq!(
            groups[1]["proxies"],
            json!(["日本 02"]),
            "AI 组只包含非香港节点，且不 include-all"
        );

        let rules: Vec<String> = cfg["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap().to_string())
            .collect();
        let chatgpt = rules
            .iter()
            .position(|r| r == "DOMAIN-SUFFIX,chatgpt.com,AI")
            .expect("静态兜底域名应存在");
        let openai = rules
            .iter()
            .position(|r| r == "GEOSITE,openai,AI")
            .expect("geosite:openai 应存在");
        let cn = rules
            .iter()
            .position(|r| r == "GEOSITE,cn,DIRECT")
            .expect("国内分类应存在");
        assert!(chatgpt < cn && openai < cn, "AI 规则必须先于国内分类");
        // gemini.google.com 同时命中 geosite:google（走 PROXY），AI 规则必须排在它前面
        let google = rules
            .iter()
            .position(|r| r == "GEOSITE,google,PROXY")
            .expect("geosite:google 应存在");
        let gemini = rules
            .iter()
            .position(|r| r == "DOMAIN-SUFFIX,gemini.google.com,AI")
            .expect("gemini 兜底应存在");
        assert!(gemini < google, "AI 规则必须先于 geosite:google");
    }

    #[test]
    fn ai_rules_absent_by_default_and_in_direct_mode() {
        // 默认关闭
        let cfg = generate_config(&two_nodes(), &MihomoPorts::default())
            .unwrap()
            .config;
        assert_eq!(cfg["proxy-groups"].as_array().unwrap().len(), 1);
        assert!(cfg["rules"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| !r.as_str().unwrap().ends_with(",AI")));

        // 直连模式即使开着也不注入（组用不上，规则全部 MATCH,DIRECT）
        let cfg = generate_config(
            &two_nodes(),
            &MihomoPorts {
                mode: RoutingMode::Direct,
                ai_non_hk: true,
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        assert_eq!(cfg["proxy-groups"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn ai_group_skipped_when_pool_is_all_hk() {
        // 全香港池：整组会变成空组（内核拒绝启动），必须整块不注入
        let mut nodes = vec![reality_vless(), reality_vless()];
        nodes[0].name = "香港 01".into();
        nodes[1].name = "🇭🇰 HK-02".into();
        let cfg = generate_config(
            &nodes,
            &MihomoPorts {
                ai_non_hk: true,
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        assert_eq!(
            cfg["proxy-groups"].as_array().unwrap().len(),
            1,
            "全香港池不应出现 AI 组"
        );
        assert!(cfg["rules"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| !r.as_str().unwrap().ends_with(",AI")));
    }

    #[test]
    fn ai_rules_in_global_mode_before_match() {
        let cfg = generate_config(
            &two_nodes(),
            &MihomoPorts {
                mode: RoutingMode::Global,
                ai_non_hk: true,
                ..Default::default()
            },
        )
        .unwrap()
        .config;
        let rules: Vec<String> = cfg["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap().to_string())
            .collect();
        let ai = rules
            .iter()
            .position(|r| r == "DOMAIN-SUFFIX,claude.ai,AI")
            .expect("Global 模式也应注入 AI 规则");
        let final_pos = rules.iter().position(|r| r == "MATCH,PROXY").unwrap();
        assert!(ai < final_pos, "AI 规则必须先于 MATCH 兜底");
    }

    #[test]
    fn hk_name_detection_matches_filter() {
        assert!(name_is_hk("香港 01"));
        assert!(name_is_hk("HK-Premium"));
        assert!(name_is_hk("🇭🇰 狮城专线"));
        assert!(name_is_hk("Hong Kong IEPL"));
        assert!(name_is_hk("hongkong-03"));
        assert!(!name_is_hk("日本 02"));
        assert!(!name_is_hk("Tokyo #1"));
        assert!(!name_is_hk("新加坡 SG"));
    }

    #[test]
    fn http1_and_h2_generate_distinct_networks() {
        use crate::node::*;
        let mk = |kind| ProxyNode {
            name: "t".into(),
            protocol: ProtocolKind::Vless,
            server: "1.2.3.4".into(),
            port: 443,
            uuid: Some("b831381d-6324-4d53-ad4f-8cda48b30811".into()),
            security: Security::Tls,
            transport: Transport {
                kind,
                path: Some("/path".into()),
                host: Some("h.example.com".into()),
                service_name: None,
            },
            ..Default::default()
        };
        let p1 = proxy_value(&mk(TransportKind::Http1)).unwrap();
        assert_eq!(p1["network"], "http", "Http1 应生成 network:http");
        assert!(p1.get("http-opts").is_some());

        let p2 = proxy_value(&mk(TransportKind::Http2)).unwrap();
        assert_eq!(p2["network"], "h2", "Http2 应生成 network:h2");
        assert!(p2.get("h2-opts").is_some());
    }

    #[test]
    fn old_http_json_deserializes_as_http2() {
        // 存量 config_json 里 "kind":"http" 应兜底为 Http2（保持现状不炸）。
        let t: Transport =
            serde_json::from_str(r#"{"kind":"http","path":"/p","host":"h","service_name":null}"#)
                .unwrap();
        assert_eq!(t.kind, TransportKind::Http2);
    }
}

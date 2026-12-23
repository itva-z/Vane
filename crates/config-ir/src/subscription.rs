//! 订阅内容嗅探与解析（设计文档 §6.1：自动识别格式并解析为统一 IR）。
//!
//! 支持格式：base64 节点列表、明文分享链接列表、Clash/Clash.Meta YAML、
//! sing-box JSON、SIP008 (JSON)。

use crate::node::*;
use crate::share_link::{b64_decode, looks_like_uri_line, parse_uri_list};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionFormat {
    Base64NodeList,
    UriList,
    ClashYaml,
    SingBoxJson,
    Sip008,
    Unknown,
}

/// 解析结果：成功节点 + 逐条失败原因（设计文档 §6.1 步骤 3）。
#[derive(Debug, Default)]
pub struct ParseOutcome {
    pub nodes: Vec<ProxyNode>,
    pub errors: Vec<String>,
    /// Clash 订阅里除节点以外的部分（策略组 / 规则 / 规则集）。
    ///
    /// 默认不生效：应用自己生成策略组与规则。只有订阅切到「原样模式」时，
    /// 这部分才会被写进内核配置。留着它是为了两件事：
    /// 1. 告诉用户「这份订阅含 N 个策略组、M 条规则，当前模式不生效」（明确降级声明）；
    /// 2. 用户切模式时不必重新下载订阅。
    pub clash: Option<ClashExtras>,
}

/// Clash 订阅里可透传的部分。
#[derive(Debug, Clone, Default)]
pub struct ClashExtras {
    /// 订阅自带的 `proxy-groups`（原样保存）。
    pub groups: Vec<Value>,
    /// 订阅自带的 `rules`（原样保存）。
    pub rules: Vec<String>,
    /// 订阅声明的 `rule-providers` 数量（只统计：规则集内容需另行下载）。
    pub providers: usize,
}

impl ClashExtras {
    /// 是否含有可透传的内容。
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty() && self.rules.is_empty() && self.providers == 0
    }
}

/// 去掉 UTF-8 BOM。
///
/// Rust 的 `char::is_whitespace` 不包含 U+FEFF，`trim_start()` 去不掉 BOM；
/// 带 BOM 的订阅会直接「无法识别的订阅格式」，整份订阅一条节点都读不出来。
fn strip_bom(raw: &str) -> &str {
    raw.trim_start_matches('\u{feff}')
}

/// 按内容特征嗅探订阅格式（不含 base64 分支）。
fn sniff_plain(raw: &str) -> SubscriptionFormat {
    let t = raw.trim_start();
    if t.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(t) {
            if v.get("outbounds").and_then(Value::as_array).is_some() {
                return SubscriptionFormat::SingBoxJson;
            }
            if v.get("servers").and_then(Value::as_array).is_some() {
                return SubscriptionFormat::Sip008;
            }
        }
        return SubscriptionFormat::Unknown;
    }
    if is_clash_yaml(t) {
        return SubscriptionFormat::ClashYaml;
    }
    if looks_like_uri_list(t) {
        return SubscriptionFormat::UriList;
    }
    SubscriptionFormat::Unknown
}

/// 按内容特征嗅探订阅格式。
pub fn sniff(raw: &str) -> SubscriptionFormat {
    let raw = strip_bom(raw);
    let plain = sniff_plain(raw);
    if plain != SubscriptionFormat::Unknown {
        return plain;
    }
    // 整体 base64：解码后再嗅探
    if let Ok(decoded) =
        b64_decode(raw.trim()).and_then(|b| String::from_utf8(b).map_err(|e| anyhow!("{e}")))
    {
        let d = decoded.trim_start();
        if is_clash_yaml(d) || looks_like_uri_list(d) || d.starts_with('{') {
            return SubscriptionFormat::Base64NodeList;
        }
    }
    SubscriptionFormat::Unknown
}

fn is_clash_yaml(t: &str) -> bool {
    t.starts_with("proxies:") || t.contains("\nproxies:")
}

fn looks_like_uri_list(t: &str) -> bool {
    t.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .any(looks_like_uri_line)
}

/// 解析订阅文本为统一 IR 节点列表。
pub fn parse(raw: &str) -> Result<ParseOutcome> {
    let raw = strip_bom(raw);
    match sniff_plain(raw) {
        SubscriptionFormat::UriList => Ok(uri_outcome(raw)),
        SubscriptionFormat::ClashYaml => parse_clash(raw),
        SubscriptionFormat::SingBoxJson => parse_singbox_json(raw),
        SubscriptionFormat::Sip008 => parse_sip008(raw),
        SubscriptionFormat::Unknown | SubscriptionFormat::Base64NodeList => {
            // 整体 base64：只解码一次，再按解码后的内容分派。
            // 解码后可能是 Clash YAML / sing-box JSON——按 URI 列表解析会得到
            // 0 个节点加一屏「不支持的分享链接协议」。
            let decoded = match b64_decode(raw.trim())
                .and_then(|b| String::from_utf8(b).map_err(|e| anyhow!("{e}")))
            {
                Ok(text) => text,
                Err(_) => bail!("{}", unknown_format_message(raw)),
            };
            match sniff_plain(&decoded) {
                SubscriptionFormat::UriList => Ok(uri_outcome(&decoded)),
                SubscriptionFormat::ClashYaml => parse_clash(&decoded),
                SubscriptionFormat::SingBoxJson => parse_singbox_json(&decoded),
                SubscriptionFormat::Sip008 => parse_sip008(&decoded),
                _ => bail!("{}", unknown_format_message(raw)),
            }
        }
    }
}

/// 无法识别订阅格式时的提示。
///
/// 带链接时不带内容预览：预览会把密码/UUID 之类的凭据带进错误信息，
/// 而错误信息会一路送到界面上。
fn unknown_format_message(raw: &str) -> String {
    if raw.contains("://") {
        return "无法识别的订阅格式（内容像链接列表，但不是受支持的协议）".to_string();
    }
    let preview: String = raw.trim().chars().take(32).collect();
    format!("无法识别的订阅格式（前 32 字符: {preview:?}）")
}

/// 订阅地址提取上限：防御超长粘贴拖垮添加流程。
const MAX_SUBSCRIPTION_URLS: usize = 100;

/// 从粘贴文本中提取订阅地址（订阅页「添加订阅」支持批量粘贴）。
///
/// 处理三种形态：
/// - 直接粘贴的 http/https 链接（多行、行内逗号/空格分隔均可）；
/// - 逐行 base64 包裹的订阅地址（解码后提取 URL）；
/// - 多条 base64 包裹的地址**无分隔符拼接**：每条地址独立编码时以
///   `https://` 的 base64 前缀（`aHR0cHM6Ly9` / `aHR0cDovL` /
///   带前导空格 `IGh0dHBzOi8v`）开头，按前缀切段逐段解码。
///
/// 去重保序，最多取 [`MAX_SUBSCRIPTION_URLS`] 条。
/// 去重收集器：保留首次出现顺序（`cap_urls` 的截断语义依赖顺序），
/// 同时用 HashSet 把「是否已存在」从线性扫描降到 O(1)。
struct UniqueUrls {
    out: Vec<String>,
    seen: HashSet<String>,
}

impl UniqueUrls {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            seen: HashSet::new(),
        }
    }

    fn push(&mut self, url: String) {
        if self.seen.insert(url.clone()) {
            self.out.push(url);
        }
    }

    fn is_empty(&self) -> bool {
        self.out.is_empty()
    }

    fn into_vec(self) -> Vec<String> {
        self.out
    }
}

pub fn extract_subscription_urls(text: &str) -> Vec<String> {
    let raw = strip_bom(text);
    let mut out = UniqueUrls::new();
    // 1. 明文 URL
    for url in find_urls(raw) {
        out.push(url);
    }
    if !out.is_empty() {
        return cap_urls(out.into_vec());
    }
    // 2. 逐行 base64：解码后可能是一段链接列表或单个地址
    let mut decoded_all = String::new();
    for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Ok(decoded) =
            b64_decode(line).and_then(|b| String::from_utf8(b).map_err(|e| anyhow!("{e}")))
        {
            decoded_all.push_str(&decoded);
            decoded_all.push('\n');
        }
    }
    if decoded_all.contains("http") {
        for url in find_urls(&decoded_all) {
            out.push(url);
        }
        if !out.is_empty() {
            return cap_urls(out.into_vec());
        }
    }
    // 3. 无分隔符拼接的多条 base64：按前缀切段逐段解码
    let squashed: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    for url in extract_from_base64_stream(&squashed) {
        out.push(url);
    }
    cap_urls(out.into_vec())
}

/// https:// / http:// 的 base64 前缀（地址从字节 0 独立编码时是确定的）：
/// `aHR0cHM6Ly9` = "https://"，`aHR0cDovL` = "http://"，
/// `IGh0dHBzOi8v` = " https://"（前导空格）。
const B64_URL_PREFIXES: [&str; 3] = ["aHR0cHM6Ly9", "aHR0cDovL", "IGh0dHBzOi8v"];

/// 把无分隔符拼接的 base64 流按 URL 前缀切段，逐段解码提取 URL。
fn extract_from_base64_stream(squashed: &str) -> Vec<String> {
    let mut positions: Vec<usize> = Vec::new();
    for prefix in B64_URL_PREFIXES {
        let mut from = 0;
        while let Some(pos) = squashed[from..].find(prefix) {
            positions.push(from + pos);
            from += pos + prefix.len();
        }
    }
    positions.sort_unstable();
    positions.dedup();
    if positions.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (i, &start) in positions.iter().enumerate() {
        let end = positions.get(i + 1).copied().unwrap_or(squashed.len());
        // 前一段的 `=` padding 会落在切段头部：b64_decode 容忍缺失/多余 padding。
        let seg = squashed[start..end].trim_matches('=');
        if seg.is_empty() {
            continue;
        }
        if let Ok(decoded) =
            b64_decode(seg).and_then(|b| String::from_utf8(b).map_err(|e| anyhow!("{e}")))
        {
            out.extend(find_urls(&decoded));
        }
    }
    out
}

/// 从文本中提取 http/https 链接：遇到空白、引号、逗号等分隔符即截断。
fn find_urls(text: &str) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < text.len() {
        let scheme = if lower[pos..].starts_with("https://") {
            8
        } else if lower[pos..].starts_with("http://") {
            7
        } else {
            // 前进到下一个字符边界（to_ascii_lowercase 保长度，安全切片）
            pos += text[pos..].chars().next().map_or(1, char::len_utf8);
            continue;
        };
        let mut end = pos + scheme;
        while end < text.len() {
            let Some(ch) = text[end..].chars().next() else {
                break;
            };
            if ch.is_whitespace()
                || !ch.is_ascii()
                || matches!(ch, '"' | '\'' | '<' | '>' | '`' | ',' | ';' | '|' | '(')
            {
                break;
            }
            end += ch.len_utf8();
        }
        // 收尾的 `.` / `)` 多半是句子标点，不属于 URL
        let url = text[pos..end].trim_end_matches(['.', ')']);
        if url.len() > 8 {
            out.push(url.to_string());
        }
        pos = end;
    }
    out
}

fn cap_urls(mut out: Vec<String>) -> Vec<String> {
    if out.len() > MAX_SUBSCRIPTION_URLS {
        out.truncate(MAX_SUBSCRIPTION_URLS);
    }
    out
}

fn uri_outcome(text: &str) -> ParseOutcome {
    let (nodes, errors) = parse_uri_list(text);
    ParseOutcome {
        nodes,
        errors,
        clash: None,
    }
}

/// 导入文本解析（节点页「直接导入」入口：分享链接或本地 Clash/mihomo YAML）。
///
/// 依次尝试：明文链接列表 → 明文 Clash YAML → 整体 base64（解码后再按前两者判断）。
/// base64 兜底是因为用户复制到的常常是一整块 base64，而不是解码后的内容。
///
/// 与 [`parse`] 的分工：导入只取节点；Clash 的 `proxy-groups` / `rules` 在导入场景
/// 不生效（应用自己生成策略组与规则），所以这里只返回节点和逐条错误。
pub fn parse_import_text(text: &str) -> (Vec<ProxyNode>, Vec<String>) {
    let raw = strip_bom(text);
    let (nodes, errors) = parse_uri_list(raw);
    if !nodes.is_empty() || !errors.is_empty() {
        return (nodes, errors);
    }
    // 本地 Clash/mihomo YAML 直接导入：与订阅共用同一个解析器，只取节点。
    if is_clash_yaml(raw) {
        return clash_import(raw);
    }
    // 整体 base64：解码后可能是链接列表或 Clash YAML。
    if let Ok(decoded) =
        b64_decode(raw.trim()).and_then(|b| String::from_utf8(b).map_err(|e| anyhow!("{e}")))
    {
        let d = decoded.trim_start();
        if is_clash_yaml(d) {
            return clash_import(&decoded);
        }
        if looks_like_uri_list(d) {
            return parse_uri_list(&decoded);
        }
    }
    (Vec::new(), Vec::new())
}

/// 导入场景的 Clash YAML：只用节点，不保留策略组/规则。
fn clash_import(raw: &str) -> (Vec<ProxyNode>, Vec<String>) {
    match parse_clash(raw) {
        Ok(outcome) => (outcome.nodes, outcome.errors),
        Err(error) => (Vec::new(), vec![format!("{error:#}")]),
    }
}

// ---------- Clash / Clash.Meta YAML ----------

fn parse_clash(raw: &str) -> Result<ParseOutcome> {
    // 只取需要的段：proxies 必取；proxy-groups / rules 一并取出（供「原样模式」
    // 透传与「该订阅含多少策略组/规则」的明确声明）。rule-providers 只数个数，
    // 不物化内容——规则集文件由应用单独下载。
    let doc: ClashDoc = serde_yaml::from_str(raw).context("Clash YAML 解析失败")?;
    let providers = doc.rule_providers_count();
    let groups = doc.proxy_groups.unwrap_or_default();
    let rules = doc.rules.unwrap_or_default();
    let mut out = ParseOutcome::default();
    let proxies = doc
        .proxies
        .ok_or_else(|| anyhow!("Clash YAML 缺少 proxies 列表"))?;
    for (i, p) in proxies.iter().enumerate() {
        match clash_proxy_to_node(p) {
            Ok(n) => out.nodes.push(n),
            Err(e) => out.errors.push(format!("proxies[{}]: {e}", i + 1)),
        }
    }
    let extras = ClashExtras {
        groups,
        providers,
        rules,
    };
    if !extras.is_empty() {
        out.clash = Some(extras);
    }
    Ok(out)
}

/// Clash 文档：取 proxies / proxy-groups / rules 三段。
#[derive(serde::Deserialize)]
struct ClashDoc {
    #[serde(default)]
    proxies: Option<Vec<Value>>,
    #[serde(default, rename = "proxy-groups")]
    proxy_groups: Option<Vec<Value>>,
    #[serde(default)]
    rules: Option<Vec<String>>,
    #[serde(default, rename = "rule-providers")]
    rule_providers: Option<serde_yaml::Value>,
}

impl ClashDoc {
    /// 规则集数量：`rule-providers` 是一个映射，键数即数量。
    fn rule_providers_count(&self) -> usize {
        match &self.rule_providers {
            Some(serde_yaml::Value::Mapping(map)) => map.len(),
            _ => 0,
        }
    }
}

fn get_str<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// ss 加密方式白名单（mihomo/shadowsocks-rust 支持的子集）。
const SS_CIPHERS: &[&str] = &[
    "aes-128-gcm",
    "aes-256-gcm",
    "chacha20-ietf-poly1305",
    "xchacha20-ietf-poly1305",
    "2022-blake3-aes-128-gcm",
    "2022-blake3-aes-256-gcm",
    "2022-blake3-chacha20-ietf-poly1305",
    "plain",
    "none",
    // 兼容旧版 SS
    "aes-128-cfb",
    "aes-256-cfb",
    "aes-128-ctr",
    "aes-256-ctr",
    "chacha20-ietf",
    "rc4-md5",
];

fn get_u16(v: &Value, k: &str) -> Option<u16> {
    v.get(k)
        .and_then(Value::as_u64)
        // 越界不能静默截断：70000 会变成 4464，节点连到错误端口。
        .and_then(|x| u16::try_from(x).ok())
        .or_else(|| {
            v.get(k)
                .and_then(Value::as_str)
                .and_then(|s| s.trim().parse().ok())
        })
}

fn get_bool(v: &Value, k: &str) -> bool {
    // 机场 YAML 常把布尔写成字符串（tls: "true"），漏识别会把节点当明文。
    match v.get(k) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
        }
        _ => false,
    }
}

fn get_str_vec(v: &Value, k: &str) -> Vec<String> {
    v.get(k)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn opt_string(v: &Value, k: &str) -> Option<String> {
    get_str(v, k).filter(|s| !s.is_empty()).map(String::from)
}

fn get_u32(v: &Value, k: &str) -> Option<u32> {
    v.get(k)
        .and_then(Value::as_u64)
        .and_then(|x| u32::try_from(x).ok())
        .or_else(|| {
            v.get(k)
                .and_then(Value::as_str)
                .and_then(|s| s.trim().parse().ok())
        })
}

fn get_u8_vec(v: &Value, k: &str) -> Vec<u8> {
    v.get(k)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_u64())
                .filter(|x| *x <= 255)
                .map(|x| x as u8)
                .collect()
        })
        .unwrap_or_default()
}

fn clash_transport(p: &Value) -> Transport {
    match get_str(p, "network").unwrap_or("tcp") {
        "ws" => {
            let ws = p.get("ws-opts");
            let host = ws
                .and_then(|w| w.get("headers"))
                .and_then(|h| h.get("Host").or_else(|| h.get("host")))
                .and_then(Value::as_str)
                .map(String::from);
            Transport {
                kind: TransportKind::Ws,
                path: ws.and_then(|w| opt_string(w, "path")),
                host,
                service_name: None,
            }
        }
        "grpc" => Transport {
            kind: TransportKind::Grpc,
            path: None,
            host: None,
            service_name: p
                .get("grpc-opts")
                .and_then(|g| opt_string(g, "grpc-service-name")),
        },
        "h2" => Transport {
            kind: TransportKind::Http2,
            path: p.get("h2-opts").and_then(|h| opt_string(h, "path")),
            host: p
                .get("h2-opts")
                .and_then(|h| h.get("host"))
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .map(String::from),
            service_name: None,
        },
        "httpupgrade" => Transport {
            kind: TransportKind::HttpUpgrade,
            path: p
                .get("httpupgrade-opts")
                .and_then(|o| opt_string(o, "path")),
            host: p
                .get("httpupgrade-opts")
                .and_then(|o| opt_string(o, "host")),
            service_name: None,
        },
        _ => Transport::default(),
    }
}

fn clash_proxy_to_node(p: &Value) -> Result<ProxyNode> {
    let typ = get_str(p, "type").ok_or_else(|| anyhow!("缺少 type"))?;
    let mut n = ProxyNode {
        name: get_str(p, "name").unwrap_or("unnamed").to_string(),
        server: get_str(p, "server")
            .ok_or_else(|| anyhow!("缺少 server"))?
            .to_string(),
        port: get_u16(p, "port").ok_or_else(|| anyhow!("缺少 port"))?,
        ..Default::default()
    };
    n.transport = clash_transport(p);
    n.insecure = get_bool(p, "skip-cert-verify");
    n.alpn = get_str_vec(p, "alpn");
    match typ {
        "ss" => {
            n.protocol = ProtocolKind::Shadowsocks;
            n.method = opt_string(p, "cipher");
            n.password = opt_string(p, "password");
            // cipher 必须命中白名单，否则连接必然失败——提前拒绝避免无效节点入库。
            if let Some(ref m) = n.method {
                if !SS_CIPHERS.contains(&m.as_str()) {
                    bail!("ss 节点不支持的加密方式: {m}");
                }
            }
        }
        "ssr" => {
            n.protocol = ProtocolKind::ShadowsocksR;
            n.method = opt_string(p, "cipher");
            n.password = opt_string(p, "password");
            n.ssr_protocol = opt_string(p, "protocol");
            n.ssr_obfs = opt_string(p, "obfs");
            n.ssr_protocol_param = opt_string(p, "protocol-param");
            n.ssr_obfs_param = opt_string(p, "obfs-param");
        }
        "vmess" => {
            n.protocol = ProtocolKind::Vmess;
            n.uuid = opt_string(p, "uuid");
            n.alter_id = get_u16(p, "alterId").unwrap_or(0);
            n.vmess_security = get_str(p, "cipher").unwrap_or("auto").to_string();
            n.sni = opt_string(p, "servername");
            if get_bool(p, "tls") {
                n.security = Security::Tls;
            }
        }
        "vless" => {
            n.protocol = ProtocolKind::Vless;
            n.uuid = opt_string(p, "uuid");
            n.flow = opt_string(p, "flow");
            n.sni = opt_string(p, "servername");
            if get_bool(p, "tls") {
                n.security = Security::Tls;
            }
            if let Some(r) = p.get("reality-opts") {
                n.security = Security::Reality;
                n.reality = Some(RealitySettings {
                    public_key: get_str(r, "public-key").unwrap_or_default().to_string(),
                    short_id: get_str(r, "short-id").unwrap_or_default().to_string(),
                    fingerprint: get_str(p, "client-fingerprint")
                        .unwrap_or("chrome")
                        .to_string(),
                });
            }
        }
        "trojan" => {
            n.protocol = ProtocolKind::Trojan;
            n.password = opt_string(p, "password");
            n.sni = opt_string(p, "sni");
            // Clash 的 trojan 基于 TLS
            n.security = Security::Tls;
        }
        "hysteria2" | "hy2" => {
            n.protocol = ProtocolKind::Hysteria2;
            n.password = opt_string(p, "password");
            n.sni = opt_string(p, "sni");
            n.obfs_password = opt_string(p, "obfs-password");
            n.security = Security::Tls;
        }
        "tuic" => {
            n.protocol = ProtocolKind::Tuic;
            n.uuid = opt_string(p, "uuid");
            n.password = opt_string(p, "password");
            n.congestion_control = opt_string(p, "congestion-controller");
            n.udp_relay_mode = opt_string(p, "udp-relay-mode");
            n.sni = opt_string(p, "sni");
            n.security = Security::Tls;
        }
        "socks5" | "socks" => {
            n.protocol = ProtocolKind::Socks5;
            n.username = opt_string(p, "username");
            n.password = opt_string(p, "password");
            n.sni = opt_string(p, "sni");
            if get_bool(p, "tls") {
                n.security = Security::Tls;
            }
        }
        "anytls" => {
            n.protocol = ProtocolKind::AnyTls;
            n.password = opt_string(p, "password").or_else(|| opt_string(p, "auth-str"));
            if n.password.is_none() {
                bail!("anytls 节点缺少 password");
            }
            n.sni = opt_string(p, "sni");
            n.security = Security::Tls;
        }
        "hysteria" => {
            n.protocol = ProtocolKind::Hysteria;
            n.password = opt_string(p, "auth-str")
                .or_else(|| opt_string(p, "auth_str"))
                .or_else(|| opt_string(p, "auth"));
            n.up_mbps = get_u32(p, "up").or_else(|| get_u32(p, "upmbps"));
            n.down_mbps = get_u32(p, "down").or_else(|| get_u32(p, "downmbps"));
            n.obfs = opt_string(p, "obfs");
            n.sni = opt_string(p, "sni");
            n.security = Security::Tls;
        }
        "wireguard" => {
            n.protocol = ProtocolKind::WireGuard;
            n.private_key = opt_string(p, "private-key");
            n.public_key = opt_string(p, "public-key");
            n.preshared_key = opt_string(p, "preshared-key");
            if n.private_key.is_none() {
                bail!("wireguard 节点缺少 private-key");
            }
            if n.public_key.is_none() {
                bail!("wireguard 节点缺少 public-key");
            }
            let mut addrs = Vec::new();
            if let Some(ip) = opt_string(p, "ip") {
                addrs.push(ip);
            }
            if let Some(ip6) = opt_string(p, "ipv6") {
                addrs.push(ip6);
            }
            n.addresses = addrs;
            n.mtu = get_u32(p, "mtu");
            n.reserved = get_u8_vec(p, "reserved");
        }
        other => bail!("Clash 节点类型 {other} 暂不支持"),
    }
    Ok(n)
}

// ---------- sing-box JSON ----------

fn parse_singbox_json(raw: &str) -> Result<ParseOutcome> {
    let v: Value = serde_json::from_str(raw).context("sing-box JSON 解析失败")?;
    let arr = v
        .get("outbounds")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("缺少 outbounds"))?;
    let mut out = ParseOutcome::default();
    for (i, ob) in arr.iter().enumerate() {
        match singbox_outbound_to_node(ob) {
            Ok(Some(n)) => out.nodes.push(n),
            Ok(None) => {}
            Err(e) => out.errors.push(format!("outbounds[{}]: {e}", i + 1)),
        }
    }
    Ok(out)
}

/// 返回 Ok(None) 表示非出站节点（selector/urltest/direct 等），跳过。
fn singbox_outbound_to_node(ob: &Value) -> Result<Option<ProxyNode>> {
    let typ = match get_str(ob, "type") {
        Some(t) => t,
        None => return Ok(None),
    };
    let supported = matches!(
        typ,
        "shadowsocks" | "vmess" | "vless" | "trojan" | "hysteria2" | "tuic"
    );
    if !supported {
        return Ok(None);
    }
    let mut n = ProxyNode {
        name: get_str(ob, "tag").unwrap_or("unnamed").to_string(),
        server: get_str(ob, "server")
            .ok_or_else(|| anyhow!("缺少 server"))?
            .to_string(),
        port: u16::try_from(
            ob.get("server_port")
                .and_then(Value::as_u64)
                .ok_or_else(|| anyhow!("缺少 server_port"))?,
        )
        .map_err(|_| anyhow!("server_port 超出 1-65535"))?,
        ..Default::default()
    };
    if let Some(t) = ob.get("tls") {
        let enabled = t.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        if enabled {
            let reality_on = t
                .get("reality")
                .and_then(|r| r.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            n.security = if reality_on {
                Security::Reality
            } else {
                Security::Tls
            };
            n.sni = opt_string(t, "server_name");
            n.insecure = get_bool(t, "insecure");
            n.alpn = get_str_vec(t, "alpn");
            if reality_on {
                let r = t.get("reality").unwrap();
                n.reality = Some(RealitySettings {
                    public_key: get_str(r, "public_key").unwrap_or_default().to_string(),
                    short_id: get_str(r, "short_id").unwrap_or_default().to_string(),
                    fingerprint: t
                        .get("utls")
                        .and_then(|u| opt_string(u, "fingerprint"))
                        .unwrap_or_else(|| "chrome".to_string()),
                });
            }
        }
    }
    if let Some(tr) = ob.get("transport") {
        n.transport = match get_str(tr, "type").unwrap_or("") {
            "ws" => Transport {
                kind: TransportKind::Ws,
                path: opt_string(tr, "path"),
                host: tr
                    .get("headers")
                    .and_then(|h| h.get("Host").or_else(|| h.get("host")))
                    .and_then(Value::as_str)
                    .map(String::from),
                service_name: None,
            },
            "grpc" => Transport {
                kind: TransportKind::Grpc,
                path: None,
                host: None,
                service_name: opt_string(tr, "service_name"),
            },
            "http" => Transport {
                kind: TransportKind::Http1,
                path: opt_string(tr, "path"),
                host: tr
                    .get("host")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(Value::as_str)
                    .map(String::from),
                service_name: None,
            },
            "httpupgrade" => Transport {
                kind: TransportKind::HttpUpgrade,
                path: opt_string(tr, "path"),
                host: opt_string(tr, "host"),
                service_name: None,
            },
            _ => Transport::default(),
        };
    }
    match typ {
        "shadowsocks" => {
            n.protocol = ProtocolKind::Shadowsocks;
            n.method = opt_string(ob, "method");
            n.password = opt_string(ob, "password");
        }
        "vmess" => {
            n.protocol = ProtocolKind::Vmess;
            n.uuid = opt_string(ob, "uuid");
            n.vmess_security = get_str(ob, "security").unwrap_or("auto").to_string();
            n.alter_id = match ob.get("alter_id").and_then(Value::as_u64) {
                Some(v) => u16::try_from(v).map_err(|_| anyhow!("alter_id 超出 1-65535: {v}"))?,
                None => 0,
            };
        }
        "vless" => {
            n.protocol = ProtocolKind::Vless;
            n.uuid = opt_string(ob, "uuid");
            n.flow = opt_string(ob, "flow");
        }
        "trojan" => {
            n.protocol = ProtocolKind::Trojan;
            n.password = opt_string(ob, "password");
        }
        "hysteria2" => {
            n.protocol = ProtocolKind::Hysteria2;
            n.password = opt_string(ob, "password");
            n.obfs_password = ob.get("obfs").and_then(|o| opt_string(o, "password"));
        }
        "tuic" => {
            n.protocol = ProtocolKind::Tuic;
            n.uuid = opt_string(ob, "uuid");
            n.password = opt_string(ob, "password");
            n.congestion_control = opt_string(ob, "congestion_control");
            n.udp_relay_mode = opt_string(ob, "udp_relay_mode");
        }
        other => bail!("不支持的出站类型: {other}"),
    }
    Ok(Some(n))
}

// ---------- SIP008（Shadowsocks JSON） ----------

fn parse_sip008(raw: &str) -> Result<ParseOutcome> {
    let v: Value = serde_json::from_str(raw).context("SIP008 JSON 解析失败")?;
    let arr = v
        .get("servers")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("缺少 servers"))?;
    let mut out = ParseOutcome::default();
    for (i, s) in arr.iter().enumerate() {
        let node = ProxyNode {
            name: get_str(s, "remarks")
                .or_else(|| get_str(s, "server"))
                .unwrap_or("unnamed")
                .to_string(),
            protocol: ProtocolKind::Shadowsocks,
            server: get_str(s, "server")
                .ok_or_else(|| anyhow!("缺少 server"))?
                .to_string(),
            port: u16::try_from(
                s.get("server_port")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| anyhow!("缺少 server_port"))?,
            )
            .map_err(|_| anyhow!("server_port 超出 1-65535"))?,
            method: opt_string(s, "method"),
            password: opt_string(s, "password"),
            ..Default::default()
        };
        if node.method.is_none() || node.password.is_none() {
            out.errors
                .push(format!("servers[{}]: 缺少 method 或 password", i + 1));
            continue;
        }
        out.nodes.push(node);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Clash 订阅里的策略组 / 规则 / 规则集要被抓出来：
    /// 一是原样模式要透传，二是界面要明确告诉用户「这些在当前模式下不生效」。
    #[test]
    fn clash_extras_are_captured() {
        let yaml = r#"
proxies:
  - name: 香港 01
    type: trojan
    server: a.example.com
    port: 443
    password: pw
proxy-groups:
  - name: 节点选择
    type: select
    proxies: [香港 01, DIRECT]
  - name: 自动
    type: url-test
    proxies: [香港 01]
rules:
  - DOMAIN-SUFFIX,netflix.com,节点选择
  - MATCH,节点选择
rule-providers:
  cn:
    type: http
    behavior: domain
    url: https://example.com/cn.yaml
    path: ./cn.yaml
  ads:
    type: http
    behavior: domain
    url: https://example.com/ads.yaml
    path: ./ads.yaml
"#;
        let outcome = parse(yaml).unwrap();
        assert_eq!(outcome.nodes.len(), 1);
        let extras = outcome.clash.expect("Clash 订阅必须带出 extras");
        assert_eq!(extras.groups.len(), 2);
        assert_eq!(extras.rules.len(), 2);
        assert_eq!(extras.providers, 2, "规则集只数个数，不物化内容");
    }

    /// 纯节点列表没有 extras：界面据此显示「该订阅只有节点」。
    #[test]
    fn plain_uri_list_has_no_clash_extras() {
        let outcome = parse("trojan://pw@a.example.com:443#node").unwrap();
        assert!(outcome.clash.is_none());
    }

    #[test]
    fn sniff_all_formats() {
        assert_eq!(sniff("{\"outbounds\":[]}"), SubscriptionFormat::SingBoxJson);
        assert_eq!(
            sniff("{\"version\":\"1\",\"servers\":[]}"),
            SubscriptionFormat::Sip008
        );
        assert_eq!(
            sniff("proxies:\n  - name: a"),
            SubscriptionFormat::ClashYaml
        );
        assert_eq!(
            sniff("ss://YWVzLTI1Ni1nY206cHdAMy40LjUuNjo0NDMj\n"),
            SubscriptionFormat::UriList
        );
        // base64("ss://x") → base64 节点列表
        let b64 = base64_of("ss://YWVzLTI1Ni1nY206cHdAMy40LjUuNjo0NDMj");
        assert_eq!(sniff(&b64), SubscriptionFormat::Base64NodeList);
        assert_eq!(sniff("random text"), SubscriptionFormat::Unknown);
    }

    /// 带 BOM 的订阅必须照样能解析：
    /// Rust 的 trim_start 去不掉 U+FEFF，整份订阅会直接「无法识别」。
    #[test]
    fn parses_utf8_bom_prefixed_subscription() {
        let link = format!("ss://{}", base64_of("aes-256-gcm:pw@3.4.5.6:443"));
        let raw = format!("\u{feff}{link}\n");
        let out = parse(&raw).unwrap();
        assert_eq!(out.nodes.len(), 1, "错误: {:?}", out.errors);
        assert_eq!(out.nodes[0].server, "3.4.5.6");
    }

    /// 导入文本：整段 base64 包裹的链接列表要能解开（节点页「批量导入」入口）；
    /// 明文的多链接一行也要能拆开。
    #[test]
    fn import_text_unwraps_base64_and_splits_multi_links() {
        let a = "ss://aes-256-gcm:pw@1.1.1.1:1111#A";
        let b = "ss://aes-256-gcm:pw@2.2.2.2:2222#B";
        let blob = base64_of(&format!("{a}\n{b}"));
        let (nodes, errors) = parse_import_text(&blob);
        assert_eq!(nodes.len(), 2, "errors: {errors:?}");
        assert_eq!(nodes[1].server, "2.2.2.2");

        // 明文：一行多条 + 序号装饰
        let (nodes, errors) = parse_import_text(&format!("1. {a} {b}"));
        assert_eq!(nodes.len(), 2, "errors: {errors:?}");
        assert_eq!(nodes[1].server, "2.2.2.2");
    }

    /// 订阅地址提取：base64 包裹的订阅地址（逐行 / 无分隔符拼接）、明文多条、去重。
    #[test]
    fn extract_subscription_urls_handles_base64_variants() {
        let u1 = "https://sub.example.com/cly/user/token/82de9378a0cd71d8ede0dd12ed0d19aa";
        let u2 = "https://sub.example.com/cly/user/token/2be305b6d1689d2e1e5e38e1f90c3fde";
        let u3 = "https://sub.example.com/cly/user/token/6767358367cda81c9106fa002fc4f83f";

        // 用户真实形态：逐行 base64，第一条带前导空格（因此前缀是 "IGh0…"）
        let with_newlines = format!(
            "{}\n{}\n{}",
            base64_of(&format!(" {u1}")),
            base64_of(u2),
            base64_of(u3)
        );
        let urls = extract_subscription_urls(&with_newlines);
        assert_eq!(
            urls,
            vec![u1.to_string(), u2.to_string(), u3.to_string()],
            "逐行 base64"
        );

        // 无分隔符拼接成一坨：按 https:// 的 base64 前缀切段
        let concatenated = format!(
            "{}{}{}",
            base64_of(&format!(" {u1}")),
            base64_of(u2),
            base64_of(u3)
        );
        let urls = extract_subscription_urls(&concatenated);
        assert_eq!(
            urls,
            vec![u1.to_string(), u2.to_string(), u3.to_string()],
            "无分隔符拼接"
        );

        // 明文多条（换行 + 逗号）
        let urls = extract_subscription_urls(&format!("{u1}\n{u2},{u3}"));
        assert_eq!(urls.len(), 3);

        // 去重保序
        let urls = extract_subscription_urls(&format!("{u1}\n{u1}"));
        assert_eq!(urls, vec![u1.to_string()]);

        // 非 URL 文本：不产出
        assert!(extract_subscription_urls("hello world").is_empty());
        assert!(extract_subscription_urls(&base64_of("hello world")).is_empty());
    }

    /// base64 包着的 Clash YAML 必须按 YAML 解析：
    /// 当成 URI 列表会得到 0 个节点加一屏「不支持的协议」。
    #[test]
    fn parses_base64_wrapped_clash_yaml() {
        let yaml = "proxies:\n  - name: a\n    type: ss\n    server: 1.2.3.4\n    port: 443\n    cipher: aes-256-gcm\n    password: pw\n";
        let raw = base64_of(yaml);
        let out = parse(&raw).unwrap();
        assert_eq!(out.nodes.len(), 1, "错误: {:?}", out.errors);
        assert_eq!(out.nodes[0].name, "a");
    }

    /// 节点页「直接导入」也要收本地 Clash/mihomo YAML（明文与整体 base64 两种）。
    #[test]
    fn import_text_accepts_clash_yaml() {
        let yaml = "proxies:\n  - name: a\n    type: ss\n    server: 1.2.3.4\n    port: 443\n    cipher: aes-256-gcm\n    password: pw\n";

        let (nodes, errors) = parse_import_text(yaml);
        assert_eq!(nodes.len(), 1, "明文 YAML errors: {errors:?}");
        assert_eq!(nodes[0].name, "a");
        assert_eq!(nodes[0].server, "1.2.3.4");

        let (nodes, errors) = parse_import_text(&base64_of(yaml));
        assert_eq!(nodes.len(), 1, "base64 YAML errors: {errors:?}");
        assert_eq!(nodes[0].name, "a");
    }

    /// 不是 YAML、也不是链接的文本仍然解析不出节点（不误报成功）。
    #[test]
    fn import_text_ignores_plain_text() {
        let (nodes, errors) = parse_import_text("hello world");
        assert!(nodes.is_empty());
        assert!(errors.is_empty());
    }

    #[test]
    fn parse_clash_new_protocols() {
        // 覆盖 2025 后常见但此前缺失的四种类型（真实订阅中出现频率很高）
        let raw = r#"
proxies:
- type: socks5
  name: s5
  server: 10.0.0.1
  port: 1080
  username: u
  password: p
- type: anytls
  name: any
  server: 1.1.1.1
  port: 8443
  password: pw
  sni: a.example.com
- type: hysteria
  name: hy1
  server: 2.2.2.2
  port: 443
  auth-str: secret
  up: 30
  down: 200
  obfs: salamander
  sni: b.example.com
- type: wireguard
  name: wg
  server: 3.3.3.3
  port: 2408
  ip: 172.16.0.2
  ipv6: fd01::2
  private-key: PRIV
  public-key: PUB
  preshared-key: PSK
  reserved: [1, 2, 3]
  mtu: 1280
"#;
        let out = parse(raw).unwrap();
        assert_eq!(out.nodes.len(), 4, "错误: {:?}", out.errors);
        assert!(out.errors.is_empty());

        let s5 = &out.nodes[0];
        assert_eq!(s5.protocol, ProtocolKind::Socks5);
        assert_eq!(s5.username.as_deref(), Some("u"));
        assert_eq!(s5.password.as_deref(), Some("p"));

        let any = &out.nodes[1];
        assert_eq!(any.protocol, ProtocolKind::AnyTls);
        assert_eq!(any.password.as_deref(), Some("pw"));
        assert_eq!(any.sni.as_deref(), Some("a.example.com"));
        assert_eq!(any.security, Security::Tls);

        let hy = &out.nodes[2];
        assert_eq!(hy.protocol, ProtocolKind::Hysteria);
        assert_eq!(hy.password.as_deref(), Some("secret"));
        assert_eq!(hy.up_mbps, Some(30));
        assert_eq!(hy.down_mbps, Some(200));
        assert_eq!(hy.obfs.as_deref(), Some("salamander"));

        let wg = &out.nodes[3];
        assert_eq!(wg.protocol, ProtocolKind::WireGuard);
        assert_eq!(wg.private_key.as_deref(), Some("PRIV"));
        assert_eq!(wg.public_key.as_deref(), Some("PUB"));
        assert_eq!(wg.preshared_key.as_deref(), Some("PSK"));
        assert_eq!(wg.addresses, vec!["172.16.0.2", "fd01::2"]);
        assert_eq!(wg.reserved, vec![1, 2, 3]);
        assert_eq!(wg.mtu, Some(1280));
    }

    #[test]
    fn wireguard_and_anytls_reject_missing_credentials() {
        let wg = r#"
proxies:
- type: wireguard
  name: wg
  server: 3.3.3.3
  port: 2408
  ip: 172.16.0.2
"#;
        let out = parse(wg).unwrap();
        assert!(out.nodes.is_empty());
        assert!(out.errors[0].contains("private-key"));

        let any = r#"
proxies:
- type: anytls
  name: any
  server: 1.1.1.1
  port: 8443
"#;
        let out = parse(any).unwrap();
        assert!(out.nodes.is_empty());
        assert!(out.errors[0].contains("password"));
    }

    fn base64_of(s: &str) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(s)
    }

    #[test]
    fn parse_clash_vmess_ws() {
        let yaml = r#"
proxies:
  - name: "vmess-ws"
    type: vmess
    server: 1.2.3.4
    port: 443
    uuid: b831381d-6324-4d53-ad4f-8cda48b30811
    alterId: 0
    cipher: auto
    tls: true
    servername: example.com
    skip-cert-verify: true
    network: ws
    ws-opts:
      path: /ray
      headers:
        Host: cdn.example.com
  - name: "ss-one"
    type: ss
    server: 5.6.7.8
    port: 8388
    cipher: aes-256-gcm
    password: "pw1"
  - name: "bad-one"
    type: mystery
"#;
        let out = parse(yaml).unwrap();
        assert_eq!(out.nodes.len(), 2);
        assert_eq!(out.errors.len(), 1);

        let vm = &out.nodes[0];
        assert_eq!(vm.protocol, ProtocolKind::Vmess);
        assert_eq!(vm.security, Security::Tls);
        assert_eq!(vm.sni.as_deref(), Some("example.com"));
        assert!(vm.insecure);
        assert_eq!(vm.transport.kind, TransportKind::Ws);
        assert_eq!(vm.transport.path.as_deref(), Some("/ray"));
        assert_eq!(vm.transport.host.as_deref(), Some("cdn.example.com"));

        let ss = &out.nodes[1];
        assert_eq!(ss.method.as_deref(), Some("aes-256-gcm"));
        assert_eq!(ss.password.as_deref(), Some("pw1"));
    }

    #[test]
    fn parse_clash_vless_reality() {
        let yaml = r#"
proxies:
  - name: vless-r
    type: vless
    server: 1.2.3.4
    port: 443
    uuid: b831381d-6324-4d53-ad4f-8cda48b30811
    flow: xtls-rprx-vision
    tls: true
    servername: www.microsoft.com
    client-fingerprint: chrome
    reality-opts:
      public-key: SbVKOEMjK0sIlbwg4akyBg5mL5KZwwB-ed4eEE7YnRc
      short-id: "6ba85179"
    network: tcp
"#;
        let out = parse(yaml).unwrap();
        let n = &out.nodes[0];
        assert_eq!(n.security, Security::Reality);
        let r = n.reality.as_ref().unwrap();
        assert_eq!(r.short_id, "6ba85179");
        assert_eq!(n.flow.as_deref(), Some("xtls-rprx-vision"));
    }

    #[test]
    fn parse_singbox_and_sip008() {
        let sb = r#"{"outbounds":[
            {"type":"hysteria2","tag":"h2","server":"1.2.3.4","server_port":443,
             "password":"pw","obfs":{"type":"salamander","password":"ob"},
             "tls":{"enabled":true,"server_name":"h.example.com","insecure":true}},
            {"type":"selector","tag":"proxy","outbounds":["h2"]}
        ]}"#;
        let out = parse(sb).unwrap();
        assert_eq!(out.nodes.len(), 1, "selector 应被跳过");
        let n = &out.nodes[0];
        assert_eq!(n.protocol, ProtocolKind::Hysteria2);
        assert_eq!(n.obfs_password.as_deref(), Some("ob"));
        assert!(n.insecure);

        let sip = r#"{"version":"1","servers":[
            {"remarks":"s1","server":"1.1.1.1","server_port":8388,
             "method":"aes-256-gcm","password":"x"}
        ]}"#;
        let out = parse(sip).unwrap();
        assert_eq!(out.nodes.len(), 1);
        assert_eq!(out.nodes[0].method.as_deref(), Some("aes-256-gcm"));
    }

    #[test]
    fn ss_unknown_cipher_skipped() {
        let yaml = r#"
proxies:
  - name: good
    type: ss
    server: 1.1.1.1
    port: 8388
    cipher: aes-256-gcm
    password: pw
  - name: bad
    type: ss
    server: 2.2.2.2
    port: 8388
    cipher: unknown-cipher
    password: pw
"#;
        let out = parse(yaml).unwrap();
        assert_eq!(out.nodes.len(), 1, "无效 cipher 的节点应被跳过");
        assert_eq!(out.nodes[0].name, "good");
        assert!(
            out.errors.iter().any(|e| e.contains("unknown-cipher")),
            "错误列表应包含上下文: {:?}",
            out.errors
        );
    }
}

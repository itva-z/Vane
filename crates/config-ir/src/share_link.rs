//! 分享链接解析（设计文档 §6.2：粘贴分享链接自动导入）。
//!
//! 支持：`ss://`（SIP002 + legacy 整体 base64）、`vmess://`（base64 JSON）、
//! `vless://`、`trojan://`、`hysteria2://`/`hy2://`、`tuic://`。

use crate::node::*;
use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use base64::Engine;
use percent_encoding::percent_decode_str;
use std::collections::HashMap;
use url::Url;

const SCHEMES: [&str; 7] = [
    "ss://",
    "vmess://",
    "vless://",
    "trojan://",
    "hysteria2://",
    "hy2://",
    "tuic://",
];

/// 判断一行文本是否为可解析的分享链接。
pub fn looks_like_uri_line(line: &str) -> bool {
    SCHEMES.iter().any(|s| line.trim_start().starts_with(s))
}

/// 解析单条分享链接。
pub fn parse_share_link(link: &str) -> Result<ProxyNode> {
    let link = link.trim();
    if let Some(rest) = link.strip_prefix("ss://") {
        parse_ss(rest)
    } else if let Some(rest) = link.strip_prefix("vmess://") {
        parse_vmess(rest)
    } else if let Some(rest) = link.strip_prefix("vless://") {
        parse_vless(rest)
    } else if let Some(rest) = link.strip_prefix("trojan://") {
        parse_trojan(rest)
    } else if let Some(rest) = link
        .strip_prefix("hysteria2://")
        .or_else(|| link.strip_prefix("hy2://"))
    {
        parse_hysteria2(rest)
    } else if let Some(rest) = link.strip_prefix("tuic://") {
        parse_tuic(rest)
    } else {
        // 不支持的协议：只报协议名，不回显整条链接（含凭据）。
        bail!("不支持的分享链接协议: {}", redact_link(link))
    }
}

/// 解析明文分享链接列表（一行一条，`#` 开头为注释）。
/// 返回 (成功节点, 每条失败的链接与原因)。
pub fn parse_uri_list(text: &str) -> (Vec<ProxyNode>, Vec<String>) {
    let mut nodes = Vec::new();
    let mut errors = Vec::new();
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("//"))
    {
        let links = split_links(line);
        if links.is_empty() {
            // 整行裸 base64（无 scheme 前缀）：解码后是一条链接。
            // 机场「批量导出」常把每条链接单独 base64 后逐行给出。
            if let Some(link) = try_b64_link(line) {
                match parse_share_link(&link) {
                    Ok(n) => nodes.push(n),
                    Err(e) => errors.push(format!("{} => {e}", redact_link(&link))),
                }
                continue;
            }
            // 也不是 base64：形似链接（含 ://）时按单条解析，
            // 保留「不支持的协议」等错误信息；纯文本行静默跳过。
            if line.contains("://") {
                match parse_share_link(line) {
                    Ok(n) => nodes.push(n),
                    Err(e) => errors.push(format!("{} => {e}", redact_link(line))),
                }
            }
            continue;
        }
        for link in links {
            match parse_share_link(&link) {
                Ok(n) => nodes.push(n),
                // 失败信息里不能带原始链接：那里面含密码/UUID，
                // 而错误信息会一路送到界面上（还会被复制到剪贴板或日志里）。
                Err(e) => errors.push(format!("{} => {e}", redact_link(&link))),
            }
        }
    }
    (nodes, errors)
}

/// 把一行文本拆成独立分享链接：在每个 scheme 出现的位置切段。
///
/// 处理三种常见粘贴形态：
/// - 一行多条（空格 / 逗号 / 分号 / 竖线分隔）；
/// - 带装饰的列表（`1. ss://…`、`• trojan://…`、`链接：vless://…`）；
/// - 引号包裹（`"ss://…"`、`<ss://…>`）。
///
/// 按 scheme 位置切段而不是按空白拆：链接备注（`#` 之后）允许含空格，
/// 按空白拆会把一条链接拆碎。base64 字母表不含冒号，链接正文里不会出现假 scheme。
fn split_links(line: &str) -> Vec<String> {
    let lower = line.to_ascii_lowercase();
    // 收集所有 scheme 出现位置。注意子串陷阱：`"vless://"` 里包含 `"ss://"`，
    // 同一位置取最长 scheme；落在更长 scheme 区间内的假匹配按位置跳过。
    let mut matches: Vec<(usize, usize)> = Vec::new(); // (位置, scheme 长度)
    for scheme in SCHEMES {
        let mut from = 0;
        while let Some(pos) = lower[from..].find(scheme) {
            matches.push((from + pos, scheme.len()));
            from += pos + scheme.len();
        }
    }
    matches.sort_by_key(|(pos, len)| (*pos, std::cmp::Reverse(*len)));
    let mut positions: Vec<usize> = Vec::new();
    let mut last_end = 0;
    for (pos, len) in matches {
        if pos < last_end {
            continue;
        }
        positions.push(pos);
        last_end = pos + len;
    }
    if positions.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (i, &start) in positions.iter().enumerate() {
        let end = positions.get(i + 1).copied().unwrap_or(line.len());
        // 掐掉段尾的连接符与收尾引号：`"ss://a", "ss://b"` 的 `",` 落在前一段尾部。
        let seg = line[start..end]
            .trim()
            .trim_end_matches([',', ';', '|', '`', '"', '\'', '>', ')'])
            .trim();
        if !seg.is_empty() {
            out.push(seg.to_string());
        }
    }
    out
}

/// 整行裸 base64：解码后恰是一条链接（无 scheme 前缀）时返回解码文本。
fn try_b64_link(line: &str) -> Option<String> {
    let decoded = b64_decode(line).ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let t = text.trim();
    if looks_like_uri_line(t) && !t.contains('\n') {
        Some(t.to_string())
    } else {
        None
    }
}

/// 分享链接脱敏：只保留协议与主机，抹掉 userinfo（密码/UUID）与查询参数。
pub fn redact_link(link: &str) -> String {
    let link = link.trim();
    let Some((scheme, rest)) = link.split_once("://") else {
        return abbreviate(link);
    };
    // userinfo 在最后一个 '@' 之前；query 之后的内容一律丢掉。
    let after_userinfo = rest.rsplit('@').next().unwrap_or(rest);
    let host = after_userinfo
        .split(['?', '#'])
        .next()
        .unwrap_or(after_userinfo);
    format!("{scheme}://{host}")
}

// ---------- 基础工具 ----------

/// 宽容 base64：URL-Safe 与标准字母表都试，容忍缺失 padding。
///
/// 先看字符集再选引擎：标准字母表（`+` / `/`）更常见，
/// 而原先固定先试 URL-Safe——标准 base64 每次都要解两遍。
pub(crate) fn b64_decode(input: &str) -> Result<Vec<u8>> {
    let s = input.trim().trim_end_matches('=');
    let decoded = if s.contains(['+', '/']) {
        STANDARD_NO_PAD.decode(s)
    } else {
        URL_SAFE_NO_PAD
            .decode(s)
            .or_else(|_| STANDARD_NO_PAD.decode(s))
    };
    // 不回显输入：base64 串里就是密码/UUID。
    decoded.context("base64 解码失败")
}

/// 敏感值脱敏：只报长度，不回显内容。
pub fn mask_secret(value: &str) -> String {
    format!("***（长度 {}）", value.chars().count())
}

fn abbreviate(s: &str) -> String {
    if s.len() <= 48 {
        s.to_string()
    } else {
        // 按字节截断会切穿多字节 UTF-8（中文/emoji）直接 panic；退到最近的字符边界。
        let mut end = 48;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &s[..end])
    }
}

fn decode_percent(s: &str) -> String {
    percent_decode_str(s).decode_utf8_lossy().into_owned()
}

/// 分离 `#` 后的节点备注并做百分号解码。
fn split_fragment(s: &str) -> (String, String) {
    match s.split_once('#') {
        Some((m, n)) => (m.to_string(), decode_percent(n)),
        None => (s.to_string(), String::new()),
    }
}

/// 未填备注时回落为 `server:port`。
fn finish(mut n: ProxyNode) -> ProxyNode {
    if n.name.trim().is_empty() {
        n.name = format!("{}:{}", n.server, n.port);
    }
    n
}

/// 解析 `host:port`，支持 `[IPv6]:port`。
fn parse_hostport(s: &str) -> Result<(String, u16)> {
    let s = s.trim().trim_start_matches('/');
    if let Some(rest) = s.strip_prefix('[') {
        let (host, after) = rest
            .split_once(']')
            .ok_or_else(|| anyhow!("IPv6 地址缺少 ']'"))?;
        let port = after
            .strip_prefix(':')
            .ok_or_else(|| anyhow!("IPv6 地址缺少端口"))?;
        return Ok((host.to_string(), port.parse()?));
    }
    // 剥 IPv6 zone-id（如 fe80::1%eth0），只取地址部分
    let s = s.split_once('%').map(|(addr, _)| addr).unwrap_or(s);
    let (h, p) = s.rsplit_once(':').ok_or_else(|| anyhow!("缺少端口: {s}"))?;
    Ok((h.to_string(), p.parse()?))
}

fn parse_url(link: &str) -> Result<Url> {
    Url::parse(link)
        .or_else(|_| {
            // hysteria2 允许逗号分隔多服务器，仅取第一个
            let cut = link.find(',').map(|i| &link[..i]).unwrap_or(link);
            Url::parse(cut.trim_end_matches([',', '/']))
        })
        .with_context(|| format!("URL 解析失败: {}", redact_link(link)))
}

fn query_map(u: &Url) -> HashMap<String, String> {
    u.query_pairs().into_owned().collect()
}

fn url_hostport(u: &Url) -> Result<(String, u16)> {
    let host = u
        .host_str()
        .ok_or_else(|| anyhow!("URL 缺少 host"))?
        .to_string();
    let port = u.port().unwrap_or(443);
    Ok((host, port))
}

/// vless/trojan/hysteria2/tuic 共用的查询参数映射（设计文档 §5 各协议字段）。
fn apply_common_query(n: &mut ProxyNode, q: &HashMap<String, String>) {
    match q.get("security").map(String::as_str) {
        Some("reality") => {
            n.security = Security::Reality;
            n.reality = Some(RealitySettings {
                public_key: q.get("pbk").cloned().unwrap_or_default(),
                short_id: q.get("sid").cloned().unwrap_or_default(),
                fingerprint: q.get("fp").cloned().unwrap_or_else(|| "chrome".to_string()),
            });
        }
        Some("tls") => {
            n.security = Security::Tls;
        }
        Some("none") => {
            n.security = Security::None;
        }
        _ => {}
    }
    if let Some(s) = q.get("sni") {
        if !s.is_empty() {
            n.sni = Some(s.clone());
        }
    }
    let truthy =
        |v: Option<&String>| matches!(v, Some(v) if v == "1" || v.eq_ignore_ascii_case("true"));
    if truthy(q.get("allowInsecure")) || truthy(q.get("insecure")) {
        n.insecure = true;
    }
    if let Some(a) = q.get("alpn") {
        n.alpn = a
            .split(',')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
    }
    let t = q.get("type").map(String::as_str).unwrap_or("tcp");
    n.transport = match t {
        "ws" => Transport {
            kind: TransportKind::Ws,
            path: non_empty(q.get("path")),
            host: non_empty(q.get("host")),
            service_name: None,
        },
        "grpc" => Transport {
            kind: TransportKind::Grpc,
            path: None,
            host: None,
            service_name: non_empty(q.get("serviceName")),
        },
        "httpupgrade" => Transport {
            kind: TransportKind::HttpUpgrade,
            path: non_empty(q.get("path")),
            host: non_empty(q.get("host")),
            service_name: None,
        },
        "http" => Transport {
            kind: TransportKind::Http1,
            path: non_empty(q.get("path")),
            host: non_empty(q.get("host")),
            service_name: None,
        },
        "h2" => Transport {
            kind: TransportKind::Http2,
            path: non_empty(q.get("path")),
            host: non_empty(q.get("host")),
            service_name: None,
        },
        _ => Transport::default(),
    };
}

fn non_empty(s: Option<&String>) -> Option<String> {
    s.filter(|s| !s.is_empty()).cloned()
}

/// 空串 → None，用于 uuid/password/method 等「有值才算」的字段。
fn non_empty_opt(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_owned())
    }
}

/// vless/tuic 的 uuid 必须是 36 字节 hex 形态（8-4-4-4-12）。
fn validate_uuid(uuid: &str, proto: &str) -> Result<String> {
    let uuid = uuid.trim();
    if uuid.len() != 36 {
        bail!(
            "{proto} 节点 uuid 格式错误（需 36 字符）: {}",
            mask_secret(uuid)
        );
    }
    let parts: Vec<&str> = uuid.split('-').collect();
    if parts.len() != 5
        || parts.iter().enumerate().any(|(i, p)| {
            let expected = [8, 4, 4, 4, 12][i];
            p.len() != expected || !p.chars().all(|c| c.is_ascii_hexdigit())
        })
    {
        // uuid 本身就是凭据：不回显内容。
        bail!("{proto} 节点 uuid 格式错误: {}", mask_secret(uuid));
    }
    Ok(uuid.to_owned())
}

// ---------- 各协议 ----------

/// Shadowsocks：SIP002 `ss://base64(method:pass)@host:port#name`
/// 与 legacy `ss://base64(method:pass@host:port)#name` 两种形态。
fn parse_ss(rest: &str) -> Result<ProxyNode> {
    let (main, name) = split_fragment(rest);
    let (userinfo, hostport) = if main.contains('@') {
        let (u, h) = main
            .rsplit_once('@')
            .ok_or_else(|| anyhow!("ss 链接缺少 host"))?;
        let h = h.split(['?', '/']).next().unwrap_or(h);
        (u.to_string(), h.to_string())
    } else {
        // legacy：整体是 base64("method:pass@host:port")，同样可能带 ?query / /path / #备注
        let decoded = String::from_utf8(b64_decode(&main)?)?;
        let (u, h) = decoded
            .rsplit_once('@')
            // 解码结果含密码：只报协议形态，不回显内容。
            .ok_or_else(|| anyhow!("legacy ss 链接格式错误"))?;
        let h = h.split(['?', '/', '#']).next().unwrap_or(h);
        (u.to_string(), h.to_string())
    };
    let (host, port) = parse_hostport(&hostport)?;
    let (method, ss_password) = decode_ss_userinfo(&userinfo)?;
    Ok(finish(ProxyNode {
        name,
        protocol: ProtocolKind::Shadowsocks,
        server: host,
        port,
        method: Some(method),
        password: Some(ss_password),
        ..Default::default()
    }))
}

fn decode_ss_userinfo(userinfo: &str) -> Result<(String, String)> {
    let raw = if userinfo.contains(':') {
        decode_percent(userinfo)
    } else {
        String::from_utf8(b64_decode(userinfo)?)?
    };
    raw.split_once(':')
        .map(|(m, p)| (m.to_string(), p.to_string()))
        .ok_or_else(|| anyhow!("ss 用户信息缺少 method:password"))
}

/// VMess：`vmess://base64(JSON)`，字段 v/ps/add/port/id/aid/scy/net/host/path/tls/sni。
fn parse_vmess(rest: &str) -> Result<ProxyNode> {
    let decoded = String::from_utf8(b64_decode(rest)?)?;
    let v: serde_json::Value = serde_json::from_str(&decoded).context("vmess JSON 解析失败")?;
    let s = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    // 端口越界不能静默截断（65536→0 会连到错误端口）；机场导出的 "443 " 常带空格。
    let port: u16 = match v.get("port") {
        Some(serde_json::Value::String(p)) => p
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| *n <= u16::MAX as u32)
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| anyhow!("vmess 端口非法: {p}"))?,
        Some(serde_json::Value::Number(n)) => n
            .as_u64()
            .filter(|x| *x <= u16::MAX as u64)
            .and_then(|x| u16::try_from(x).ok())
            .ok_or_else(|| anyhow!("vmess 端口非法: {n}"))?,
        _ => 443,
    };
    let transport = match s("net").as_deref().unwrap_or("tcp") {
        "ws" => Transport {
            kind: TransportKind::Ws,
            path: s("path"),
            host: s("host"),
            service_name: None,
        },
        "grpc" => Transport {
            kind: TransportKind::Grpc,
            path: None,
            host: None,
            // vmess JSON 中 grpc 服务名习惯放在 path 字段
            service_name: s("path"),
        },
        "http" => Transport {
            kind: TransportKind::Http1,
            path: s("path"),
            host: s("host"),
            service_name: None,
        },
        "h2" => Transport {
            kind: TransportKind::Http2,
            path: s("path"),
            host: s("host"),
            service_name: None,
        },
        _ => Transport::default(),
    };
    let security = if s("tls").as_deref() == Some("tls") {
        Security::Tls
    } else {
        Security::None
    };
    Ok(finish(ProxyNode {
        name: s("ps").unwrap_or_default(),
        protocol: ProtocolKind::Vmess,
        server: s("add").ok_or_else(|| anyhow!("vmess 缺少 add"))?,
        port,
        uuid: s("id"),
        alter_id: v
            .get("aid")
            .and_then(|x| x.as_u64())
            .filter(|x| *x <= u16::MAX as u64)
            .and_then(|x| u16::try_from(x).ok())
            .unwrap_or(0),
        vmess_security: s("scy").unwrap_or_else(|| "auto".to_string()),
        security,
        sni: s("sni"),
        transport,
        ..Default::default()
    }))
}

fn parse_vless(rest: &str) -> Result<ProxyNode> {
    let u = parse_url(&format!("vless://{rest}"))?;
    let q = query_map(&u);
    let (host, port) = url_hostport(&u)?;
    let uuid = non_empty_opt(u.username()).ok_or_else(|| anyhow!("vless 链接缺少 uuid"))?;
    let uuid = validate_uuid(&uuid, "vless")?;
    let mut n = ProxyNode {
        name: decode_percent(u.fragment().unwrap_or_default()),
        protocol: ProtocolKind::Vless,
        server: host,
        port,
        uuid: Some(uuid),
        flow: non_empty(q.get("flow")),
        ..Default::default()
    };
    apply_common_query(&mut n, &q);
    Ok(finish(n))
}

fn parse_trojan(rest: &str) -> Result<ProxyNode> {
    let u = parse_url(&format!("trojan://{rest}"))?;
    let q = query_map(&u);
    let (host, port) = url_hostport(&u)?;
    // 密码在 userinfo：优先 password 段，兼容只写了 username 的链接
    let pass = match u.password() {
        Some(p) => decode_percent(p),
        None => decode_percent(u.username()),
    };
    let mut n = ProxyNode {
        name: decode_percent(u.fragment().unwrap_or_default()),
        protocol: ProtocolKind::Trojan,
        server: host,
        port,
        password: if pass.is_empty() { None } else { Some(pass) },
        // Trojan 协议本身基于 TLS
        security: Security::Tls,
        ..Default::default()
    };
    apply_common_query(&mut n, &q);
    Ok(finish(n))
}

fn parse_hysteria2(rest: &str) -> Result<ProxyNode> {
    let u = parse_url(&format!("hysteria2://{rest}"))?;
    let q = query_map(&u);
    let (host, port) = url_hostport(&u)?;
    // 兼容 `user:pass@` 形态（auth 取 user:pass 整体）
    let pass = match u.password() {
        Some(p) => format!("{}:{}", u.username(), decode_percent(p)),
        None => decode_percent(u.username()),
    };
    let mut n = ProxyNode {
        name: decode_percent(u.fragment().unwrap_or_default()),
        protocol: ProtocolKind::Hysteria2,
        server: host,
        port,
        password: if pass.is_empty() { None } else { Some(pass) },
        security: Security::Tls,
        ..Default::default()
    };
    apply_common_query(&mut n, &q);
    n.obfs_password = non_empty(q.get("obfs-password"));
    Ok(finish(n))
}

fn parse_tuic(rest: &str) -> Result<ProxyNode> {
    let u = parse_url(&format!("tuic://{rest}"))?;
    let q = query_map(&u);
    let (host, port) = url_hostport(&u)?;
    let pass = u.password().map(decode_percent).unwrap_or_default();
    let uuid = non_empty_opt(u.username()).ok_or_else(|| anyhow!("tuic 链接缺少 uuid"))?;
    let uuid = validate_uuid(&uuid, "tuic")?;
    let mut n = ProxyNode {
        name: decode_percent(u.fragment().unwrap_or_default()),
        protocol: ProtocolKind::Tuic,
        server: host,
        port,
        uuid: Some(uuid),
        password: if pass.is_empty() { None } else { Some(pass) },
        congestion_control: non_empty(q.get("congestion_control")),
        udp_relay_mode: non_empty(q.get("udp_relay_mode")),
        security: Security::Tls,
        ..Default::default()
    };
    apply_common_query(&mut n, &q);
    Ok(finish(n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};

    #[test]
    fn ss_sip002_and_legacy() {
        // SIP002：base64(method:pass)@host:port
        let userinfo = URL_SAFE_NO_PAD.encode(b"aes-256-gcm:testPassword");
        let link = format!("ss://{userinfo}@1.2.3.4:8388#My%20SS");
        let n = parse_share_link(&link).unwrap();
        assert_eq!(n.protocol, ProtocolKind::Shadowsocks);
        assert_eq!(n.method.as_deref(), Some("aes-256-gcm"));
        assert_eq!(n.password.as_deref(), Some("testPassword"));
        assert_eq!(n.server, "1.2.3.4");
        assert_eq!(n.port, 8388);
        assert_eq!(n.name, "My SS");

        // legacy：整体 base64(method:pass@host:port)
        let legacy = STANDARD.encode(b"chacha20-ietf-poly1305:pw2@5.6.7.8:443");
        let n = parse_share_link(&format!("ss://{legacy}")).unwrap();
        assert_eq!(n.method.as_deref(), Some("chacha20-ietf-poly1305"));
        assert_eq!(n.server, "5.6.7.8");
        assert_eq!(n.port, 443);
        assert_eq!(n.name, "5.6.7.8:443", "无备注时回落 server:port");
    }

    #[test]
    fn one_line_many_links_and_decorations() {
        let a = format!(
            "ss://{}#A",
            URL_SAFE_NO_PAD.encode(b"aes-256-gcm:pw@1.1.1.1:1111")
        );
        let b = format!(
            "ss://{}#B",
            URL_SAFE_NO_PAD.encode(b"aes-256-gcm:pw@2.2.2.2:2222")
        );
        let c = format!(
            "ss://{}#C",
            URL_SAFE_NO_PAD.encode(b"aes-256-gcm:pw@3.3.3.3:3333")
        );

        // 一行多条（空格分隔）
        let (nodes, errors) = parse_uri_list(&format!("{a} {b}"));
        assert_eq!(nodes.len(), 2, "errors: {errors:?}");
        assert_eq!(nodes[0].server, "1.1.1.1");
        assert_eq!(nodes[1].server, "2.2.2.2");

        // 逗号分隔 + 序号/项目符号装饰（前缀在切段时被丢弃）
        let (nodes, errors) = parse_uri_list(&format!("1. {a}\n• {b}\n- {c}\n"));
        assert_eq!(nodes.len(), 3, "errors: {errors:?}");
        assert_eq!(nodes[2].server, "3.3.3.3");

        // 引号包裹 + 尾随逗号
        let (nodes, errors) = parse_uri_list(&format!("\"{a}\", \"{b}\""));
        assert_eq!(nodes.len(), 2, "errors: {errors:?}");
        assert_eq!(nodes[1].server, "2.2.2.2");

        // 备注含空格不被拆碎：切段按 scheme 位置，不按空白
        let named = format!(
            "ss://{}#Node Name Spaces",
            URL_SAFE_NO_PAD.encode(b"aes-256-gcm:pw@4.4.4.4:4444")
        );
        let (nodes, errors) = parse_uri_list(&format!("{named} {b}"));
        assert_eq!(nodes.len(), 2, "errors: {errors:?}");
        assert_eq!(nodes[0].name, "Node Name Spaces");
        assert_eq!(nodes[1].server, "2.2.2.2");
    }

    #[test]
    fn bare_base64_line_without_scheme() {
        // 整行是 base64 链接（无 ss:// 前缀）：机场批量导出的常见形态
        let raw = STANDARD.encode(b"ss://aes-256-gcm:pw@9.9.9.9:9999#Bare");
        let (nodes, errors) = parse_uri_list(&raw);
        assert_eq!(nodes.len(), 1, "errors: {errors:?}");
        assert_eq!(nodes[0].server, "9.9.9.9");
        assert_eq!(nodes[0].name, "Bare");

        // 解码后不是链接的 base64：静默忽略，不产生错误
        let (nodes, errors) = parse_uri_list(&STANDARD.encode(b"just some text"));
        assert!(nodes.is_empty() && errors.is_empty());
    }

    #[test]
    fn vmess_base64_json() {
        let payload = serde_json::json!({
            "v": "2", "ps": "V 节点", "add": "example.com", "port": "443",
            "id": "b831381d-6324-4d53-ad4f-8cda48b30811", "aid": "0",
            "scy": "auto", "net": "ws", "host": "cdn.example.com",
            "path": "/ray", "tls": "tls", "sni": "sni.example.com"
        });
        let link = format!("vmess://{}", URL_SAFE_NO_PAD.encode(payload.to_string()));
        let n = parse_share_link(&link).unwrap();
        assert_eq!(n.protocol, ProtocolKind::Vmess);
        assert_eq!(n.server, "example.com");
        assert_eq!(n.port, 443);
        assert_eq!(
            n.uuid.as_deref(),
            Some("b831381d-6324-4d53-ad4f-8cda48b30811")
        );
        assert_eq!(n.security, Security::Tls);
        assert_eq!(n.transport.kind, TransportKind::Ws);
        assert_eq!(n.transport.path.as_deref(), Some("/ray"));
        assert_eq!(n.transport.host.as_deref(), Some("cdn.example.com"));
        assert_eq!(n.sni.as_deref(), Some("sni.example.com"));
    }

    #[test]
    fn vless_reality_ws() {
        let link = "vless://b831381d-6324-4d53-ad4f-8cda48b30811@1.2.3.4:443?\
            encryption=none&security=reality&sni=www.microsoft.com&fp=chrome&\
            pbk=SbVKOEMjK0sIlbwg4akyBg5mL5KZwwB-ed4eEE7YnRc&sid=6ba85179&type=ws&\
            path=%2Fws&host=cdn.example.com&flow=xtls-rprx-vision#Reality%20Node";
        let n = parse_share_link(link).unwrap();
        assert_eq!(n.protocol, ProtocolKind::Vless);
        assert_eq!(n.security, Security::Reality);
        let r = n.reality.unwrap();
        assert_eq!(r.public_key, "SbVKOEMjK0sIlbwg4akyBg5mL5KZwwB-ed4eEE7YnRc");
        assert_eq!(r.short_id, "6ba85179");
        assert_eq!(r.fingerprint, "chrome");
        assert_eq!(n.flow.as_deref(), Some("xtls-rprx-vision"));
        assert_eq!(n.transport.kind, TransportKind::Ws);
        assert_eq!(n.transport.path.as_deref(), Some("/ws"));
        assert_eq!(n.name, "Reality Node");
    }

    #[test]
    fn trojan_with_encoded_password() {
        let link =
            "trojan://pass%40word%3A1@1.2.3.4:443?sni=t.example.com&allowInsecure=1&type=ws&path=%2Ft#T";
        let n = parse_share_link(link).unwrap();
        assert_eq!(n.protocol, ProtocolKind::Trojan);
        assert_eq!(n.password.as_deref(), Some("pass@word:1"));
        assert_eq!(n.security, Security::Tls);
        assert!(n.insecure);
        assert_eq!(n.transport.kind, TransportKind::Ws);
    }

    #[test]
    fn hysteria2_and_tuic() {
        let h2 = parse_share_link(
            "hysteria2://pw@1.2.3.4:443?sni=h2.example.com&insecure=1&obfs=salamander&obfs-password=ob#H2",
        )
        .unwrap();
        assert_eq!(h2.protocol, ProtocolKind::Hysteria2);
        assert_eq!(h2.password.as_deref(), Some("pw"));
        assert_eq!(h2.obfs_password.as_deref(), Some("ob"));
        assert!(h2.insecure);

        let tuic = parse_share_link(
            "tuic://b831381d-6324-4d53-ad4f-8cda48b30811:pass@1.2.3.4:443?congestion_control=bbr&udp_relay_mode=native&alpn=h3#TU",
        )
        .unwrap();
        assert_eq!(tuic.protocol, ProtocolKind::Tuic);
        assert_eq!(
            tuic.uuid.as_deref(),
            Some("b831381d-6324-4d53-ad4f-8cda48b30811")
        );
        assert_eq!(tuic.password.as_deref(), Some("pass"));
        assert_eq!(tuic.congestion_control.as_deref(), Some("bbr"));
        assert_eq!(tuic.alpn, vec!["h3"]);
    }

    #[test]
    fn uri_list_and_failures() {
        let ok = "vless://b831381d-6324-4d53-ad4f-8cda48b30811@1.2.3.4:443#a";
        let (nodes, errs) = parse_uri_list(&format!("{ok}\nvmess://!!!bad!!!\n# comment\n"));
        assert_eq!(nodes.len(), 1);
        assert_eq!(errs.len(), 1);
        assert!(looks_like_uri_line(" ss://x"));
        assert!(!looks_like_uri_line("https://example.com"));
    }

    /// 解析失败的提示里不能出现凭据：错误信息会一路送到界面上。
    #[test]
    fn failure_messages_do_not_leak_credentials() {
        // 不支持的协议：只报协议名与主机
        let (_, errs) = parse_uri_list("wat://user:sup3rsecret@1.2.3.4:443\n");
        assert_eq!(errs.len(), 1);
        assert!(
            !errs[0].contains("sup3rsecret"),
            "失败提示泄露了密码: {}",
            errs[0]
        );

        // uuid 格式不对时也不能回显 uuid 本身
        let err = parse_share_link("vless://not-a-uuid@1.2.3.4:443#t").unwrap_err();
        assert!(!err.to_string().contains("not-a-uuid"), "{err}");
        assert!(err.to_string().contains("uuid"), "{err}");

        // 链接本身不合法时也不能回显其中的密码
        let err = parse_share_link("trojan://x:sup3rsecret@1.2.3.4:99999#t").unwrap_err();
        assert!(!err.to_string().contains("sup3rsecret"), "{err}");
    }

    #[test]
    fn abbreviate_respects_utf8_boundaries() {
        // 48 字节正好切穿多字节字符也不能 panic（回归：用户粘贴中文备注即触发）。
        //
        // 用例必须让 48 落在字符**中间**：单一 3 字节字符（如 "这"）不行——
        // 48 是 3 的倍数，永远落在边界上，去掉边界回退也不会 panic，
        // 等于没测（变异测试实测：删掉 is_char_boundary 循环后本用例仍通过）。
        let s = "这".repeat(30); // 30*3 = 90 字节
        let out = abbreviate(&s);
        assert!(out.ends_with('…'));
        assert!(out.len() < 52);
        assert!(abbreviate("short") == "short");

        // 48 落在字符中间：3 字节中文 + 2 字节字符混合，49 字节时 48 在字符内部。
        // 去掉边界回退这里会 panic（byte index 48 is not a char boundary）。
        let mixed = "香港节点01🇭🇰备用".to_string() + &"中".repeat(7); // 49 字节
        assert_eq!(mixed.len(), 49, "前置条件：48 必须落在多字节字符中间");
        let out = abbreviate(&mixed);
        assert!(out.ends_with('…'), "{out}");
        assert!(out.len() < 52, "{out}");

        // 4 字节 emoji：48 落在 emoji 内部同样不能 panic。
        let emoji = "😀".repeat(13); // 52 字节，48 在第 13 个 emoji 中间
        let out = abbreviate(&emoji);
        assert!(out.ends_with('…'), "{out}");
    }

    #[test]
    fn mask_secret_reports_length_without_leaking_value() {
        // 契约：只报长度，绝不回显内容（uuid 本身就是凭据）。
        // 变异测试实测：把长度换成固定 0 后现有用例全部通过——本用例补上这个盲区。
        let secret = "11111111-2222-3333-4444-555555555555";
        let masked = mask_secret(secret);
        assert!(!masked.contains("11111111"), "不得回显凭据内容: {masked}");
        assert!(!masked.contains("2222"), "不得回显凭据内容: {masked}");
        assert!(
            masked.contains(&secret.chars().count().to_string()),
            "必须报出真实长度: {masked}"
        );

        // 长度按字符计（不是字节）：多字节字符不能被算成多个字符。
        assert!(mask_secret("中文").contains("2"), "按字符计数");
        assert!(mask_secret("").contains("0"), "空值长度为 0");
    }

    #[test]
    fn vless_empty_uuid_rejected() {
        let err = parse_share_link("vless://@1.2.3.4:443#test").unwrap_err();
        assert!(err.to_string().contains("uuid"), "{err}");
    }

    #[test]
    fn vless_bad_uuid_rejected() {
        let err = parse_share_link("vless://not-a-uuid@1.2.3.4:443#test").unwrap_err();
        assert!(err.to_string().contains("uuid"), "{err}");
    }

    #[test]
    fn tuic_empty_uuid_rejected() {
        let err = parse_share_link("tuic://:pass@1.2.3.4:443#test").unwrap_err();
        assert!(err.to_string().contains("uuid"), "{err}");
    }

    #[test]
    fn vless_valid_uuid_accepted() {
        let n = parse_share_link("vless://b831381d-6324-4d53-ad4f-8cda48b30811@1.2.3.4:443#test")
            .unwrap();
        assert_eq!(
            n.uuid.as_deref(),
            Some("b831381d-6324-4d53-ad4f-8cda48b30811")
        );
    }
}

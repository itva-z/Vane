//! 分流解释：与 `config-ir` 翻译器共用 `rule_plan()` 单一事实来源。
//!
//! 分流写在内核配置里，这里遍历同一 `rule_plan()` 做匹配，
//! 给出真实决策与一句话说明。
//! geo 数据直接读随包的 `kernels/geosite.dat`、`geoip.dat`（v2ray domain-list-community 格式）。

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::OnceLock;
use vane_config_ir::{rule_plan, CustomRule, CustomTarget, PlannedRule, RoutingMode, RuleMatch};

// ---------- 结果 ----------

#[derive(Debug, Clone)]
pub struct SmartExplanation {
    pub target: String,
    /// 命中的规则标签，如 `geosite:cn`。
    pub rule_label: String,
    /// 命中规则在 `rule_plan()` 输出中的下标。
    pub rule_index: Option<usize>,
    /// 命中的自建规则在自建规则列表中的下标（非自建规则为 None）。
    pub custom_rule_index: Option<usize>,
    /// 一句话说明（给人看）。
    pub note: String,
    pub resolved_ips: Vec<IpAddr>,
    pub dns_attempted: bool,
    pub dns_succeeded: bool,
}

/// 解释一次单活模式的路由决策。遍历 `rule_plan()`（与内核配置同一顺序）。
/// DNS 失败时按"解析不到"继续走后续规则。
pub async fn explain(
    mode: RoutingMode,
    custom: &[CustomRule],
    host: &str,
    port: u16,
    ai_non_hk: bool,
) -> SmartExplanation {
    let geo = GeoDb::load();
    let geo_available = geo.is_some();
    let plan = rule_plan(mode, geo_available, custom, true, false, ai_non_hk);
    explain_with_plan(&plan, custom, host, port, geo).await
}

async fn explain_with_plan(
    plan: &[PlannedRule],
    custom: &[CustomRule],
    host: &str,
    port: u16,
    geo: Option<&'static GeoDb>,
) -> SmartExplanation {
    let host_lc = host.to_ascii_lowercase();
    let literal = host.parse::<IpAddr>().ok();
    let mut ips: Vec<IpAddr> = literal.into_iter().collect();
    let mut dns_attempted = false;
    let mut dns_succeeded = false;

    for (i, rule) in plan.iter().enumerate() {
        let matched = match &rule.matcher {
            RuleMatch::QuicReject => false,     // 传输层规则，解释器不建模
            RuleMatch::UdpDstPort(_) => false,  // WebRTC 传输层规则，解释器不建模
            RuleMatch::ProcessName(_) => false, // 无进程上下文，无法匹配
            RuleMatch::Final => true,           // 兜底必然命中
            RuleMatch::DomainSuffix(v) => host_lc == *v || host_lc.ends_with(&format!(".{v}")),
            RuleMatch::DomainKeyword(v) => host_lc.contains(v.as_str()),
            RuleMatch::GeoSite(v) => geo.is_some_and(|g| g.geosite_match(&host_lc, v)),
            RuleMatch::IpCidr(v) => literal.is_some_and(|ip| ip_in_cidr(ip, v)),
            RuleMatch::Private => literal.is_some_and(is_private),
            RuleMatch::GeoIp(v) => {
                if rule.no_resolve {
                    // no-resolve：只匹配字面 IP
                    literal.is_some_and(|ip| geo.is_some_and(|g| g.geoip_match(ip, v)))
                } else {
                    // 需要 DNS 解析（惰性，只在到达该规则时才解析）
                    if !dns_attempted {
                        dns_attempted = true;
                        if let Ok(Ok(addrs)) = tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            tokio::net::lookup_host((host, port)),
                        )
                        .await
                        {
                            ips = addrs.map(|a| a.ip()).collect();
                            dns_succeeded = true;
                        }
                    }
                    dns_succeeded
                        && ips
                            .iter()
                            .any(|ip| geo.is_some_and(|g| g.geoip_match(*ip, v)))
                }
            }
        };
        if matched {
            return build_result(rule, i, custom, &ips, dns_attempted, dns_succeeded);
        }
    }
    // 理论上 Final 必然命中，兜底防御。
    SmartExplanation {
        target: "PROXY".into(),
        rule_label: "MATCH".into(),
        rule_index: plan.len().checked_sub(1),
        custom_rule_index: None,
        note: "兜底规则，走代理出口".into(),
        resolved_ips: ips,
        dns_attempted,
        dns_succeeded,
    }
}

fn build_result(
    rule: &PlannedRule,
    plan_index: usize,
    custom: &[CustomRule],
    ips: &[IpAddr],
    dns_attempted: bool,
    dns_succeeded: bool,
) -> SmartExplanation {
    let target = rule.target.as_str().to_owned();
    // 判断是否命中了自建规则（在 rule_plan 中自建规则紧跟在模板规则之后、内置域名之前）
    let custom_rule_index = find_custom_index(rule, custom);
    let note = if let Some(ci) = custom_rule_index {
        let cr = &custom[ci];
        let target_cn = match rule.target {
            CustomTarget::Direct => "直连",
            CustomTarget::Reject => "拦截",
            CustomTarget::Proxy => "走代理",
            // 自建规则的目标只有 DIRECT/PROXY/REJECT 三档，Ai 不会出现
            CustomTarget::Ai => "走 AI 优选",
        };
        format!(
            "命中自建规则 #{}（{} {}），{}",
            ci + 1,
            rule.label,
            cr.value,
            target_cn
        )
    } else {
        note_for_rule(rule, plan_index)
    };
    SmartExplanation {
        target,
        rule_label: rule.label.clone(),
        rule_index: Some(plan_index),
        custom_rule_index,
        note,
        resolved_ips: ips.to_vec(),
        dns_attempted,
        dns_succeeded,
    }
}

/// 在自建规则列表中找到与骨架条目对应的下标（label 前缀 + value 匹配）。
fn find_custom_index(rule: &PlannedRule, custom: &[CustomRule]) -> Option<usize> {
    for (i, cr) in custom.iter().enumerate() {
        if cr.kind == vane_config_ir::CustomRuleKind::Final {
            continue;
        }
        let prefix = match cr.kind {
            vane_config_ir::CustomRuleKind::DomainSuffix => "domain-suffix",
            vane_config_ir::CustomRuleKind::DomainKeyword => "domain-keyword",
            vane_config_ir::CustomRuleKind::IpCidr => "ip-cidr",
            _ => continue,
        };
        if rule.label == format!("{prefix}:{}", cr.value) {
            return Some(i);
        }
    }
    None
}

fn note_for_rule(rule: &PlannedRule, _plan_index: usize) -> String {
    match &rule.matcher {
        RuleMatch::DomainSuffix(v) if v == "local" => "本地域名，不走代理".into(),
        RuleMatch::DomainSuffix(v) if rule.target == CustomTarget::Ai => {
            format!("AI 服务域名 {v}，走非香港出口")
        }
        RuleMatch::Private => "私有网段地址，不走代理".into(),
        RuleMatch::DomainSuffix(v) => format!("视频域名 {v}，走代理"),
        RuleMatch::GeoSite(v) => match v.as_str() {
            "openai" | "anthropic" | "google-gemini" | "category-ai-!cn" => {
                "AI 服务，走非香港出口".into()
            }
            "google" | "youtube" => "Google 服务，走代理".into(),
            "category-ads-all" => "命中广告拦截规则".into(),
            "cn" => "国内域名，不走代理".into(),
            _ => format!("命中 geosite:{v}"),
        },
        RuleMatch::GeoIp(v) => match v.as_str() {
            "CN" => "解析到国内 IP，不走代理".into(),
            "LAN" => "局域网 IP，不走代理".into(),
            _ => format!("命中 geoip:{v}"),
        },
        RuleMatch::Final => match rule.target {
            CustomTarget::Direct => "兜底规则，直连".into(),
            CustomTarget::Reject => "兜底规则，拦截".into(),
            CustomTarget::Proxy => "非国内流量，走代理出口".into(),
            CustomTarget::Ai => "兜底规则，走 AI 优选".into(),
        },
        RuleMatch::QuicReject => "QUIC 走不了代理，拒绝".into(),
        RuleMatch::UdpDstPort(port) => format!("WebRTC STUN/TURN UDP/{port}"),
        RuleMatch::ProcessName(name) => format!("进程 {name}（需要进程上下文）"),
        RuleMatch::IpCidr(v) => format!("命中 IP-CIDR {v}"),
        RuleMatch::DomainKeyword(v) => format!("命中域名关键字 {v}"),
    }
}

/// 私有网段（与模板 IP-CIDR 列表一致，含链路本地与 CGNAT）。
fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 127
                || o[0] == 10
                || (o[0] == 172 && (16..=31).contains(&o[1]))
                || (o[0] == 192 && o[1] == 168)
                || (o[0] == 169 && o[1] == 254)
                || (o[0] == 100 && (64..=127).contains(&o[1]))
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// IP 是否在 CIDR 段内（如 `10.0.0.0/8`）。
fn ip_in_cidr(ip: IpAddr, cidr: &str) -> bool {
    let Some((addr_str, prefix_str)) = cidr.split_once('/') else {
        return false;
    };
    let Ok(prefix) = prefix_str.parse::<u32>() else {
        return false;
    };
    let Ok(net) = addr_str.parse::<IpAddr>() else {
        return false;
    };
    let (ip_bytes, net_bytes) = match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(b)) => (a.octets().to_vec(), b.octets().to_vec()),
        (IpAddr::V6(a), IpAddr::V6(b)) => (a.octets().to_vec(), b.octets().to_vec()),
        _ => return false,
    };
    ip_in_prefix_bytes(&ip_bytes, &net_bytes, prefix)
}

fn ip_in_prefix_bytes(ip_bytes: &[u8], raw: &[u8], prefix: u32) -> bool {
    if ip_bytes.len() != raw.len() {
        return false;
    }
    let full = (prefix / 8) as usize;
    let rem = prefix % 8;
    if ip_bytes[..full] != raw[..full] {
        return false;
    }
    if rem == 0 {
        return true;
    }
    let mask = 0xffu8 << (8 - rem);
    (ip_bytes[full] & mask) == (raw[full] & mask)
}

// ---------- geo 数据（v2ray protobuf，轻量手写解析） ----------

#[derive(Debug, Clone)]
enum DomainRule {
    Plain(String),
    Domain(String),
    Full(String),
    /// 预编译的正则（避免每次 match 都重新编译）。
    Regex(regex::Regex),
}

impl DomainRule {
    fn matches(&self, host: &str) -> bool {
        match self {
            DomainRule::Plain(v) => host.contains(v.as_str()),
            DomainRule::Domain(v) => host == v || host.ends_with(&format!(".{v}")),
            DomainRule::Full(v) => host == v,
            DomainRule::Regex(r) => r.is_match(host),
        }
    }
}

/// GeoIP 网段条目：(网络字节序地址, 前缀长度)。
type IpCidr = (Vec<u8>, u32);

/// GeoIP 分类：(分类名, 该分类下的网段列表)。
type GeoIpSection = (String, Vec<IpCidr>);

pub struct GeoDb {
    geosite: Vec<(String, Vec<DomainRule>)>,
    geoip: Vec<GeoIpSection>,
}

/// 只留解释要用到的分类，避免把整个 domain-list-community 全装进内存。
const WANTED_SITES: [&str; 4] = ["cn", "google", "youtube", "category-ads-all"];
const WANTED_IPS: [&str; 1] = ["CN"];

impl GeoDb {
    fn load() -> Option<&'static GeoDb> {
        static DB: OnceLock<Option<GeoDb>> = OnceLock::new();
        DB.get_or_init(|| {
            let root = find_kernels_root()?;
            let geosite = parse_geosite(&root.join("geosite.dat"));
            let geoip = parse_geoip(&root.join("geoip.dat"));
            Some(GeoDb { geosite, geoip })
        })
        .as_ref()
    }

    fn geosite_match(&self, host: &str, code: &str) -> bool {
        self.geosite
            .iter()
            .find(|(c, _)| c.eq_ignore_ascii_case(code))
            .is_some_and(|(_, rules)| rules.iter().any(|r| r.matches(host)))
    }

    fn geoip_match(&self, ip: IpAddr, code: &str) -> bool {
        self.geoip
            .iter()
            .find(|(c, _)| c.eq_ignore_ascii_case(code))
            .is_some_and(|(_, cidrs)| {
                cidrs
                    .iter()
                    .any(|(bytes, prefix)| ip_in_prefix(ip, bytes, *prefix))
            })
    }
}

/// 随包 geosite 数据是否可用。
///
/// 集成测试据此区分「真实数据」与「退化路径」：新克隆的仓库和 CI 都没有
/// `kernels/`（已 gitignore），此时智能模式只能退化为「私有网段直连、其余走代理」。
#[allow(dead_code)] // 仅集成测试使用（app 库自身不调用）
pub(crate) fn geosite_available() -> bool {
    GeoDb::load().is_some_and(|db| !db.geosite.is_empty())
}

/// 随包 geoip 数据是否可用（与 [`geosite_available`] 分开，缺一类时断言不错位）。
#[allow(dead_code)] // 仅集成测试使用（app 库自身不调用）
pub(crate) fn geoip_available() -> bool {
    GeoDb::load().is_some_and(|db| !db.geoip.is_empty())
}

fn ip_in_prefix(ip: IpAddr, raw: &[u8], prefix: u32) -> bool {
    let ip_bytes = match ip {
        IpAddr::V4(v4) => v4.octets().to_vec(),
        IpAddr::V6(v6) => v6.octets().to_vec(),
    };
    ip_in_prefix_bytes(&ip_bytes, raw, prefix)
}

// ---------- 极简 protobuf 读取（field key / varint / length-delimited） ----------

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Cursor { buf, pos: 0 }
    }

    fn done(&self) -> bool {
        self.pos >= self.buf.len()
    }

    fn varint(&mut self) -> Option<u64> {
        let mut value = 0u64;
        let mut shift = 0;
        loop {
            let byte = *self.buf.get(self.pos)?;
            self.pos += 1;
            value |= ((byte & 0x7f) as u64) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
            shift += 7;
            if shift > 63 {
                return None;
            }
        }
    }

    /// 返回 (field_no, wire_type)。wire: 0=varint, 2=len-delimited。
    fn key(&mut self) -> Option<(u32, u8)> {
        let raw = self.varint()?;
        Some(((raw >> 3) as u32, (raw & 7) as u8))
    }

    fn bytes(&mut self) -> Option<&'a [u8]> {
        let len = self.varint()? as usize;
        let end = self.pos.checked_add(len)?;
        let slice = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn skip(&mut self, wire: u8) -> Option<()> {
        match wire {
            0 => {
                self.varint()?;
            }
            1 => self.pos = self.pos.checked_add(8)?,
            2 => {
                self.bytes()?;
            }
            5 => self.pos = self.pos.checked_add(4)?,
            _ => return None,
        }
        Some(())
    }
}

fn parse_domain(buf: &[u8]) -> Option<DomainRule> {
    let mut c = Cursor::new(buf);
    let mut kind = 0u64;
    let mut value = String::new();
    while !c.done() {
        let (field, wire) = c.key()?;
        match (field, wire) {
            (1, 0) => kind = c.varint()?,
            (2, 2) => value = String::from_utf8_lossy(c.bytes()?).into_owned(),
            _ => c.skip(wire)?,
        }
    }
    Some(match kind {
        1 => match regex::Regex::new(&value) {
            Ok(r) => DomainRule::Regex(r),
            Err(_) => DomainRule::Plain(value), // 无效正则退化为子串匹配
        },
        2 => DomainRule::Domain(value),
        3 => DomainRule::Full(value),
        _ => DomainRule::Plain(value),
    })
}

fn parse_geosite(path: &std::path::Path) -> Vec<(String, Vec<DomainRule>)> {
    let Ok(data) = std::fs::read(path) else {
        return Vec::new();
    };
    let mut out: Vec<(String, Vec<DomainRule>)> = Vec::new();
    let mut c = Cursor::new(&data);
    while !c.done() {
        let Some((field, wire)) = c.key() else {
            break;
        };
        if field != 1 || wire != 2 {
            if c.skip(wire).is_none() {
                break;
            }
            continue;
        }
        let Some(entry) = c.bytes() else { break };
        let mut code = String::new();
        let mut rules = Vec::new();
        let mut e = Cursor::new(entry);
        while !e.done() {
            let Some((f, w)) = e.key() else { break };
            match (f, w) {
                (1, 2) => code = String::from_utf8_lossy(e.bytes().unwrap_or(b"")).into_owned(),
                (2, 2) => {
                    if let Some(raw) = e.bytes() {
                        if let Some(rule) = parse_domain(raw) {
                            rules.push(rule);
                        }
                    }
                }
                _ => {
                    if e.skip(w).is_none() {
                        break;
                    }
                }
            }
        }
        if WANTED_SITES.iter().any(|w| w.eq_ignore_ascii_case(&code)) {
            out.push((code, rules));
        }
    }
    out
}

fn parse_cidr(buf: &[u8]) -> Option<(Vec<u8>, u32)> {
    let mut c = Cursor::new(buf);
    let mut ip = Vec::new();
    let mut prefix = 0u64;
    while !c.done() {
        let (field, wire) = c.key()?;
        match (field, wire) {
            (1, 2) => ip = c.bytes()?.to_vec(),
            (2, 0) => prefix = c.varint()?,
            _ => c.skip(wire)?,
        }
    }
    Some((ip, prefix as u32))
}

fn parse_geoip(path: &std::path::Path) -> Vec<GeoIpSection> {
    let Ok(data) = std::fs::read(path) else {
        return Vec::new();
    };
    let mut out: Vec<GeoIpSection> = Vec::new();
    let mut c = Cursor::new(&data);
    while !c.done() {
        let Some((field, wire)) = c.key() else {
            break;
        };
        if field != 1 || wire != 2 {
            if c.skip(wire).is_none() {
                break;
            }
            continue;
        }
        let Some(entry) = c.bytes() else { break };
        let mut code = String::new();
        let mut cidrs = Vec::new();
        let mut e = Cursor::new(entry);
        while !e.done() {
            let Some((f, w)) = e.key() else { break };
            match (f, w) {
                (1, 2) => code = String::from_utf8_lossy(e.bytes().unwrap_or(b"")).into_owned(),
                (2, 2) => {
                    if let Some(raw) = e.bytes() {
                        if let Some(cidr) = parse_cidr(raw) {
                            cidrs.push(cidr);
                        }
                    }
                }
                _ => {
                    if e.skip(w).is_none() {
                        break;
                    }
                }
            }
        }
        if WANTED_IPS.iter().any(|w| w.eq_ignore_ascii_case(&code)) {
            out.push((code, cidrs));
        }
    }
    out
}

/// kernels 目录定位与 state::locate_kernel 同源（安装布局优先，开发布局兜底）。
pub(crate) fn find_kernels_root() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let root = dir.join("kernels");
            if root.is_dir() {
                return Some(root);
            }
        }
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../kernels");
    root.is_dir().then_some(root)
}

//! 统一节点 IR 类型（设计文档 §4.1：所有内核配置翻译器的公共输入）。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// TLS 安全层类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum Security {
    #[default]
    None,
    Tls,
    Reality,
}

/// REALITY 专用参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RealitySettings {
    pub public_key: String,
    pub short_id: String,
    /// uTLS 指纹，默认模拟 Chrome。
    #[serde(default = "default_fingerprint")]
    pub fingerprint: String,
}

fn default_fingerprint() -> String {
    "chrome".to_string()
}

/// 传输层类型（设计文档 §5：ws / grpc / http / h2 / httpupgrade / raw）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransportKind {
    Raw,
    Ws,
    Grpc,
    /// HTTP/1.1 传输（mihomo `network: "http"`）。
    Http1,
    /// HTTP/2 传输（mihomo `network: "h2"`）。
    /// 旧序列化 `"http"` 由 alias 兜底映射到此变体（存量数据不炸）。
    #[serde(alias = "http")]
    Http2,
    HttpUpgrade,
}

/// 传输层参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transport {
    pub kind: TransportKind,
    /// ws path / http path。
    pub path: Option<String>,
    /// ws Host 头 / http host。
    pub host: Option<String>,
    /// grpc serviceName。
    pub service_name: Option<String>,
}

impl Default for Transport {
    fn default() -> Self {
        Transport {
            kind: TransportKind::Raw,
            path: None,
            host: None,
            service_name: None,
        }
    }
}

/// 出站代理协议（设计文档 §5 协议清单的 IR 表示）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolKind {
    Shadowsocks,
    ShadowsocksR,
    Vmess,
    Vless,
    Trojan,
    Hysteria2,
    Tuic,
    /// SOCKS5（可带用户名密码；用于小型私有节点与落地机）
    Socks5,
    /// AnyTLS（TLS 上的多路复用协议，2025 年后新机场常用）
    AnyTls,
    /// Hysteria v1（旧版，与 v2 参数不同）
    Hysteria,
    /// WireGuard（家用/中转入口常见）
    WireGuard,
}

impl ProtocolKind {
    /// 全部变体：供反查 round-trip 与能力矩阵对账使用。
    pub const ALL: [ProtocolKind; 11] = [
        ProtocolKind::Shadowsocks,
        ProtocolKind::ShadowsocksR,
        ProtocolKind::Vmess,
        ProtocolKind::Vless,
        ProtocolKind::Trojan,
        ProtocolKind::Hysteria2,
        ProtocolKind::Tuic,
        ProtocolKind::Socks5,
        ProtocolKind::AnyTls,
        ProtocolKind::Hysteria,
        ProtocolKind::WireGuard,
    ];

    pub fn name(&self) -> &'static str {
        match self {
            ProtocolKind::Shadowsocks => "shadowsocks",
            ProtocolKind::ShadowsocksR => "shadowsocks_r",
            ProtocolKind::Vmess => "vmess",
            ProtocolKind::Vless => "vless",
            ProtocolKind::Trojan => "trojan",
            ProtocolKind::Hysteria2 => "hysteria2",
            ProtocolKind::Tuic => "tuic",
            ProtocolKind::Socks5 => "socks5",
            ProtocolKind::AnyTls => "anytls",
            ProtocolKind::Hysteria => "hysteria",
            ProtocolKind::WireGuard => "wireguard",
        }
    }

    /// 反解 [`ProtocolKind::name`] 的产物。
    ///
    /// 用于「只有元数据、需要协议枚举」的路径（选路、探测）——这些路径不能为了
    /// 拿一个枚举去水合整个节点。识别不了返回 `None`，由调用方当作「不支持」处理，
    /// 绝不 panic：库里的历史脏数据不该让连接直接失败。
    pub fn from_name(text: &str) -> Option<Self> {
        match text {
            "shadowsocks" => Some(ProtocolKind::Shadowsocks),
            "shadowsocks_r" => Some(ProtocolKind::ShadowsocksR),
            "vmess" => Some(ProtocolKind::Vmess),
            "vless" => Some(ProtocolKind::Vless),
            "trojan" => Some(ProtocolKind::Trojan),
            "hysteria2" => Some(ProtocolKind::Hysteria2),
            "tuic" => Some(ProtocolKind::Tuic),
            "socks5" => Some(ProtocolKind::Socks5),
            "anytls" => Some(ProtocolKind::AnyTls),
            "hysteria" => Some(ProtocolKind::Hysteria),
            "wireguard" => Some(ProtocolKind::WireGuard),
            _ => None,
        }
    }
}

/// 统一节点 IR。
///
/// 设计取舍：扁平结构（Option 字段）而非每协议一个枚举体，
/// 以便订阅/分享链接解析与三个内核翻译器共用同一结构做部分更新。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxyNode {
    pub name: String,
    pub protocol: ProtocolKind,
    pub server: String,
    pub port: u16,
    /// vmess / vless / tuic 的用户 UUID。
    pub uuid: Option<String>,
    /// trojan / tuic / hysteria2 / shadowsocks 的密码。
    pub password: Option<String>,
    /// shadowsocks / shadowsocksr 加密方法。
    pub method: Option<String>,
    /// vmess alterId，现代配置恒为 0。
    pub alter_id: u16,
    /// vmess 加密方式，默认 "auto"。
    pub vmess_security: String,
    /// vless flow（如 xtls-rprx-vision）。
    pub flow: Option<String>,
    /// SSR 专有（仅 mihomo 支持，见能力矩阵）。
    pub ssr_protocol: Option<String>,
    pub ssr_obfs: Option<String>,
    pub ssr_protocol_param: Option<String>,
    pub ssr_obfs_param: Option<String>,
    /// hysteria2 混淆（salamander）密码。
    pub obfs_password: Option<String>,
    /// tuic 拥塞控制算法（bbr / cubic / new_reno）。
    pub congestion_control: Option<String>,
    /// tuic UDP 中继模式（native / quadratic）。
    pub udp_relay_mode: Option<String>,
    /// socks5 用户名（可空）。
    pub username: Option<String>,
    /// hysteria v1 上行 / 下行带宽（Mbps）。
    pub up_mbps: Option<u32>,
    pub down_mbps: Option<u32>,
    /// hysteria v1 obfs 类型（如 salamander）。
    pub obfs: Option<String>,
    /// wireguard 本地地址（CIDR，可多条：IPv4/IPv6）。
    pub addresses: Vec<String>,
    /// wireguard 私钥 / 对端公钥 / 预共享密钥。
    pub private_key: Option<String>,
    pub public_key: Option<String>,
    pub preshared_key: Option<String>,
    /// wireguard MTU 与保留字段（Cloudflare WARP 风格端点需要）。
    pub mtu: Option<u32>,
    pub reserved: Vec<u8>,
    pub security: Security,
    pub sni: Option<String>,
    pub insecure: bool,
    pub alpn: Vec<String>,
    pub reality: Option<RealitySettings>,
    pub transport: Transport,
}

impl Default for ProxyNode {
    fn default() -> Self {
        ProxyNode {
            name: String::new(),
            protocol: ProtocolKind::Shadowsocks,
            server: String::new(),
            port: 443,
            uuid: None,
            password: None,
            method: None,
            alter_id: 0,
            vmess_security: "auto".to_string(),
            flow: None,
            ssr_protocol: None,
            ssr_obfs: None,
            ssr_protocol_param: None,
            ssr_obfs_param: None,
            obfs_password: None,
            congestion_control: None,
            udp_relay_mode: None,
            username: None,
            up_mbps: None,
            down_mbps: None,
            obfs: None,
            addresses: Vec::new(),
            private_key: None,
            public_key: None,
            preshared_key: None,
            mtu: None,
            reserved: Vec::new(),
            security: Security::None,
            sni: None,
            insecure: false,
            alpn: Vec::new(),
            reality: None,
            transport: Transport::default(),
        }
    }
}

impl ProxyNode {
    /// 节点指纹（设计文档 §6.1：按 协议+地址+端口+关键参数 去重；不含节点名，
    /// 同一节点在不同订阅里备注不同也视为同一节点）。
    ///
    /// 指纹稳定性契约：算法为 SHA-256 截断 16 字节（32 hex），**不可再改**。
    /// 改动算法会导致全部旧指纹失效，订阅全量「重新添加」、Keyring 凭据成孤儿。
    pub fn fingerprint(&self) -> String {
        let identity = serde_json::json!({
            "protocol": self.protocol,
            "server": self.server.to_lowercase(),
            "port": self.port,
            "uuid": self.uuid,
            "password": self.password,
            "method": self.method,
            "alter_id": self.alter_id,
            "flow": self.flow,
            "ssr_protocol": self.ssr_protocol,
            "ssr_obfs": self.ssr_obfs,
            "ssr_protocol_param": self.ssr_protocol_param,
            "ssr_obfs_param": self.ssr_obfs_param,
            "obfs_password": self.obfs_password,
            "congestion_control": self.congestion_control,
            "udp_relay_mode": self.udp_relay_mode,
            "username": self.username,
            "up_mbps": self.up_mbps,
            "down_mbps": self.down_mbps,
            "obfs": self.obfs,
            "addresses": self.addresses,
            "public_key": self.public_key,
            "mtu": self.mtu,
            "security": self.security,
            "sni": self.sni,
            "alpn": self.alpn,
            "reality": self.reality,
            "transport": self.transport,
        });
        let mut hasher = Sha256::new();
        hasher.update(identity.to_string().as_bytes());
        let digest = hasher.finalize();
        // 截断前 16 字节 → 32 hex 字符
        digest[..16].iter().map(|b| format!("{b:02x}")).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_ignores_name_but_sensitive_to_params() {
        let mut a = ProxyNode {
            name: "A".into(),
            protocol: ProtocolKind::Trojan,
            server: "Example.COM".into(),
            port: 443,
            password: Some("pw".into()),
            ..Default::default()
        };
        let b = ProxyNode {
            name: "完全不同的备注".into(),
            protocol: ProtocolKind::Trojan,
            server: "example.com".into(),
            port: 443,
            password: Some("pw".into()),
            ..Default::default()
        };
        assert_eq!(a.fingerprint(), b.fingerprint(), "同名异备注应同指纹");

        a.sni = Some("cdn.example.com".into());
        assert_ne!(a.fingerprint(), b.fingerprint(), "参数不同应异指纹");
    }

    #[test]
    fn ir_json_roundtrip() {
        let n = ProxyNode {
            name: "t".into(),
            protocol: ProtocolKind::Vless,
            server: "1.2.3.4".into(),
            port: 443,
            uuid: Some("u".into()),
            security: Security::Reality,
            reality: Some(RealitySettings {
                public_key: "pk".into(),
                short_id: "sid".into(),
                fingerprint: "chrome".into(),
            }),
            transport: Transport {
                kind: TransportKind::Ws,
                path: Some("/ws".into()),
                host: Some("cdn".into()),
                service_name: None,
            },
            ..Default::default()
        };
        let s = serde_json::to_string(&n).unwrap();
        let back: ProxyNode = serde_json::from_str(&s).unwrap();
        assert_eq!(n, back);
    }

    #[test]
    fn protocol_name_roundtrips_for_every_variant() {
        for protocol in ProtocolKind::ALL {
            assert_eq!(
                ProtocolKind::from_name(protocol.name()),
                Some(protocol),
                "{} 无法反解",
                protocol.name()
            );
        }
    }

    #[test]
    fn unknown_protocol_text_is_none() {
        // 历史脏数据 / 近似拼写都不能 panic，只能返回 None 由调用方降级。
        assert_eq!(ProtocolKind::from_name("shadowsocksr"), None);
        assert_eq!(ProtocolKind::from_name("VLESS"), None);
        assert_eq!(ProtocolKind::from_name(""), None);
    }
}

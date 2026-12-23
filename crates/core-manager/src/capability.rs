//! 内核能力矩阵（设计文档 §4.2：能力矩阵驱动自动选核，§5 协议清单的数据来源）。
//! 当前只内置 mihomo，矩阵也只保留其协议覆盖。

use vane_config_ir::ProtocolKind;

#[derive(Debug)]
pub struct CapabilityMatrix {
    /// 该内核支持的出站协议。
    pub outbound: &'static [ProtocolKind],
}

impl CapabilityMatrix {
    pub fn supports(&self, p: ProtocolKind) -> bool {
        self.outbound.contains(&p)
    }
}

/// mihomo（https://github.com/MetaCubeX/mihomo）。
/// 覆盖面最广，含 SSR。
pub const MIHOMO: CapabilityMatrix = CapabilityMatrix {
    outbound: &[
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
    ],
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_matches_design_doc_table() {
        use ProtocolKind::*;
        assert!(MIHOMO.supports(ShadowsocksR));
        assert!(MIHOMO.supports(Hysteria2));
        assert!(MIHOMO.supports(Tuic));
        assert!(MIHOMO.supports(WireGuard));
    }
}

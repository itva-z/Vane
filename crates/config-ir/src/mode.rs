//! 路由模式：界面只暴露三档，避免用户理解规则/策略组。

use serde::{Deserialize, Serialize};

/// 代理路由模式。
///
/// - `Smart`：私有网段与国内流量直连，其余走代理（默认）。
/// - `Global`：全部流量走代理。
/// - `Direct`：全部直连，仅保留本地入口。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RoutingMode {
    #[default]
    Smart,
    Global,
    Direct,
}

impl RoutingMode {
    pub fn as_str(self) -> &'static str {
        match self {
            RoutingMode::Smart => "smart",
            RoutingMode::Global => "global",
            RoutingMode::Direct => "direct",
        }
    }

    /// 界面与数据库共用的中文标签。
    pub fn label(self) -> &'static str {
        match self {
            RoutingMode::Smart => "智能分流",
            RoutingMode::Global => "全局代理",
            RoutingMode::Direct => "直连",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "smart" => Some(RoutingMode::Smart),
            "global" => Some(RoutingMode::Global),
            "direct" => Some(RoutingMode::Direct),
            _ => None,
        }
    }

    /// 内核不具备国内分流能力时，`Smart` 退化为 `Global`。
    pub fn fallback_global(self) -> Self {
        match self {
            RoutingMode::Direct => RoutingMode::Direct,
            _ => RoutingMode::Global,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_roundtrip() {
        for mode in [RoutingMode::Smart, RoutingMode::Global, RoutingMode::Direct] {
            assert_eq!(RoutingMode::parse(mode.as_str()), Some(mode));
        }
        assert_eq!(RoutingMode::parse(" SMART "), Some(RoutingMode::Smart));
        assert_eq!(RoutingMode::parse("rule"), None);
        assert_eq!(RoutingMode::default(), RoutingMode::Smart);
    }

    #[test]
    fn global_fallback_keeps_direct() {
        assert_eq!(RoutingMode::Smart.fallback_global(), RoutingMode::Global);
        assert_eq!(RoutingMode::Global.fallback_global(), RoutingMode::Global);
        assert_eq!(RoutingMode::Direct.fallback_global(), RoutingMode::Direct);
    }
}

//! 用户自建分流规则：单活模式直接写进内核配置（翻译器按内核语法落地）。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustomRuleKind {
    DomainSuffix,
    DomainKeyword,
    IpCidr,
    /// geosite 数据库分类匹配（U-05）。
    GeoSite,
    /// geoip 数据库分类匹配（U-05）。
    GeoIp,
    /// 进程名匹配（U-05）；解释器无进程上下文时返回「需要进程上下文」。
    ProcessName,
    /// 兜底规则；同一组里只取第一条。
    Final,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustomTarget {
    Direct,
    Proxy,
    Reject,
    /// AI 服务专属组（「AI 网站走非香港节点」）：只由内置规则骨架产出，
    /// 用户自建规则的目标仍只有 DIRECT/PROXY/REJECT 三档。
    Ai,
}

impl CustomTarget {
    pub fn as_str(&self) -> &'static str {
        match self {
            CustomTarget::Direct => "DIRECT",
            CustomTarget::Proxy => "PROXY",
            CustomTarget::Reject => "REJECT",
            CustomTarget::Ai => "AI",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomRule {
    pub kind: CustomRuleKind,
    pub value: String,
    pub target: CustomTarget,
}

impl CustomRule {
    /// 从数据库字段解析（kind/target 为界面上的稳定字符串）。
    /// 未知类型或目标返回 None，由调用方跳过并记日志。
    pub fn parse(kind: &str, value: &str, target: &str) -> Option<Self> {
        let kind = match kind {
            "geosite" => CustomRuleKind::GeoSite,
            "geoip" => CustomRuleKind::GeoIp,
            "process_name" => CustomRuleKind::ProcessName,
            "domain_suffix" => CustomRuleKind::DomainSuffix,
            "domain_keyword" => CustomRuleKind::DomainKeyword,
            "ip_cidr" => CustomRuleKind::IpCidr,
            "final" => CustomRuleKind::Final,
            _ => return None,
        };
        let target = match target.to_ascii_uppercase().as_str() {
            "DIRECT" => CustomTarget::Direct,
            "PROXY" => CustomTarget::Proxy,
            "REJECT" => CustomTarget::Reject,
            _ => return None,
        };
        Some(CustomRule {
            kind,
            value: value.trim().to_string(),
            target,
        })
    }

    /// 兜底规则的目标（没有自建 final 时返回 None，由各模式默认兜底）。
    pub fn final_target(rules: &[CustomRule]) -> Option<CustomTarget> {
        rules
            .iter()
            .find(|r| r.kind == CustomRuleKind::Final)
            .map(|r| r.target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_rules_and_rejects_unknown() {
        let rule = CustomRule::parse("domain_suffix", " example.com ", "proxy").unwrap();
        assert_eq!(rule.kind, CustomRuleKind::DomainSuffix);
        assert_eq!(rule.target, CustomTarget::Proxy);
        assert_eq!(rule.value, "example.com");
        assert!(CustomRule::parse("unknown", "x", "DIRECT").is_none());
        assert!(CustomRule::parse("final", "", "NOPE").is_none());
    }

    #[test]
    fn final_target_takes_first_final_rule() {
        let rules = vec![
            CustomRule::parse("domain_suffix", "a.com", "DIRECT").unwrap(),
            CustomRule::parse("final", "", "PROXY").unwrap(),
        ];
        assert_eq!(CustomRule::final_target(&rules), Some(CustomTarget::Proxy));
        assert_eq!(CustomRule::final_target(&rules[..1]), None);
    }
}

//! Vane 统一配置中间表示（IR）、分享链接/订阅解析、内核配置翻译器。
//!
//! 对应设计文档：
//! - §4.1 内核抽象（`generate_config` 的输入统一为 IR）
//! - §5   协议支持清单与订阅格式
//! - §6   节点与订阅管理（导入去重指纹）

pub mod enhance;
pub mod mihomo;
pub mod mode;
pub mod node;
pub mod rule;
pub mod share_link;
pub mod subscription;

pub use enhance::ClashPassthrough;
pub use mihomo::{rule_plan, GenerateOutcome, PlannedRule, RuleMatch};
pub use mode::RoutingMode;
pub use node::{ProtocolKind, ProxyNode, RealitySettings, Security, Transport, TransportKind};
pub use rule::{CustomRule, CustomRuleKind, CustomTarget};

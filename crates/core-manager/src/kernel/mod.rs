//! 内核抽象层（设计文档 §4.1 KernelDriver trait）。当前只内置 mihomo。

pub mod mihomo;

use crate::capability::CapabilityMatrix;
use anyhow::Result;
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use vane_config_ir::{ProxyNode, RoutingMode};

/// 内核端口规划（设计文档 §4.3：单活模式固定 7890）。
#[derive(Debug, Clone)]
pub struct PortPlan {
    /// 本地 mixed（SOCKS5+HTTP）入站端口。
    pub mixed_in_port: u16,
    /// Clash API 外部控制端口（可选，仅本机）。
    pub clash_api_port: Option<u16>,
    /// 访问外部控制端口的密钥。只在本机使用。
    pub clash_api_secret: Option<String>,
    /// TUN 模式（需管理员权限；§7）
    pub tun: bool,
    /// 路由模式（智能/全局/直连）。
    pub mode: RoutingMode,
    /// 内核目录是否带 geoip.dat / geosite.dat；缺失时智能模式退化为私有网段直连。
    /// 由 `manager::start_nodes` 按内核实际路径探测覆盖。
    pub geo_available: bool,
    /// 用户自建分流规则；单活模式直接生成进内核配置。
    pub rules: Vec<vane_config_ir::CustomRule>,
    /// TUN 严格路由（SM-4）：阻止多宿主 DNS 泄漏，默认关闭。
    pub strict_route: bool,
    /// DoH 优选结果（SM-4）：境外/国内主备；空则沿用配置默认。
    pub doh: vane_config_ir::mihomo::DohNameservers,
    /// 订阅原样模式：透传订阅自带的策略组与规则。None = 应用自己生成（默认）。
    pub passthrough: Option<vane_config_ir::enhance::ClashPassthrough>,
    /// 用户 Merge 片段（YAML）：叠加到生成配置上（DNS/TUN 等）。
    pub merge: Option<String>,
    /// 是否允许内核使用 IPv6（实验开关，默认关闭）。
    pub ipv6: bool,
    /// AI 网站走非香港节点（界面上默认开启；生成端有全香港池守卫）。
    pub ai_non_hk: bool,
    /// DNS 兼容模式：DoH 不可达时回退明文 DNS（默认关闭，会削弱防泄漏）。
    pub dns_compat: bool,
}

impl Default for PortPlan {
    fn default() -> Self {
        PortPlan {
            mixed_in_port: 7890,
            clash_api_port: None,
            clash_api_secret: None,
            tun: false,
            mode: RoutingMode::Smart,
            geo_available: true,
            rules: Vec::new(),
            strict_route: false,
            doh: Default::default(),
            passthrough: None,
            merge: None,
            ipv6: false,
            ai_non_hk: false,
            dns_compat: false,
        }
    }
}

/// 探测内核二进制同级（或上两级目录）是否具备 geoip.dat / geosite.dat。
pub fn geo_files_available(bin: &Path) -> bool {
    let mut dir = bin.parent();
    for _ in 0..3 {
        let Some(current) = dir else { break };
        if current.join("geoip.dat").is_file() && current.join("geosite.dat").is_file() {
            return true;
        }
        dir = current.parent();
    }
    false
}

/// 内核驱动抽象：新增内核 = 新增一个 driver，其余模块零改动（§4.1）。
#[async_trait]
pub trait KernelDriver: Send + Sync {
    /// 内核 id（当前只有 "mihomo"）。
    fn id(&self) -> &'static str;

    /// 协议能力矩阵（§4.2）。
    fn capabilities(&self) -> &'static CapabilityMatrix;

    /// 探测内核版本（运行 `<bin> version`）。
    async fn detect_version(&self, bin: &Path) -> Result<String>;

    /// 由统一 IR 生成本内核配置（返回 JSON / YAML 文本内容，由调用方落盘）。
    async fn generate_config(
        &self,
        nodes: &[ProxyNode],
        ports: &PortPlan,
    ) -> Result<vane_config_ir::mihomo::GenerateOutcome>;

    /// 启动参数（mihomo CLI：`-d/-f`）。
    fn run_args(&self, config_path: &Path) -> Vec<String>;
}

/// 当前可用的内核驱动集合（只保留 mihomo）。
pub fn default_drivers() -> Vec<std::sync::Arc<dyn KernelDriver>> {
    vec![std::sync::Arc::new(mihomo::MihomoDriver)]
}

/// 内核配置文件落盘路径约定（manager 使用）。
pub(crate) fn config_file_name(kernel_id: &str) -> PathBuf {
    PathBuf::from(format!("{kernel_id}-current.json"))
}

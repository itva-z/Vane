//! mihomo 驱动（设计文档 §4.1，M2 里程碑交付）。

use crate::capability::MIHOMO;
use crate::kernel::{KernelDriver, PortPlan};
use anyhow::{Context, Result};
use async_trait::async_trait;
use std::path::Path;
use vane_config_ir::mihomo::MihomoPorts;
use vane_config_ir::ProxyNode;

pub struct MihomoDriver;

#[async_trait]
impl KernelDriver for MihomoDriver {
    fn id(&self) -> &'static str {
        "mihomo"
    }

    fn capabilities(&self) -> &'static crate::capability::CapabilityMatrix {
        &MIHOMO
    }

    async fn detect_version(&self, bin: &Path) -> Result<String> {
        let out = crate::proc_util::quiet_command(bin)
            .arg("-v")
            .output()
            .await
            .with_context(|| format!("运行 {} -v 失败", bin.display()))?;
        parse_mihomo_version(&String::from_utf8_lossy(&out.stdout))
            .ok_or_else(|| anyhow::anyhow!("无法从输出解析 mihomo 版本"))
    }

    async fn generate_config(
        &self,
        nodes: &[ProxyNode],
        ports: &PortPlan,
    ) -> Result<vane_config_ir::mihomo::GenerateOutcome> {
        vane_config_ir::mihomo::generate_config(
            nodes,
            &MihomoPorts {
                mixed_port: ports.mixed_in_port,
                tun: ports.tun,
                mode: ports.mode,
                geo_available: ports.geo_available,
                api_port: ports.clash_api_port,
                api_secret: ports.clash_api_secret.clone(),
                rules: ports.rules.clone(),
                webrtc_mitigate: true,
                webrtc_strict: false,
                strict_route: ports.strict_route,
                doh: ports.doh.clone(),
                passthrough: ports.passthrough.clone(),
                merge: ports.merge.clone(),
                ipv6: ports.ipv6,
                ai_non_hk: ports.ai_non_hk,
                dns_compat: ports.dns_compat,
            },
        )
    }

    /// mihomo CLI：`mihomo -d <工作目录> -f <配置文件>`
    fn run_args(&self, config_path: &Path) -> Vec<String> {
        vec![
            "-d".to_string(),
            config_path
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| ".".into()),
            "-f".to_string(),
            config_path.to_string_lossy().into_owned(),
        ]
    }
}

/// 解析 `Mihomo Meta v1.19.2 windows amd64 with go1.23 ...` 输出。
pub fn parse_mihomo_version(output: &str) -> Option<String> {
    let line = output.lines().next()?;
    line.split_whitespace()
        .find(|w| w.starts_with('v') && w.chars().nth(1).is_some_and(|c| c.is_ascii_digit()))
        .map(|s| s.trim_start_matches('v').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parse() {
        assert_eq!(
            parse_mihomo_version("Mihomo Meta v1.19.2 windows amd64 with go1.23.4"),
            Some("1.19.2".into())
        );
        assert_eq!(parse_mihomo_version("Mihomo Meta unknown"), None);
        assert_eq!(parse_mihomo_version(""), None);
    }
}

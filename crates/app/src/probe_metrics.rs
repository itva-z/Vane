//! 出口观测与测速的纯函数：状态分类、网络类型、ip-api 解析、测速源清单。
//!
//! 从 [`crate::service::probe`] 抽出，便于在 `crates/app` 的 `[lib] test = false`
//! 前提下用 `tests/` 的 `#[path]` 镜像跑单元测试。编排与 HTTP 仍留在 service 层。

/// 测速源：按顺序尝试，任一成功即止。
///
/// 不能只依赖一家：Cloudflare 对同一出口 IP 会回 429（共享节点尤其容易撞上），
/// 而用户点一次「一键测速」不应该看到 429 就失败。OVH 的公共样本文件
/// 是稳定的备用源（实测固定返回 10 MiB）。
pub(crate) struct SpeedSource {
    pub(crate) label: &'static str,
    pub(crate) url: &'static str,
    /// 该源的样本体积（字节）：进度条的分母。
    pub(crate) bytes: u64,
}

pub(crate) const SPEED_TEST_SOURCES: &[SpeedSource] = &[
    SpeedSource {
        label: "Cloudflare",
        url: "https://speed.cloudflare.com/__down?bytes=10000000",
        bytes: 10_000_000,
    },
    SpeedSource {
        label: "OVH",
        url: "https://proof.ovh.net/files/10Mb.dat",
        bytes: 10_485_760,
    },
];

/// ip-api 的 JSON 视图。字段名按接口的 camelCase 映射。
#[derive(serde::Deserialize)]
pub(crate) struct IpApiBody {
    #[serde(default)]
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) message: Option<String>,
    #[serde(default)]
    pub(crate) query: Option<String>,
    #[serde(default, rename = "countryCode")]
    pub(crate) country_code: Option<String>,
    #[serde(default, rename = "regionName")]
    pub(crate) region_name: Option<String>,
    #[serde(default)]
    pub(crate) city: Option<String>,
    #[serde(default)]
    pub(crate) isp: Option<String>,
    #[serde(default)]
    pub(crate) org: Option<String>,
    #[serde(default, rename = "as")]
    pub(crate) asn: Option<String>,
    #[serde(default)]
    pub(crate) hosting: bool,
    #[serde(default)]
    pub(crate) mobile: bool,
    #[serde(default)]
    pub(crate) proxy: bool,
}

/// 把 ip-api 的三个布尔标签归成一个类型。
///
/// 优先级：机房 > 移动 > 已知代理 > 住宅。一个机房里的手机号流量仍然算机房，
/// 用户关心的是「这是不是机房 IP」这个主要问题。
pub(crate) fn classify_network(hosting: bool, mobile: bool, proxy: bool) -> &'static str {
    if hosting {
        "datacenter"
    } else if mobile {
        "mobile"
    } else if proxy {
        "proxy"
    } else {
        "residential"
    }
}

/// 非 2xx 响应分类：给用户看的说法 + 是否值得在原地重试。
pub(crate) fn classify_status(status: reqwest::StatusCode) -> (String, bool) {
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return ("被限流（429）".to_string(), true);
    }
    (
        format!("返回 {}", status.as_u16()),
        status.is_server_error(),
    )
}

#[cfg(test)]
mod tests {
    use super::{classify_status, SPEED_TEST_SOURCES};
    use reqwest::StatusCode;

    /// 429 必须被判成可重试：这正是用户看到的「测速服务器返回 429」。
    #[test]
    fn throttling_is_retryable() {
        let (message, retryable) = classify_status(StatusCode::TOO_MANY_REQUESTS);
        assert!(retryable);
        assert!(message.contains("429"), "{message}");
    }

    #[test]
    fn server_errors_are_retryable_but_client_errors_are_not() {
        assert!(classify_status(StatusCode::BAD_GATEWAY).1);
        assert!(classify_status(StatusCode::SERVICE_UNAVAILABLE).1);
        assert!(!classify_status(StatusCode::FORBIDDEN).1);
        assert!(!classify_status(StatusCode::NOT_FOUND).1);
    }

    /// 每个源都必须声明正数体积：它为 0 会让进度条除零。
    #[test]
    fn every_source_declares_size() {
        assert!(SPEED_TEST_SOURCES.len() >= 2, "单源被限流就没有兜底了");
        for source in SPEED_TEST_SOURCES {
            assert!(source.bytes > 0, "{} 没声明样本体积", source.label);
            assert!(
                source.url.starts_with("https://"),
                "{} 的样本必须走 HTTPS，否则 IP 与流量会明文暴露",
                source.label
            );
        }
    }

    /// 机房优先：一个机房里的手机号流量仍然是机房 IP。
    #[test]
    fn network_classification_prefers_datacenter() {
        use super::classify_network;
        assert_eq!(classify_network(true, false, false), "datacenter");
        assert_eq!(classify_network(true, true, true), "datacenter");
        assert_eq!(classify_network(false, true, false), "mobile");
        assert_eq!(classify_network(false, false, true), "proxy");
        assert_eq!(classify_network(false, false, false), "residential");
    }

    /// ip-api 的关镀字段必须能解析，否则「机房IP」永远拿不到。
    #[test]
    fn parses_ip_api_payload() {
        use super::IpApiBody;
        let body: IpApiBody = serde_json::from_str(
            r#"{"status":"success","query":"45.32.100.1","country":"Singapore",
                "countryCode":"SG","regionName":"South West","city":"Singapore",
                "isp":"The Constant Company","org":"Vultr Holdings, LLC",
                "as":"AS20473 The Constant Company, LLC",
                "hosting":true,"mobile":false,"proxy":false}"#,
        )
        .expect("真实响应必须能解析");
        assert_eq!(body.status, "success");
        assert_eq!(body.country_code.as_deref(), Some("SG"));
        assert_eq!(
            body.asn.as_deref(),
            Some("AS20473 The Constant Company, LLC")
        );
        assert!(body.hosting);
    }

    /// 失败响应也是 200 + status=fail：必须能读出原因，而不是当成成功。
    #[test]
    fn parses_ip_api_failure_payload() {
        use super::IpApiBody;
        let body: IpApiBody = serde_json::from_str(
            r#"{"status":"fail","message":"private range","query":"10.0.0.1"}"#,
        )
        .expect("失败响应也必须能解析");
        assert_eq!(body.status, "fail");
        assert_eq!(body.message.as_deref(), Some("private range"));
    }
}

//! 智能模式路由解释的集成测试（走公开 `explain`，用随包 geo 数据验证）。
//! `kernels/` 不入库，缺失 geo 数据时按退化行为断言（私有网段直连、其余走代理），
//! 因此新克隆的仓库与 CI 也能稳定运行；CI 会额外下载 geo 数据以覆盖真实路径。
//! 与其它集成测试一致：`#[path]` 单模块编译，不链接整个 app 库（避免 WebView2 依赖）。

#[allow(dead_code)]
#[path = "../src/smart.rs"]
mod smart;

use smart::{explain, geoip_available, geosite_available};
use vane_config_ir::{CustomRule, RoutingMode};

#[tokio::test]
async fn smart_mode_cn_domains_go_direct() {
    // `kernels/` 不入库：新克隆的仓库与 CI 没有 geo 数据，此时智能模式按设计退化
    // 为「私有网段直连、其余走代理」。两种环境都要断言确定的预期，而不是跳过。
    let geo = geosite_available();
    let cn = explain(RoutingMode::Smart, &[], "www.bilibili.com", 443, false).await;
    if geo {
        assert_eq!(cn.target, "DIRECT");
        assert!(cn.note.contains("国内"), "note={}", cn.note);
    } else {
        assert_eq!(cn.target, "PROXY", "无 geo 数据时应退化: note={}", cn.note);
    }
    let cn2 = explain(RoutingMode::Smart, &[], "www.baidu.com", 443, false).await;
    assert_eq!(cn2.target, if geo { "DIRECT" } else { "PROXY" });
}

#[tokio::test]
async fn smart_mode_foreign_domains_go_proxy() {
    let other = explain(RoutingMode::Smart, &[], "www.google.com", 443, false).await;
    assert_eq!(other.target, "PROXY");
    let video = explain(
        RoutingMode::Smart,
        &[],
        "r1---sn.googlevideo.com",
        443,
        false,
    )
    .await;
    assert_eq!(video.target, "PROXY");
}

#[tokio::test]
async fn smart_mode_private_ip_goes_direct() {
    for host in ["192.168.2.1", "10.1.2.3", "127.0.0.1", "172.20.0.1"] {
        let got = explain(RoutingMode::Smart, &[], host, 80, false).await;
        assert_eq!(got.target, "DIRECT", "{host}");
    }
}

#[tokio::test]
async fn smart_mode_cn_ip_goes_direct_and_public_ip_goes_proxy() {
    let geo = geoip_available();
    let cn_ip = explain(RoutingMode::Smart, &[], "114.114.114.114", 443, false).await;
    assert_eq!(
        cn_ip.target,
        if geo { "DIRECT" } else { "PROXY" },
        "{}",
        cn_ip.note
    );
    let us_ip = explain(RoutingMode::Smart, &[], "8.8.8.8", 443, false).await;
    assert_eq!(us_ip.target, "PROXY");
}

#[tokio::test]
async fn global_and_direct_modes_are_constant() {
    assert_eq!(
        explain(RoutingMode::Global, &[], "www.baidu.com", 443, false)
            .await
            .target,
        "PROXY"
    );
    assert_eq!(
        explain(RoutingMode::Direct, &[], "www.google.com", 443, false)
            .await
            .target,
        "DIRECT"
    );
}

#[tokio::test]
async fn global_mode_custom_direct_rule_wins() {
    // Global 模式内核仍应用自建规则：自建 DIRECT 应先于 MATCH,PROXY 命中。
    let custom = vec![CustomRule::parse("domain_suffix", "internal.corp", "DIRECT").unwrap()];
    let hit = explain(
        RoutingMode::Global,
        &custom,
        "app.internal.corp",
        443,
        false,
    )
    .await;
    assert_eq!(
        hit.target, "DIRECT",
        "Global 模式自建 DIRECT 应生效: {}",
        hit.note
    );
    assert!(hit.custom_rule_index.is_some());

    // 未命中自建规则时仍走代理。
    let miss = explain(RoutingMode::Global, &custom, "www.google.com", 443, false).await;
    assert_eq!(miss.target, "PROXY");
}

#[tokio::test]
async fn smart_mode_custom_rule_precedes_geo_template() {
    // 自建规则应在 GEOSITE,cn 等模板之前命中。
    let custom = vec![CustomRule::parse("domain_suffix", "bilibili.com", "REJECT").unwrap()];
    let hit = explain(RoutingMode::Smart, &custom, "www.bilibili.com", 443, false).await;
    assert_eq!(
        hit.target, "REJECT",
        "自建规则应先于 geosite:cn 命中: {}",
        hit.note
    );
    assert_eq!(hit.custom_rule_index, Some(0));
}

#[tokio::test]
async fn smart_mode_google_domain_hits_proxy_not_reject() {
    // google 域名双命中（google + ads）时应走代理（google 在 ads 之前）。
    let hit = explain(RoutingMode::Smart, &[], "www.google.com", 443, false).await;
    assert_eq!(hit.target, "PROXY", "google 域名应命中 PROXY: {}", hit.note);
}

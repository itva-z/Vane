//! mihomo 配置回归断言（实施方案 P3 / 3a）。
//!
//! 背景：设计评审 10 分钟内查出 3 个会让内核起不来的配置缺陷（`inet6-address`
//! 必须是数组、`fake-ip-range6` 与 `inet6-address` 前缀不得重叠、
//! `respect-rules: true` 时 `proxy-server-nameserver` 不可为空）。这类问题
//! 纯静态断言能覆盖一部分，但只有让真实内核解析一遍才算闭环——本文件做后者。
//!
//! 两层断言：
//! 1. 纯 `Value` 断言：锁定 DNS / 顶层 `ipv6` / TUN 的关键片段；
//! 2. `mihomo -t`：用与生产完全相同的落盘形态（`serde_json::to_vec_pretty`）
//!    写出配置，让内核自己解析一遍。
//!
//! 找不到内核二进制时（CI 的 `kernels/` 不入库）跳过执行；
//! 设 `VANE_REQUIRE_KERNEL=1` 可强制失败——**打 tag 前请在本地这样跑一次**。
//!
//! WebRTC 缓解规则（SM-5）的片段断言留待 0.4.0：`AND,((NETWORK,UDP),
//! (DST-PORT,3478/5349/19302)),PROXY`。本轮不实现该规则，故不在此断言，
//! 避免用空测试伪装覆盖。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use vane_config_ir::mihomo::{generate_config, MihomoPorts};
use vane_config_ir::{
    ProtocolKind, ProxyNode, RealitySettings, RoutingMode, Security, Transport, TransportKind,
};

/// 内核二进制位置：`$VANE_MIHOMO_BIN` → 随包 `kernels/mihomo.exe`。
fn mihomo_bin() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("VANE_MIHOMO_BIN") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("kernels")
        .join("mihomo.exe");
    path.is_file().then_some(path)
}

/// 测试工作目录：`target/mihomo-config-test`。
///
/// 不能直接把 `kernels/` 当 `-d`：mihomo 会在那里写 `cache.db`，
/// 污染随包目录。geo 数据复制一份过来（约 21MB，只复制一次）。
fn workdir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("mihomo-config-test");
        std::fs::create_dir_all(&dir).expect("创建测试工作目录失败");
        if let Some(bin) = mihomo_bin() {
            if let Some(kernel_dir) = bin.parent() {
                for (src, dst) in [("geoip.dat", "GeoIP.dat"), ("geosite.dat", "GeoSite.dat")] {
                    let from = kernel_dir.join(src);
                    let to = dir.join(dst);
                    if from.is_file() && !to.is_file() {
                        std::fs::copy(&from, &to).expect("复制 geo 数据失败");
                    }
                }
            }
        }
        dir
    })
}

fn skip_or_bin() -> Option<PathBuf> {
    match mihomo_bin() {
        Some(bin) => Some(bin),
        None => {
            if std::env::var("VANE_REQUIRE_KERNEL").as_deref() == Ok("1") {
                panic!("VANE_REQUIRE_KERNEL=1 但未找到 kernels/mihomo.exe");
            }
            eprintln!(
                "skip: 未找到 kernels/mihomo.exe（或 $VANE_MIHOMO_BIN），跳过 mihomo -t 断言"
            );
            None
        }
    }
}

/// 写配置 + 跑 `mihomo -t`，失败时把内核 stderr 一并断言出来。
fn assert_kernel_accepts(case: &str, cfg: &serde_json::Value, geo_available: bool) {
    let Some(bin) = skip_or_bin() else {
        return;
    };
    let dir = if geo_available {
        workdir().to_path_buf()
    } else {
        let dir = workdir().join(format!("{case}-{}", std::process::id()));
        std::fs::create_dir(&dir).expect("创建无 geo 数据的独立测试目录失败");
        dir
    };
    let file = dir.join(format!("{case}.json"));
    // 与生产 write_config 完全同形态：mihomo 的 YAML 解析器接受 JSON 子集。
    std::fs::write(
        &file,
        serde_json::to_vec_pretty(cfg).expect("序列化配置失败"),
    )
    .expect("写配置失败");

    let stderr_path = dir.join(format!("{case}.stderr.txt"));
    let stderr_file = std::fs::File::create(&stderr_path).expect("创建 stderr 文件失败");
    let mut child = Command::new(&bin)
        .arg("-t")
        .arg("-d")
        .arg(&dir)
        .arg("-f")
        .arg(&file)
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .expect("启动 mihomo -t 失败");

    // 30 秒看门狗：`-t` 只做解析，正常几百毫秒；卡住就杀掉并报错。
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        match child.try_wait().expect("mihomo -t wait 失败") {
            Some(status) => break status,
            None => {
                if Instant::now() > deadline {
                    let _ = child.kill();
                    panic!("mihomo -t 超时（{case}）");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };

    let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    assert!(
        status.success(),
        "mihomo -t 拒绝配置 {case}（退出码 {:?}）:\n{stderr}",
        status.code()
    );
    assert!(
        !stderr.to_ascii_lowercase().contains("fatal"),
        "mihomo -t 报告 fatal（{case}）:\n{stderr}"
    );
    if !geo_available {
        for name in ["GeoIP.dat", "GeoSite.dat", "country.mmdb"] {
            assert!(!dir.join(name).exists(), "无 geo 测试不应下载 {name}");
        }
        std::fs::remove_dir_all(&dir).expect("清理无 geo 测试目录失败");
    }
}

fn trojan(name: &str, server: &str) -> ProxyNode {
    ProxyNode {
        name: name.into(),
        protocol: ProtocolKind::Trojan,
        server: server.into(),
        port: 443,
        password: Some("pw".into()),
        security: Security::Tls,
        sni: Some("cdn.example.com".into()),
        ..Default::default()
    }
}

fn vless_reality() -> ProxyNode {
    ProxyNode {
        name: "vless".into(),
        protocol: ProtocolKind::Vless,
        server: "2.2.2.2".into(),
        port: 443,
        uuid: Some("00000000-0000-4000-8000-000000000000".into()),
        flow: Some("xtls-rprx-vision".into()),
        security: Security::Tls,
        reality: Some(RealitySettings {
            public_key: "pk".into(),
            short_id: "sid".into(),
            fingerprint: "chrome".into(),
        }),
        transport: Transport {
            kind: TransportKind::Ws,
            path: Some("/ws".into()),
            host: Some("cdn.example.com".into()),
            service_name: None,
        },
        ..Default::default()
    }
}

fn ports(mode: RoutingMode, tun: bool, geo_available: bool) -> MihomoPorts {
    MihomoPorts {
        mixed_port: 7890,
        tun,
        mode,
        geo_available,
        api_port: Some(9090),
        api_secret: Some("s3cret".into()),
        rules: Vec::new(),
        webrtc_mitigate: true,
        webrtc_strict: false,
        strict_route: false,
        doh: Default::default(),
        ..Default::default()
    }
}

fn assert_strict_dns_defaults(dns: &serde_json::Value) {
    assert_eq!(
        dns["nameserver"],
        serde_json::json!(["https://1.1.1.1/dns-query", "tls://8.8.4.4:853"]),
        "通用 nameserver 只能使用境外 DNS"
    );
    assert!(dns.get("fallback").is_none(), "严格默认不得带 fallback");
    assert!(
        dns.get("fallback-filter").is_none(),
        "移除 fallback 后不得残留 fallback-filter"
    );
    assert_eq!(
        dns["default-nameserver"],
        serde_json::json!(["223.5.5.5", "119.29.29.29"]),
        "必须保留 DoH 域名 bootstrap"
    );
    assert_eq!(
        dns["proxy-server-nameserver"],
        serde_json::json!(["https://dns.alidns.com/dns-query", "tls://223.5.5.5:853"]),
        "必须保留节点域名 bootstrap"
    );
    assert_eq!(dns["respect-rules"], true);
}

#[test]
fn smart_tun_config_passes_kernel_test() {
    // 现有 19 个内联测试全部 tun:false，TUN 分支此前零覆盖。
    let cfg = generate_config(
        &[trojan("t", "1.1.1.1"), vless_reality()],
        &ports(RoutingMode::Smart, true, true),
    )
    .expect("生成配置失败")
    .config;

    assert_eq!(cfg["tun"]["enable"], true);
    assert_eq!(cfg["tun"]["stack"], "mixed");
    assert_eq!(cfg["tun"]["auto-route"], true);
    assert_eq!(cfg["tun"]["auto-detect-interface"], true);
    // 智能模式接管 53 端口：系统 DNS 也走分流解析，否则泄漏到运营商 DNS。
    assert_eq!(cfg["tun"]["dns-hijack"], serde_json::json!(["any:53"]));
    assert_kernel_accepts("smart_tun", &cfg, true);
}

#[test]
fn tun_strict_route_toggle_passes_kernel_test() {
    let nodes = [trojan("t", "1.1.1.1"), vless_reality()];
    // 默认关闭：不出现 strict-route 键（保持与旧配置一致）。
    let off = generate_config(&nodes, &ports(RoutingMode::Smart, true, true))
        .expect("生成配置失败")
        .config;
    assert!(
        off["tun"].get("strict-route").is_none(),
        "默认不应带 strict-route"
    );
    assert_kernel_accepts("tun_strict_route_off", &off, true);

    // 开启：strict-route=true，真实内核接受。
    let mut on_ports = ports(RoutingMode::Smart, true, true);
    on_ports.strict_route = true;
    let on = generate_config(&nodes, &on_ports)
        .expect("生成配置失败")
        .config;
    assert_eq!(on["tun"]["strict-route"], true);
    assert_kernel_accepts("tun_strict_route_on", &on, true);

    // 未开 TUN 时即使 strict_route=true 也不产生 tun 段（strict-route 是 TUN 子项）。
    let mut no_tun = ports(RoutingMode::Smart, false, true);
    no_tun.strict_route = true;
    let cfg = generate_config(&nodes, &no_tun)
        .expect("生成配置失败")
        .config;
    assert!(cfg.get("tun").is_none(), "未开 TUN 不应有 tun 段");
}

#[test]
fn doh_selection_overrides_nameservers_and_passes_kernel() {
    let mut p = ports(RoutingMode::Smart, true, true);
    p.doh = vane_config_ir::mihomo::DohNameservers {
        foreign: vec![
            "https://8.8.4.4/dns-query".into(),
            "https://1.1.1.1/dns-query".into(),
        ],
        cn: vec![
            "https://doh.pub/dns-query".into(),
            "https://dns.alidns.com/dns-query".into(),
        ],
    };
    let cfg = generate_config(&[trojan("t", "1.1.1.1")], &p)
        .expect("生成配置失败")
        .config;
    // 优选主备覆盖通用 nameserver 与国内 policy。
    assert_eq!(
        cfg["dns"]["nameserver"],
        serde_json::json!(["https://8.8.4.4/dns-query", "https://1.1.1.1/dns-query"])
    );
    assert_eq!(
        cfg["dns"]["nameserver-policy"]["geosite:cn"],
        serde_json::json!([
            "https://doh.pub/dns-query",
            "https://dns.alidns.com/dns-query"
        ])
    );
    // bootstrap 段不受优选影响（解析 DoH 域名自身用）。
    assert_eq!(
        cfg["dns"]["default-nameserver"],
        serde_json::json!(["223.5.5.5", "119.29.29.29"])
    );
    assert_kernel_accepts("doh_selection", &cfg, true);
}

#[test]
fn global_and_direct_pass_kernel_test() {
    let nodes = vec![trojan("t", "1.1.1.1")];
    for (case, mode) in [
        ("global", RoutingMode::Global),
        ("direct", RoutingMode::Direct),
    ] {
        let cfg = generate_config(&nodes, &ports(mode, false, true))
            .expect("生成配置失败")
            .config;
        // 非智能模式不带 DNS 段：交给系统解析器，避免自建 DNS 改变行为。
        assert!(cfg.get("dns").is_none(), "{case} 不应带 dns 段");
        assert!(cfg.get("tun").is_none(), "{case} 未开 tun");
        assert_kernel_accepts(case, &cfg, true);
    }
}

/// 订阅原样模式 + Merge 片段：组合起来真实内核仍然接受。
///
/// 这两项都会往配置里塞用户/机场提供的内容，是最容易把内核搞到「启动失败」的入口：
/// 策略组引用不存在的节点、Merge 改坏 DNS 结构。
#[test]
fn passthrough_and_merge_pass_kernel_test() {
    let mut p = ports(RoutingMode::Smart, false, true);
    p.passthrough = Some(vane_config_ir::enhance::ClashPassthrough {
        groups: vec![
            serde_json::json!({
                "name": "节点选择",
                "type": "select",
                "proxies": ["t", "已失效节点", "DIRECT"],
            }),
            serde_json::json!({
                "name": "自动",
                "type": "url-test",
                "url": "https://www.gstatic.com/generate_204",
                "interval": 300,
                "proxies": ["t"],
            }),
            // 指向「成员全失效」的组：应被丢弃
            serde_json::json!({
                "name": "空组",
                "type": "select",
                "proxies": ["已失效节点"],
            }),
        ],
        rules: vec![
            "DOMAIN-SUFFIX,netflix.com,节点选择".into(),
            // 指向被剔除的节点 / 被丢掉的空组：都应被剔除
            "DOMAIN-SUFFIX,dead.example,已失效节点".into(),
            "DOMAIN-SUFFIX,empty.example,空组".into(),
            "MATCH,节点选择".into(),
        ],
    });
    p.merge = Some("dns:\n  nameserver:\n    - https://1.1.1.1/dns-query\n".into());
    p.ipv6 = true;

    let cfg = generate_config(&[trojan("t", "1.1.1.1")], &p)
        .expect("生成配置失败")
        .config;
    // 失效节点被剔除；空组被丢弃；指向它们的规则被剔除；Merge 的 DNS 生效。
    assert_eq!(
        cfg["proxy-groups"][1]["proxies"],
        serde_json::json!(["t", "DIRECT"])
    );
    let names: Vec<&str> = cfg["proxy-groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| group["name"].as_str().unwrap())
        .collect();
    assert!(!names.contains(&"空组"), "空组要丢弃: {names:?}");
    let rule_text: Vec<&str> = cfg["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|rule| rule.as_str().unwrap())
        .collect();
    assert!(
        !rule_text
            .iter()
            .any(|rule| rule.contains("dead.example") || rule.contains("empty.example")),
        "指向失效出站的规则要剔除: {rule_text:?}"
    );
    assert_eq!(
        cfg["dns"]["nameserver"],
        serde_json::json!(["https://1.1.1.1/dns-query"])
    );
    assert_eq!(cfg["ipv6"], true);
    assert_kernel_accepts("passthrough_merge", &cfg, true);
}

#[test]
fn smart_without_geo_degrades_but_stays_valid() {
    let cfg = generate_config(
        &[trojan("t", "1.1.1.1")],
        &ports(RoutingMode::Smart, false, false),
    )
    .expect("生成配置失败")
    .config;
    // 无 geo 时退化为「私有网段直连」，不允许引用 geosite:cn 之类（会触发联网下载）。
    for rule in cfg["rules"].as_array().expect("rules 应为数组") {
        let text = rule.as_str().unwrap_or_default();
        assert!(
            !text.starts_with("GEOSITE,") && !text.starts_with("GEOIP,"),
            "无 geo 数据时不得引用 geo 规则: {text}"
        );
    }
    let dns = &cfg["dns"];
    assert_strict_dns_defaults(dns);
    assert!(dns.get("nameserver-policy").is_none());
    assert!(dns["fake-ip-filter"]
        .as_array()
        .expect("fake-ip-filter 应为数组")
        .iter()
        .all(|v| !v
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .starts_with("geosite:")));
    assert_eq!(cfg["geo-auto-update"], false);
    assert_kernel_accepts("smart_no_geo", &cfg, false);
}

#[test]
fn dns_and_ipv6_fragments_are_locked_down() {
    let cfg = generate_config(
        &[trojan("t", "1.1.1.1")],
        &ports(RoutingMode::Smart, true, true),
    )
    .expect("生成配置失败")
    .config;

    // 顶层 IPv6 关闭：避免 AAAA 解析把流量引到没有出口的 v6 路径。
    assert_eq!(cfg["ipv6"], false);
    let dns = &cfg["dns"];
    assert_eq!(dns["ipv6"], false);
    assert_eq!(dns["respect-rules"], true);
    assert_eq!(dns["enhanced-mode"], "fake-ip");
    assert_strict_dns_defaults(dns);
    // 候选池（§4.1）：切组后已有连接自然结束，长下载不断流。
    assert_eq!(cfg["proxy-groups"][0]["interrupt-exist-connections"], false);
    // 内核 profile 缓存：选中的节点由应用自己持久化（配置里排在策略组第一位），
    // 不需要内核再存一份；fake-ip 映射只有 TUN 模式才需要落盘。
    assert_eq!(cfg["profile"]["store-selected"], false);
    assert_eq!(cfg["profile"]["store-fake-ip"], true);
    // 智能模式调优（2026-11-06 A/B 实测）：keepalive-15 + TFO + parse-pure-ip 关。
    assert_eq!(cfg["keep-alive-interval"], 15);
    assert_eq!(cfg["keep-alive-idle"], 15);
    assert_eq!(cfg["tcp-fast-open"], true);
    assert_eq!(cfg["sniffer"]["parse-pure-ip"], false);
    // override-destination 必须保留：GEOSITE/DOMAIN 规则靠它重写目标域名。
    assert_eq!(cfg["sniffer"]["override-destination"], true);
    assert_eq!(
        dns["nameserver-policy"],
        serde_json::json!({
            "geosite:cn": [
                "https://dns.alidns.com/dns-query",
                "https://doh.pub/dns-query"
            ]
        }),
        "国内解析策略只能匹配 geosite:cn"
    );
    assert!(dns["fake-ip-filter"]
        .as_array()
        .expect("fake-ip-filter 应为数组")
        .iter()
        .any(|v| v == "geosite:cn"));
    assert_kernel_accepts("smart_dns", &cfg, true);
}

#[test]
fn profile_cache_only_persists_fake_ip_in_tun_mode() {
    // TUN 模式：内核接管 DNS，浏览器拿到的是 fake IP → 映射必须落盘，
    // 否则内核重启后浏览器缓存里的 fake IP 会指向别的域名。
    let tun = generate_config(
        &[trojan("t", "1.1.1.1")],
        &ports(RoutingMode::Smart, true, true),
    )
    .expect("生成配置失败")
    .config;
    assert_eq!(tun["profile"]["store-fake-ip"], true);
    // 选中的节点由应用自己持久化并排在策略组第一位，内核不用再存一份。
    assert_eq!(tun["profile"]["store-selected"], false);

    // 系统代理模式：浏览器自己解析 DNS，用不到 fake-ip 持久化。
    // 顺带避开「环境不允许内核写 cache.db」时每次启动刷一条告警。
    let proxy = generate_config(
        &[trojan("t", "1.1.1.1")],
        &ports(RoutingMode::Smart, false, true),
    )
    .expect("生成配置失败")
    .config;
    assert_eq!(proxy["profile"]["store-fake-ip"], false);
    assert_eq!(proxy["profile"]["store-selected"], false);
}

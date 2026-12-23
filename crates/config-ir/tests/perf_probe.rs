//! 热点基准（本地手动运行，不进 CI 门禁）。
//!
//!   cargo test -p vane-config-ir --test perf_probe --release -- --nocapture
//!
//! 目的：在优化前后量化 `uniquify_tags` / `parse_uri_list` / `extract_subscription_urls`
//! 的真实耗时，避免凭直觉改代码。数据规模取真实大订阅量级（1000 / 5000 节点）。

use std::time::Instant;
use vane_config_ir::mihomo::uniquify_tags;
use vane_config_ir::node::{ProtocolKind, ProxyNode, Security, Transport, TransportKind};
use vane_config_ir::subscription::{extract_subscription_urls, parse};

fn node(name: &str) -> ProxyNode {
    ProxyNode {
        name: name.to_string(),
        protocol: ProtocolKind::Vless,
        server: "1.2.3.4".into(),
        port: 443,
        uuid: Some("11111111-2222-3333-4444-555555555555".into()),
        security: Security::Reality,
        sni: Some("www.microsoft.com".into()),
        insecure: true,
        transport: Transport {
            kind: TransportKind::Ws,
            path: Some("/ws".into()),
            host: Some("cdn.example.com".into()),
            service_name: None,
        },
        ..Default::default()
    }
}

fn bench<F: FnMut()>(label: &str, iters: u32, mut f: F) -> f64 {
    // 预热
    f();
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    let per = start.elapsed().as_secs_f64() * 1000.0 / iters as f64;
    println!("  {label:<46} {per:>10.3} ms");
    per
}

#[test]
fn probe_hotspots() {
    println!("\n=== uniquify_tags（同名节点去重） ===");
    for n in [100usize, 1000, 5000] {
        // 最坏情况：全部同名，while 循环要线性探测 n 次 → 暴露 O(n²)
        let base: Vec<ProxyNode> = (0..n).map(|_| node("香港 01")).collect();
        bench(&format!("全部同名 n={n}"), 3, || {
            let mut v = base.clone();
            uniquify_tags(&mut v);
        });
        // 常规情况：名字各不相同
        let distinct: Vec<ProxyNode> = (0..n).map(|i| node(&format!("节点 {i}"))).collect();
        bench(&format!("名字各异 n={n}"), 3, || {
            let mut v = distinct.clone();
            uniquify_tags(&mut v);
        });
    }

    println!("\n=== parse（订阅解析） ===");
    for n in [100usize, 1000, 5000] {
        let links: String = (0..n)
            .map(|i| {
                format!(
                    "vless://11111111-2222-3333-4444-555555555555@1.2.3.{i}:443?security=reality&sni=www.microsoft.com&type=ws&path=%2Fws&host=cdn.example.com#node{i}\n"
                )
            })
            .collect();
        bench(&format!("URI 列表 n={n}"), 3, || {
            let _ = parse(&links);
        });
    }

    println!("\n=== extract_subscription_urls（URL 去重，O(n²) 嫌疑） ===");
    for n in [100usize, 1000, 5000] {
        let text: String = (0..n)
            .map(|i| format!("https://example.com/sub/{i} "))
            .collect();
        bench(&format!("n={n}"), 3, || {
            let _ = extract_subscription_urls(&text);
        });
    }
}

//! 真机测试辅助（不进 CI 门禁）：把全部节点水合并导出为 mihomo 配置，
//! 供性能基准脚本（scripts/bench_targets.py）横向比较所有订阅节点。
//!
//! 仅本地手动运行：
//!   cargo test -p vane-storage --test bench_dump -- --nocapture
//!
//! 依赖真实数据库（%APPDATA%\Vane\vane.db）与 Windows 凭据管理器，
//! 因此不设断言、只做导出——CI 上没有数据时直接跳过。

use vane_config_ir::mihomo::proxy_value;
use vane_storage::nodes::NodeRepository;
use vane_storage::secrets::KeyringSecretBackend;
use vane_storage::Database;

fn db_path() -> String {
    std::env::var("VANE_DATA_DIR")
        .map(|d| format!("{d}\\vane.db"))
        .or_else(|_| std::env::var("APPDATA").map(|a| format!("{a}\\Vane\\vane.db")))
        .expect("无法确定数据库路径")
}

#[test]
#[ignore = "需要真实数据库与凭据，按文件头说明手动运行"]
fn dump_all_nodes_for_benchmark() {
    let path = db_path();
    if !std::path::Path::new(&path).exists() {
        eprintln!("数据库不存在（{path}），跳过导出");
        return;
    }
    let db = Database::open(&path).expect("打开数据库失败");
    let secrets = KeyringSecretBackend::new("Vane");
    let repo = NodeRepository::new(&db, &secrets);
    let records = repo.list_nodes(None, true).expect("读取节点失败");
    if records.is_empty() {
        eprintln!("没有存活节点，跳过导出");
        return;
    }

    let mut proxies = Vec::new();
    let mut names = Vec::new();
    let mut failed = 0usize;
    for r in &records {
        match proxy_value(&r.node) {
            Ok(p) => {
                names.push(r.node.name.clone());
                proxies.push(p);
            }
            Err(e) => {
                eprintln!("节点 [{}] 生成失败，跳过: {e}", r.node.name);
                failed += 1;
            }
        }
    }

    // 组：全部节点 + DIRECT，第一个排最前（便于 PUT /proxies/PROXY 切换）
    let group: Vec<serde_json::Value> = names
        .iter()
        .map(|n| serde_json::json!(n))
        .chain(std::iter::once(serde_json::json!("DIRECT")))
        .collect();
    let cfg = serde_json::json!({
        "mixed-port": 18990,
        "allow-lan": false,
        "mode": "rule",
        "log-level": "warning",
        "ipv6": false,
        "external-controller": "127.0.0.1:18991",
        "secret": "bench-secret",
        "geodata-mode": true,
        "geo-auto-update": false,
        "proxies": proxies,
        "proxy-groups": [{
            "name": "PROXY",
            "type": "select",
            "proxies": group,
            "interrupt-exist-connections": true,
        }],
        "rules": ["MATCH,PROXY"],
    });

    // 集成测试的 CWD 是 crate 目录，输出写到工作区 target 下
    let out =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/bench-nodes.json");
    std::fs::create_dir_all(out.parent().unwrap()).ok();
    std::fs::write(&out, serde_json::to_string_pretty(&cfg).unwrap()).expect("写入配置失败");
    eprintln!(
        "已导出 {} 个节点（{} 个生成失败）→ {}",
        names.len(),
        failed,
        out.display()
    );
    eprintln!("节点名清单: {:?}", names);
}

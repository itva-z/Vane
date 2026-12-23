//! 路由模式设置仓储（`src/routing.rs`）的集成测试。
//! 应用层单测二进制受 Tauri/WebView2 链接限制无法启动，故放在 integration test 中执行。
#[allow(dead_code)]
#[path = "../src/routing.rs"]
mod routing;

use vane_config_ir::RoutingMode;
use vane_storage::{settings::SettingsRepository, Database};

fn db() -> Database {
    Database::open_in_memory().unwrap()
}

#[test]
fn default_is_smart_and_roundtrips() {
    let db = db();
    assert_eq!(routing::load(&db).unwrap(), RoutingMode::Smart);
    for mode in [RoutingMode::Global, RoutingMode::Direct, RoutingMode::Smart] {
        routing::save(&db, mode).unwrap();
        assert_eq!(routing::load(&db).unwrap(), mode);
    }
}

#[test]
fn invalid_stored_value_falls_back_to_smart() {
    let db = db();
    SettingsRepository::new(&db)
        .set("routing.mode", "rule")
        .unwrap();
    assert_eq!(routing::load(&db).unwrap(), RoutingMode::Smart);
}

#[test]
fn parse_rejects_unknown() {
    assert_eq!(routing::parse("global").unwrap(), RoutingMode::Global);
    assert!(routing::parse("pac").is_err());
}

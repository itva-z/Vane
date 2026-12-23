//! 完整性级别检测的集成测试（app lib 单测二进制受 WebView2 链接限制无法启动）。
// 镜像模块只用到了 level()，其余对外接口在此编译单元里没有调用者。
#[allow(dead_code)]
#[path = "../src/native_integrity.rs"]
mod native_integrity;

#[test]
fn integrity_level_is_readable() {
    if cfg!(windows) {
        let level = native_integrity::level();
        assert!(level.is_some(), "应能读取当前进程完整性级别");
    }
}

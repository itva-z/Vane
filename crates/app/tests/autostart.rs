//! 开机自启模块的集成测试（app lib 单测二进制受 WebView2 链接限制无法启动）。
#[allow(dead_code)]
#[path = "../src/autostart.rs"]
mod autostart;

use std::path::Path;

#[test]
fn command_quotes_path_and_adds_flag() {
    let cmd = autostart::command_for(Path::new(r"C://Apps//my Proxy//Vane.exe"));
    assert!(cmd.starts_with('"'), "路径必须带引号: {cmd}");
    assert!(cmd.ends_with(autostart::HIDDEN_FLAG));
    assert!(cmd.contains(r"C://Apps//my Proxy//Vane.exe"));
}

#[test]
fn status_does_not_panic() {
    let status = autostart::status();
    // 默认应为关闭（本机未开启）；只断言可读，不依赖具体状态
    let _ = status.enabled;
    let _ = status.command;
}

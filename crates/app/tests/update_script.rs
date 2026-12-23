//! 更新替换脚本的集成测试（app lib 单测二进制受 WebView2 链接限制无法启动）。
#[allow(dead_code)]
#[path = "../src/update_script.rs"]
mod update_script;

use std::path::Path;

fn plan() -> update_script::Plan<'static> {
    update_script::Plan {
        pid: 4242,
        install_dir: Path::new(r"D:\Apps\Vane"),
        staging_dir: Path::new(r"C:\Users\me\AppData\Local\Vane\update\0.9.0"),
        exe_name: "Vane.exe",
        log_path: Path::new(r"C:\Users\me\AppData\Local\Vane\update\update.log"),
    }
}

#[test]
fn waits_for_process_then_copies_and_restarts() {
    let script = update_script::render(&plan());
    assert!(script.contains("$targetPid = 4242"));
    assert!(script.contains("Get-Process -Id $targetPid"));
    assert!(script.contains(r"Get-ChildItem -LiteralPath 'C:\Users\me\AppData\Local\Vane\update\0.9.0' -Force | Copy-Item -Destination 'D:\Apps\Vane' -Recurse -Force"));
    assert!(script.contains(r"Join-Path 'D:\Apps\Vane' 'Vane.exe'"));
    assert!(script.contains("Remove-Item -LiteralPath $PSCommandPath"));
    assert!(
        !script.contains("$pid "),
        "不能用 PowerShell 的只读自动变量 $pid"
    );
}

#[test]
fn escapes_single_quotes_in_paths() {
    let mut plan = plan();
    plan.install_dir = Path::new(r"D:\O'Brien\Vane");
    let script = update_script::render(&plan);
    assert!(script.contains(r"'D:\O''Brien\Vane'"));
}

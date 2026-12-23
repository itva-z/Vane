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

/// 实际执行生成的脚本：覆盖安装目录、删掉暂存目录、写入结果日志。
#[cfg(windows)]
#[test]
fn applies_staged_files_and_cleans_up() {
    let base = std::env::temp_dir().join(format!("vane-update-script-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let install = base.join("install");
    let staging = base.join("stage");
    std::fs::create_dir_all(staging.join("kernels")).unwrap();
    std::fs::create_dir_all(&install).unwrap();

    let windows = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
    std::fs::copy(
        format!(r"{windows}\System32\where.exe"),
        staging.join("Vane.exe"),
    )
    .unwrap();
    std::fs::write(staging.join("marker.txt"), b"new").unwrap();
    std::fs::write(staging.join("kernels").join("mihomo.exe"), b"kernel").unwrap();
    std::fs::write(install.join("stale.txt"), b"old").unwrap();

    let script_path = base.join("apply.ps1");
    let log_path = base.join("update.log");
    let script = update_script::render(&update_script::Plan {
        pid: 999_999,
        install_dir: &install,
        staging_dir: &staging,
        exe_name: "Vane.exe",
        log_path: &log_path,
    });
    std::fs::write(&script_path, script).unwrap();

    let status = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&script_path)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(std::fs::read(install.join("marker.txt")).unwrap(), b"new");
    assert_eq!(
        std::fs::read(install.join("kernels").join("mihomo.exe")).unwrap(),
        b"kernel"
    );
    assert!(install.join("Vane.exe").is_file());
    let log_text = std::fs::read_to_string(&log_path).unwrap();
    assert_eq!(
        log_text.trim_start_matches('\u{feff}').trim(),
        "ok",
        "脚本日志: {log_text:?}"
    );
    assert!(!staging.exists(), "暂存目录应被删除");
    assert!(!script_path.exists(), "脚本自身应被删除");
    let _ = std::fs::remove_dir_all(&base);
}

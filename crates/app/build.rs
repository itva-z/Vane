fn main() {
    // 构建标识：git 短哈希（脏树加 -dirty）。设置页/侧栏展示。
    //
    // **刻意不再往这里塞编译期时间戳**（历史版本是 `MYPROXY_BUILD_TS = now()`）：
    // `cargo:rustc-env` 的值是**整个包**的指纹输入，cargo 并不知道哪个 target
    // 真的用到了它，所以只要值变了，lib 和 bin 会一起被判脏。而本脚本又监听了
    // `src`（第 12 行），于是「改一行 main.rs」→ 脚本重跑 → 吐出新时间戳 →
    // **整个 lib 被迫重新 codegen**。实测这一步占增量构建的大头：
    // `codegen-units=4` 时约 62 s、`=1` 时约 180 s，是「改一行要等几分钟」的
    // 最大单点。构建时间改由运行时读可执行文件的 mtime（见 bootstrap.rs）——
    // 那正是链接时刻，语义一致且不进指纹。
    //
    // REV 保留：它只在 HEAD 前进或脏/净状态翻转时才变，频率是「每次提交」，
    // 不会拖累日常增量。
    println!("cargo:rustc-env=VANE_BUILD_REV={}", git_rev());
    // 源码/产物变化时重跑本脚本（否则会被 tauri-build 的监听范围收窄、REV 不刷新）。
    // 注意：重跑本身**不会**导致重编——只要上面吐出的指令逐字不变，cargo 就认为
    // lib/bin 仍是 fresh。这正是把易变的时间戳挪走的意义。
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=ui/src");
    println!("cargo:rerun-if-changed=ui/dist");
    println!("cargo:rerun-if-changed=Cargo.toml");

    emit_preset_import();

    if let Err(e) = tauri_build::try_build(tauri_build::Attributes::new()) {
        eprintln!("tauri-build failed: {e:#}");
        std::process::exit(1);
    }
}

fn emit_preset_import() {
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("preset_import.rs");
    let manifest = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let source = std::env::var_os("VANE_PRESET_FILE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| manifest.join("../../presets.local.json"));
    println!("cargo:rerun-if-changed={}", source.display());
    println!("cargo:rerun-if-env-changed=VANE_PRESET_FILE");
    let literal = match std::fs::read_to_string(&source) {
        Ok(text) => format!("Some({text:?})"),
        Err(_) => "None".to_string(),
    };
    std::fs::write(
        out,
        format!("pub const PRESET_IMPORT: Option<&str> = {literal};\n"),
    )
    .unwrap();
}

fn git_rev() -> String {
    let rev = std::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into());
    let dirty = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false);
    if dirty {
        format!("{rev}-dirty")
    } else {
        rev
    }
}

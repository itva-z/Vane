fn main() {
    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let target = out_dir.join("payload.bin");
    match std::env::var("VANE_SFX_PAYLOAD") {
        Ok(path) => {
            std::fs::copy(&path, &target).expect("复制 payload 失败");
            println!("cargo:rerun-if-changed={path}");
        }
        Err(_) => std::fs::write(&target, b"").expect("写入空 payload 失败"),
    }
    println!("cargo:rerun-if-env-changed=VANE_SFX_PAYLOAD");
}

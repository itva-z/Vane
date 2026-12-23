//! `ttl_cache` 的镜像测试。
//!
//! `crates/app/Cargo.toml` 里 `[lib] test = false`（Windows 上该测试二进制
//! 加载 WebView2 依赖会 STATUS_ENTRYPOINT_NOT_FOUND），src 里的内联
//! `#[cfg(test)] mod tests` 不会随 `cargo test --workspace` 运行；
//! 纯逻辑模块必须经 `#[path]` 镜像到这里才会被执行（见 scripts/check.sh 门禁）。

#[allow(dead_code)]
#[path = "../src/ttl_cache.rs"]
mod ttl_cache;

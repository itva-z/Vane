//! `tun_host` 的单元测试镜像（见 README「测试门禁」）。
//!
//! `crates/app/Cargo.toml` 里 `[lib] test = false`，lib 的 `#[cfg(test)]`
//! 不会被执行，必须通过 `#[path]` 镜像进集成测试。

#[path = "../src/kernel_path.rs"]
mod kernel_path;
#[allow(dead_code)]
#[path = "../src/native_integrity.rs"]
mod native_integrity;
#[allow(dead_code)]
#[path = "../src/tun_host.rs"]
mod tun_host;

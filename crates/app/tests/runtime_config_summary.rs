//! `runtime_config_summary` 的单元测试镜像（见 README「测试门禁」）。
//!
//! 原测试位于 `commands/bootstrap.rs`：该文件依赖 Tauri 命令层与 `AppState`，
//! 不能整文件 `#[path]` 引入。被测对象是生效配置 YAML 的纯摘要解析。

#[allow(dead_code)]
#[path = "../src/runtime_config_summary.rs"]
mod runtime_config_summary;

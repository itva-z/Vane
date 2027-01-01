//! `probe_metrics` 的单元测试镜像（见 README「测试门禁」）。
//!
//! 原测试位于 `service/probe.rs`：该文件依赖 `AppState` 与 `tauri::Emitter`，
//! 不能整文件 `#[path]` 引入。被测对象是测速状态分类、网络类型、ip-api 解析
//! 与测速源清单，已抽到本模块。

#[allow(dead_code)]
#[path = "../src/probe_metrics.rs"]
mod probe_metrics;

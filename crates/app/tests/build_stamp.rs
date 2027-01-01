//! `build_stamp` 的单元测试镜像（见 README「测试门禁」）。
//!
//! 原测试位于 `service/bootstrap.rs`：该文件依赖 `AppState` 与 doctor/内核编排，
//! 不能整文件 `#[path]` 引入。被测对象是运行时读取 exe mtime 的 `exe_build_ts`。

#[allow(dead_code)]
#[path = "../src/build_stamp.rs"]
mod build_stamp;

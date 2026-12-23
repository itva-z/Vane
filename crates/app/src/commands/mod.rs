//! Tauri 命令层：前端 ↔ 业务编排层的薄壳（设计文档 §3 GUI 层）。
//!
//! # 模块划分
//!
//! 命令按域拆分；命令名与 `ui/src/api.ts` 一一对应。命令函数只做三件事：
//! 接收参数（`State`/`AppHandle`）→ 调用 [`crate::service`] 编排 → 返回 DTO。
//! 多步业务流程（启动事务、换线、热加载、刷新后的故障转移等）都在 service 层，
//! 与托盘菜单、后台任务共用。
//!
//! | 模块 | 职责 | 对应设计章节 |
//! | --- | --- | --- |
//! | [`subscription`] | 订阅增删改查、刷新、启用/禁用、下载路线 | §6.1 |
//! | [`node`] | 节点导入、列表、删除、选路偏好 | §6.2 |
//! | [`proxy`] | 内核启停、路由模式、运行状态、候选池 | §4.3 |
//! | [`rules`] | 分流规则 CRUD 与连接中热生效 | §4.4 |
//! | [`probe`] | 入口探活、URL 测延迟、分流解释、站点/流量观测 | §7 |
//! | [`kernel`] | 内核注册、更新检查/安装 | §4.1/§4.5 |
//! | [`latency`] | 节点测速与取消、进度事件 | §7 |
//! | [`sysproxy`] | Windows 系统代理接管/恢复、本地端口 | §7 |
//! | [`prefs`] | 应用偏好（关闭行为、TUN 开关等） | — |
//! | [`app_update`] | 应用自更新：版本检查、下载安装包、重启替换 | §4.5 |
//! | [`bootstrap`] | 首屏聚合、自检/修复、诊断导出、备份恢复、开机自启 | §A2 |
//!
//! 命令函数统一用 `Result<T, CommandError/String>`；错误模型见 [`crate::error`]。

mod app_update;
mod bootstrap;
mod kernel;
mod latency;
mod node;
mod prefs;
mod probe;
mod proxy;
mod rules;
mod subscription;
mod sysproxy;

pub use app_update::*;
pub use bootstrap::*;
pub use kernel::*;
pub use latency::*;
pub use node::*;
pub use prefs::*;
pub use probe::*;
pub use proxy::*;
pub use rules::*;
pub use subscription::*;
pub use sysproxy::*;

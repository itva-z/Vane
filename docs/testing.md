# 测试与验收

本文给出用户可见流程的功能地图、自动化门禁，以及 Windows 真机验收清单。功能事实以 [design.md](design.md) 与仓库根 [README.md](../README.md) 为准。

## Feature Map

| 流程 | 用户入口 | 预期行为 |
| --- | --- | --- |
| 订阅导入 | 订阅页添加 URL / 粘贴文本；节点页粘贴分享链接或导入本地文件 | 自动识别分享链接、base64、Clash/Clash.Meta YAML、sing-box JSON、SIP008；导入后节点出现在列表，停用订阅后线路立即移出 |
| 智能 / 全局 / 直连切换 | 首页或设置中的路由模式 | `smart`（默认）走私有网段与国内直连，其余走 `PROXY`；`global` 全部代理；`direct` 全部直连。切换后立即按新模式转发 |
| 自动节点故障切换 | 首页「自动选择」 | 启动时探测最多 8 个候选；当前出口连续 3 次探测失败（约 32 秒）才换线；候选耗尽时保持当前出口并慢重试，预算耗尽后低频恢复；换网或唤醒后重置预算；不回退 DIRECT |
| 系统代理开关 | 连接 / 断开；概览「详情与高级设置 → 系统代理」 | 连接时把 WinINET 代理指到 `127.0.0.1:<端口>`；关闭 `sysproxy.auto` 后连接不再自动接管 |
| 启动后端口归属 | 连接 | Windows 上 mixed 端口必须由本应用拉起的内核监听，否则连接失败并提示占用进程 |
| 运行中系统代理被改写 | 连接后其他软件改掉系统代理 | 横幅提示并可一键接管；不自动写回。断开、接管成功或代理恢复指向本应用后提示消失 |
| TUN / UAC 开关 | 设置中的虚拟网卡 | 首次开启弹出一次 UAC，提权助手托管内核，界面不重启；取消授权时保持原模式并给出可读错误 |
| 自更新 | 设置页「检查更新」 | 读取 `itva-z/Vane` 最新 release 的 ZIP 与 `.sha256`，校验通过后解压并由独立脚本覆盖安装目录后重启 |
| 干净退出与系统代理恢复 | 托盘「退出」或进程结束 | 停止订阅任务、内核与调度器；仅当系统代理仍由本应用接管时恢复接管前快照 |
| 强杀或崩溃后立即恢复系统代理 | 任务管理器结束进程或主进程崩溃 | `--proxy-watch` 子进程在 stdin 意外 EOF 后立刻恢复仍归本应用的系统代理；正常断开先恢复再解除监视 |

## 如何跑本地门禁

在仓库根执行：

```bash
bash scripts/check.sh
```

该脚本等价于 CI 的测试阶段，依次执行：

1. 校验 `crates/app/src/` 及其子目录中带 `mod tests`、`#[test]` 或 `#[tokio::test]` 的模块都有 `crates/app/tests/` 下的 `#[path]` 镜像（`scripts/check-app-test-mirrors.sh`，CI 的 linux 快速门禁也会跑）
2. 前端 `typecheck` 与 `lint`（缺少 `crates/app/ui/node_modules` 时直接失败，不再静默跳过）
3. 静态防回退与自测：生产代码不得绕过 `write_protected_config` / `write_owner_only` 直接写 `*-current.json`；未认证网络流不得使用无界 `read_line()`；注入违规样本必须失败。同时核对清单与 `patch/` 目录一致
4. 错误码与 `error.rs` 的 `CODE_TABLE` 一致性
5. `cargo fmt --all -- --check`
6. `cargo clippy --workspace --all-targets -- -D warnings`
7. `cargo test --workspace`
8. `cargo test -p vane-app --lib --no-run`（app 库编译门禁）

首次运行前安装前端依赖：

```bash
npm --prefix crates/app/ui ci
```

智能模式集成测试若要覆盖真实 geo 路径，需在 `kernels/` 放入 `geoip.dat` 与 `geosite.dat`。CI 从 `MetaCubeX/meta-rules-dat` 的固定 release tag `latest` 下载，并用仓库内固定的 SHA-256 校验；哈希不一致则失败。上游该 tag 会滚动更新，维护者需重新核验后再改固定哈希。

`crates/app/Cargo.toml` 设置了 `[lib] test = false`（Windows 上 app 单元测试二进制加载 WebView2 会失败）。纯逻辑模块通过 `tests/<module>.rs` 的 `#[path]` 镜像运行，覆盖范围包括 `src/` 子目录。

## 自动化检查清单

在开发机或 CI 上应全部通过：

- [ ] `bash scripts/check.sh` 退出码为 0
- [ ] 前端依赖缺失时 `scripts/check.sh` 失败并提示安装命令
- [ ] `cargo test -p vane-sfx`：路径穿越拒绝（含嵌套 `..`、绝对/根路径；Windows 上还有盘符与 `\\?\` 路径）、完整解压、中断后再次启动能恢复
- [ ] `cargo test -p vane-core-manager file_acl`：运行期配置 ACL 收紧后所有者仍可改写；Windows 上校验保护 DACL（当前用户 + SYSTEM + Administrators，无 Everyone/Users）
- [ ] `cargo test -p vane-core-manager restore_reapplies_config_acl`：配置回滚写回后仍保持收紧后的权限/ACL
- [ ] `cargo test -p vane-core-manager restore_failure_cleans_config_and_leaves_kernel_stopped`：恢复失败清理明文配置且不留运行实例
- [ ] `cargo test -p vane-core-manager concurrent_snapshot_and_stop_do_not_deadlock`：快照与停止并发不死锁
- [ ] `crates/app/tests/session.rs`：失败路径释放 `lifecycle` / `active_plan`，并清理本应用接管的系统代理
- [ ] `crates/app/tests/lifecycle_lock.rs`：`lifecycle > active_plan > db/health` 在争用下于时限内完成
- [ ] `crates/app/tests/proxy_settings.rs`：Windows 上接管后恢复系统代理，不留下本应用脏状态
- [ ] `crates/app/tests/proxy_watch.rs`：DISARM 后不恢复；意外 EOF 才恢复；外部改写代理时跳过；重复接管只保留一个监视进程，启动失败不阻断连接
- [ ] `cargo test -p vane-core-manager port_guard`：本进程 PID 通过、他进程 PID 报错并带占用者信息、监听表解析边界
- [ ] `crates/app/tests/sysproxy_watch.rs`：正常接管 → 外部改写提醒 → 接管或断开后消退；未连接 / 未开自动接管 / TUN 不误报
- [ ] `crates/app/tests/tun_host.rs`：握手 token 不出现在命令行、未认证停滞连接不会堵住后续合法握手、超长握手行被拒绝、未认证并发超限立即拒绝且不堵合法助手、祖先目录下的 `kernels/mihomo.exe` 被拒绝
- [ ] `crates/app/tests/kernel_path.rs`：内核路径按分量校验，拒绝同名前缀兄弟目录
- [ ] `crates/app/tests/node_health.rs`：熔断阈值、半开重开、冷却窗口边界（确定性时钟）
- [ ] `crates/app/tests/scheduler_sim.rs`：节点抖动不换线、主节点失败切备节点、全灭退化与恢复、冷却窗口内跳过熔断节点、换网/唤醒重置预算、预算耗尽后低频恢复与退避、手动模式与断开不被后台恢复改出口
- [ ] GitHub Actions `windows-latest` 工作流：前端 typecheck/lint/build、`cargo fmt`、Clippy、geo 数据 SHA-256、`cargo test --workspace`
- [ ] GitHub Actions `ubuntu-latest`：app 单元测试镜像检查、静态防回退，以及 `cargo check -p vane-core-manager -p vane-sfx`（拦截 `cfg(windows)` / `cfg(unix)` 分叉回归）
- [ ] GitHub Actions Windows E2E：真实 `vane-sfx` 解压/恢复/拒穿越、Playwright 前端截图、ACL 与 TUN 测试，并上传 Artifact
- [ ] GitHub Actions Ubuntu Bombadil：对前端 preview 做短时探索（官方二进制不支持 Windows）

Windows 实机 E2E：

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/e2e-windows.ps1
```

产物默认写到 `artifacts/e2e-windows/`（日志、`summary.txt`、`screenshots/*.png`、`acl-tun-report.log`）。

本仓库的 GNU 工具链目标是 `x86_64-pc-windows-gnu`。Linux 开发机可以跑部分 crate 测试，但不能替代 Windows CI 与真机验收。项目级自验证步骤见 `.cursor/skills/verify-vane/SKILL.md`。

## Windows 真机验收清单

以下步骤需要 Windows 10/11 x64、WebView2，以及已放入 `kernels/` 的 `mihomo.exe`（TUN 还需要 `wintun.dll`）。建议使用便携包或 `cargo build --release -p vane-app --features custom-protocol` 产物。

### 订阅导入

- [ ] 用订阅 URL 添加一份订阅，节点出现在节点列表
- [ ] 粘贴分享链接或 Clash YAML，节点被导入且策略组仍由应用生成
- [ ] 停用订阅后对应节点立即从列表消失，重新启用后恢复

### 路由切换

- [ ] 智能模式下访问国内站点直连、境外站点走当前节点
- [ ] 切到全局后，原先直连的流量改走代理
- [ ] 切到直连后，流量不再经过节点
- [ ] 连接中切换模式后无需手动重启应用

### 自动节点故障切换

- [ ] 打开「自动选择」并连接，出口为探测可用的节点
- [ ] 让当前出口不可用（断开该节点或阻断其入口），约 32 秒内自动换到其他候选
- [ ] 手动选定节点后，故障时不会自动改选其他节点

### 系统代理开关

- [ ] 连接后系统代理指向 `127.0.0.1:<端口>`，浏览器走本应用
- [ ] 断开后系统代理恢复为连接前的设置
- [ ] 关闭「系统代理」偏好后再连接，系统代理保持原样

### TUN / UAC

- [ ] 首次开启 TUN 弹出一次 UAC；确认后虚拟网卡生效，界面保持原窗口状态
- [ ] 取消 UAC 后 TUN 保持关闭，并提示授权已取消
- [ ] 连接中开启 TUN 会立即按新模式重连
- [ ] 任务管理器或 Process Explorer 中，提权助手命令行不含握手 token

### 自更新

- [ ] 「检查更新」能识别当前版本与最新 release
- [ ] 提供 ZIP + `.sha256` 时可完成下载、校验、覆盖并重启
- [ ] 缺少校验文件或哈希不匹配时拒绝安装

### 干净退出与系统代理恢复

- [ ] 托盘退出后 `mihomo.exe` 与提权助手进程均结束
- [ ] 由本应用接管的系统代理在退出后恢复
- [ ] 若退出前系统代理已被其他程序改写，本应用不覆盖外部修改
- [ ] 连接并接管系统代理后，用任务管理器结束 `Vane.exe`，系统代理应立即回到接管前状态
- [ ] 正常断开或退出后，任务管理器中不应残留 `--proxy-watch` 进程
- [ ] 单文件包解压中途杀掉进程后，再次运行同一安装包能得到完整目录并启动 `Vane.exe`

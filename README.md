# Vane

轻量 Windows 代理客户端，内核为 mihomo，支持 Windows 10/11 x64。实现细节见 [docs/design.md](docs/design.md)。

## 工作区结构

```text
crates/
├─ config-ir/     # 统一节点 IR、分享链接/订阅解析、mihomo 配置翻译器
├─ storage/       # SQLite + 平台凭据后端（Windows 默认 DPAPI）
├─ core-manager/  # 内核驱动、进程守护、订阅管理、测速、更新器
└─ app/           # Tauri 2 桌面外壳 + Vue 3 前端，Windows 使用 WebView2
```

## 构建与运行

依赖 Rust stable（Windows x64）、Node.js ≥ 20、WebView2 Runtime；GNU 工具链需要 MinGW-w64。

```bash
source scripts/dev-env.sh
npm --prefix crates/app/ui ci
npm --prefix crates/app/ui run build
cargo build --release -p vane-app --features custom-protocol
```

开发时先跑 `npm --prefix crates/app/ui run dev`，再另开终端执行 `cargo run -p vane-app`。生产构建必须启用 `custom-protocol` 以嵌入前端资源。

### 测试门禁

提交前执行 `bash scripts/check.sh`：前端 typecheck/lint、`cargo fmt --check`、`cargo clippy -D warnings`、`cargo test --workspace`、app 库编译检查。工具链版本由 `rust-toolchain.toml` 固定，CI 读取同一文件。

`crates/app/Cargo.toml` 的 `[lib] test = false` 使 app 单元测试不参与 `cargo test`（Windows 上该测试二进制加载 WebView2 会失败）。纯逻辑模块用 `tests/<module>.rs` 镜像参与运行，`scripts/check-app-test-mirrors.sh` 会扫描 `crates/app/src/` 及其子目录中的 `mod tests`、`#[test]` 与 `#[tokio::test]`：

```rust
// crates/app/tests/runtime_files.rs
#[path = "../src/runtime_files.rs"]
mod runtime_files;
```

新增纯逻辑模块时必须同步添加镜像，否则用例不会执行；依赖 `AppState`/tauri 的模块由 `commands` 层集成测试覆盖。

## 平台支持

仅 Windows 10/11 x64。系统代理走 WinINET（`InternetSetOptionW`），TUN 走 Wintun，自启写 HKCU Run 项，内核管理与提权依赖 Windows 语义。代码中的 `#[cfg(not(windows))]` 分支只是编译兜底，未验证。跨平台需要重写系统代理、虚拟网卡与自启，暂无计划。

### 内核文件获取

`kernels/` 不入库，新克隆的仓库需先下载：

```powershell
powershell -ExecutionPolicy Bypass -File scripts/fetch-kernels.ps1
# 指定版本： -Version v1.19.36
```

手动方式：从 [MetaCubeX/mihomo Releases](https://github.com/MetaCubeX/mihomo/releases) 下载 `mihomo-windows-amd64-*.zip`（跳过 `compatible` 变体），取出 `mihomo.exe`；再从 [meta-rules-dat](https://github.com/MetaCubeX/meta-rules-dat/releases) 取 `geoip.dat`、`geosite.dat` 放入同一目录。缺 geo 数据时退化为仅私有网段直连。

## 功能行为

- **路由**：智能（默认）、全局、直连三档。智能模式私有网段与国内流量直连，依赖随包 geo 数据并关闭 mmdb 自动下载。
- **端口**：默认 `7890`，设置页可改 `1–65535`，保存时检查 TCP/UDP 占用，启动仍以实际绑定为准；系统代理与 URL 测速共用该端口。
- **节点**：首页「自动选择」开关切换模式，点击列表节点转为手动。自动模式启动时现场探测最多 8 个候选，运行中不做延迟追逐，当前出口连续 3 次探测失败（约 32 秒）才换线；手动模式只使用指定节点。
- **订阅**：支持「经代理下载」（代理不可用时回退直连）与启用/停用。停用后线路立即移出节点列表、不再参与定时更新，重新启用即恢复。
- **配置所有权**：默认 `rewrite`，由应用生成策略组与规则；可切到 `passthrough` 原样写入订阅的 `proxy-groups`/`rules`，同时剔除指向失效节点的成员、注入局域网直连与 WebRTC 缓解规则。声明 `rule-providers` 的 `RULE-SET`/`SUB-RULE` 规则会被剔除并在卡片上注明条数，否则内核会拒绝启动整份配置。
- **TUN**：仅单活模式使用。首次开启弹一次 UAC，由提权助手托管内核，界面不重启、不丢状态；连接中开启会立即重连。
- **自建规则**：支持域名后缀、域名关键词、IP 段、geosite、geoip、进程名与最终规则。连接中增删改会重新生成配置并热重启内核，失败回滚。
- **窗口与退出**：关闭窗口隐藏到托盘，左键唤出、右键菜单（显示、启动、停止、退出）。退出会停止订阅任务、内核与调度器，并恢复由本应用设置的系统代理。

## 连接行为

「连接」同时把 Windows 系统代理接管到 `127.0.0.1:<端口>`，使遵循系统代理的程序真正走本应用。断开或退出时恢复接管前的设置，仅当系统代理仍归本应用管理。关闭概览「详情与高级设置 → 系统代理」开关（`sysproxy.auto`）可禁止自动接管，该偏好会被记住。

## 数据与安全边界

- 数据目录为 `%APPDATA%\Vane`：SQLite 数据库 + Windows DPAPI 加密的 `secrets.dat`，可用 `VANE_DATA_DIR` 重定向。
- 内核配置含节点凭据明文，写入 `%APPDATA%\Vane\configs\<内核 id>-current.json`：先独占创建空文件并收紧为当前用户 / SYSTEM / Administrators 的保护 DACL（剥离继承），再写入内容；停止代理时删除。同目录的 `runtime-config.yaml` 已脱敏，供诊断页查看。
- 前端 CSP 为 `default-src 'self'`，仅放行 Tauri IPC，开发态由 `devCsp` 放行 Vite HMR。
- 启动内核前校验二进制路径必须位于安装目录 `kernels/` 或为随包内核，否则改回随包内核并记录告警。

## 打包与分发

便携包布局：

```text
Vane.exe
WebView2Loader.dll          # 与 EXE 同级，取自 target/release
libgcc_s_seh-1.dll          # MinGW 运行时
libstdc++-6.dll
libwinpthread-1.dll
kernels/                    # mihomo 内核与相关资源
```

目标机器需预装 WebView2 Runtime。一键打包（前端构建 → Release 编译 → 组装 → ZIP + SHA256）：

```powershell
scripts\package.cmd
# 或 powershell -NoProfile -ExecutionPolicy Bypass -File scripts/package.ps1
```

产物位于 `dist/Vane-<版本>-win-x64-<时间戳>.zip`，参数与异常处理见 [docs/packaging.md](docs/packaging.md)。

发版时需把 ZIP 与同名 `.sha256` 一起上传到 GitHub Releases：设置页的「检查更新」按这两份资产做校验与安装。

只想分发一个文件时，执行 `scripts\make-sfx.ps1`，产出内含整包的单文件 exe；运行后会解压到 `%LOCALAPPDATA%\Vane\app\<哈希>` 并启动。

## 普通权限启动修复

构建目录若带 Low Mandatory Level 标签，EXE 会以低完整性运行，表现为日志拒绝访问、数据库只读或 WebView2 初始化失败（`0x800700AA`）。应用检测到会弹窗询问是否以管理员身份修复（一次 UAC）。也可手动执行：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/repair-launch.ps1 -Executable .\dist\Vane-<版本>-win-x64-<时间戳>\Vane.exe
# 或
icacls "<程序所在目录>" /setintegritylevel M
```

目录必须一起处理，否则新文件会再次继承低完整性标签。

## 文档索引

| 文档 | 内容 |
| --- | --- |
| [docs/design.md](docs/design.md) | 功能与架构说明（功能事实以本文为准） |
| [docs/scheduler.md](docs/scheduler.md) | 调度架构：内核观测、应用决策 |
| [docs/testing.md](docs/testing.md) | 功能地图、本地门禁与 Windows 真机验收清单 |
| [docs/packaging.md](docs/packaging.md) | 一键打包脚本的参数与异常处理 |

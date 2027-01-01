# Vane 当前实现

本文描述仓库当前代码已实现的行为，是功能与架构的事实依据。

## 产品边界

- 平台为 Windows 10/11 x64；外壳用 Rust、Tauri 2、Vue 3、TypeScript 与 WebView2。
- 只支持随包的 mihomo 内核，不支持运行时切换其他内核或多内核并行。
- 系统代理使用 WinINET；TUN 使用 mihomo 的 Wintun 能力与独立提权助手。
- 发布形式为便携 ZIP，含 `Vane.exe`、WebView2Loader、MinGW 运行库与 `kernels/`；不含安装器与代码签名。应用可从 GitHub Releases 检查并安装自身更新。

## 代码结构

| 模块 | 职责 |
| --- | --- |
| `crates/config-ir` | 节点 IR、分享链接与订阅解析、mihomo 配置生成、分流规则规划 |
| `crates/storage` | SQLite（schema v9）、节点/订阅/规则/设置存储、敏感字段与迁移 |
| `crates/core-manager` | mihomo 进程管理、守护、订阅下载与调度、延迟探测、DoH 优选 |
| `crates/app/src/service` | 启停、换线、热加载、订阅、系统代理、TUN、诊断等编排 |
| `crates/app/src/commands` | Tauri IPC 薄壳：校验参数、调用 service、返回 DTO 或错误 |
| `crates/app/ui` | Vue 页面、状态管理、错误展示、可访问性与托盘界面 |

`crates/app/src/state.rs` 固定锁顺序为 `lifecycle > active_plan > db/health`；持生命周期锁时禁止等待外部网络或诊断 I/O。

## 运行路径

系统代理模式下，遵循 WinINET 的程序连接到 `127.0.0.1:<mixed-port>`，由 mihomo 转发到远端节点。TUN 模式由提权助手托管虚拟网卡并接管系统流量，首次启用触发一次 UAC，界面进程不重启，授权结果经管道返回。

一次连接的流程：读取节点摘要 → 按自动/手动模式确定节点与候选池 → 只读取待连接节点的凭据 → 生成并校验 mihomo 配置 → 启动内核 → 等待控制器监听 → 写入脱敏运行时配置与活动计划。切换节点与修改规则走统一的 session/service 路径，失败时恢复旧状态。

## 路由与故障处理

- 路由模式为 `smart`、`global`、`direct`。智能模式使用应用生成的分流规则，私有网段与国内流量直连，其余走 `PROXY`。
- AI 组默认开启，成员只含非香港节点，出口由应用在生成配置时决定（当前节点非香港则与 `PROXY` 同出口，否则取池内第一个非香港节点），运行中不追延迟；换线时同步改写。
- `PROXY` 与 `AI` 都是 `select` 组，全配置不使用 `url-test`、`fallback` 或 `proxy-providers`，内核不自行选路。
- 自动模式启动时现场探测最多 8 个候选；手动模式只用指定节点。
- 运行中每 10 秒对当前出口做一次真实 URL 探测（两个独立域名，任一探通即视为可用）。连续 3 次失败进入换线，一个故障周期最多成功切换 2 次。
- 换线使用控制器 `PUT /proxies/PROXY`，不重启内核。候选全部不可用时保持当前出口并进入降级慢重试（约 3 分钟一次），不回退 DIRECT。预算耗尽后改为有上限的低频恢复检查，避免长期停在不可用状态。
- 网络切换或系统唤醒会清零当前故障周期的失败计数与切换预算，并解除降级，使新网络下可以重新自动换线。
- 候选池结构耗尽时通过 `PUT /configs` 热加载一份新池（排除刚失败与当前节点），逐个探测后再写出口；扩展后仍无可用节点则进入降级。
- 候选池按入口主机与订阅配额取样，两者都是偏好：填不满时先放宽订阅配额、再放宽主机分散。
- 网络切换或系统唤醒由后台监听器识别（5 秒轮询接口指纹 + 时钟跳变），命中后立即触发健康检查并唤醒策略巡检与 DoH 优选。健康传感器复用 45 秒内的新鲜探测结果，不重复请求。
- 节点级失败记忆独立于出口策略：候选探测连续失败 3 次的节点 30 分钟内不进入候选池（窗口过期半开，成功一次清零，网络切换清空）。
- 探测预算分两档：批量测速 32 并发，出口健康与换线候选 6 并发。
- 每次换线（自动故障、扩池、订阅刷新、节点删除、手动选择）写一条诊断记录：原因、起止节点、首次失败时间、失败次数与各候选探测结果。
- 订阅刷新提交后主动探测最多 32 个节点（8 并发、5 秒超时），失败节点写回 `probed_at` 并在 30 分钟内不进候选池；扩池同样排除熔断窗口内的节点。直连下载失败且本地代理在监听时自动改走代理重试。
- 3 秒内相同参数的重复连接请求复用上一次成功结果，不重复启动内核。

## 节点导入

节点来源为订阅（自动识别分享链接、base64、Clash/Clash.Meta YAML、sing-box JSON、SIP008）与本地导入。节点页可粘贴分享链接或 `proxies:` 开头的 Clash/mihomo YAML（含整体 base64），也可导入本地文件（UTF-8，上限 2 MiB）。导入只取节点，Clash YAML 中的 `proxy-groups` / `rules` 不生效，策略组与规则仍由应用生成。

## 配置生成

`config-ir` 生成 mihomo 配置，含代理、`PROXY` 组、规则、DNS 与可选 TUN。配置使用随包 `geoip.dat`/`geosite.dat` 并关闭 geo 自动下载；`profile.store-selected` 关闭，当前节点由应用持久化；TUN 启用 `store-fake-ip`。

订阅默认 `rewrite` 模式；切为 `passthrough` 后把订阅保存的 `proxy-groups` 与 `rules` 原样写入，同时保留应用的安全边界与节点过滤。`rule-providers` 不透传（仅统计数量），引用规则集的 `RULE-SET` / `SUB-RULE` 规则会被剔除并在卡片上说明。Merge 片段能力在 `config-ir` 中预留，当前恒为 `None`。

自建规则存储 `kind/value/target/enabled/position`，支持域名后缀、域名关键词、IP 段、geosite、geoip、进程名和最终规则（后三类依赖随包 geo 数据或进程扫描，缺失时界面禁用）。连接中修改触发重新生成配置并热重启，失败回滚数据库与运行配置。

DNS 使用 fake-ip，智能模式下接管 DNS 请求。DoH 由后台选择器从国内与境外候选中按延迟选主备，约每 6 小时刷新，热加载失败时保留旧配置。IPv6 为实验开关（默认关闭），开启后生成 IPv6 DNS/TUN 配置；`strict-route` 仅在 TUN 中生效，默认关闭。

WebRTC 不修改浏览器策略或注册表。TUN 模式下可对 STUN/TURN UDP 端口注入代理或拒绝规则；系统代理模式只覆盖遵循系统代理的程序，界面须提示无法完全防护 WebRTC、DNS 与 UDP 泄漏。

## 存储与凭据

数据库使用 SQLite WAL，`PRAGMA user_version` 为 9，迁移只向前递增。节点配置中的密码、UUID、私钥等替换为 `$MYPROXY_SECRET:<key>` 占位符（前缀沿用旧名，历史库中已写入）。订阅变更递增 `config_revision`；刷新提交在单个事务中校验代次并写入节点、流量与订阅原样数据，过期结果整批丢弃。

- Windows 使用 DPAPI 加密文件 `%APPDATA%/Vane/secrets.dat`，密文绑定当前用户与本机；升级时按数据库实际引用的键把旧 Credential Manager 凭据迁入，幂等且不删旧条目。
- 非 Windows 构建回落到平台 Keyring，但不承诺可运行。
- 节点按订阅分组：`nodes` 唯一约束为 `(subscription_id, fingerprint)`，同一节点出现在多份订阅时各留一行，手动导入的节点按指纹去重。凭据键按指纹共享，仅在无任何行引用时删除。
- 不提供备份/恢复：重新导入订阅即可恢复线路，凭据文件不接受外部导入。

运行时脱敏副本写入 `configs/runtime-config.yaml`；停止代理时删除当前内核配置与此副本，启动时扫描删除崩溃残留的 `*-current.json`。日志与崩溃文件位于数据目录的 `logs/`。

## 系统集成

- 系统代理保存接管前快照；断开、退出与失败回滚时恢复，避免覆盖外部程序的后续修改。
- Windows 上内核 SOCKS5 就绪后核对本机 mixed 端口的监听 PID；若被其他进程占用则按启动失败回滚。TUN 模式使用提权助手回传的内核 PID。
- 已连接且开启自动接管、非 TUN 时，每 5 秒检查系统代理是否仍指向本应用；被外部改写只提示并保留一键接管，不自动写回。
- 本应用持有系统代理期间，另有普通权限 `--proxy-watch` 子进程通过 stdin 管道监视主进程。正常断开先恢复代理再写 `DISARM` 后关闭管道，监视进程直接退出。主进程被强杀或崩溃导致管道意外 EOF 时，监视进程立即按同一套归属判断恢复快照；外部已改过系统代理则跳过。该子进程不进入随主进程结束的 Job Object。
- 本地内核子进程加入 kill-on-close 的 Job Object，应用被强杀时系统一并结束内核。
- 关闭窗口默认隐藏到托盘；托盘菜单可显示、连接、断开、退出。
- 可选 HKCU Run 开机启动；静默启动只驻留托盘。
- 单实例由 Tauri 插件保证，重复启动唤醒已有窗口。
- 诊断自检覆盖 WebView2、目录可写性、端口、内核路径、系统代理、TUN 与凭据后端，可修复项提供操作入口。
- 应用更新从 `itva-z/Vane` 的最新 release 读取 `Vane-<版本>-win-x64-*.zip` 与其 `.sha256`，校验通过后解压到 `%LOCALAPPDATA%\Vane\update`，由独立 PowerShell 脚本在进程退出后覆盖安装目录并重启。安装目录不可写或运行的不是 `Vane.exe` 时拒绝执行。更新请求按「应用自身代理 → 系统代理 → 直连」依次尝试，任一环节失败自动换下一条；GitHub 直连异常时也能经代理完成。

## 构建、测试与发布

工具链由 `rust-toolchain.toml` 固定。提交前运行 `bash scripts/check.sh`（前端 typecheck/lint、格式、Clippy、workspace 测试、app 库编译门禁）；功能地图与真机验收见 [testing.md](testing.md)，打包见 [packaging.md](packaging.md)。

`scripts/package.ps1` 完成前端构建、Release 编译、组装、ZIP 与 SHA-256。目标机器需要 WebView2 Runtime；`kernels/` 至少含 `mihomo.exe`，TUN 还需 `wintun.dll`。

vendored `patch/tauri-build` 与 `patch/tauri-utils` 的差异清单见 [tauri-patch.md](tauri-patch.md)。这些补丁仍被构建使用，清单与目录不一致时 `scripts/check-tauri-patch.sh` 失败。

## 明确不支持

- Linux、macOS 或移动端运行。
- Xray、sing-box 等其他内核，多内核并行调度。
- 修改 Chrome、Edge、Firefox 的 WebRTC 策略，或写浏览器策略注册表。
- 安装器、代码签名。

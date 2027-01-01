# 打包说明

`scripts/package.ps1` 完成前端构建 → Release 编译 → 组装便携包 → 内容校验 → ZIP + SHA256，保证产物清单、目录结构与命名一致。`scripts/package.cmd` 是双击入口（结束后暂停窗口），`scripts/package-native.ps1` 只做组装与压缩。

脚本可在任意目录调用，会自行切到仓库根。

## 环境依赖

| 项 | 要求 |
| --- | --- |
| 操作系统 | Windows 10 / 11 x64 |
| PowerShell | 5.1 或更高 |
| Rust | stable，host `x86_64-pc-windows-gnu` |
| MinGW-w64 | 提供 `gcc.exe` / `ar.exe`，未在 PATH 时尝试发现 WinGet 安装的 WinLibs |
| Node.js | ≥ 20（`-SkipUiBuild` / `-SkipBuild` 可跳过） |
| 内核文件 | `kernels/mihomo.exe` 必需；`geoip.dat`、`geosite.dat`、`wintun.dll` 缺失会告警降级 |
| 压缩工具 | 优先 `tar.exe`，缺失时回退 `Compress-Archive` |

`kernels/` 不入库，先执行：

```powershell
powershell -ExecutionPolicy Bypass -File scripts/fetch-kernels.ps1
```

脚本识别新版 release 的可执行文件名并统一改为 `kernels/mihomo.exe`，版本记录在 `kernels/.mihomo-version`，相同则跳过下载（约 85MB），`-Force` 强制更新。`wintun.dll` 取自 [wintun.net](https://www.wintun.net/) 并附带 `LICENSE-Wintun`。`github.com` 直连不通时回退到 Releases API 资产端点，下载用 `curl.exe`。

## 包内容

| 路径 | 来源 | 必需 |
| --- | --- | --- |
| `Vane.exe` | `target/release/vane-app.exe` 重命名 | 是 |
| `WebView2Loader.dll` | `target/release/`，缺失时回退仓库根 | 是 |
| `README.md` | 仓库根 | 是 |
| `LICENSE` | 仓库根 | 否 |
| `libgcc_s_seh-1.dll`、`libstdc++-6.dll`、`libwinpthread-1.dll` | `target/release/` 或 PATH | 建议 |
| `kernels/mihomo.exe` | `kernels/` | 是 |
| `kernels/geoip.dat`、`kernels/geosite.dat` | `kernels/` | 建议（缺失退化为仅私有网段直连） |
| `kernels/wintun.dll` | `kernels/` | 建议（TUN 需要） |
| `kernels/LICENSE`、`kernels/LICENSE-Wintun` | `kernels/` | 否 |

排除项会在校验阶段命中即失败：目录 `node_modules`、`ui`、`WebView2`、`src`、`target`、`.git`；文件 `*.pdb`、`*.ilk`、`*.log`、`*.rlib`、`*.rmeta`、`*.d`；以及前端源码、Tauri schema、构建缓存与本机数据目录。

## 执行步骤

1. 预检：Windows x64、cargo/rustc、MinGW、Node/npm、`kernels/mihomo.exe`。
2. 前端构建：`npm --prefix crates/app/ui run build`（缺 `node_modules` 时先 `npm ci`），源码未变则跳过。
3. 后端编译：`cargo build --release -p vane-app --features custom-protocol`，源码早于现有 EXE 时跳过。脚本自动设置 `TMP`/`TEMP` → `target/tmp`、`VANE_GEN_DIR` → `target/gen-schemas`、`VANE_SKIP_UI_BUILD=1`。
4. 组装：按上表白名单复制到 `dist/<包名>/`。
5. 校验：必需文件、EXE 体积、排除项。
6. 压缩：`tar.exe -a -c` 生成 ZIP，写同名 `.sha256`（`sha256sum` 兼容格式）。
7. 启动：交互终端下提示按 L 启动最新包（`dist/<包名>/Vane.exe`）。`-NoLaunchPrompt` 关闭提示，输入被重定向时自动跳过。产物只写到 `dist/`，仓库根不再生成 EXE。

## 参数

| 参数 | 默认值 | 说明 |
| --- | --- | --- |
| `-Version <string>` | `tauri.conf.json` 的 version | 用于产物命名 |
| `-OutputRoot <path>` | `dist` | 产物根目录 |
| `-KernelDir <path>` | `kernels` | 内核与 geo 数据目录 |
| `-SkipUiBuild` | 关 | 复用现有 `crates/app/ui/dist` |
| `-SkipBuild` | 关 | 仅用现有 release 产物组装 |
| `-ForceBuild` | 关 | 忽略增量判断，强制重建 |
| `-NoZip` | 关 | 只生成包目录，不压缩 |
| `-NoLaunchPrompt` | 关 | 结束后不提示按键启动 |
| `-Force` | 关 | 同名产物存在时覆盖 |
| `-LogPath <path>` | `target/logs/package-<时间戳>.log` | 打包日志 |

```powershell
# 标准全流程
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/package.ps1
# 只重新组装
scripts\package.cmd -SkipBuild -Force
# 指定版本
scripts\package.cmd -Version 0.2.1
```

## 增量与耗时

| 阶段 | 跳过条件 | 省时 |
| --- | --- | --- |
| 前端 | `crates/app/ui/src` 与构建配置均早于 `ui/dist/index.html` | 1–3 秒 |
| Rust | `crates/*/src`、`crates/*/tests`、`patch/**`、各 `Cargo.toml`、`Cargo.lock`、`tauri.conf.json`、`ui/dist/index.html` 均早于 EXE | 约 60 秒 |

跳过的阶段占一个步骤位并打印「源码未变更，跳过编译」。需要刷新构建标识或强制重编时加 `-ForceBuild`。

全量 release 约 10–15 分钟，保留 `target/` 后单次约 70–90 秒；`-SkipBuild` 约 5–8 秒出包；源码未变重新打包约 8–10 秒。每次打包保留最近 3 份 `dist/` 产物与最近 10 个日志。

## 产物

```text
dist/
├─ Vane-<Version>-win-x64-<yyyyMMdd-HHmmss>/          # 包目录，可直接运行
├─ Vane-<Version>-win-x64-<yyyyMMdd-HHmmss>.zip       # 分发包
└─ Vane-<Version>-win-x64-<yyyyMMdd-HHmmss>.zip.sha256
```

`Version` 默认取 `tauri.conf.json`，非法字符替换为 `-`；时间戳为本机时间，精确到秒。

## 异常处理

| 场景 | 行为 | 退出码 |
| --- | --- | --- |
| 非 Windows / 32 位 | 直接失败并说明设计边界 | 1 |
| 缺 cargo / rustc | 提示安装 rustup | 1 |
| 缺 gcc/ar | 尝试 WinGet WinLibs，失败提示配置 PATH | 1 |
| Node < 20 / 缺 npm | 提示升级或改用 `-SkipUiBuild` | 1 |
| 缺 `kernels/mihomo.exe` | 指引运行 `fetch-kernels.ps1` | 1 |
| 前端构建失败 | 日志尾部 20–25 行 + 修复提示 | 2 |
| Rust 编译失败 | 日志尾部 30 行；识别 `os error 5`、MinGW 缺库、EPERM | 3 |
| 缺 `WebView2Loader.dll` / README | 指出缺失项 | 4 |
| 包内出现排除项 | 列出前 10 个路径 | 4 |
| 产物已存在 | 提示加 `-Force` | 4 / 5 |
| `tar` 压缩失败 | 提示检查磁盘空间与占用 | 5 |

阶段日志写入 `target/logs/package-<时间戳>.log`，原生命令输出另存 `package-<时间戳>.native.log`（UTF-8，无 ANSI 颜色码），失败时终端会打印日志路径。

## 分发

只需 `Vane-<Version>-win-x64-<时间戳>.zip`，校验用同名 `.sha256`：

```powershell
Get-FileHash .\Vane-0.2.1-win-x64-20261105-110320.zip -Algorithm SHA256
```

目标机器需预装 WebView2 Runtime；解压后若带 Low Integrity 标签导致启动异常，先运行 `scripts/repair-launch.ps1 -Executable .\Vane.exe`。

发版时 ZIP 与 `.sha256` 必须同时上传：应用内「检查更新」按这两个资产名称匹配，缺任一项时拒绝安装。

## 单文件分发

交付一个可执行文件时，用外壳把整包编译进 exe：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/make-sfx.ps1
```

子命令默认取 `dist/` 下最新的 `Vane-*-win-x64-*.zip`，产出同名 `.exe`（约 38MB）。运行后：

1. 解压到 `%LOCALAPPDATA%\Vane\app\<内容哈希>`（同一份包重复运行命中已有目录，不再解压）；
2. 启动该目录下的 `Vane.exe`。

外壳以静态 CRT 构建，除系统 DLL 外不依赖其他文件，因此只需分发这一个 exe。后续自更新会替换 `%LOCALAPPDATA%\Vane\app\*` 下的实例。

新版启动时会删除同级目录下的旧版本解压副本（仅当自身就在 `Vane\app\<哈希>\` 下运行时生效）。目录名不会因自更新改名，想回退时先删掉该目录再运行旧的单文件 exe。

## GitHub Actions 草稿发布

`.github/workflows/release-draft.yml` 只接受手动 `workflow_dispatch`，不会在普通 push 上运行，也不会自动公开发布。

在仓库 Actions 页选择 **Draft Release**，填入 `version`（如 `0.9.3`）和 `tag`（如 `v0.9.3`）后运行。工作流会先确认 `inputs.version` 与 `Cargo.toml`、`crates/app/tauri.conf.json`、`crates/app/ui/package.json` 完全一致，再在 `windows-latest` 上跑前端 / Rust / 静态门禁，随后执行 `scripts/fetch-kernels.ps1`（钉住随包 mihomo `v1.19.36`）、`scripts/package.ps1` 与 `scripts/make-sfx.ps1`，校验 ZIP 与 `.sha256` 匹配后，以 `--target` 指向当前构建提交创建 **Draft** Release（`prerelease: false`）并上传：

- `Vane-<版本>-win-x64-<时间戳>.zip`
- 同名 `.zip.sha256`
- 同名 `.exe`

产物未签名。确认无误后再在 GitHub 上将草稿改为正式 Release。本工作流不会改仓库里的版本号，也不会代替人工打 tag 之外的发布决策。

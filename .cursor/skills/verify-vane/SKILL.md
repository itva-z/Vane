---
name: verify-vane
description: Vane 项目级自验证。改完代码后按同一套本地/CI 命令收集实跑证据。
---

# 验证 Vane

功能地图与真机清单以 [docs/testing.md](../../../docs/testing.md) 为准。先看 Feature Map，再跑门禁。

## 环境隔离

- 正式工具链：`rust-toolchain.toml` 的 `1.99.1-x86_64-pc-windows-gnu`。Windows 上先 `. scripts/dev-env.sh`。
- Linux 只能跑部分 crate 与前端；`cargo clippy --workspace` 的 Windows-only `dead_code` 不能代替 Windows CI。
- 数据目录用 `VANE_DATA_DIR` 指到临时目录，禁止写进真实 `%APPDATA%\Vane`。
- SFX 实证把 `LOCALAPPDATA` 指到临时目录。
- 前端浏览器 E2E 不启动 Tauri 壳，用 `scripts/e2e/serve-preview.mjs` 注入 IPC mock。

## 本地命令

```bash
npm --prefix crates/app/ui ci
bash scripts/check.sh
```

`scripts/check.sh` 含：测试镜像、前端 typecheck/lint、错误码表、静态防回退（禁止绕过 `write_protected_config` 写 `*-current.json`，禁止未认证流无界 `read_line()`）、fmt、clippy、`cargo test --workspace`、app 库编译。

针对性：

```bash
cargo test -p vane-sfx
cargo test -p vane-core-manager file_acl
cargo test -p vane-core-manager restore_reapplies_config_acl
cargo test -p vane-app --test tun_host
```

Windows 实机 E2E（需已构建前端）：

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/e2e-windows.ps1
```

前端预览冒烟（任意 OS）：

```bash
npm --prefix crates/app/ui run build
npm --prefix scripts/e2e install
npx --prefix scripts/e2e playwright install chromium
node scripts/e2e/playwright-ui.mjs
```

Bombadil 仅 Linux/macOS 官方二进制。Linux 上对 preview 探索：

```bash
node scripts/e2e/serve-preview.mjs
bombadil browser test --headless --time-limit 20s --exit-on-violation http://127.0.0.1:4173/
```

跨平台 cfg 编译：

```bash
cargo check -p vane-core-manager -p vane-sfx
```

Linux 上需覆盖工具链：`RUSTUP_TOOLCHAIN=1.99.1`。

## CI

- `.github/workflows/ci.yml`：`windows-latest` 全部门禁；`ubuntu-latest` 上跑 app 单元测试镜像检查、静态防回退，以及 `cargo check -p vane-core-manager -p vane-sfx`。
- `.github/workflows/e2e-windows.yml`：Windows SFX/Playwright/ACL+TUN，并上传 Artifact；Ubuntu Bombadil 探索。

## 什么算实跑证据

必须同时具备：

1. 命令与退出码（本地终端或 CI 日志）。
2. 对应断言输出，例如 `test result: ok`、SFX 完成标记、Playwright 截图路径。
3. CI Artifact：`e2e-windows.log`、`summary.txt`、`screenshots/*.png`、`acl-tun-report.log`、Bombadil 日志。

只改测试、只看类型检查、或只复述代码路径，都不算通过。Windows 行为以 `windows-latest` 跑绿为准。

# vendored Tauri 补丁盘点

对照 crates.io 上游 `tauri-build 2.7.4` 与 `tauri-utils 2.10.2`。工作区通过根 `Cargo.toml` 的 `[patch.crates-io]` 指向 `patch/tauri-build` 与 `patch/tauri-utils`。

这些差异仍被当前构建与 CI 使用，**不能**安全改回上游 crates，也不应为此升级或替换 Tauri。本阶段只盘点，不改 `patch/` 内 vendored 源码。

机器核对清单见 [tauri-patch-manifest.json](tauri-patch-manifest.json)。`scripts/check-tauri-patch.sh` 在清单与实际 `patch/` 目录不一致时失败。

差异文件（相对 `patch/`）：

- `tauri-build/src/acl.rs`
- `tauri-build/src/codegen/context.rs`
- `tauri-build/src/lib.rs`
- `tauri-utils/src/acl/schema.rs`
- `tauri-utils/src/lib.rs`

## 仍需保留的差异

| crate | 文件 | 相对上游改了什么 | 为什么还需要 |
| --- | --- | --- | --- |
| tauri-build | `src/acl.rs` | `save_capabilities` / `save_acl_manifests` 在设置 `VANE_GEN_DIR` 时把 schema 写到该目录，否则仍写 `./gen/schemas` | CI 与打包把生成文件重定向到 `target/gen-schemas`，避免污染 `crates/app/gen` |
| tauri-build | `src/codegen/context.rs` | 递归 `rerun-if-changed` 前端产物目录；生成文件改为唯一临时文件 + 改名 | 前端目录变化要触发重建；Windows 并发编译时直接 `File::create` 会 `os error 5` |
| tauri-build | `src/lib.rs` | 非 dev 构建执行 `beforeBuildCommand`，并可用 `VANE_SKIP_UI_BUILD` 跳过；监听 `frontendDist` 目录 | CI 先独立构建前端，再让 cargo 复用已有 `ui/dist` |
| tauri-utils | `src/acl/schema.rs` | `generate_capability_schema` 同样尊重 `VANE_GEN_DIR` | 与 tauri-build 的 schema 输出目录保持一致 |
| tauri-utils | `src/lib.rs` | `write_if_changed` 改为唯一临时文件 + 改名，失败再回退直接写 | lib 与 lib-test 并发写同一生成文件时避免 Windows 拒绝访问 |

## 盘点时看到、但本阶段不动的内容

- `patch/tauri-build/src/acl.rs` 留有 `PROBE:` 调试输出。它不改变 ACL 语义，清理它属于改 vendored 源码，超出本阶段默认范围。
- `patch/tauri-build/src/lib.rs` 有两处无关紧要的缩进变化。
- 两个 crate 都省略了 crates.io 包里的 `Cargo.toml.orig`；`patch/tauri-utils/.cargo-ok` 是解包标记。
- 上游包版本、依赖声明与许可证文件与 crates.io 一致。

## 不能改回上游的原因

1. 去掉 `VANE_GEN_DIR` 后，构建脚本会重新写工作区 `gen/schemas`。
2. 去掉 `VANE_SKIP_UI_BUILD` 后，CI 的 cargo 阶段会再跑一遍前端构建。
3. 去掉临时文件 + 改名后，Windows 并行 `clippy` / `test` 可能回到文件占用失败。

因此继续锁定 `tauri-build 2.7.4` 与 `tauri-utils 2.10.2` 的 vendored 副本。

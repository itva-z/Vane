#!/usr/bin/env bash
# 统一门禁：本地提交前跑这一条即可，等价于 CI 的测试阶段。
#
#   bash scripts/check.sh
#
# 与裸 `cargo test --workspace` 的区别：
# crates/app/Cargo.toml 里 `[lib] test = false`（Windows 上该测试二进制加载 WebView2
# 依赖会 STATUS_ENTRYPOINT_NOT_FOUND），所以 app 的单元测试默认不参与 `cargo test`。
# 纯逻辑模块通过 tests/*.rs 的 `#[path]` 镜像参与运行，其余至少做一次编译检查，
# 避免再次出现「测试代码悄悄腐烂、连编译都过不了还没人发现」。
# 镜像检查覆盖 crates/app/src/ 及其子目录；确实无法镜像的文件列入白名单并注明原因。
# 另含静态防回退：crates/core-manager/src 生产代码禁止绕过受保护写入的写盘
# （manager.rs 仅 write_protected_config；file_acl.rs 仅 write_owner_only /
# create_empty_exclusive；updater.rs / app_update.rs 按函数收窄白名单），
# 禁止生产代码绕过受保护写入写 *-current.json，
# 禁止未认证网络流使用无界 read_line()。
# 静态门禁自测会注入违规样本；Tauri 补丁清单必须与 patch/ 目录一致。
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

# shellcheck source=dev-env.sh
. scripts/dev-env.sh

echo "==> 校验 app 单元测试镜像"
missing=0
# 无法用 #[path] 镜像、且测试本身依赖 Tauri 运行时 / 完整 AppState 的文件。
# 当前没有此类文件：子目录里原先漏跑的纯逻辑测试已抽到可镜像模块。
# 若以后必须豁免，按「路径  # 原因」追加，避免再次静默漏跑。
mirror_whitelist=()
is_whitelisted() {
    local src=$1
    local item
    [ "${#mirror_whitelist[@]}" -eq 0 ] && return 1
    for item in "${mirror_whitelist[@]}"; do
        [ "$item" = "$src" ] && return 0
    done
    return 1
}
while IFS= read -r src; do
    grep -q "mod tests" "$src" || continue
    if is_whitelisted "$src"; then
        echo "  白名单跳过: $src"
        continue
    fi
    rel=${src#crates/app/}
    if ! grep -rq "$rel" crates/app/tests/; then
        echo "  缺少测试镜像: $src（tests 中应引用 #[path = \"../$rel\"]）" >&2
        missing=1
    fi
done < <(find crates/app/src -name '*.rs' | sort)
if [ "$missing" -ne 0 ]; then
    echo "存在未镜像的单元测试模块：这些用例不会被执行。" >&2
    exit 1
fi
echo "  全部已镜像"

echo "==> 前端门禁：typecheck + lint"
if [ ! -d crates/app/ui/node_modules ]; then
    echo "错误：缺少前端依赖 crates/app/ui/node_modules，无法执行 typecheck/lint。" >&2
    echo "      请先运行: npm --prefix crates/app/ui ci" >&2
    exit 1
fi
( cd crates/app/ui && npm run --silent typecheck )
( cd crates/app/ui && npm run --silent lint )

bash scripts/check-static.sh
bash scripts/check-static.sh --self-test
bash scripts/check-tauri-patch.sh

echo "==> 错误码一致性（用到的 code 必须在 error.rs 的 CODE_TABLE 里登记）"
python3 - <<'PYCODE'
import pathlib, re, sys

root = pathlib.Path("crates/app/src")
used = set()
for path in root.rglob("*.rs"):
    text = path.read_text(encoding="utf-8", errors="replace")
    used |= set(re.findall(r'CommandError::new\(\s*"([A-Z][A-Z_]+)"', text))
    used |= set(re.findall(r'from_anyhow\(\s*"([A-Z][A-Z_]+)"', text))
    used |= set(re.findall(r'code:\s*"([A-Z][A-Z_]+)"', text))

table_src = (root / "error.rs").read_text(encoding="utf-8")
table = set(re.findall(r'CodeSpec\s*\{\s*code:\s*"([A-Z][A-Z_]+)"', table_src))

missing = sorted(used - table)
if missing:
    print("  用到了未登记的错误码（会退化成无建议、无重试语义）：", ", ".join(missing), file=sys.stderr)
    sys.exit(1)
print(f"  {len(table)} 个错误码全部已登记")
PYCODE

echo "==> cargo fmt --all -- --check"
cargo fmt --all -- --check

echo "==> cargo clippy --workspace --all-targets -- -D warnings"
if cargo clippy --version >/dev/null 2>&1; then
    # -j 1：tauri-codegen 把同一份压缩资产写到同一个 OUT_DIR，`--all-targets` 下
    # lib 与 lib-test 两个 rustc 并发写会偶发 "os error 5（拒绝访问）"。
    # 串行编译虽然慢几秒，但门禁必须稳定，否则每次失败都要人工判断是不是假警报。
    cargo clippy --workspace --all-targets -j 1 -- -D warnings
else
    echo "  ! 未安装 clippy，跳过 lint（rustup component add clippy）" >&2
fi

echo "==> cargo test --workspace"
cargo test --workspace -j 1

echo "==> cargo test -p vane-app --lib --no-run（编译门禁）"
cargo test -p vane-app --lib --no-run

echo "==> 门禁通过"

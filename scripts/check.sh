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
# 另含静态防回退：禁止生产代码绕过 write_protected_config 写 *-current.json，
# 禁止未认证网络流使用无界 read_line()。
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

# shellcheck source=dev-env.sh
. scripts/dev-env.sh

echo "==> 校验 app 单元测试镜像"
missing=0
for src in crates/app/src/*.rs; do
    mod=$(basename "$src" .rs)
    grep -q "mod tests" "$src" || continue
    if ! grep -rq "src/$mod.rs" crates/app/tests/; then
        echo "  缺少测试镜像: crates/app/tests/$mod.rs（#[path = \"../src/$mod.rs\"]）" >&2
        missing=1
    fi
done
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

echo "==> 静态防回退：禁止绕过 write_protected_config 写 *-current.json；禁止未认证流无界 read_line()"
python3 - <<'PYCODE'
import pathlib, re, sys

ROOT = pathlib.Path(".")
WRITE_RE = re.compile(
    r"(?:std::fs::write|tokio::fs::write|fs::write|File::create)\s*\("
)
READ_LINE_RE = re.compile(r"\.read_line\s*\(")
TAKE_RE = re.compile(r"\.take\s*\(")

def strip_cfg_test(text: str) -> str:
    out = []
    i = 0
    lines = text.splitlines(keepends=True)
    while i < len(lines):
        if lines[i].lstrip().startswith("#[cfg(test)]"):
            # 跳过随后的 mod tests { ... } 或单个测试函数块。
            i += 1
            while i < len(lines) and (lines[i].strip() == "" or lines[i].lstrip().startswith("#[")):
                i += 1
            if i >= len(lines):
                break
            if "{" not in lines[i]:
                i += 1
                continue
            depth = 0
            started = False
            while i < len(lines):
                depth += lines[i].count("{") - lines[i].count("}")
                started = True
                i += 1
                if started and depth <= 0:
                    break
            continue
        out.append(lines[i])
        i += 1
    return "".join(out)

violations = []
for path in sorted(ROOT.glob("crates/**/*.rs")):
    rel = path.as_posix()
    if "/tests/" in rel or rel.endswith("/tests.rs"):
        continue
    raw = path.read_text(encoding="utf-8", errors="replace")
    prod = strip_cfg_test(raw)
    prod_lines = prod.splitlines()

    if "current.json" in prod:
        for idx, line in enumerate(prod_lines, 1):
            if "current.json" not in line:
                continue
            window = "\n".join(prod_lines[max(0, idx - 4) : idx + 3])
            if WRITE_RE.search(window) and "write_protected_config" not in window and "write_owner_only" not in window:
                violations.append(f"{rel}:{idx}: 生产代码直接写 *-current.json，必须走 write_protected_config/write_owner_only")

    for idx, line in enumerate(prod_lines, 1):
        stripped = line.split("//", 1)[0]
        if not READ_LINE_RE.search(stripped):
            continue
        window = "\n".join(prod_lines[max(0, idx - 6) : idx])
        if not TAKE_RE.search(window) and not TAKE_RE.search(stripped):
            violations.append(f"{rel}:{idx}: 未认证/网络读取使用无界 read_line()，必须先 take(上限)")

if violations:
    print("  静态防回退失败：", file=sys.stderr)
    for item in violations:
        print(f"    {item}", file=sys.stderr)
    sys.exit(1)
print("  未发现绕过受保护写入或无界 read_line()")
PYCODE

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

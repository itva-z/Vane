#!/usr/bin/env bash
# 校验 crates/app 单元测试都有 tests/ 下的 #[path] 镜像。
# 可独立运行，也被 scripts/check.sh 与 CI 调用。
#
#   bash scripts/check-app-test-mirrors.sh
#
# crates/app/Cargo.toml 里 `[lib] test = false`（Windows 上该测试二进制加载
# WebView2 会 STATUS_ENTRYPOINT_NOT_FOUND），所以 app 的单元测试默认不参与
# `cargo test`。纯逻辑模块通过 tests/*.rs 的 `#[path]` 镜像参与运行。
#
# 判定「含单元测试」不只看 `mod tests`：同时覆盖 `#[test]` / `#[tokio::test]`，
# 避免 `#[cfg(test)] mod unit_tests` 这类改名绕过。扫描 crates/app/src/ 及其子目录。
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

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
has_unit_tests() {
    grep -Eq 'mod tests|#\[test\]|#\[tokio::test\]' "$1"
}
while IFS= read -r src; do
    has_unit_tests "$src" || continue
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

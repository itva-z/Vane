#!/usr/bin/env bash
# 静态防回退门禁：可独立运行，也被 scripts/check.sh 与 CI 调用。
#
#   bash scripts/check-static.sh
#   bash scripts/check-static.sh --self-test
#
# - crates/core-manager/src/manager.rs 生产代码禁止 fs::write / File::create /
#   File::options / OpenOptions / 别名 write / 带空白的 :: 写盘（仅唯一的
#   write_protected_config 白名单），间接路径变量也无法绕过。
# - 其他生产代码不得绕过 write_protected_config / write_owner_only 直接写 *-current.json。
# - 未认证网络流不得使用无界 read_line()。
# - --self-test 注入违规样本，断言退出码非 0，干净树退出码 0。
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

if [ "${1:-}" = "--self-test" ]; then
    python3 scripts/check_static.py --self-test --root .
    exit $?
fi

python3 scripts/check_static.py --root .

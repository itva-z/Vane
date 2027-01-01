#!/usr/bin/env bash
# 静态防回退门禁：可独立运行，也被 scripts/check.sh 与 CI 调用。
#
#   bash scripts/check-static.sh
#   bash scripts/check-static.sh --self-test
#
# - crates/core-manager/src 生产代码禁止绕过受保护写入的写盘：字面
#   fs::write / File::create / File::create_new / File::options / OpenOptions /
#   fs::copy / fs::rename，以及 write/File/OpenOptions 别名、这些 API 的函数指针
#   绑定、带空白的 ::，还有 include!("...") 拉入的同规则代码。
#   manager.rs 仅唯一的 write_protected_config 可写运行期配置；
#   file_acl.rs 仅 write_owner_only / create_empty_exclusive；
#   updater.rs / app_update.rs 仅内核与更新包落盘函数；
#   sync_geo_assets 复制 geo 数据仍放行。
# - 其他生产代码不得用上述写盘形式直接写 *-current.json。
# - 本门禁按源码文本匹配，不展开宏，也不跟踪跨函数传递的路径变量。
# - 未认证网络流不得使用无界 read_line()。
# - --self-test 注入违规样本，断言退出码非 0，干净树退出码 0。
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

if [ "${1:-}" = "--self-test" ]; then
    python3 scripts/check_static.py --self-test --root .
    exit $?
fi

python3 scripts/check_static.py --root .

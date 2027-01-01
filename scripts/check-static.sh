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
#   白名单按函数实际原语收窄，且每个白名单函数必须唯一定义：
#   manager.rs 仅 write_protected_config；
#   file_acl.rs 仅 write_owner_only / create_empty_exclusive（后者仅 OpenOptions）；
#   updater.rs 的 install_verified_archive 仅 rename，
#   download_with_resume 仅 File::create / OpenOptions，
#   extract_kernel_exe 仅 File::create；
#   app_update.rs 的 extract_package 仅 File::create，
#   download_package_round 仅 File::create / OpenOptions / rename。
#   非受保护写盘白名单函数体内禁止出现 current.json / runtime-config.yaml。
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

#!/usr/bin/env bash
# 从 Git Bash source 本文件后即可使用 Windows GNU 工具链：
#
#   . scripts/dev-env.sh
#
# 这里做三件事，缺一件都会让构建在别的机器上以奇怪的方式失败：
#   1. 找到 MinGW 的 gcc/ar（ring、libsqlite3-sys 等 C 依赖要用）；
#   2. 把 TMP/TEMP/TMPDIR 指到工作区内（受限账户下 %TEMP% 不可写时，
#      gcc 会以 “Cannot create temporary file” 失败，表现为 ring 构建卡住）；
#   3. 让打过补丁的 tauri-build 把生成的 schema 写到 target/ 而不是源码树。

VANE_REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

export PATH="$(cygpath -u "$USERPROFILE")/.cargo/bin:$PATH"

# MinGW 来源不固定（WinGet / MSYS2 / 手工解压都可能），按顺序探测而不是写死一条路径。
# 实施方案 P2：写死 WinGet 包名会在换机、升级包版本后静默失效。
vane_find_mingw() {
    local candidates=(
        "$(cygpath -u "${LOCALAPPDATA:-}")/Microsoft/WinGet/Packages/BrechtSanders.WinLibs.POSIX.UCRT_Microsoft.Winget.Source_8wekyb3d8bbwe/mingw64/bin"
        "/c/msys64/ucrt64/bin"
        "/c/msys64/mingw64/bin"
        "/c/mingw64/bin"
        "/c/tools/mingw64/bin"
    )
    local dir
    for dir in "${candidates[@]}"; do
        if [ -x "$dir/gcc.exe" ] || [ -x "$dir/gcc" ]; then
            printf '%s\n' "$dir"
            return 0
        fi
    done
    # 最后看 PATH 里是否已经有可用的 gcc（例如用户自己配置过）。
    if command -v gcc >/dev/null 2>&1; then
        dirname "$(command -v gcc)"
        return 0
    fi
    return 1
}

if VANE_MINGW_BIN="$(vane_find_mingw)"; then
    export PATH="$VANE_MINGW_BIN:$PATH"
    export VANE_MINGW_BIN
else
    echo "错误：未找到 MinGW 的 gcc/ar，无法构建 C 依赖（ring、libsqlite3-sys）。" >&2
    echo "      安装方式（任选其一）：" >&2
    echo "        winget install BrechtSanders.WinLibs.POSIX.UCRT" >&2
    echo "        或安装 MSYS2 后执行 pacman -S mingw-w64-ucrt-x86_64-gcc" >&2
    echo "      装好后重开终端，或把 mingw64/bin 加进 PATH 再重试。" >&2
    return 1 2>/dev/null || exit 1
fi
# 显式指定给 cc-rs：不依赖 PATH 解析结果，换 shell 也不会漂。
export CC_x86_64_pc_windows_gnu=gcc
export AR_x86_64_pc_windows_gnu=ar

VANE_BUILD_TEMP="$VANE_REPO_ROOT/target/tmp"
mkdir -p "$VANE_BUILD_TEMP"
export TMPDIR="$(cygpath -m "$VANE_BUILD_TEMP")"
export TMP="$TMPDIR"
export TEMP="$TMPDIR"
# 打过补丁的 tauri-build 把 schema 写到 target 下，不污染工作区。
export VANE_GEN_DIR="$(cygpath -m "$VANE_REPO_ROOT/target/gen-schemas")"
mkdir -p "$VANE_GEN_DIR"
# 前端由独立步骤构建（npm run build），cargo 阶段不再重复跑 npm。
export VANE_SKIP_UI_BUILD="${VANE_SKIP_UI_BUILD:-1}"

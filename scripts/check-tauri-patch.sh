#!/usr/bin/env bash
# 核对 docs/tauri-patch 清单与 patch/ 目录是否一致。
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
python3 scripts/check_tauri_patch.py

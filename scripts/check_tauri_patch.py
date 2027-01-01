#!/usr/bin/env python3
"""Fail when docs/tauri-patch inventory does not match patch/."""

from __future__ import annotations

import hashlib
import json
import pathlib
import sys


def configure_stdio() -> None:
    """Force UTF-8 so Windows cp1252 consoles can print this gate's Chinese messages."""
    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if callable(reconfigure):
            reconfigure(encoding="utf-8")


ROOT = pathlib.Path(__file__).resolve().parent.parent
MANIFEST = ROOT / "docs" / "tauri-patch-manifest.json"
DOC = ROOT / "docs" / "tauri-patch.md"
PATCH = ROOT / "patch"


def sha256(path: pathlib.Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def actual_files() -> dict[str, str]:
    files = {}
    for path in sorted(PATCH.rglob("*")):
        if path.is_file():
            files[path.relative_to(PATCH).as_posix()] = sha256(path)
    return files


def main() -> int:
    configure_stdio()
    print("==> 核对 vendored Tauri 补丁清单与 patch/ 目录")
    if not MANIFEST.is_file() or not DOC.is_file():
        print("  缺少 docs/tauri-patch.md 或 docs/tauri-patch-manifest.json", file=sys.stderr)
        return 1
    manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
    expected = manifest.get("files")
    if not isinstance(expected, dict) or not expected:
        print("  清单缺少 files 映射", file=sys.stderr)
        return 1

    actual = actual_files()
    missing = sorted(set(expected) - set(actual))
    extra = sorted(set(actual) - set(expected))
    changed = sorted(
        path for path in set(expected) & set(actual) if expected[path] != actual[path]
    )
    errors = []
    if missing:
        errors.append("清单有、目录无: " + ", ".join(missing))
    if extra:
        errors.append("目录有、清单无: " + ", ".join(extra))
    if changed:
        errors.append("内容与清单哈希不一致: " + ", ".join(changed))

    doc = DOC.read_text(encoding="utf-8")
    for crate, version in manifest.get("upstreams", {}).items():
        needle = f"{crate} {version}"
        if needle not in doc and f"`{crate} {version}`" not in doc:
            errors.append(f"文档未记录上游版本 {needle}")
        cargo = PATCH / crate / "Cargo.toml"
        if not cargo.is_file():
            errors.append(f"缺少 {cargo.relative_to(ROOT)}")
            continue
        text = cargo.read_text(encoding="utf-8")
        if f'version = "{version}"' not in text:
            errors.append(f"{crate} 的 vendored 版本不是 {version}")

    for rel in manifest.get("changed_files", []):
        if rel not in actual:
            errors.append(f"文档记录的差异文件不存在: {rel}")
        if rel not in doc:
            errors.append(f"docs/tauri-patch.md 未列出差异文件 {rel}")

    cargo_toml = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    if 'tauri-build = { path = "patch/tauri-build" }' not in cargo_toml:
        errors.append("根 Cargo.toml 未再 patch tauri-build")
    if 'tauri-utils = { path = "patch/tauri-utils" }' not in cargo_toml:
        errors.append("根 Cargo.toml 未再 patch tauri-utils")

    if errors:
        print("  Tauri 补丁清单核对失败：", file=sys.stderr)
        for item in errors:
            print(f"    {item}", file=sys.stderr)
        return 1
    print(f"  {len(actual)} 个 patch 文件与清单一致")
    return 0


if __name__ == "__main__":
    sys.exit(main())

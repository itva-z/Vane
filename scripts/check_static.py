#!/usr/bin/env python3
"""Static regression gate used by scripts/check-static.sh."""

from __future__ import annotations

import argparse
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile

MANAGER_REL = "crates/core-manager/src/manager.rs"
WRITE_RE = re.compile(
    r"(?:std::fs::write|tokio::fs::write|fs::write|File::create|fs::copy)\s*\("
)
MANAGER_WRITE_RE = re.compile(
    r"(?:(?:std|tokio)::)?fs::write\s*\(|File::create\s*\(|File::options\s*\(|OpenOptions"
)
COPY_RE = re.compile(r"(?:(?:std|tokio)::)?fs::copy\s*\(")
READ_LINE_RE = re.compile(r"\.read_line\s*\(")
TAKE_RE = re.compile(r"\.take\s*\(")
FN_WRITE_PROTECTED_RE = re.compile(
    r"(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+write_protected_config\s*\("
)
FN_SYNC_GEO_RE = re.compile(r"(?:pub(?:\([^)]*\))?\s+)?fn\s+sync_geo_assets\s*\(")
USE_WRITE_ALIAS_RE = re.compile(
    r"use\s+(?:std|tokio)::fs::(?:write\s+as\s+([A-Za-z_][A-Za-z0-9_]*)|\{([^}]*)\})"
)
GROUP_WRITE_ALIAS_RE = re.compile(r"\bwrite\s+as\s+([A-Za-z_][A-Za-z0-9_]*)")
RUNTIME_CONFIG_RE = re.compile(r"current\.json|runtime-config\.ya?ml")


def strip_cfg_test(text: str) -> str:
    out = []
    i = 0
    lines = text.splitlines(keepends=True)
    while i < len(lines):
        if lines[i].lstrip().startswith("#[cfg(test)]"):
            i += 1
            while i < len(lines) and (
                lines[i].strip() == "" or lines[i].lstrip().startswith("#[")
            ):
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


def _skip_raw_string(text: str, i: int) -> int | None:
    n = len(text)
    if i >= n or text[i] != "r":
        return None
    j = i + 1
    hashes = 0
    while j < n and text[j] == "#":
        hashes += 1
        j += 1
    if j >= n or text[j] != '"':
        return None
    j += 1
    closer = '"' + ("#" * hashes)
    end = text.find(closer, j)
    if end < 0:
        return n
    return end + len(closer)


def strip_comments_keep_strings(text: str) -> str:
    out: list[str] = []
    i = 0
    n = len(text)
    while i < n:
        c = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        if c == "/" and nxt == "/":
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
            continue
        if c == "/" and nxt == "*":
            out.append(" ")
            out.append(" ")
            i += 2
            while i < n:
                if text[i] == "*" and i + 1 < n and text[i + 1] == "/":
                    out.append(" ")
                    out.append(" ")
                    i += 2
                    break
                out.append("\n" if text[i] == "\n" else " ")
                i += 1
            continue
        if c in ('"', "'"):
            quote = c
            out.append(c)
            i += 1
            while i < n:
                out.append(text[i])
                if text[i] == "\\" and i + 1 < n:
                    out.append(text[i + 1])
                    i += 2
                    continue
                if text[i] == quote:
                    i += 1
                    break
                i += 1
            continue
        out.append(c)
        i += 1
    return "".join(out)


def strip_comments_and_strings(text: str) -> str:
    out: list[str] = []
    i = 0
    n = len(text)
    while i < n:
        c = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        if c == "/" and nxt == "/":
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
            continue
        if c == "/" and nxt == "*":
            out.append(" ")
            out.append(" ")
            i += 2
            while i < n:
                if text[i] == "*" and i + 1 < n and text[i + 1] == "/":
                    out.append(" ")
                    out.append(" ")
                    i += 2
                    break
                out.append("\n" if text[i] == "\n" else " ")
                i += 1
            continue
        raw_start = i
        if c == "b" and nxt == "r":
            raw_start = i + 1
        if text[raw_start] == "r":
            end = _skip_raw_string(text, raw_start)
            if end is not None:
                chunk = text[i:end]
                out.append("".join("\n" if ch == "\n" else " " for ch in chunk))
                i = end
                continue
        if c in ('"', "'") or (c == "b" and nxt in ('"', "'")):
            quote = nxt if c == "b" else c
            start = i
            i += 2 if c == "b" else 1
            if quote == "'" and c != "b":
                # Distinguish lifetimes (`'a`) from character literals (`'a'`).
                if i < n and text[i] != "\\" and not (
                    i + 1 < n and text[i + 1] == "'"
                ):
                    out.append(c)
                    continue
            while i < n:
                if text[i] == "\\" and i + 1 < n:
                    i += 2
                    continue
                if text[i] == quote:
                    i += 1
                    break
                i += 1
            chunk = text[start:i]
            out.append("".join("\n" if ch == "\n" else " " for ch in chunk))
            continue
        out.append(c)
        i += 1
    return "".join(out)


def normalize_colons(text: str) -> str:
    return re.sub(r"\s*::\s*", "::", text)


def function_spans(code: str, pattern: re.Pattern[str]) -> list[tuple[int, int]]:
    spans = []
    for match in pattern.finditer(code):
        brace = code.find("{", match.end())
        if brace < 0:
            continue
        depth = 0
        i = brace
        n = len(code)
        while i < n:
            c = code[i]
            if c == "{":
                depth += 1
            elif c == "}":
                depth -= 1
                if depth == 0:
                    spans.append((match.start(), i + 1))
                    break
            i += 1
    return spans


def in_spans(index: int, spans: list[tuple[int, int]]) -> bool:
    return any(start <= index < end for start, end in spans)


def write_aliases(code: str) -> set[str]:
    aliases: set[str] = set()
    for match in USE_WRITE_ALIAS_RE.finditer(code):
        if match.group(1):
            aliases.add(match.group(1))
        grouped = match.group(2) or ""
        aliases.update(GROUP_WRITE_ALIAS_RE.findall(grouped))
    return aliases


def scan(root: pathlib.Path) -> list[str]:
    violations: list[str] = []
    crates = root / "crates"
    if not crates.is_dir():
        return [f"{root}: 缺少 crates/ 目录，无法执行静态门禁"]

    for path in sorted(crates.rglob("*.rs")):
        rel = path.relative_to(root).as_posix()
        if "/tests/" in rel or rel.endswith("/tests.rs"):
            continue
        raw = path.read_text(encoding="utf-8", errors="replace")
        prod = strip_cfg_test(raw)
        prod_lines = prod.splitlines()
        commentless = normalize_colons(strip_comments_keep_strings(prod))
        stripped = normalize_colons(strip_comments_and_strings(prod))
        stripped_lines = stripped.splitlines()
        commentless_lines = commentless.splitlines()

        if rel == MANAGER_REL:
            defs = list(FN_WRITE_PROTECTED_RE.finditer(stripped))
            spans = function_spans(stripped, FN_WRITE_PROTECTED_RE)
            geo_spans = function_spans(stripped, FN_SYNC_GEO_RE)
            if len(defs) != 1 or len(spans) != 1:
                violations.append(
                    f"{rel}: 生产代码必须恰好有一个 write_protected_config 定义，实际 {len(defs)} 个"
                )
            for match in MANAGER_WRITE_RE.finditer(stripped):
                if in_spans(match.start(), spans):
                    continue
                line_no = stripped.count("\n", 0, match.start()) + 1
                snippet = match.group(0)
                violations.append(
                    f"{rel}:{line_no}: 生产代码禁止 {snippet} 写盘，必须走 write_protected_config"
                )
            for alias in sorted(write_aliases(stripped)):
                alias_re = re.compile(rf"\b{re.escape(alias)}\s*\(")
                for match in alias_re.finditer(stripped):
                    if in_spans(match.start(), spans):
                        continue
                    line_no = stripped.count("\n", 0, match.start()) + 1
                    violations.append(
                        f"{rel}:{line_no}: 生产代码禁止通过别名 {alias}() 写盘，必须走 write_protected_config"
                    )
            for match in COPY_RE.finditer(stripped):
                line_no = stripped.count("\n", 0, match.start()) + 1
                window = "\n".join(
                    commentless_lines[max(0, line_no - 4) : line_no + 3]
                )
                writes_runtime_config = bool(RUNTIME_CONFIG_RE.search(window))
                if in_spans(match.start(), spans):
                    continue
                if in_spans(match.start(), geo_spans) and not writes_runtime_config:
                    continue
                violations.append(
                    f"{rel}:{line_no}: 生产代码禁止 {match.group(0)} 复制到运行期配置，必须走 write_protected_config"
                )

        if "current.json" in commentless:
            for idx, line in enumerate(commentless_lines, 1):
                if "current.json" not in line:
                    continue
                window = "\n".join(commentless_lines[max(0, idx - 4) : idx + 3])
                write_window = "\n".join(stripped_lines[max(0, idx - 4) : idx + 3])
                if (
                    WRITE_RE.search(write_window)
                    and "write_protected_config" not in window
                    and "write_owner_only" not in window
                ):
                    violations.append(
                        f"{rel}:{idx}: 生产代码直接写 *-current.json，必须走 write_protected_config/write_owner_only"
                    )

        for idx, line in enumerate(prod_lines, 1):
            commentless = line.split("//", 1)[0]
            if not READ_LINE_RE.search(commentless):
                continue
            window = "\n".join(prod_lines[max(0, idx - 6) : idx])
            if not TAKE_RE.search(window) and not TAKE_RE.search(commentless):
                violations.append(
                    f"{rel}:{idx}: 未认证/网络读取使用无界 read_line()，必须先 take(上限)"
                )

    return violations


def run_gate(root: pathlib.Path) -> int:
    print(
        "==> 静态防回退：manager.rs 生产代码禁止绕过 write_protected_config 的写盘调用；禁止绕过受保护写入写 *-current.json；禁止未认证流无界 read_line()"
    )
    violations = scan(root)
    if violations:
        print("  静态防回退失败：", file=sys.stderr)
        for item in violations:
            print(f"    {item}", file=sys.stderr)
        return 1
    print("  未发现绕过受保护写入或无界 read_line()")
    return 0


CLEAN_MANAGER = """\
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

fn sync_geo_assets(src: &Path, dst: &Path) {
    let _ = std::fs::copy(src, dst);
}

fn note() {
    let _hint = "tokio::fs::write(path); std::fs::File::options(); OpenOptions; fs::copy(a, current.json)";
    let _raw = r#"std::fs::write("x", b"y")"#;
}
"""

VIOLATION_SAMPLES = {
    "alias-tokio-write": """\
use tokio::fs::write as dump_config;
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

async fn leak(path: &Path) {
    let _ = dump_config(path, b"secret").await;
}
""",
    "alias-std-write": """\
use std::fs::write as dump_config;
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

fn leak(path: &Path) {
    let _ = dump_config(path, b"secret");
}
""",
    "alias-grouped-write": """\
use std::fs::{read, write as dump_config};
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

fn leak(path: &Path) {
    let _ = dump_config(path, b"secret");
}
""",
    "file-options": """\
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

fn leak(path: &Path) {
    let _ = std::fs::File::options().write(true).open(path);
}
""",
    "open-options": """\
use std::fs::OpenOptions;
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

fn leak(path: &Path) {
    let _ = OpenOptions::new().write(true).open(path);
}
""",
    "spaced-colons": """\
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

async fn leak(path: &Path) {
    let _ = tokio::fs :: write(path, b"secret").await;
}
""",
    "fs-copy-runtime-config": """\
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

fn leak(src: &Path, dst: &Path) {
    let _ = dst.join("mihomo-current.json");
    let _ = std::fs::copy(src, dst);
}
""",
    "duplicate-whitelist": """\
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = std::fs::write(path, bytes);
    Ok(())
}
""",
}


def _write_sample_tree(root: pathlib.Path, manager_src: str) -> None:
    manager = root / MANAGER_REL
    manager.parent.mkdir(parents=True, exist_ok=True)
    manager.write_text(manager_src, encoding="utf-8")


def run_self_test(repo_root: pathlib.Path) -> int:
    print("==> 静态门禁自测：干净树退出码 0，注入违规样本退出码非 0")
    clean = subprocess.run(
        [sys.executable, str(pathlib.Path(__file__).resolve()), "--root", str(repo_root)],
        check=False,
        capture_output=True,
        text=True,
    )
    if clean.returncode != 0:
        print("  干净树静态门禁失败，自测中止", file=sys.stderr)
        sys.stderr.write(clean.stdout)
        sys.stderr.write(clean.stderr)
        return 1
    print("  干净树退出码 0")

    failures = 0
    with tempfile.TemporaryDirectory(prefix="vane-static-selftest-") as tmp:
        tmp_root = pathlib.Path(tmp)
        _write_sample_tree(tmp_root, CLEAN_MANAGER)
        clean_sample = scan(tmp_root)
        if clean_sample:
            print("  字符串字面量样本被误报：", file=sys.stderr)
            for item in clean_sample:
                print(f"    {item}", file=sys.stderr)
            failures += 1
        else:
            print("  字符串字面量中的写盘字样未误报")

        for name, source in VIOLATION_SAMPLES.items():
            sample_root = tmp_root / name
            if sample_root.exists():
                shutil.rmtree(sample_root)
            _write_sample_tree(sample_root, source)
            result = subprocess.run(
                [
                    sys.executable,
                    str(pathlib.Path(__file__).resolve()),
                    "--root",
                    str(sample_root),
                ],
                check=False,
                capture_output=True,
                text=True,
            )
            if result.returncode == 0:
                print(f"  违规样本 {name} 未被拦截", file=sys.stderr)
                failures += 1
            else:
                print(f"  违规样本 {name} 退出码 {result.returncode}")

    if failures:
        print(f"  静态门禁自测失败：{failures} 项", file=sys.stderr)
        return 1
    print("  静态门禁自测通过")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", default=os.environ.get("CHECK_STATIC_ROOT", "."))
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    root = pathlib.Path(args.root).resolve()
    if args.self_test:
        return run_self_test(root)
    return run_gate(root)


if __name__ == "__main__":
    sys.exit(main())

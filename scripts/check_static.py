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


def configure_stdio() -> None:
    """Force UTF-8 so Windows cp1252 consoles can print the gate's Chinese messages."""
    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if callable(reconfigure):
            reconfigure(encoding="utf-8")


MANAGER_REL = "crates/core-manager/src/manager.rs"
CORE_MANAGER_SRC_PREFIX = "crates/core-manager/src/"
FILE_ACL_REL = "crates/core-manager/src/file_acl.rs"
UPDATER_REL = "crates/core-manager/src/updater.rs"
APP_UPDATE_REL = "crates/core-manager/src/app_update.rs"

WRITE_RE = re.compile(
    r"(?:(?:std|tokio)::)?fs::(?:write|copy|rename)\s*\("
    r"|File::(?:create|create_new|options)\s*\("
    r"|\bOpenOptions\b"
)
COPY_RE = re.compile(r"(?:(?:std|tokio)::)?fs::copy\s*\(")
READ_LINE_RE = re.compile(r"\.read_line\s*\(")
TAKE_RE = re.compile(r"\.take\s*\(")
FN_WRITE_PROTECTED_RE = re.compile(
    r"(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+write_protected_config\s*\("
)
FN_SYNC_GEO_RE = re.compile(r"(?:pub(?:\([^)]*\))?\s+)?fn\s+sync_geo_assets\s*\(")
FN_WRITE_OWNER_ONLY_RE = re.compile(
    r"(?:pub(?:\([^)]*\))?\s+)?fn\s+write_owner_only\s*\("
)
FN_CREATE_EMPTY_RE = re.compile(r"fn\s+create_empty_exclusive\s*\(")
FN_INSTALL_VERIFIED_RE = re.compile(r"fn\s+install_verified_archive\s*\(")
FN_DOWNLOAD_RESUME_RE = re.compile(
    r"(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+download_with_resume\s*\("
)
FN_EXTRACT_KERNEL_RE = re.compile(
    r"(?:pub(?:\([^)]*\))?\s+)?fn\s+extract_kernel_exe\s*\("
)
FN_EXTRACT_PACKAGE_RE = re.compile(
    r"(?:pub(?:\([^)]*\))?\s+)?fn\s+extract_package\s*\("
)
FN_DOWNLOAD_PACKAGE_ROUND_RE = re.compile(
    r"(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+download_package_round\s*\("
)
USE_FS_ITEM_RE = re.compile(
    r"use\s+(?:std|tokio)::fs::(?:\{([^}]*)\}|([^;]+));",
    re.DOTALL,
)
GROUP_WRITE_ALIAS_RE = re.compile(r"\bwrite\s+as\s+([A-Za-z_][A-Za-z0-9_]*)")
GROUP_FILE_ALIAS_RE = re.compile(r"\bFile\s+as\s+([A-Za-z_][A-Za-z0-9_]*)")
GROUP_OPEN_ALIAS_RE = re.compile(r"\bOpenOptions\s+as\s+([A-Za-z_][A-Za-z0-9_]*)")
WRITE_AS_RE = re.compile(r"^write\s+as\s+([A-Za-z_][A-Za-z0-9_]*)$")
FILE_AS_RE = re.compile(r"^File\s+as\s+([A-Za-z_][A-Za-z0-9_]*)$")
OPEN_AS_RE = re.compile(r"^OpenOptions\s+as\s+([A-Za-z_][A-Za-z0-9_]*)$")
IMPORTED_WRITE_FNS = {"write", "copy", "rename"}
TYPE_FILE_ALIAS_RE = re.compile(
    r"\btype\s+([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(?:(?:std|tokio)::)?(?:fs::)?File\s*;"
)
LET_BIND_RE = re.compile(
    r"\blet\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*(?::[^=;]+)?=\s*([^;]+);"
)
INCLUDE_RE = re.compile(r"\binclude\s*!")
RUNTIME_CONFIG_RE = re.compile(r"current\.json|runtime-config\.ya?ml")
IDENT_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")

# 白名单按干净树上该函数实际用到的写盘原语收窄。
# protected=True 表示受保护写盘路径，函数体允许出现运行期配置名。
CORE_MANAGER_ALLOW_FNS: dict[str, tuple[tuple[re.Pattern[str], str, frozenset[str], bool], ...]] = {
    MANAGER_REL: (
        (FN_WRITE_PROTECTED_RE, "write_protected_config", frozenset(), True),
    ),
    FILE_ACL_REL: (
        (FN_WRITE_OWNER_ONLY_RE, "write_owner_only", frozenset(), True),
        (FN_CREATE_EMPTY_RE, "create_empty_exclusive", frozenset({"OpenOptions"}), True),
    ),
    UPDATER_REL: (
        (FN_INSTALL_VERIFIED_RE, "install_verified_archive", frozenset({"rename"}), False),
        (
            FN_DOWNLOAD_RESUME_RE,
            "download_with_resume",
            frozenset({"create", "OpenOptions"}),
            False,
        ),
        (FN_EXTRACT_KERNEL_RE, "extract_kernel_exe", frozenset({"create"}), False),
    ),
    APP_UPDATE_REL: (
        (FN_EXTRACT_PACKAGE_RE, "extract_package", frozenset({"create"}), False),
        (
            FN_DOWNLOAD_PACKAGE_ROUND_RE,
            "download_package_round",
            frozenset({"create", "OpenOptions", "rename"}),
            False,
        ),
    ),
}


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


def _split_use_items(grouped: str) -> list[str]:
    return [part.strip() for part in grouped.split(",") if part.strip()]


def fs_import_aliases(code: str) -> tuple[dict[str, str], set[str], set[str]]:
    write_aliases: dict[str, str] = {}
    file_aliases: set[str] = set()
    open_aliases: set[str] = set()
    for match in USE_FS_ITEM_RE.finditer(code):
        grouped, single = match.group(1), match.group(2)
        items = _split_use_items(grouped) if grouped is not None else [single.strip()]
        for item in items:
            write_as = WRITE_AS_RE.match(item)
            if write_as:
                write_aliases[write_as.group(1)] = "write"
                continue
            file_as = FILE_AS_RE.match(item)
            if file_as:
                file_aliases.add(file_as.group(1))
                continue
            open_as = OPEN_AS_RE.match(item)
            if open_as:
                open_aliases.add(open_as.group(1))
                continue
            if item in IMPORTED_WRITE_FNS:
                write_aliases[item] = item
                continue
            if item == "File":
                file_aliases.add("File")
                continue
            if grouped is not None:
                for alias in GROUP_WRITE_ALIAS_RE.findall(item):
                    write_aliases[alias] = "write"
                file_aliases.update(GROUP_FILE_ALIAS_RE.findall(item))
                open_aliases.update(GROUP_OPEN_ALIAS_RE.findall(item))
                for imported in IMPORTED_WRITE_FNS:
                    if re.search(rf"\b{imported}\b", item) and " as " not in item:
                        write_aliases[imported] = imported
    for match in TYPE_FILE_ALIAS_RE.finditer(code):
        file_aliases.add(match.group(1))
    return write_aliases, file_aliases, open_aliases


def _write_path_primitive(
    expr: str, file_aliases: set[str], write_aliases: dict[str, str]
) -> str | None:
    value = expr.strip()
    if value in write_aliases:
        return write_aliases[value]
    mapping = {
        "std::fs::write": "write",
        "tokio::fs::write": "write",
        "fs::write": "write",
        "std::fs::copy": "copy",
        "tokio::fs::copy": "copy",
        "fs::copy": "copy",
        "std::fs::rename": "rename",
        "tokio::fs::rename": "rename",
        "fs::rename": "rename",
        "std::fs::File::create": "create",
        "tokio::fs::File::create": "create",
        "fs::File::create": "create",
        "File::create": "create",
        "std::fs::File::create_new": "create_new",
        "tokio::fs::File::create_new": "create_new",
        "fs::File::create_new": "create_new",
        "File::create_new": "create_new",
        "std::fs::File::options": "options",
        "tokio::fs::File::options": "options",
        "fs::File::options": "options",
        "File::options": "options",
    }
    if value in mapping:
        return mapping[value]
    for alias in file_aliases:
        if value == f"{alias}::create":
            return "create"
        if value == f"{alias}::create_new":
            return "create_new"
        if value == f"{alias}::options":
            return "options"
    return None


def fn_ptr_aliases(
    code: str, file_aliases: set[str], write_aliases: dict[str, str]
) -> dict[str, str]:
    aliases: dict[str, str] = {}
    for match in LET_BIND_RE.finditer(code):
        name, rhs = match.group(1), match.group(2)
        primitive = _write_path_primitive(rhs, file_aliases, write_aliases)
        if primitive:
            aliases[name] = primitive
    return aliases


def classify_write_snippet(snippet: str) -> str:
    text = snippet.strip()
    if "rename" in text:
        return "rename"
    if "copy" in text:
        return "copy"
    if "create_new" in text:
        return "create_new"
    if "options" in text:
        return "options"
    if "create" in text:
        return "create"
    if "OpenOptions" in text:
        return "OpenOptions"
    return "write"


class WriteContext:
    def __init__(self, stripped: str) -> None:
        write_aliases, file_aliases, open_aliases = fs_import_aliases(stripped)
        self.write_aliases = write_aliases
        self.file_aliases = file_aliases
        self.open_aliases = open_aliases
        self.fn_ptrs = fn_ptr_aliases(stripped, file_aliases, write_aliases)
        self.call_aliases = {**write_aliases, **self.fn_ptrs}


def iter_write_matches(code: str, ctx: WriteContext) -> list[tuple[int, str, str]]:
    hits: list[tuple[int, str, str]] = []
    for match in WRITE_RE.finditer(code):
        snippet = match.group(0)
        hits.append((match.start(), snippet, classify_write_snippet(snippet)))
    for alias in sorted(ctx.file_aliases):
        alias_re = re.compile(
            rf"\b{re.escape(alias)}::(create|create_new|options)\s*\("
        )
        for match in alias_re.finditer(code):
            hits.append((match.start(), match.group(0), match.group(1)))
    for alias in sorted(ctx.open_aliases):
        alias_re = re.compile(rf"\b{re.escape(alias)}\b")
        for match in alias_re.finditer(code):
            hits.append((match.start(), match.group(0), "OpenOptions"))
    for alias, primitive in sorted(ctx.call_aliases.items()):
        if not IDENT_RE.match(alias):
            continue
        alias_re = re.compile(rf"(?<![:\w.]){re.escape(alias)}\s*\(")
        for match in alias_re.finditer(code):
            hits.append((match.start(), match.group(0), primitive))
    hits.sort(key=lambda item: item[0])
    return hits


def window_has_write(code: str, ctx: WriteContext) -> bool:
    return bool(iter_write_matches(code, ctx))


def include_paths(commentless: str, stripped: str) -> list[str]:
    # 只在去掉字符串后的代码里确认存在 include!，避免字符串字面量误报。
    if not INCLUDE_RE.search(stripped):
        return []
    return re.findall(r'\binclude\s*!\s*\(\s*"([^"]+)"\s*\)', commentless)


def is_skipped_rel(rel: str) -> bool:
    return "/tests/" in rel or rel.endswith("/tests.rs")


def is_core_manager_prod(rel: str) -> bool:
    return rel.startswith(CORE_MANAGER_SRC_PREFIX) and not is_skipped_rel(rel)


def allowed_write_entries(
    rel: str, stripped: str
) -> list[tuple[tuple[int, int], frozenset[str], bool, str]]:
    entries: list[tuple[tuple[int, int], frozenset[str], bool, str]] = []
    for pattern, name, primitives, protected in CORE_MANAGER_ALLOW_FNS.get(rel, ()):
        for span in function_spans(stripped, pattern):
            entries.append((span, primitives, protected, name))
    return entries


def primitive_allowed_at(
    index: int,
    primitive: str,
    entries: list[tuple[tuple[int, int], frozenset[str], bool, str]],
) -> bool:
    for (start, end), primitives, _protected, _name in entries:
        if start <= index < end and primitive in primitives:
            return True
    return False


def check_whitelist_defs(rel: str, stripped: str, violations: list[str]) -> None:
    for pattern, name, _primitives, _protected in CORE_MANAGER_ALLOW_FNS.get(rel, ()):
        defs = list(pattern.finditer(stripped))
        spans = function_spans(stripped, pattern)
        if len(defs) != 1 or len(spans) != 1:
            violations.append(
                f"{rel}: 生产代码必须恰好有一个 {name} 定义，实际 {len(defs)} 个"
            )


def check_whitelist_runtime_config(
    rel: str, commentless: str, violations: list[str]
) -> None:
    for pattern, name, _primitives, protected in CORE_MANAGER_ALLOW_FNS.get(rel, ()):
        if protected:
            continue
        for start, end in function_spans(commentless, pattern):
            body = commentless[start:end]
            if RUNTIME_CONFIG_RE.search(body):
                violations.append(
                    f"{rel}: 非受保护写盘白名单函数 {name} 禁止出现运行期配置名"
                )


def prepare_source(raw: str) -> tuple[str, str, str, list[str], list[str], list[str]]:
    prod = strip_cfg_test(raw)
    commentless = normalize_colons(strip_comments_keep_strings(prod))
    stripped = normalize_colons(strip_comments_and_strings(prod))
    return (
        prod,
        commentless,
        stripped,
        prod.splitlines(),
        commentless.splitlines(),
        stripped.splitlines(),
    )


def scan_write_rules(
    *,
    rel: str,
    commentless: str,
    stripped: str,
    commentless_lines: list[str],
    stripped_lines: list[str],
    rule_rel: str,
    violations: list[str],
) -> None:
    ctx = WriteContext(stripped)
    core_manager = is_core_manager_prod(rule_rel)
    allow_entries = allowed_write_entries(rule_rel, stripped) if core_manager else []
    geo_spans = (
        function_spans(stripped, FN_SYNC_GEO_RE) if rule_rel == MANAGER_REL else []
    )

    if rel in CORE_MANAGER_ALLOW_FNS:
        check_whitelist_defs(rel, stripped, violations)
        check_whitelist_runtime_config(rel, commentless, violations)

    if core_manager:
        for index, snippet, primitive in iter_write_matches(stripped, ctx):
            if primitive_allowed_at(index, primitive, allow_entries):
                continue
            line_no = stripped.count("\n", 0, index) + 1
            if COPY_RE.search(snippet):
                window = "\n".join(
                    commentless_lines[max(0, line_no - 4) : line_no + 3]
                )
                writes_runtime_config = bool(RUNTIME_CONFIG_RE.search(window))
                if (
                    rule_rel == MANAGER_REL
                    and in_spans(index, geo_spans)
                    and not writes_runtime_config
                ):
                    continue
                violations.append(
                    f"{rel}:{line_no}: 生产代码禁止 {snippet} 复制到运行期配置，必须走 write_protected_config"
                )
                continue
            violations.append(
                f"{rel}:{line_no}: 生产代码禁止 {snippet} 写盘，必须走 write_protected_config"
            )

    if "current.json" in commentless:
        for idx, line in enumerate(commentless_lines, 1):
            if "current.json" not in line:
                continue
            window = "\n".join(commentless_lines[max(0, idx - 4) : idx + 3])
            write_window = "\n".join(stripped_lines[max(0, idx - 4) : idx + 3])
            if (
                window_has_write(write_window, ctx)
                and "write_protected_config" not in window
                and "write_owner_only" not in window
            ):
                violations.append(
                    f"{rel}:{idx}: 生产代码直接写 *-current.json，必须走 write_protected_config/write_owner_only"
                )


def scan_read_line(rel: str, prod_lines: list[str], violations: list[str]) -> None:
    for idx, line in enumerate(prod_lines, 1):
        commentless = line.split("//", 1)[0]
        if not READ_LINE_RE.search(commentless):
            continue
        window = "\n".join(prod_lines[max(0, idx - 6) : idx])
        if not TAKE_RE.search(window) and not TAKE_RE.search(commentless):
            violations.append(
                f"{rel}:{idx}: 未认证/网络读取使用无界 read_line()，必须先 take(上限)"
            )


def scan_included_files(
    *,
    root: pathlib.Path,
    parent_path: pathlib.Path,
    parent_rel: str,
    commentless: str,
    stripped: str,
    seen: set[pathlib.Path],
    violations: list[str],
) -> None:
    for inc in include_paths(commentless, stripped):
        included = (parent_path.parent / inc).resolve()
        if included in seen or not included.is_file():
            continue
        seen.add(included)
        try:
            raw = included.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        try:
            rel = included.relative_to(root).as_posix()
        except ValueError:
            rel = included.as_posix()
        prod, inc_commentless, inc_stripped, prod_lines, commentless_lines, stripped_lines = (
            prepare_source(raw)
        )
        scan_write_rules(
            rel=rel,
            commentless=inc_commentless,
            stripped=inc_stripped,
            commentless_lines=commentless_lines,
            stripped_lines=stripped_lines,
            rule_rel=parent_rel,
            violations=violations,
        )
        scan_read_line(rel, prod_lines, violations)
        scan_included_files(
            root=root,
            parent_path=included,
            parent_rel=parent_rel,
            commentless=inc_commentless,
            stripped=inc_stripped,
            seen=seen,
            violations=violations,
        )


def scan(root: pathlib.Path) -> list[str]:
    violations: list[str] = []
    crates = root / "crates"
    if not crates.is_dir():
        return [f"{root}: 缺少 crates/ 目录，无法执行静态门禁"]

    seen_includes: set[pathlib.Path] = set()
    for path in sorted(crates.rglob("*.rs")):
        rel = path.relative_to(root).as_posix()
        if is_skipped_rel(rel):
            continue
        raw = path.read_text(encoding="utf-8", errors="replace")
        prod, commentless, stripped, prod_lines, commentless_lines, stripped_lines = (
            prepare_source(raw)
        )
        scan_write_rules(
            rel=rel,
            commentless=commentless,
            stripped=stripped,
            commentless_lines=commentless_lines,
            stripped_lines=stripped_lines,
            rule_rel=rel,
            violations=violations,
        )
        scan_read_line(rel, prod_lines, violations)
        scan_included_files(
            root=root,
            parent_path=path,
            parent_rel=rel,
            commentless=commentless,
            stripped=stripped,
            seen=seen_includes,
            violations=violations,
        )

    unique: list[str] = []
    seen_msgs: set[str] = set()
    for item in violations:
        if item in seen_msgs:
            continue
        seen_msgs.add(item)
        unique.append(item)
    return unique


def run_gate(root: pathlib.Path) -> int:
    print(
        "==> 静态防回退：core-manager 生产代码禁止绕过 write_protected_config / write_owner_only 的写盘调用；禁止绕过受保护写入写 *-current.json；禁止未认证流无界 read_line()"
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
    let _hint = "tokio::fs::write(path); std::fs::File::options(); OpenOptions; fs::copy(a, current.json); File::create_new(p); std::fs::rename(a, b); let dump = std::fs::write; include!(\\"leak_impl.rs\\")";
    let _raw = r#"std::fs::write("x", b"y")"#;
}
"""

VIOLATION_SAMPLES: dict[str, str | dict[str, str]] = {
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
    "fn-ptr-write": """\
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

fn leak(path: &Path) {
    let dump = std::fs::write;
    let _ = dump(path, b"x");
}
""",
    "fn-ptr-file-create": """\
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

fn leak(path: &Path) {
    let cr = std::fs::File::create;
    let _ = cr(path);
}
""",
    "file-alias-create": """\
use std::fs::File as F;
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

fn leak(path: &Path) {
    let _ = F::create(path);
}
""",
    "file-alias-grouped": """\
use std::fs::{File as F, read};
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

fn leak(path: &Path) {
    let _ = (F::create(path), read);
}
""",
    "file-alias-options": """\
use std::fs::File as F;
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

fn leak(path: &Path) {
    let _ = F::options().write(true).open(path);
}
""",
    "file-create-new": """\
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

fn leak(path: &Path) {
    let _ = std::fs::File::create_new(path);
}
""",
    "std-rename": """\
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

fn leak(src: &Path, dst: &Path) {
    let _ = std::fs::rename(src, dst);
}
""",
    "tokio-rename": """\
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

async fn leak(src: &Path, dst: &Path) {
    let _ = tokio::fs::rename(src, dst).await;
}
""",
    "include-leak": {
        MANAGER_REL: """\
include!("leak_impl.rs");
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}
""",
        "crates/core-manager/src/leak_impl.rs": """\
fn leak(path: &std::path::Path) {
    let _ = std::fs::write(path, b"x");
}
""",
    },
    "same-crate-mod-write": {
        MANAGER_REL: CLEAN_MANAGER,
        "crates/core-manager/src/leak_mod.rs": """\
fn leak(path: &std::path::Path) {
    let _ = std::fs::write(path, b"x");
}
""",
    },
    "imported-write": """\
use std::fs::write;
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

fn leak(path: &Path) {
    let _ = write(path, b"x");
}
""",
    "imported-write-fn-ptr": """\
use std::fs::write;
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

fn leak(path: &Path) {
    let dump = write;
    let _ = dump(path, b"x");
}
""",
    "type-alias-file": """\
type F = std::fs::File;
use std::path::Path;

async fn write_protected_config(path: &Path, bytes: &[u8]) -> Result<(), ()> {
    let _ = (path, bytes);
    Ok(())
}

fn leak(path: &Path) {
    let _ = F::create(path);
}
""",
    "whitelist-unallowed-primitive": {
        MANAGER_REL: CLEAN_MANAGER,
        UPDATER_REL: """\
fn install_verified_archive(src: &std::path::Path, dst: &std::path::Path) {
    let _ = std::fs::rename(src, dst);
    let _ = std::fs::write(dst, b"{}");
}

async fn download_with_resume(dest: &std::path::Path) {
    let _ = tokio::fs::File::create(dest);
    let _ = tokio::fs::OpenOptions::new();
}

fn extract_kernel_exe(dest: &std::path::Path) {
    let _ = std::fs::File::create(dest);
}
""",
    },
    "whitelist-duplicate-def": {
        MANAGER_REL: CLEAN_MANAGER,
        UPDATER_REL: """\
fn install_verified_archive(src: &std::path::Path, dst: &std::path::Path) {
    let _ = std::fs::rename(src, dst);
}

async fn download_with_resume(dest: &std::path::Path) {
    let _ = tokio::fs::File::create(dest);
    let _ = tokio::fs::OpenOptions::new();
}

fn extract_kernel_exe(dest: &std::path::Path) {
    let _ = std::fs::File::create(dest);
}

mod leak_inner {
    fn install_verified_archive(path: &std::path::Path) {
        let _ = std::fs::write(path, b"{}");
    }
}
""",
    },
    "whitelist-runtime-config": {
        MANAGER_REL: CLEAN_MANAGER,
        UPDATER_REL: """\
fn install_verified_archive(src: &std::path::Path, dst: &std::path::Path) {
    let qa_name = "mihomo-current.json";
    let _ = (qa_name, std::fs::rename(src, dst));
}

async fn download_with_resume(dest: &std::path::Path) {
    let _ = dest.with_file_name("runtime-config.yaml");
    let _ = tokio::fs::File::create(dest);
    let _ = tokio::fs::OpenOptions::new();
}

fn extract_kernel_exe(dest: &std::path::Path) {
    let _ = std::fs::File::create(dest);
}
""",
    },
}


def _write_sample_tree(root: pathlib.Path, sample: str | dict[str, str]) -> None:
    files = {MANAGER_REL: sample} if isinstance(sample, str) else sample
    for rel, source in files.items():
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(source, encoding="utf-8")


def run_self_test(repo_root: pathlib.Path) -> int:
    print("==> 静态门禁自测：干净树退出码 0，注入违规样本退出码非 0")
    clean = subprocess.run(
        [sys.executable, str(pathlib.Path(__file__).resolve()), "--root", str(repo_root)],
        check=False,
        capture_output=True,
        text=True,
        encoding="utf-8",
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
                encoding="utf-8",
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
    configure_stdio()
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

#!/usr/bin/env bash
# 静态防回退门禁：可独立运行，也被 scripts/check.sh 与 CI 调用。
#
#   bash scripts/check-static.sh
#
# - crates/core-manager/src/manager.rs 生产代码禁止 fs::write / File::create /
#   OpenOptions 写盘（仅 write_protected_config 白名单），间接路径变量也无法绕过。
# - 其他生产代码不得绕过 write_protected_config / write_owner_only 直接写 *-current.json。
# - 未认证网络流不得使用无界 read_line()。
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

echo "==> 静态防回退：manager.rs 生产代码禁止绕过 write_protected_config 的写盘调用；禁止绕过受保护写入写 *-current.json；禁止未认证流无界 read_line()"
python3 - <<'PYCODE'
import pathlib, re, sys

ROOT = pathlib.Path(".")
MANAGER_REL = "crates/core-manager/src/manager.rs"
WRITE_RE = re.compile(
    r"(?:std::fs::write|tokio::fs::write|fs::write|File::create)\s*\("
)
MANAGER_WRITE_RE = re.compile(
    r"(?:(?:std|tokio)::)?fs::write\s*\(|File::create\s*\(|OpenOptions"
)
READ_LINE_RE = re.compile(r"\.read_line\s*\(")
TAKE_RE = re.compile(r"\.take\s*\(")
FN_WRITE_PROTECTED_RE = re.compile(
    r"(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+write_protected_config\s*\("
)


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


def strip_comments(text: str) -> str:
    out = []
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
        if c in ("\"", "'"):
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


def whitelist_spans(code: str) -> list[tuple[int, int]]:
    spans = []
    for match in FN_WRITE_PROTECTED_RE.finditer(code):
        brace = code.find("{", match.end())
        if brace < 0:
            continue
        depth = 0
        i = brace
        n = len(code)
        while i < n:
            c = code[i]
            if c in ("\"", "'"):
                quote = c
                i += 1
                while i < n:
                    if code[i] == "\\" and i + 1 < n:
                        i += 2
                        continue
                    if code[i] == quote:
                        i += 1
                        break
                    i += 1
                continue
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


violations = []
for path in sorted(ROOT.glob("crates/**/*.rs")):
    rel = path.as_posix()
    if "/tests/" in rel or rel.endswith("/tests.rs"):
        continue
    raw = path.read_text(encoding="utf-8", errors="replace")
    prod = strip_cfg_test(raw)
    prod_lines = prod.splitlines()

    if rel == MANAGER_REL:
        code = strip_comments(prod)
        spans = whitelist_spans(code)
        if not spans:
            violations.append(
                f"{rel}: 生产代码缺少 write_protected_config 白名单函数，无法核对写盘门禁"
            )
        for match in MANAGER_WRITE_RE.finditer(code):
            if in_spans(match.start(), spans):
                continue
            line_no = code.count("\n", 0, match.start()) + 1
            snippet = match.group(0)
            violations.append(
                f"{rel}:{line_no}: 生产代码禁止 {snippet} 写盘，必须走 write_protected_config"
            )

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

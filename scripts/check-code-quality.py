#!/usr/bin/env python3
"""Zero-dependency quantitative code quality gate for codegraphen."""

from __future__ import annotations

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
SRC_DIR = ROOT / "src"

NEW_FILE_MAX_LOC = 700
# Non-regression per-file ratchets pinned to current production file sizes (v0.10.0 QA).
LEGACY_RATCHETS: dict[str, int] = {
    "src/storage.rs": 3257,
    "src/sync.rs": 3081,
    "src/hg_advanced.rs": 2671,
    "src/hg_math_cmd.rs": 1741,
    "src/analyzer/rust.rs": 1310,
    "src/format.rs": 1335,
    "src/mcp.rs": 1139,
    "src/model.rs": 1116,
    "src/reasoning.rs": 1119,
    "src/main.rs": 1036,
    "src/query.rs": 867,
}

FORBIDDEN_PATTERNS = [
    ("unwrap", re.compile(r"\.unwrap\s*\(")),
    ("expect", re.compile(r"\.expect\s*\(")),
    ("todo", re.compile(r"\btodo!\s*\(")),
    ("unimplemented", re.compile(r"\bunimplemented!\s*\(")),
]
DECISION_RE = re.compile(r"\b(if|else\s+if|while|for|match)\b|&&|\|\|")
FN_HEADER_RE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:const\s+)?fn\s+([A-Za-z0-9_]+)")


def strip_comments_and_strings(text: str) -> str:
    """Replaces Rust comments and string/char literals with spaces, preserving newlines."""
    out: list[str] = []
    i = 0
    n = len(text)
    while i < n:
        c = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        # Line comment
        if c == "/" and nxt == "/":
            while i < n and text[i] != "\n":
                i += 1
            continue
        # Block comment
        if c == "/" and nxt == "*":
            depth = 1
            i += 2
            while i < n and depth > 0:
                if text[i : i + 2] == "/*":
                    depth += 1
                    i += 2
                elif text[i : i + 2] == "*/":
                    depth -= 1
                    i += 2
                else:
                    if text[i] == "\n":
                        out.append("\n")
                    i += 1
            continue
        # Raw string r#"..."#
        if c == "r" and (nxt == '"' or nxt == "#"):
            j = i + 1
            hashes = 0
            while j < n and text[j] == "#":
                hashes += 1
                j += 1
            if j < n and text[j] == '"':
                end_delim = '"' + ("#" * hashes)
                j += 1
                while j < n and not text.startswith(end_delim, j):
                    if text[j] == "\n":
                        out.append("\n")
                    j += 1
                i = j + len(end_delim) if j < n else n
                out.append(" ")
                continue
        # Normal string literal
        if c == '"':
            i += 1
            while i < n:
                if text[i] == "\\":
                    i += 2
                    continue
                if text[i] == "\n":
                    out.append("\n")
                if text[i] == '"':
                    i += 1
                    break
                i += 1
            out.append(" ")
            continue
        # Char literal (avoid lifetimes like 'a or &'static)
        if c == "'" and i + 2 < n:
            if text[i + 1] == "\\" and i + 3 < n and text[i + 3] == "'":
                i += 4
                out.append(" ")
                continue
            if text[i + 2] == "'" and text[i + 1] != "\n":
                i += 3
                out.append(" ")
                continue
        out.append(c)
        i += 1
    return "".join(out)


def strip_cfg_test_sections(cleaned: str) -> str:
    """Truncates `#[cfg(test)]` module items so unit tests are excluded from prod checks."""
    lines = cleaned.splitlines()
    out: list[str] = []
    i = 0
    while i < len(lines):
        if re.search(r"#\[\s*cfg\s*\(\s*test\s*\)\s*\]", lines[i]):
            out.append("")
            i += 1
            # Skip module or function body if present
            brace = 0
            started = False
            while i < len(lines):
                line = lines[i]
                brace += line.count("{") - line.count("}")
                if "{" in line:
                    started = True
                out.append("")
                i += 1
                if (started and brace <= 0) or (not started and ";" in line):
                    break
            continue
        out.append(lines[i])
        i += 1
    return "\n".join(out)


def analyze_functions(rel: str, prod_text: str) -> list[tuple[int, int, str, str]]:
    """Returns (lines, decisions, rel, fn_name) for functions in prod_text."""
    lines = prod_text.splitlines()
    results: list[tuple[int, int, str, str]] = []
    i = 0
    while i < len(lines):
        m = FN_HEADER_RE.match(lines[i])
        if not m:
            i += 1
            continue
        fn_name = m.group(1)
        start = i
        brace = 0
        started = False
        body_lines: list[str] = []
        while i < len(lines):
            line = lines[i]
            body_lines.append(line)
            brace += line.count("{") - line.count("}")
            if "{" in line:
                started = True
            i += 1
            if started and brace <= 0:
                break
            if not started and ";" in line:
                break
        if started:
            span = i - start
            decisions = sum(len(DECISION_RE.findall(l)) for l in body_lines)
            results.append((span, decisions, rel, fn_name))
    return results


def main() -> int:
    files = sorted(SRC_DIR.rglob("*.rs"))
    total_loc = 0
    ratchet_failures: list[str] = []
    panic_failures: list[str] = []
    all_fns: list[tuple[int, int, str, str]] = []

    for path in files:
        rel = path.relative_to(ROOT).as_posix()
        raw = path.read_text(encoding="utf-8")
        loc = len(raw.splitlines())
        total_loc += loc
        limit = LEGACY_RATCHETS.get(rel, NEW_FILE_MAX_LOC)
        if loc > limit:
            ratchet_failures.append(f"{rel}: {loc} lines exceeds ratchet {limit}")

        cleaned = strip_comments_and_strings(raw)
        prod = strip_cfg_test_sections(cleaned)
        for lineno, line in enumerate(prod.splitlines(), start=1):
            for label, pat in FORBIDDEN_PATTERNS:
                if pat.search(line):
                    panic_failures.append(f"{rel}:{lineno}: forbidden .{label}/macro in prod code")

        all_fns.extend(analyze_functions(rel, prod))

    print(f"codegraphen quality report: {len(files)} files, {total_loc} total LOC")
    by_lines = sorted(all_fns, key=lambda x: x[0], reverse=True)[:5]
    by_dec = sorted(all_fns, key=lambda x: x[1], reverse=True)[:5]
    print("Top 5 longest production functions:")
    for span, dec, rel, name in by_lines:
        print(f"  {span:4d} lines  {dec:3d} decisions  {rel}::{name}")
    print("Top 5 highest-decision production functions:")
    for span, dec, rel, name in by_dec:
        print(f"  {dec:3d} decisions  {span:4d} lines  {rel}::{name}")

    errors = ratchet_failures + panic_failures
    if errors:
        print("Quality check FAILED:", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    print("codegraphen quality checks passed (ratchets ok, zero prod unwrap/expect/todo/unimplemented)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

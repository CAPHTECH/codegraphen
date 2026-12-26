#!/usr/bin/env python3
"""Reproducible A/B benchmark: Baseline (rg + git diff + all tests) vs codegraphen CLI."""

from __future__ import annotations

import argparse
import json
import pathlib
import re
import shutil
import sqlite3
import subprocess
import sys
import time


def run_timed(cmd: list[str], cwd: pathlib.Path) -> tuple[str, float, int]:
    t0 = time.perf_counter()
    proc = subprocess.run(
        cmd, cwd=cwd, capture_output=True, text=True, check=False
    )
    dt_ms = (time.perf_counter() - t0) * 1000.0
    return proc.stdout, dt_ms, proc.returncode


def approx_tokens(n_bytes: int) -> int:
    return (n_bytes + 3) // 4


def pick_top_symbols(db_path: pathlib.Path, limit: int = 5) -> list[str]:
    conn = sqlite3.connect(db_path)
    try:
        rows = conn.execute(
            """
            SELECT c.label, count(i.inc_id) AS deg
            FROM hg_cells c
            JOIN hg_incidences i ON i.to_pk = c.cell_pk
            WHERE c.cell_type IN ('code.function', 'code.method')
              AND i.relation_type = 'calls'
              AND length(c.label) >= 6
            GROUP BY c.cell_pk
            ORDER BY deg DESC, c.label ASC
            LIMIT 40
            """
        ).fetchall()
    finally:
        conn.close()
    seen: set[str] = set()
    picked: list[str] = []
    for label, _ in rows:
        short = label.rsplit("::", 1)[-1]
        if len(short) < 6 or short in seen:
            continue
        if short in {"default", "from_str", "to_string", "collect", "contains", "unwrap", "expect"}:
            continue
        seen.add(short)
        picked.append(short)
        if len(picked) >= limit:
            break
    return picked


def count_total_test_fns(repo: pathlib.Path) -> int:
    pat = re.compile(r"#\[test\]|fn\s+test_")
    total = 0
    for sub in ("tests", "src", "crates"):
        base = repo / sub
        if not base.is_dir():
            continue
        for rs in base.rglob("*.rs"):
            try:
                txt = rs.read_text(encoding="utf-8", errors="ignore")
            except OSError:
                continue
            total += len(pat.findall(txt))
    return total


def pick_recent_src_commits(repo: pathlib.Path, limit: int) -> list[str]:
    out, _, rc = run_timed(
        ["git", "log", "--no-merges", f"-n{limit * 3}", "--format=%H", "--", "src/*.rs", "src/**/*.rs", "crates/**/*.rs"],
        repo,
    )
    if rc != 0:
        return []
    shas = [line.strip() for line in out.splitlines() if line.strip()]
    return shas[:limit]


def db_health(repo: pathlib.Path) -> dict[str, object]:
    db_path = repo / ".codegraphen" / "index.db"
    wal_path = repo / ".codegraphen" / "index.db-wal"
    db_bytes = db_path.stat().st_size if db_path.is_file() else 0
    wal_bytes = wal_path.stat().st_size if wal_path.is_file() else 0
    conn = sqlite3.connect(db_path)
    try:
        total_cells = conn.execute("SELECT count(*) FROM hg_cells").fetchone()[0]
        unresolved_cells = conn.execute(
            "SELECT count(*) FROM hg_cells WHERE cell_type = 'code.unresolved'"
        ).fetchone()[0]
        total_inc = conn.execute("SELECT count(*) FROM hg_incidences").fetchone()[0]
        unresolved_inc = conn.execute(
            """
            SELECT count(*) FROM hg_incidences i
            JOIN hg_cells ct ON ct.cell_pk = i.to_pk
            WHERE ct.cell_type = 'code.unresolved'
            """
        ).fetchone()[0]
        ev_rows = conn.execute("SELECT count(*) FROM hg_evidence").fetchone()[0]
        morph_rows = conn.execute("SELECT count(*) FROM hg_morphisms").fetchone()[0]
        mat_reach = conn.execute("SELECT count(*) FROM hg_mat_reach").fetchone()[0]
    finally:
        conn.close()
    return {
        "db_mb": round(db_bytes / (1024 * 1024), 2),
        "wal_mb": round(wal_bytes / (1024 * 1024), 2),
        "total_mb": round((db_bytes + wal_bytes) / (1024 * 1024), 2),
        "total_cells": total_cells,
        "unresolved_cells": unresolved_cells,
        "unresolved_cell_pct": round(100.0 * unresolved_cells / max(total_cells, 1), 1),
        "total_incidences": total_inc,
        "unresolved_incidences": unresolved_inc,
        "unresolved_edge_pct": round(100.0 * unresolved_inc / max(total_inc, 1), 1),
        "hg_mat_reach": mat_reach,
        "hg_evidence": ev_rows,
        "hg_morphisms": morph_rows,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description="A/B benchmark: rg/git vs codegraphen")
    ap.add_argument("--repo", required=True, type=pathlib.Path)
    ap.add_argument("--bin", dest="cg_bin", default="codegraphen")
    ap.add_argument("--commits", type=int, default=5)
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args()

    repo = args.repo.resolve()
    db_path = repo / ".codegraphen" / "index.db"
    if not db_path.is_file():
        print(f"error: {db_path} not found; run sync first", file=sys.stderr)
        return 1
    rg_bin = shutil.which("rg")
    if not rg_bin:
        print("error: ripgrep (rg) not found in PATH", file=sys.stderr)
        return 1

    symbols = pick_top_symbols(db_path, 5)
    total_tests = count_total_test_fns(repo)

    # 1. Caller discovery
    callers_a_bytes = callers_b_bytes = 0
    callers_a_ms = callers_b_ms = 0.0
    callers_a_hits = callers_b_hits = 0
    for sym in symbols:
        out_a, ms_a, _ = run_timed([rg_bin, "-n", rf"\b{sym}\b"], repo)
        callers_a_bytes += len(out_a.encode("utf-8"))
        callers_a_ms += ms_a
        callers_a_hits += len(out_a.splitlines())

        out_b, ms_b, _ = run_timed(
            [args.cg_bin, "callers", sym, "--repo", str(repo)], repo
        )
        callers_b_bytes += len(out_b.encode("utf-8"))
        callers_b_ms += ms_b
        callers_b_hits += len(out_b.splitlines())

    # 2. Symbol context gathering (A = reading matched files from rg; B = cg context)
    ctx_a_bytes = ctx_b_bytes = 0
    ctx_a_ms = ctx_b_ms = 0.0
    for sym in symbols:
        out_files, ms_files, _ = run_timed([rg_bin, "-l", rf"\b{sym}\b"], repo)
        ctx_a_ms += ms_files
        t0 = time.perf_counter()
        for rel in out_files.splitlines():
            p = repo / rel.strip()
            if p.is_file():
                try:
                    ctx_a_bytes += p.stat().st_size
                except OSError:
                    pass
        ctx_a_ms += (time.perf_counter() - t0) * 1000.0

        out_b, ms_b, _ = run_timed(
            [args.cg_bin, "context", sym, "--repo", str(repo)], repo
        )
        ctx_b_bytes += len(out_b.encode("utf-8"))
        ctx_b_ms += ms_b

    # 3. Commit impact & minimal test selection
    commits = pick_recent_src_commits(repo, args.commits)
    diff_a_bytes = diff_b_bytes = 0
    diff_a_ms = diff_b_ms = 0.0
    selected_tests_sum = 0
    for sha in commits:
        out_a, ms_a, _ = run_timed(["git", "diff", f"{sha}~1..{sha}"], repo)
        diff_a_bytes += len(out_a.encode("utf-8"))
        diff_a_ms += ms_a

        out_b, ms_b, _ = run_timed(
            [args.cg_bin, "diff-impact", "--commit", f"{sha}~1..{sha}", "--repo", str(repo), "--summary"],
            repo,
        )
        diff_b_bytes += len(out_b.encode("utf-8"))
        diff_b_ms += ms_b
        m = re.search(r"minimal tests\s*\((\d+)/(\d+)\s+reachable", out_b)
        if m:
            selected_tests_sum += int(m.group(1))
        else:
            selected_tests_sum += len(re.findall(r"^\s*-\s+`?test_", out_b, re.MULTILINE))

    avg_selected = round(selected_tests_sum / max(len(commits), 1), 1)
    health = db_health(repo)

    summary = {
        "repo": repo.name,
        "symbols": symbols,
        "commits": len(commits),
        "total_test_fns": total_tests,
        "callers": {
            "a_bytes": callers_a_bytes,
            "a_tokens": approx_tokens(callers_a_bytes),
            "a_hits": callers_a_hits,
            "a_ms": round(callers_a_ms, 1),
            "b_bytes": callers_b_bytes,
            "b_tokens": approx_tokens(callers_b_bytes),
            "b_lines": callers_b_hits,
            "b_ms": round(callers_b_ms, 1),
            "ratio": round(callers_a_bytes / max(callers_b_bytes, 1), 2),
        },
        "context": {
            "a_bytes": ctx_a_bytes,
            "a_tokens": approx_tokens(ctx_a_bytes),
            "a_ms": round(ctx_a_ms, 1),
            "b_bytes": ctx_b_bytes,
            "b_tokens": approx_tokens(ctx_b_bytes),
            "b_ms": round(ctx_b_ms, 1),
            "ratio": round(ctx_a_bytes / max(ctx_b_bytes, 1), 2),
        },
        "diff_impact": {
            "a_bytes": diff_a_bytes,
            "a_tokens": approx_tokens(diff_a_bytes),
            "a_ms": round(diff_a_ms, 1),
            "b_bytes": diff_b_bytes,
            "b_tokens": approx_tokens(diff_b_bytes),
            "b_ms": round(diff_b_ms, 1),
            "ratio": round(diff_a_bytes / max(diff_b_bytes, 1), 2),
            "avg_selected_tests": avg_selected,
            "test_reduction_pct": round(100.0 * (1.0 - avg_selected / max(total_tests, 1)), 1),
        },
        "db_health": health,
    }

    if args.json:
        print(json.dumps(summary, indent=2))
        return 0

    print(f"### A/B Benchmark: `{repo.name}` (symbols: {', '.join(symbols)})")
    print()
    print("| Task | Baseline A (rg/git) | codegraphen B | Token Ratio (A/B) | Latency (A vs B) |")
    print("|---|---:|---:|---:|---:|")
    c = summary["callers"]
    x = summary["context"]
    d = summary["diff_impact"]
    print(f"| Callers (5 syms) | {c['a_tokens']:,} tok ({c['a_hits']} lines) | {c['b_tokens']:,} tok ({c['b_lines']} lines) | **{c['ratio']}x** | {c['a_ms']}ms vs {c['b_ms']}ms |")
    print(f"| Context (5 syms) | {x['a_tokens']:,} tok (matched files) | {x['b_tokens']:,} tok | **{x['ratio']}x** | {x['a_ms']}ms vs {x['b_ms']}ms |")
    print(f"| Diff-impact ({len(commits)} commits) | {d['a_tokens']:,} tok | {d['b_tokens']:,} tok | **{d['ratio']}x** | {d['a_ms']}ms vs {d['b_ms']}ms |")
    print(f"| Test selection (avg/commit) | {total_tests} tests | {avg_selected} tests | **-{d['test_reduction_pct']}%** | — |")
    print()
    h = health
    print(f"- **DB footprint**: `{h['db_mb']} MB` DB + `{h['wal_mb']} MB` WAL = **`{h['total_mb']} MB`**")
    print(f"- **Unresolved**: `{h['unresolved_cells']}` / `{h['total_cells']}` cells (**{h['unresolved_cell_pct']}%**), `{h['unresolved_incidences']}` / `{h['total_incidences']}` edges (**{h['unresolved_edge_pct']}%**)")
    print(f"- **Active HG tables**: `hg_mat_reach={h['hg_mat_reach']}`, `hg_evidence={h['hg_evidence']}`, `hg_morphisms={h['hg_morphisms']}`")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

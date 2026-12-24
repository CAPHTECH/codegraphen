# codegraphen

Incremental multi-language code graph indexer, query CLI, and stdio MCP server
built on [HigherGraphen](https://github.com/CAPHTECH/higher-graphen) — designed
to cut AI coding agent context-window token consumption by **85%–99%** across
core exploration and hierarchical overview workflows (and **~71%** end-to-end
when including target-file reads for editing) compared to a realistic `rg` +
windowed-read workflow, while keeping queries in the millisecond range.

## Supported Languages

| Language | Extensions |
| --- | --- |
| Rust | `.rs` |
| TypeScript | `.ts`, `.mts`, `.cts` |
| TSX | `.tsx` |
| JavaScript / JSX | `.js`, `.jsx`, `.mjs`, `.cjs` |
| Python | `.py` |
| Go | `.go` |
| Kotlin | `.kt`, `.kts` |
| Swift | `.swift` |
| PHP | `.php` |

Cross-file call resolution is isolated by language family (e.g., `.tsx` resolves
`.ts` and `.js`, while Go/Python/Rust/Kotlin/Swift/PHP do not cross-link into
unrelated languages).

## Performance

The primary performance goal of `codegraphen` is minimizing **AI agent token
consumption** while preserving exact call-graph, test-caller, and specification
context. All measurements below were collected with `v0.6.0` (`--release` on
Linux, backed by [`higher-graphen-store-sqlite`](https://crates.io/crates/higher-graphen-store-sqlite)
`0.12.0` Schema v3) on [`CAPHTECH/higher-graphen`](https://github.com/CAPHTECH/higher-graphen)
(`323` indexed files including `.rs`, `.md`, and `.xry` with `.gitignore` and
hidden dot-directories excluded; `6,271` defined symbols, `1,319` unresolved
stubs, `30,232` incidences). Exact figures depend on hardware and repository
size.

### AI Agent Token Consumption Reduction

Tokens are estimated as `ceil(chars / 4)` for `codegraphen` output versus a
realistic AI coding agent workflow without a code graph: `rg -n` plus targeted
50–90-line windowed reads around matching definitions and call sites (not
reading every matching file or the entire repository in full):

| Task | Realistic Baseline (`rg` + windowed reads) | `codegraphen` | Reduction |
| --- | ---: | ---: | ---: |
| File structure survey (`outline store/patch.rs --signatures`) | ~4,526 tok (reading 1 file, 561 lines) | ~425 tok | **90.6%** (10.6x) |
| Symbol context + 2-hop callers (`brief validate_cell_references --depth 2`) | ~4,438 tok (2-hop `rg` + 3 windowed reads) | ~492 tok | **88.9%** (9.0x) |
| Symbol survey (`brief validate_cell_references --depth 2 --signatures`) | ~4,438 tok (2-hop `rg` + 3 windowed reads) | ~277 tok | **93.8%** (16.0x) |
| Change impact incl. tests, VOI (w/ inline snippet), abstract interp & minimal tests (`impact apply_patch --depth 2`) | ~2,393 tok (`rg` + 3 windowed reads) | ~1,084 tok | **54.7%** (2.2x) |
| Hub-symbol impact summary (`impact Id::new --depth 2 --summary`, 558+ callers, prod-first + minimal tests) | ~2,815 tok (`rg -n Id::new` only) / ~7,043 tok (raw call graph) | ~1,245 tok | **55.8%** / **82.3%** vs raw |
| Budgeted crate overview (`overview --level crates --budget 25`) | ~19,049 tok (`Cargo.toml` + `.rs` tree + crate `lib.rs`) | ~256 tok | **98.7%** (74.4x) |
| Budgeted symbol overview (`overview --level symbols --budget 25`) | ~19,049 tok (`Cargo.toml` + `.rs` tree + crate `lib.rs`) | ~723 tok | **96.2%** (26.3x) |
| Seeded neighborhood overview (`overview --seed apply_patch --depth 2 --budget 25`) | ~2,393 tok (`rg` + 3 windowed reads) | ~787 tok | **67.1%** (3.0x) |
| Multi-hop call path (`path run_architecture_input_lift Id::new`) | ~2,019 tok (2 `rg` + 3 hop windows) | ~68 tok | **96.6%** (29.7x) |
| Exact `s-t` min-cut (`cut run_architecture_input_lift Id::new`, untruncated) | ~2,019 tok (2 `rg` + 3 hop windows) | ~180 tok | **91.1%** (11.2x) |
| Reachability verification (`verify --from run_architecture_input_lift --target Id::new`) | ~2,019 tok (2 `rg` + 3 hop windows) | ~92 tok | **95.4%** (21.9x) |
| **Combined (4 core exploration tasks: outline + brief + impact + path)** | **~13,376 tok** | **~2,070 tok** (`~1,854` w/ `--signatures`) | **84.5%** (6.5x) / **86.1%** (7.2x) |
| **End-to-end investigate + edit (2-hop `brief` + 120-line target read in both arms)** | **~5,525 tok** | **~1,579 tok** | **71.4%** (3.5x) |

> Note: Since `v0.5.0`, `impact` bundles abstract interpretation, VOI `next best check`, and weighted set-cover `minimal tests` in one call, which increases per-call output relative to `v0.4.2` (`~379 tok`) while eliminating follow-up manual test/ambiguity queries.

### Why it saves tokens (and what HigherGraphen adds)

1. **Base graph layer (`85–94%`)**: Returning exact symbol snippets (or
   signatures via `--signatures`), `file:line` locations, and file-grouped call
   relations instead of repeated `rg` outputs and surrounding code windows
   provides the foundational savings shared by pre-indexed call-graph stores.
2. **HigherGraphen layer (`94% → 99%` & stopping repeated fallback `rg` loops)**:
   - **Hub compression (`analyze_subgraph_in`)**: Extracts local dominators and
     prod-first cut-boundary callers directly on SQLite without loading the
     full space — compressing high-fanin hubs like `Id::new` (`558+` callers)
     by **82.3%** beyond raw `impact` (`~7,043 → ~1,250 tok`, including minimal
     test selection and abstract interpretation).
   - **Budgeted hierarchical projection with explicit `loss_metrics` (`project_budgeted_in`)**:
     Zooms natively across `crates` (`~256 tok`, 100% coverage of 18 crates),
     `files` (`~820 tok`), and `symbols` (`~727 tok`) within an explicit item
     budget while reporting coverage ratio and omitted count.
   - **Explicit ambiguity + direct verification + minimal tests + persistent memory (`Obstruction`, `ModelChecker`, `WeightedCoverageSelector`, `hg_accepted_resolutions`)**:
     Surfaces unresolved and ambiguous edges instead of silently hiding gaps,
     answers reachability and ordering invariants directly (`~92 tok`), selects
     monotonic distance-tiered minimal test sets with adaptive deepening
     (`diff-impact`), and persists confirmed edge resolutions across syncs,
     turns, and subagents so the same verification work is never repeated.
3. **Benchmark scope (honest caveat)**: Even after adding a 120-line target-file
   read for editing to both arms, the net task-level reduction is **~71.4%
   (3.5x)**. For trivial single-file symbol lookups where the location is
   already known, `rg` alone is already sufficient.

### Indexing, Storage & Sync Latency

| Operation / Metric | Value (`v0.7.0`) | vs `v0.6.0` / `v0.5.2` |
| --- | ---: | ---: |
| SQLite index size (346 files, 8,236 defined, 31,881 incidences, Schema v3 + 2-cells + `symbol_metrics`) | **16.23 MB** | +1.95 MB (new 2-cells & caches) / **-76.4%** vs 68.91 MB |
| Cold full `index` (parallel parsing + atomic `SpacePatch` on `SqliteSpaceStore`) | **~3.37 s** | +12% (2-cells + `symbol_metrics`) |
| Incremental no-op `sync` (SHA-256 fast-path, median of 5 runs) | **~9.95 ms** | ~flat |
| MCP `tools/list` schema overhead (20 tools) | **~2,324 tok** | +433 tok (+3 new math tools) |

### Warm MCP Query Latency

Median of 5 runs over a single warm stdio MCP session (`v0.7.0`, including live
disk reads for verbatim symbol snippets and VOI inline call-site snippets):

| Tool | Time | vs `v0.6.0` |
| --- | ---: | ---: |
| `codegraph_outline` (`store/patch.rs`) | ~0.08 ms | ~flat |
| `codegraph_topology` (`zset`) | **~0.36 ms** (~108 tok) | new |
| `codegraph_topology` (`hodge` / `sheaf` / `homology`) | **0.73–0.97 ms** (13–42 tok) | new |
| `codegraph_overview` (`level: symbols`, `budget: 25`, `symbol_metrics`) | **~2.79 ms** | **-98.6%** (**69.7× faster**) |
| `codegraph_brief` (`apply_patch`, `depth: 2`) | ~3.62 ms | ~flat |
| `codegraph_scenario` (`what-if` DPO dangling check) | **~3.86 ms** (~741 tok) | new |
| `codegraph_search` (`apply_patch`) | ~4.99 ms | ~flat |
| `codegraph_path` (`run_architecture_input_lift -> Id::new`) | ~12.46 ms | ~flat |
| `codegraph_topology` (`mdl`, ratio `0.78`, `173.0 → 135.0 bits`) | **~14.78 ms** (~156 tok) | new |
| `codegraph_verify` (`ModelChecker`, `run_architecture_input_lift -> Id::new`) | ~19.63 ms | ~flat |
| `codegraph_topology` (`fca`) | **~20.33 ms** (~27 tok) | new |
| `codegraph_overview` (`level: crates`, `budget: 25`) | ~22.50 ms | ~flat |
| `codegraph_overview` (`level: files`, `budget: 25`) | ~25.09 ms | ~flat |
| `codegraph_cut` (exact `s-t` intersection, untruncated) | ~31.55 ms | ~flat |
| `codegraph_impact` (`apply_patch`, `depth: 2`, batch VOI + inline snippet) | ~38.66 ms | ~flat |
| `codegraph_overview` (`seed: apply_patch`, `depth: 2`, Local PPR) | ~55.65 ms | ~flat |
| `codegraph_audit` (`IncidenceConsistencyEngine` + Hodge/FCA/Sheaf/order) | ~65.30 ms (~323 tok) | +math summary |
| `codegraph_impact` (`Id::new`, `depth: 2`, `--summary`) | ~80.37 ms | ~flat |
| `codegraph_diff_impact` (`HEAD~1`, `depth: 3`, Local PPR + Why + Pareto) | ~103.37 ms | +math signals |

### Real AI Agent A/B Benchmark (Claude Code)

Single-call microbenchmarks (above) measure raw exploration output; to measure
end-to-end session savings honestly, we ran **Claude Code** (`claude-opus-5-6`,
`claude -p --output-format stream-json --strict-mcp-config`, read-only tools)
on [`CAPHTECH/higher-graphen`](https://github.com/CAPHTECH/higher-graphen)
across 3 multi-file engineering tasks comparing **Baseline** (`Read`/`Grep`/`Glob`/`Bash`,
no MCP servers) vs **`codegraphen v0.7.0` MCP** (20 tools, `~2,324 tok` schema):

| Task | Arm | Turns | Tools | Wall Time | API Cost | Total Tokens | Delta (Tok / Cost) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| T1: `apply_patch` impact + minimal tests | Baseline | 12 | 11 | 45.29 s | $0.6741 | 410,172 | — |
| T1: `apply_patch` impact + minimal tests | `codegraphen` | 12 | 11 | **35.33 s** | **$0.5816** | **302,957** | **-26.1% / -13.7%** |
| T2: `arch_lift -> Id::new` exact path + cut | Baseline | 7 | 6 | 23.91 s | $0.3711 | 167,886 | — |
| T2: `arch_lift -> Id::new` exact path + cut | `codegraphen` | 11 | 10 | 37.96 s | $0.5321 | 354,014 | +110.9% / +43.4% |
| T3: Commit `5605421` blast radius + tests | Baseline | 15 | 14 | 95.43 s | $1.0003 | 545,954 | — |
| T3: Commit `5605421` blast radius + tests | `codegraphen` | **11** | **10** | **70.28 s** | **$0.7791** | **319,677** | **-41.4% / -22.1%** |
| **Total (3 tasks)** | **Baseline** | **34** | **31** | **164.63 s** | **$2.0455** | **1,124,012** | — |
| **Total (3 tasks)** | **`codegraphen`** | **34** | **31** | **143.57 s** | **$1.8928** | **976,648** | **-13.1% / -7.5%** |

> Notes: `Total Tokens = input + cache_creation + cache_read + output`. With Local PPR ranking, `WhyProvenance` witness chains, and submodular/Pareto minimal tests in `v0.7.0`, **T3** flipped from `+3.1%` (`v0.6.0`) to **`-41.4% tokens / -22.1% API cost / -26.4% wall / -4 turns`**. Single-run per task — T2 showed high variance (`v0.6.0` measured `-55.7% tok / -48.8% cost` on T2 vs baseline completing in 7 turns here). Treat exact percentages as directional.

### Minimal Test Selection (`diff-impact`)

Measured on commit `0483988` (`HEAD~1`: 13 files, 89 changed production
symbols) and hub `Id::new`. Because `v0.5.2` builds an in-memory reverse
adjacency map once and runs monotonic distance tiers with adaptive deepening:

| Target | `--depth` | Median Latency | Minimal Tests | Test Reduction | `[changed]` Selected | Tokens |
| --- | ---: | ---: | --- | ---: | ---: | ---: |
| `HEAD~1` (89 targets) | `3` (`auto-depth<=12`) | ~418 ms | **11 / 78** (targets 84/89) | **85.9%** | First 7 tests | ~4,040 tok |
| `HEAD~1` (89 targets) | `10` (`auto-depth<=12`) | ~522 ms | **11 / 78** (targets 84/89) | **85.9%** | First 7 tests | ~4,572 tok |
| `HEAD~1` (89 targets) | `15` (`depth<=15`) | ~523 ms | **11 / 78** (targets 84/89) | **85.9%** | First 7 tests | ~4,571 tok |
| `Id::new` (1 hub target) | `3` (`depth<=6`) | ~596 ms | **12 / 253** (targets 1/1) | **95.3%** | — | ~3,411 tok |
| `Id::new` (1 hub target) | `10` (`depth<=10`) | ~595 ms | **12 / 253** (targets 1/1) | **95.3%** | — | ~3,991 tok |
| `Id::new` (1 hub target) | `15` (`depth<=15`) | ~587 ms | **12 / 253** (targets 1/1) | **95.3%** | — | ~3,991 tok |

Raising `--depth` from `3 → 15` selected the **exact same 11 tests** on
`HEAD~1` (never displacing `[changed]` or close `d1` tests with distant
catch-all tests) with nearly flat latency.

## Install

### Prebuilt Binary (Recommended, No Rust / `cargo` Required)

Linux (`x86_64`, `aarch64`) and macOS (`arm64`, `x86_64`):

```sh
curl -fsSL https://raw.githubusercontent.com/CAPHTECH/codegraphen/main/install.sh | sh
```

The installer downloads the matching archive from GitHub Releases, verifies its
SHA-256 checksum against `SHA256SUMS.txt`, and installs into `~/.local/bin`
(override with `CODEGRAPHEN_INSTALL_DIR` and `CODEGRAPHEN_VERSION`). Windows
(`x86_64-pc-windows-msvc`) `.zip` archives are also attached to every release.

### `cargo-binstall` (Optional — Requires [`cargo-binstall`](https://github.com/cargo-bins/cargo-binstall))

Requires the third-party `cargo-binstall` subcommand to be installed separately
(if you see `no such command: binstall`, use the `install.sh` command above
instead).

```sh
cargo binstall codegraphen
```

### Build from Source

```sh
# From crates.io
cargo install codegraphen

# From GitHub
cargo install --git https://github.com/CAPHTECH/codegraphen --tag v0.6.0
```

## Upgrading

1. **Upgrade the binary**

   ```sh
   # Prebuilt binary (recommended; no Rust/cargo required; pass CODEGRAPHEN_INSTALL_DIR=~/.cargo/bin if replacing a cargo-installed binary)
   curl -fsSL https://raw.githubusercontent.com/CAPHTECH/codegraphen/main/install.sh | sh

   # Or via cargo-binstall (only if cargo-binstall is installed)
   cargo binstall codegraphen

   # Or rebuild from source
   cargo install codegraphen --locked --force
   ```

2. **Restart MCP sessions**
   Existing MCP and hook configurations that point to `codegraphen` do not need
   changes. Start a new agent session or restart the MCP server so newly added
   tools become visible.

3. **Automatic index rebuild & migration**
   `codegraphen` stores an `extractor_version` in `hg_meta` inside
   `.codegraphen/index.db`. Whenever a release changes AST extraction, symbol
   IDs, edge semantics, or storage schema (including upgrading from v0.3.0 to
   v0.4.0's `higher-graphen-store-sqlite 0.10.0` schema v2 compression and
   `.gitignore`/dot-directory filtering), the next `sync`, `mcp --auto-sync`,
   or `hook` call automatically performs a transactional rebuild — no manual
   `rm -rf .codegraphen` is required. Strict parse failures preserve the prior
   index and version until the broken file is fixed. (Git worktrees skip
   seeding from a stale main-worktree DB and rebuild cleanly.)

4. **Update agent instructions (when new tools are added)**
   Refresh the `codegraphen` section in `CLAUDE.md`, `AGENTS.md`, or your
   editor rules so agents know to use newer tools such as `codegraph_overview`,
   `codegraph_impact` (with `summary` / `max_callers`), `codegraph_resolve`,
   `codegraph_verify`, and `codegraph_audit`.

## Build

```sh
cargo build --release
```

## Storage Layout, Exclusions & Concurrency

By default, `codegraphen` stores its SQLite index at `<repo>/.codegraphen/index.db`
and automatically writes `.codegraphen/.gitignore` containing `*` so local index
artifacts stay untracked even if a repository forgets to add `.codegraphen/` to
its root `.gitignore`. Override the location anytime with `--db <path>`.

Multiple agents and subagents can share the same repository concurrently:
SQLite runs in WAL mode with `BEGIN IMMEDIATE` transactions and a 15-second
`busy_timeout`, opening initialized indexes and no-op `--auto-sync` checks take
a zero-write lock-free read-only fast path, and mutating syncs/rebuilds
serialize via an advisory `<db_path>.sync.lock` file with double-checked
locking. Linked git worktrees continue to use isolated per-worktree indexes.

File discovery respects `.gitignore` rules (including nested `.gitignore` and
`.git/info/exclude`) and automatically skips hidden dot-directories (such as
`.git/`, `.codegraphen/`, `.codex/`, `.claude/`, `.gemini/`, `.venv/`) and
common build output folders (`target/`, `node_modules/`, `dist/`, `build/`).

## CLI Usage

```sh
# Index or incrementally sync a repository (writes <repo>/.codegraphen/index.db)
codegraphen index /path/to/repo
codegraphen sync /path/to/repo

# Strict parse-error handling is the default (fails without advancing watermarks).
# Pass --lenient to skip files with syntax/UTF-8 errors and report warnings:
codegraphen sync --lenient /path/to/repo

# Query commands (pass --repo <path> or --db <path> outside the repo root)
codegraphen --repo /path/to/repo overview --level crates --budget 25
codegraphen --repo /path/to/repo overview --level files --budget 25
codegraphen --repo /path/to/repo overview --seed InMemorySpaceStore::apply_patch --depth 2 --budget 25 --signatures
codegraphen --repo /path/to/repo diff-impact --git-diff
codegraphen --repo /path/to/repo diff-impact --targets CompletionReviewRequest::new,run_architecture_input_lift
codegraphen --repo /path/to/repo cut architecture_input_lift_json Id::new
codegraphen --repo /path/to/repo search apply_patch
codegraphen --repo /path/to/repo search apply_patch --context spec
codegraphen --repo /path/to/repo outline store/patch.rs --signatures
codegraphen --repo /path/to/repo context InMemorySpaceStore::apply_patch
codegraphen --repo /path/to/repo context apply_patch insert_cell --signatures
codegraphen --repo /path/to/repo brief validate_cell_references --depth 3
codegraphen --repo /path/to/repo impact InMemorySpaceStore::apply_patch --depth 2
codegraphen --repo /path/to/repo impact Id::new --depth 2 --summary
codegraphen --repo /path/to/repo impact Id::new --depth 2 --tests-minimal
codegraphen --repo /path/to/repo impact Id::new --depth 2 --max-callers 30
codegraphen --repo /path/to/repo resolve --from run --target A::validate --notes "confirmed concrete dispatch"
codegraphen --repo /path/to/repo resolutions
codegraphen --repo /path/to/repo unresolve --from run --target A::validate
codegraphen --repo /path/to/repo verify --from run_architecture_input_lift --target InMemorySpaceStore::insert_cell
codegraphen --repo /path/to/repo audit --check-test-coverage
codegraphen --repo /path/to/repo callers validate_cell_references --depth 3
codegraphen --repo /path/to/repo callees run_architecture_input_lift --depth 3
codegraphen --repo /path/to/repo path run_architecture_input_lift InMemorySpaceStore::insert_cell
codegraphen --repo /path/to/repo cycles --relation calls --max-cycles 10
codegraphen --repo /path/to/repo stats
```

### Indexing Specification & DSL Files (`.md`, `.xry`, `.fsl`, ...)

Markdown (`.md`) and `.xry` specs are indexed into `context:spec` by default and
linked to matching code symbols via soft `corresponds_to` edges (without
polluting the `calls` graph). Add custom DSL extensions via `.codegraphen.toml`
at the repository root or `--spec-ext`:

```toml
[spec]
extensions = ["md", "xry", "fsl"]

[[invariants]]
id = "no-domain-to-infra"
kind = "forbidden"        # forbidden | always_before | acyclic
from = "src/domain"
to = "src/infra"
severity = "high"
max_depth = 8
```

```sh
codegraphen sync --spec-ext fsl /path/to/repo
```

Add `--json` to any command for structured JSON output.

## MCP Server (stdio)

```json
{
  "mcpServers": {
    "codegraphen": {
      "command": "/path/to/codegraphen/target/release/codegraphen",
      "args": ["mcp", "--repo", "/path/to/repo", "--auto-sync"]
    }
  }
}
```

With `--auto-sync`, read tools run a fast SHA-256 incremental check (~5 ms on
no-op) before querying so results reflect working-tree edits automatically.
Add `--lenient` to skip files with syntax or UTF-8 errors during `--auto-sync`
and as the default for `codegraph_sync` (which also accepts a per-call
`lenient: true|false` argument).

## Git Worktrees & Agent Hooks

Each git worktree maintains its own isolated `<worktree>/.codegraphen/index.db`:

- **Automatic seeding**: On the first sync of a newly created linked git worktree,
  `codegraphen` safely snapshots the main worktree's `.codegraphen/index.db` via
  SQLite `VACUUM INTO` (WAL-safe) and only re-parses files that differ from `main`.
- **CLI auto-discovery**: When `--repo` and `--db` are omitted, CLI commands walk
  up from the current directory to the enclosing `.git` directory or worktree `.git` file.
- **MCP dynamic routing**: Every MCP tool accepts an optional `repo` argument
  (root or any subdirectory of a worktree), keeping a separate warm SQLite connection
  per worktree so `main`'s index is never polluted.
- **Built-in lifecycle hook**: `codegraphen hook --lenient` reads Antigravity /
  Claude Code hook JSON from `stdin`, resolves the edited file's worktree root,
  syncs that worktree's index, and always outputs `{}` (fail-open).

```json
{
  "codegraphen-sync": {
    "SessionStart": [
      {
        "type": "command",
        "command": "codegraphen hook --lenient",
        "timeout": 30
      }
    ],
    "PostToolUse": [
      {
        "matcher": "edit_file|write_file",
        "hooks": [
          {
            "type": "command",
            "command": "codegraphen hook --lenient",
            "timeout": 15
          }
        ]
      }
    ]
  }
}
```

## Agent Instructions (AGENTS.md / CLAUDE.md)

Add the following snippet to your repository's `AGENTS.md` or `CLAUDE.md` so AI
coding agents prefer `codegraphen` over broad `rg` scans and full-file reads:

````markdown
## Code Navigation (`codegraphen`)

Prefer `codegraphen` (MCP tools or CLI) over `rg` + reading entire files —
especially **before design and before editing** so you scope architectural
dependencies and blast radius early with minimal tokens:

- **Explore architecture first**: use `codegraph_overview` (`budget: 25`, optional `seed` + `depth` + `signatures_only`) to get a budgeted map of key hub/boundary symbols with explicit coverage & information-loss metrics.
- **Locate**: use `codegraph_search` (with optional `context: "code" | "test" | "spec"`) / `codegraph_outline` (with `signatures_only: true` / `--signatures`) before opening files.
- **Inspect**: use `codegraph_brief` or `codegraph_context` (`signatures_only: true` for broad surveys) to read exact snippets alongside immediate callers and callees.
- **Change impact before editing**: use `codegraph_impact` (`summary: true` or `max_callers: 30` for high-fanin hub symbols) — it returns definite prod callers, definite test callers (including macro calls), dominator/boundary summaries on hubs, non-definite candidates (`possible_calls`, `references`, `trait_dispatch`), linked spec/doc sections, and HigherGraphen `Obstruction`s (`status: closed | open_with_obstructions`).
- **Confirm ambiguous calls**: when you verify a non-definite call edge, persist it with `codegraph_resolve` (`action: "accept" | "remove" | "list"`) so obstructions clear immediately and survive subsequent syncs.
- **Verify & audit**: use `codegraph_verify` (reachability / `always_before` invariants via `ModelChecker`), `codegraph_cycles`, and `codegraph_audit` (`IncidenceConsistencyEngine`).
- **Git worktrees & repos**: pass `repo: "<repo_or_worktree_path>"` to MCP tools when the target is a different repository or linked git worktree (or run the CLI inside that worktree) so queries hit its isolated `.codegraphen/index.db`.
- **Fallback**: when `codegraph_impact` reports `open_with_obstructions`, inspect the listed candidates/obstructions (or use targeted `rg` for unindexed extensions); read files directly only for non-code files or exact surrounding edit context.
````

## License

Licensed under the Apache License 2.0. See [LICENSE](LICENSE) and
[NOTICE](NOTICE).

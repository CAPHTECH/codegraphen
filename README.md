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
| Java | `.java` |
| C | `.c`, `.h` |
| C++ | `.cpp`, `.cc`, `.cxx`, `.hpp`, `.hh`, `.hxx` |
| C# | `.cs` |
| Elixir | `.ex`, `.exs` |

Cross-file call resolution is isolated by language family (e.g., `.tsx` resolves
`.ts` and `.js`, `.h` headers resolve cleanly across C and C++, while unrelated
language families do not cross-link).

### Hybrid On-Demand LSP Disambiguation

When static AST analysis leaves ambiguous `possible_calls` edges, run an
ephemeral stdio LSP server on demand (no daemon required) to verify and promote
confirmed targets (`source_kind: custom:lsp`, strictly
`ReviewStatus::Unreviewed`, atomically clearing redundant `possible_calls`):

```sh
# Auto-detect installed LSP server per language family
# (rust-analyzer, basedpyright-langserver/pyright-langserver,
#  typescript-language-server, gopls, clangd, jdtls, etc.)
codegraphen evidence --action lsp-resolve [--target <SYMBOL>]

# Or specify an explicit LSP command (bare known names auto-append --stdio where required)
codegraphen evidence --action lsp-resolve --lsp-cmd "rust-analyzer"
```

Only definitions resolving strictly **outside** `repo_root` are treated as
external and allowed to refute `possible_calls` candidates; definitions under
`repo_root` (including `.venv/` or `node_modules/`, which may contain a copy of
the repository's own package) never auto-refute in-repo candidates. Note: live
LSP integration testing currently covers `rust-analyzer` only; non-Rust servers
are exercised via mock stdio LSP tests and command/family discovery checks.

### Contract Drift, Boundary, Dynamic Evidence & Assurance Summary

- **Symbol-scoped drift hashing (`target_symbol_sha256`)**: `xiryu` evidence
  records a normalized symbol-body hash alongside the file-level
  `target_code_sha256` — subtracting `tree-sitter` comment spans while
  preserving every non-comment byte (including all string/literal contents)
  verbatim, and failing closed to whole-file `target_code_sha256` on parse
  errors or extensions without a `tree-sitter` grammar — reducing false drift
  alerts from unrelated edits while still detecting real changes to anchored
  symbols.
- **SQL & Config boundary extraction**: Static extraction indexes database table
  and configuration/environment boundary contracts (`boundary:db:*`,
  `boundary:config:*`) to surface cross-boundary dependencies in impact and
  contract queries.
- **Dynamic evidence & zero-config auto-discovery**: Ingest runtime coverage
  and formal witnesses via `codegraphen evidence --action ingest --format
  lcov|trace|xiryu|scip --path <FILE>`, or simply place `.codegraphen/index.scip`,
  `.codegraphen/evidence/*.json`, `lcov.info`, or `.codegraphen/trace.jsonl` in
  the repository and run `codegraphen sync` (`ReviewStatus::Unreviewed` is always
  preserved; disable via `[sync]\nauto_discover = false` in `.codegraphen.toml`).
- **CI / gate flags**: `verify --fail-on-unsafe` (exits non-zero on `unsafe`,
  `violated`, or `unknown`), `cycles --fail-on-cycles`, and
  `audit --fail-on-layer-violation` (while `sync --repo <PATH>` matches global
  `--repo` conventions). `verify` accepts multi-cell selectors (`crate:<name>`,
  `context:*`, path prefixes, `boundary:config:`, `boundary:db:`, `unresolved:*`,
  and canonicalized stdlib side-effect sinks like `std::fs::`, `std::env::var`,
  `std::time::SystemTime::now`, `Command::new`).
- **Assurance tier summary**: `codegraphen evidence --action summary` (and
  `codegraphen audit` when evidence records exist) reports per-symbol
  assurance tiers across formal proofs, bounded checks, dynamic/coverage hits,
  unit-tested symbols, and unverified symbols, gated by freshness and violation
  checks.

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

| Operation / Metric | Value (`v0.10.0`) | vs `v0.8.0` / `v0.5.2` |
| --- | ---: | ---: |
| SQLite index size (357 files, 6,637 defined, 32,392 incidences, Schema v3 + `dbsp_test_reach` int PKs) | **17.41 MB** | +0.98 MB / **-74.7%** vs 68.91 MB |
| Cold full `index` (parallel parsing + atomic `SpacePatch` + `dbsp_test_reach`) | **~3.69 s** | +0.17 s |
| Incremental no-op `sync` (SHA-256 fast-path) | **~11.99 ms** | ~flat |
| MCP `tools/list` schema — `--preset core` (6 tools) / `--preset full` (20 tools) | **~731 tok** / ~2,419 tok | **-69.8%** schema overhead |

### CLI & Math Kernel Latency (`v0.10.0`)

Measured with `--release` on [`CAPHTECH/higher-graphen`](https://github.com/CAPHTECH/higher-graphen)
(`357` indexed files, `6,637` defined symbols, `32,392` incidences):

| Command / Mode | Time | Notes |
| --- | ---: | --- |
| `impact apply_patch_conn --summary --tests-minimal` | **~57.69 ms** | 2-hop E-Graph `equiv class` (`SpaceWriter::apply_space_patch`) + `cargo test` cmd |
| `cut run_architecture_input_lift Id::new` | **~62.25 ms** | 6-path `condensed dag` + `to callers in cone` + 3 `cut defs` |
| `path run_architecture_input_lift Id::new` | **~71.41 ms** | basename-qualified (`architecture.rs:643`) + `min_cut` + `indirect_in_cone` |
| `diff-impact --git-diff HEAD~1 --depth 3` | **~133.42 ms** | 74 targets / 6 files + `impacted crates` + `contract_deltas` |
| `diff-impact --commit 5605421 --summary` | **~415.18 ms** | **`4,567 chars`** (-70.3% vs `15,384 chars`) + commit summary + symbol deltas |
| `topology` (`zset` / `hodge` / `homology` / `mdl` / `cochange` / `dowker` / `sheaf` / `dbsp` / `egraph` / `fca`) | **2.45–26.67 ms** | unchanged from `v0.8.0` |

### Real AI Agent A/B Benchmark (Claude Code)

Single-call microbenchmarks (above) measure raw exploration output; to measure
end-to-end session savings honestly, we ran **Claude Code** (`claude-opus-5-6`,
`claude -p --output-format stream-json --strict-mcp-config`, read-only tools)
on [`CAPHTECH/higher-graphen`](https://github.com/CAPHTECH/higher-graphen)
across 3 multi-file engineering tasks comparing **Baseline** (`Read`/`Grep`/`Glob`/`Bash`,
no MCP servers) vs **`codegraphen v0.10.0` MCP (`--preset core`, 6 tools, `~731 tok`)**:

| Task | Arm | Turns | Tools | Wall Time | API Cost | Total Tokens | Delta (Tok / Wall / Cost) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | --- |
| T1: `apply_patch` impact + minimal tests | Baseline | 9 | 8 | 35.11 s | $0.4218 | 253,205 | — |
| T1: `apply_patch` impact + minimal tests | `codegraphen` | 11 | 10 | **32.95 s** | $0.5782 | **248,092** | **-2.0% / -6.2%** / +37.1% |
| T2: `arch_lift -> Id::new` exact path + cut | Baseline | 7 | 6 | 33.18 s | $0.3535 | 292,307 | — |
| T2: `arch_lift -> Id::new` exact path + cut | `codegraphen` | 8 | 7 | 38.15 s | $0.3903 | **204,145** | **-30.2%** / +15.0% / +10.4% |
| T3: Commit `5605421` blast radius + tests | Baseline | 17 | 16 | 99.35 s | $0.8159 | 501,388 | — |
| T3: Commit `5605421` blast radius + tests | `codegraphen` | **15** | **14** | **67.11 s** | **$0.7115** | **341,702** | **-31.8% / -32.5% / -12.8%** |
| **Total (3 tasks)** | **Baseline** | **33** | **30** | **167.64 s** | **$1.5912** | **1,046,900** | — |
| **Total (3 tasks)** | **`codegraphen`** | **34** | **31** | **138.21 s** | **$1.6800** | **793,939** | **-24.2% / -17.6%** / +5.6% |

> Progression on the `codegraphen` arm (total tokens across T1+T2+T3): `v0.8.0` `1,116,669` → `v0.7.0` `976,648` → `v0.9.0` `878,090` → **`v0.10.0` (`--preset core`) `793,939 tok` (-28.9% vs `v0.8.0`)**. T3 (`diff-impact --commit --summary`) cut tokens by **-31.8%**, wall time by **-32.5%**, API cost by **-12.8%**, and even beat baseline on `cache_creation` (`67,917` vs `68,276`). Single-run variance applies to API cost.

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
cargo install --git https://github.com/CAPHTECH/codegraphen --tag v0.13.0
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

   > **Upgrading from extractor `v14` → `v18`:** The automatic rebuild
   > resets LSP-promoted `calls` edges back to `possible_calls`. Re-run
   > `codegraphen evidence --action lsp-resolve` after upgrading if you rely on
   > LSP-disambiguated call edges.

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
Add `--preset core` to expose 6 compact unified tools (`~731 tok` schema,
**-69.8%** vs default `--preset full` 20 tools at `~2,419 tok`).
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
coding agents route structural questions to `codegraphen` and localized text
edits directly to `rg` / file reads (for MCP, start with `--preset core` to keep
tool-schema overhead to 6 unified tools / `~731 tok`):

````markdown
## Code Navigation (`codegraphen` vs `rg` / Direct Reads)

Route by task shape rather than calling `codegraphen` unconditionally:

- **Use `rg` / direct file reads directly** when:
  - Target files or symbols are already named for a localized edit (do **not** run `overview` / `brief` first on already-known files).
  - Searching literal strings, comments, error messages, config keys, or non-code files.
  - Reading exact lines around an edit before making a patch.
- **Use `codegraphen` first** (MCP `--preset core` or CLI) when:
  - Exploring an unfamiliar codebase or subsystem.
  - Tracing transitive callers/callees or cross-module / cross-repo change impact.
  - Selecting minimal tests for a commit or working-tree diff.
  - Diagnosing architecture (dependency cycles, `--path` slice audits, `topology curvature` / `tropical`, `verify`, `xiryu` drift).

| Need | First Tool to Call |
| --- | --- |
| Localized edit on named file/symbol, literal string / config / error search | `rg` / direct file read (skip `overview` / `brief`) |
| Unfamiliar repo / subsystem map | `codegraph_overview` (`level: "crates" \| "files" \| "symbols"`, `budget: 25`) |
| Symbol / file lookup (when file is unknown) | `codegraph_search` / `codegraph_outline` (`signatures_only: true`) / `codegraph_brief` |
| Transitive impact & minimal tests for a symbol | `codegraph_impact` (`summary: true`, `tests_minimal: true`) — returns `equiv class`, `run: cargo test ...`, `downstream repos`, `SoundnessCertificate` |
| Call path & bottleneck proof | `codegraph_path` + `codegraph_cut` — returns basename-qualified paths, `condensed dag`, and `indirect_in_cone` |
| Blast radius & minimal tests for a commit / diff | `codegraph_diff_impact` (`commit: "<SHA>"` or `git_diff: ""`) — returns `file deltas`, `impacted crates`, `contract deltas`, `run: cargo test ...` |
| Architecture / invariant / drift checks | `codegraph_resolve` (`action: "accept"`) / `codegraph_verify` / `codegraph_audit` (`--path` slices) / `topology curvature` & `tropical` / `xiryu` drift |

- **MCP preset**: prefer `codegraphen mcp --preset core --auto-sync` (`6` unified tools, `~731 tok`) unless you specifically need all `20` tools in `--preset full`.
- **Git worktrees & linked repos**: sibling/path-dependency repos with an initialized `.codegraphen/index.db` are auto-discovered (git worktrees of the same repo are excluded; disable via `[federation]\nauto_discover = false` in `.codegraphen.toml`). You can also pass `repo: "<path>"`, configure `[federation] linked_repos = ["../other"]`, or pass `linked_repos` on `codegraph_impact` / `codegraph_diff_impact`.
- **Fallback**: when `codegraph_impact` reports `open_with_obstructions`, inspect the listed candidates/obstructions (or use targeted `rg` for unindexed extensions).
````

## Known Limitations (CI Gates)

- **Parameter-typed stdlib handles**: method calls on a `File` (or similar I/O handle) received via function parameter (e.g. `f.write_all(...)`) may not carry a receiver type hint in tree-sitter-only mode and are not guaranteed to be flagged as `std::fs::` / `std::io::` sinks.
- **Function-pointer references**: higher-order calls passing a sink function as a value (e.g. `.map(std::fs::read)`) are not followed by call-graph `verify` (unresolved `references` edges are discarded for stdlib targets).
- **Third-party HTTP/I/O clients**: non-stdlib crates such as `reqwest` (e.g. `use reqwest::Client;` / `reqwest::get`) are not canonicalized into the built-in stdlib sink allowlist; target them explicitly (e.g. `reqwest::get` or `unresolved:calls:...`).
- **Custom types shadowing stdlib names**: when a repository defines a type with the same name as a pure stdlib type (e.g. `Path::new`, `HashMap::new`) behind a glob import or in the same file and adds its method later, incremental `sync` may miss the newly added edge until a fresh rebuild.
- **Stale index detection**: read-only gate commands (`verify`, `cycles`, `audit`) check that the index DB exists, not whether source files have changed since the last `codegraphen sync`. Always run `codegraphen sync` before gates in CI.

## License

Licensed under the Apache License 2.0. See [LICENSE](LICENSE) and
[NOTICE](NOTICE).

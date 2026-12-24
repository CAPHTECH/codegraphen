# codegraphen

Incremental multi-language code graph indexer, query CLI, and stdio MCP server
built on [HigherGraphen](https://github.com/CAPHTECH/higher-graphen) — designed
to cut AI coding agent context-window token consumption by **84%–97%** during
code exploration and impact scoping (and **~72%** end-to-end when including
target-file reads for editing) compared to a realistic `rg` + windowed-read
workflow, while keeping queries in the single-digit millisecond range.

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
context. Token measurements below were collected with `v0.4.2` (`--release` on
Linux, backed by [`higher-graphen-store-sqlite`](https://crates.io/crates/higher-graphen-store-sqlite)
`0.10.1`) on [`CAPHTECH/higher-graphen`](https://github.com/CAPHTECH/higher-graphen)
(`318` indexed files including `.rs`, `.md`, and `.xry` with `.gitignore` and
hidden dot-directories excluded; `6,186` defined symbols, `1,006` unresolved
stubs, `29,254` incidences). Storage/indexing/latency figures below were
measured on `v0.4.0` (`store-sqlite 0.10.0`). Exact figures depend on hardware
and repository size.

### AI Agent Token Consumption Reduction

Tokens are estimated as `ceil(chars / 4)` for `codegraphen` output versus a
realistic AI coding agent workflow without a code graph: `rg -n` plus targeted
50–90-line windowed reads around matching definitions and call sites (not
reading every matching file or the entire repository in full):

| Task | Realistic Baseline (`rg` + windowed reads) | `codegraphen` | Reduction |
| --- | ---: | ---: | ---: |
| File structure survey (`outline store/patch.rs --signatures`) | ~4,526 tok (reading 1 file, 561 lines) | ~426 tok | **90.6%** (10.6x) |
| Symbol context + 2-hop callers (`brief validate_cell_references --depth 2`) | ~4,438 tok (2-hop `rg` + 3 windowed reads) | ~475 tok | **89.3%** (9.3x) |
| Symbol survey (`brief validate_cell_references --depth 2 --signatures`) | ~4,438 tok (2-hop `rg` + 3 windowed reads) | ~260 tok | **94.1%** (17.1x) |
| Change impact incl. tests & specs (`impact apply_patch --depth 2`) | ~2,393 tok (`rg` + 3 windowed reads) | ~379 tok | **84.2%** (6.3x) |
| Hub-symbol impact summary (`impact Id::new --depth 2 --summary`, 558 callers) | ~2,815 tok (`rg -n Id::new` only) / ~7,043 tok (raw call graph) | ~313 tok | **88.9%** (9.0x) / **95.6%** (22.5x vs raw) |
| Budgeted repo overview (`overview --budget 25`) | ~19,049 tok (`Cargo.toml` + `.rs` tree + crate `lib.rs`) | ~646 tok | **96.6%** (29.5x) |
| Seeded neighborhood overview (`overview --seed apply_patch --depth 2 --budget 25`) | ~2,393 tok (`rg` + 3 windowed reads) | ~804 tok | **66.4%** (3.0x) |
| Multi-hop call path (`path run_architecture_input_lift insert_cell`) | ~2,019 tok (2 `rg` + 3 hop windows) | ~63 tok | **96.9%** (32.0x) |
| Reachability verification (`verify --from ... --target ...`) | ~2,019 tok (2 `rg` + 3 hop windows) | ~88 tok | **95.6%** (22.9x) |
| **Combined (4 core exploration tasks: outline + brief + impact + path)** | **~13,376 tok** | **~1,343 tok** (`~1,128` w/ `--signatures`) | **90.0%** (10.0x) / **91.6%** (11.9x) |
| **End-to-end investigate + edit (2-hop `brief` + 120-line target read in both arms)** | **~5,525 tok** | **~1,562 tok** | **71.7%** (3.5x) |

### Why it saves tokens (and what HigherGraphen adds)

1. **Base graph layer (`84–94%`)**: Returning exact symbol snippets (or
   signatures via `--signatures`), `file:line` locations, and file-grouped call
   relations instead of repeated `rg` outputs and surrounding code windows
   provides the foundational savings shared by pre-indexed call-graph stores.
2. **HigherGraphen layer (`94% → 97%` & stopping repeated fallback `rg` loops)**:
   - **Hub compression (`analyze_subgraph_in`)**: Extracts local dominators and
     cut-boundary callers directly on SQLite without loading the full space —
     compressing high-fanin hubs like `Id::new` (`558` callers) by an additional
     **95.6%** beyond raw `impact` (`~7,043 → ~313 tok`).
   - **Budgeted projection with explicit `loss_metrics` (`project_budgeted_in`)**:
     Selects the highest-priority hub and boundary symbols within an explicit
     item budget while reporting coverage ratio and omitted count, preventing
     agents from running extra `rg` scans out of uncertainty.
   - **Explicit ambiguity + direct verification + persistent memory (`Obstruction`, `ModelChecker`, `hg_accepted_resolutions`)**:
     Surfaces unresolved and ambiguous edges instead of silently hiding gaps,
     answers reachability and ordering invariants directly (`~88 tok`), and
     persists confirmed edge resolutions across syncs, turns, and subagents so
     the same verification work is never repeated.
3. **Benchmark scope (honest caveat)**: Even after adding a 120-line target-file
   read for editing to both arms, the net task-level reduction is **~71.7%
   (3.5x)**. For trivial single-file symbol lookups where the location is
   already known, `rg` alone is already sufficient.

### Indexing, Storage & Sync Latency

| Operation / Metric | Value |
| --- | ---: |
| SQLite index size (`higher-graphen-store-sqlite 0.10.0` schema v2) | 67.72 MB (`-9.1%` vs v0.3.0's 74.48 MB) |
| Cold full `index` (parallel parsing + atomic `SpacePatch` on `SqliteSpaceStore`) | ~2.25 s |
| Incremental no-op `sync` (SHA-256 fast-path, median of 3 runs) | ~9.2 ms |

### Warm MCP Query Latency

Median of 3 runs over a single warm stdio MCP session (confirming that token
savings add only milliseconds of latency):

| Tool | Time |
| --- | ---: |
| `codegraph_outline` | ~0.14 ms |
| `codegraph_brief` (`depth: 2`) | ~3.5 ms |
| `codegraph_search` | ~4.6 ms |
| `codegraph_impact` (`depth: 2` on `apply_patch`) | ~6.1 ms |
| `codegraph_path` (HigherGraphen `reachable_in` w/ batched frontier) | ~13.1 ms |
| `codegraph_verify` (HigherGraphen `ModelChecker` on `SqliteSpaceStore`) | ~28.7 ms |
| `codegraph_audit` (`IncidenceConsistencyEngine`) | ~33.9 ms |
| `codegraph_impact` (`depth: 2`, `--summary` on 558-caller hub `Id::new`) | ~39.2 ms |
| `codegraph_overview` (`seed: apply_patch`, `depth: 2`, `budget: 25`) | ~64.6 ms |
| `codegraph_overview` (whole-space `budget: 25`) | ~152 ms |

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
cargo install --git https://github.com/CAPHTECH/codegraphen --tag v0.5.0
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

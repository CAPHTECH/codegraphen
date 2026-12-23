# codegraphen

Incremental multi-language code graph indexer, query CLI, and stdio MCP server
built on [HigherGraphen](https://github.com/CAPHTECH/higher-graphen) — designed
to cut AI coding agent context-window token consumption by **90%–99%** compared
to `rg` + full-file reads, while keeping queries in the single-digit millisecond range.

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
context. All measurements below were collected with `v0.2.1` (`--release` on
Linux) on [`CAPHTECH/higher-graphen`](https://github.com/CAPHTECH/higher-graphen)
(`306` files including `.rs`, `.md`, and `.xry`; `5,790` defined symbols,
`747` unresolved stubs, `27,424` incidences). Exact figures depend on hardware
and repository size.

### AI Agent Token Consumption Reduction

Tokens are estimated as `ceil(chars / 4)` for `codegraphen` output versus a
baseline of running `rg -n` and reading the matching source, test, and spec
files in full:

| Task | Baseline (`rg` + files) | `codegraphen` | Reduction |
| --- | ---: | ---: | ---: |
| File structure survey (`outline --signatures` on `patch.rs`) | ~4,526 tok (1 file) | ~426 tok | **90.6%** (10.6x) |
| Symbol context + 2-hop callers (`brief validate_cell_references`) | ~9,758 tok (`rg` + 2 files) | ~492 tok | **95.0%** (19.8x) |
| Symbol survey (`brief --signatures validate_cell_references`) | ~9,758 tok (`rg` + 2 files) | ~277 tok | **97.2%** (35.2x) |
| Change impact incl. tests & specs (`impact apply_patch --depth 2`) | ~13,299 tok (`rg` + 4 files) | ~258 tok | **98.1%** (51.5x) |
| Multi-hop call path (`path run_architecture_input_lift insert_cell`) | ~14,594 tok (`rg` + 2 files) | ~63 tok | **99.6%** (231.7x) |
| Reachability verification (`verify --from ... --target ...`) | ~14,594 tok (`rg` + 2 files) | ~88 tok | **99.4%** (165.8x) |
| **Combined (4 independent tasks: outline + brief + impact + path)** | **~42,177 tok** | **~1,239 tok** (`~1,024` w/ `--signatures`) | **97.1%** (34.0x) / **97.6%** (41.2x) |

Outputs stay compact without sacrificing recall because `codegraphen` returns
exact symbol snippets (or signatures only via `--signatures`), elides repeated
same-file paths, groups multi-hop callers by file, and bundles production
callers, test callers (including macro calls), linked specs, and HigherGraphen
obstructions into a single `impact` response instead of dumping full files.

### Indexing & Sync Latency

| Operation | Time |
| --- | ---: |
| Cold full `index` (parallel parsing + atomic `SpacePatch` + SQLite commit) | ~725 ms |
| Incremental no-op `sync` (SHA-256 fast-path, median of 3 runs) | ~6.5 ms |

### Warm MCP Query Latency

Median of 3 runs over a single warm stdio MCP session (confirming that token
savings add only milliseconds of latency):

| Tool | Time |
| --- | ---: |
| `codegraph_outline` | ~0.1 ms |
| `codegraph_impact` (`depth: 2`) | ~3.4 ms |
| `codegraph_brief` (`depth: 2`) | ~3.6 ms |
| `codegraph_search` | ~4.4 ms |
| `codegraph_path` (bidirectional SQLite BFS) | ~6.8 ms |
| `codegraph_audit` (`IncidenceConsistencyEngine`) | ~24 ms |
| `codegraph_verify` (`ModelChecker`) | ~116 ms |

## Install

```sh
# From crates.io
cargo install codegraphen

# From GitHub
cargo install --git https://github.com/CAPHTECH/codegraphen --tag v0.2.1
```

## Upgrading

1. **Upgrade the binary**

   ```sh
   cargo install codegraphen --locked --force
   ```

2. **Restart MCP sessions**
   Existing MCP and hook configurations that point to `codegraphen` (for
   example `~/.cargo/bin/codegraphen`) do not need changes. Start a new agent
   session or restart the MCP server so newly added tools become visible.

3. **Automatic index rebuild**
   `codegraphen` stores an `extractor_version` in `.codegraphen/index.db`.
   Whenever a release changes AST extraction, symbol IDs, edge semantics, or
   context mapping, the next `sync`, `mcp --auto-sync`, or `hook` call
   automatically performs a transactional full rebuild — no manual
   `rm -rf .codegraphen` is required. Strict parse failures preserve the prior
   index and version until the broken file is fixed. (Git worktrees skip
   seeding from a stale main-worktree DB and rebuild cleanly.)

4. **Update agent instructions (when new tools are added)**
   Refresh the `codegraphen` section in `CLAUDE.md`, `AGENTS.md`, or your
   editor rules so agents know to use newer tools such as `codegraph_impact`,
   `codegraph_verify`, and `codegraph_audit`.

## Build

```sh
cargo build --release
```

## Storage Layout

By default, `codegraphen` stores its SQLite index at `<repo>/.codegraphen/index.db`
and automatically writes `.codegraphen/.gitignore` containing `*` so local index
artifacts stay untracked even if a repository forgets to add `.codegraphen/` to
its root `.gitignore`. Override the location anytime with `--db <path>`.

## CLI Usage

```sh
# Index or incrementally sync a repository (writes <repo>/.codegraphen/index.db)
codegraphen index /path/to/repo
codegraphen sync /path/to/repo

# Strict parse-error handling is the default (fails without advancing watermarks).
# Pass --lenient to skip files with syntax/UTF-8 errors and report warnings:
codegraphen sync --lenient /path/to/repo

# Query commands (pass --repo <path> or --db <path> outside the repo root)
codegraphen --repo /path/to/repo search apply_patch
codegraphen --repo /path/to/repo search apply_patch --context spec
codegraphen --repo /path/to/repo outline store/patch.rs --signatures
codegraphen --repo /path/to/repo context InMemorySpaceStore::apply_patch
codegraphen --repo /path/to/repo context apply_patch insert_cell --signatures
codegraphen --repo /path/to/repo brief validate_cell_references --depth 3
codegraphen --repo /path/to/repo impact InMemorySpaceStore::apply_patch --depth 2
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

Prefer `codegraphen` (MCP tools or CLI) over `rg` + reading entire files when
locating definitions, assessing change impact, verifying call-graph invariants,
or exploring architecture:

- **Locate**: use `codegraph_search` (with optional `context: "code" | "test" | "spec"`) / `codegraph_outline` (with `signatures_only: true` / `--signatures`) before opening files.
- **Inspect**: use `codegraph_brief` or `codegraph_context` (`signatures_only: true` for broad surveys) to read exact snippets alongside immediate callers and callees.
- **Change impact**: use `codegraph_impact` before editing symbols — it returns definite prod callers, definite test callers (including macro calls), non-definite candidates (`possible_calls`, `references`, `trait_dispatch`), linked spec/doc sections, and HigherGraphen `Obstruction`s (`status: closed | open_with_obstructions`).
- **Verify & audit**: use `codegraph_verify` (reachability / `always_before` invariants via `ModelChecker`), `codegraph_cycles`, and `codegraph_audit` (`IncidenceConsistencyEngine`).
- **Git worktrees & repos**: pass `repo: "<repo_or_worktree_path>"` to MCP tools when the target is a different repository or linked git worktree (or run the CLI inside that worktree) so queries hit its isolated `.codegraphen/index.db`.
- **Fallback**: when `codegraph_impact` reports `open_with_obstructions`, inspect the listed candidates/obstructions (or use targeted `rg` for unindexed extensions); read files directly only for non-code files or exact surrounding edit context.
````

## License

Licensed under the Apache License 2.0. See [LICENSE](LICENSE) and
[NOTICE](NOTICE).

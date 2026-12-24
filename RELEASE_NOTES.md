# Release Notes

## v0.4.3

Addresses 5 real-world Rust call-graph accuracy and UX findings from field
testing (`EXTRACTOR_VERSION = "6"`, auto-rebuilds existing indexes):

- **Stdlib method false-binding & `Cargo.toml` dependency isolation**:
  - In Rust, method calls (`.f()`) now resolve exclusively to `code.method`
    cells (never binding `text.strip_prefix("by")` to a free function
    `strip_prefix`), and `is_generic_method_name` now covers common Rust stdlib
    collection/string/path/sync/numeric methods (e.g. `strip_prefix`, `keys`,
    `values`, `split_once`, `lock`).
  - `discover_workspace_crates` now parses `[dependencies]`,
    `[dev-dependencies]`, `[build-dependencies]`, `[target.*.dependencies]`,
    dotted dep tables, and `package = "..."` aliases, and enforces transitive
    workspace dependency reachability so unrelated crates cannot cross-bind.
- **Unresolved same-name call obstructions (`impact`)**:
  - Added `load_unresolved_same_name_callers` so unresolved non-generic calls
    matching a symbol's short name (e.g. `unknown_ext::target_fn()` in minimal
    repos without `Cargo.toml`) surface as `unresolved_call:...` candidates
    and mark `impact` as `open_with_obstructions` instead of falsely reporting
    `status: closed`.
- **Production-first hub-symbol `impact` summaries**:
  - `dominator_summary` and `boundary_summary` now order production callers
    ahead of test callers (seeding production callers when heavy test fan-in
    fills the subgraph cap), and `format_impact` prints `prod callers (N):`
    upfront whenever all production callers fit within `max_callers`.
- **Same-crate inline modules, turbofish & transitive re-exports**:
  - Added `generic_function` support in `extract_callee` so turbofish calls
    (`foo::<T>()`, `census::json_kinds::<String>()`) are captured.
  - Added inline `mod` and mixed `file_mod::inline_mod::fn` resolution across
    `self::`, `super::`, `crate::`, workspace crate, and relative qualified
    paths (e.g. `tests::test_cache_root()`, `census::json_kinds()`), plus
    transitive workspace dependency lookup for re-exported types
    (e.g. `facade_lib::InnerReq::create()`).
- **Function-value references in Rust**:
  - Expanded value-position `references` extraction beyond call arguments to
    cover tail expressions (`fn as_value() -> fn() -> i32 { target }`),
    `return`, `let`, assignments, struct field initializers, match arms,
    closures, arrays/tuples, casts, references, `const`/`static` items, and
    branch blocks — while excluding local parameter/pattern bindings.

## v0.4.2

Fixes the v0.4.0/v0.4.1 cross-crate Rust call-resolution regression where fresh
indexes dropped cross-crate workspace calls, `pub use` re-exports, and
`super::Type::method()` calls:

- **Workspace crate discovery (`discover_workspace_crates`)**:
  - Scans `Cargo.toml` manifests (handling `[package] name`, optional
    `[lib] name`, and hyphen-to-underscore normalization) plus a fallback
    inference from `.../src/` and `.../tests/` paths so cross-crate paths like
    `core_lib::foo` and `custom_api::deep_fn` map accurately to their crate
    directory.
- **Unified crate-aware qualified path resolution (`resolve_qualified_path`)**:
  - Preserves `crate::`, `self::`, and `super::` prefixes during Rust `use`
    alias extraction and handles braced `self` (`use foo::bar::{self, baz};`).
  - Handles `self::`, `super::` (including inline `#[cfg(test)] mod tests` and
    `super::Type::method()`), `crate::` (strictly scoped to the caller's crate),
    workspace crate paths (including `pub use` re-exports at crate root and
    module subtree levels without leaking across crates), and external/stdlib
    paths (still strictly `Unresolved` with zero false positives on `fs::write`
    or `serde_json::from_str`).
- **Automatic reindex (`EXTRACTOR_VERSION = "5"`)**:
  - Existing v0.4.0/v0.4.1 `.codegraphen/index.db` indexes rebuild
    automatically on the next `sync`, `mcp --auto-sync`, or `hook` call.
- **Regression tests**:
  - Added `resolves_cross_crate_workspace_calls_reexports_and_qualified_paths`
    covering multi-crate workspaces, hyphenated dirs, custom `[lib] name`,
    `pub use` re-exports, braced `self`, `as` aliases, integration tests,
    external-crate isolation, and fresh-vs-incremental parity.

## v0.4.1

Hardens multi-agent / multi-process concurrency when multiple MCP servers,
subagents, or hooks share the same `.codegraphen/index.db` directory:

- **Adopts `higher-graphen-store-sqlite 0.10.1`**:
  - Write transactions use `BEGIN IMMEDIATE` with `PRAGMA busy_timeout = 15000`
    so read-then-write upgrades wait cleanly instead of failing immediately
    with `SQLITE_BUSY`.
  - Opening an initialized schema v2 database performs zero DDL and acquires
    zero SQLite write locks.
- **Zero-write `open()` & no-op `--auto-sync` fast path**:
  - `CodeGraphDb::open` skips sidecar DDL and `.gitignore` writes once the
    database is initialized (double-checked inside `BEGIN IMMEDIATE` if missing).
  - `sync` performs a lock-free read-only fast path when disk files and sync
    metadata (`unindexed_extensions`, `skipped_files`) already match the index,
    and `save_sync_metadata` skips writes when unchanged.
- **Advisory sync lock (`.sync.lock`)**:
  - Mutating syncs, cold indexes, and schema rebuilds acquire an OS advisory
    file lock at `<db_path>.sync.lock` (using safe `std::fs::File::lock()`)
    and re-check disk/DB state under the lock, preventing duplicate concurrent
    full rebuilds across agents.
- **Worktree seeding timeout**:
  - Raised `seed_worktree_db_if_needed` SQLite `busy_timeout` to `15000` ms.
- **Concurrency tests (`tests/concurrency.rs`)**:
  - Added integration tests covering 8-thread concurrent cold indexing,
    concurrent readers/no-op `--auto-sync` alongside active file-edit &
    resolution writers, and lock-free no-op `sync` + reads while an external
    writer holds an `IMMEDIATE` lock.

## v0.4.0

Integrates `higher-graphen v0.10.0` (`core`, `structure`, `projection`,
`reasoning`, `store-sqlite` — all resolved from crates.io) with hub-symbol
dominator summarization, budgeted architectural overviews, persistent accepted
resolutions, SQLite schema v2 storage compression, `.gitignore` + dot-directory
filtering, and cross-module call-resolution precision hardening:

- **Hub-symbol Dominator summarization (`impact` / `codegraph_impact`)**:
  - Uses `higher_graphen_structure::space::analyze_subgraph_in` directly on
    `SqliteSpaceStore`.
  - Added `--max-callers <N>` (default `30`) and `--summary` on `impact` CLI and
    `codegraph_impact` MCP tool.
  - Extended `ImpactReport` with `dominator_summary`, `boundary_summary`,
    `truncated_callers`, `total_prod_callers`, and `total_test_callers`.
  - High-fanin hubs like `Id::new` (`558` callers) collapse from `~6,988` raw
    impact tokens (`~264,135` `rg`+files tokens) to **`~313` tokens** (**95.5%**
    reduction vs raw impact; **99.9%** vs `rg`+files).
- **Budgeted hierarchical overview (`overview` / `codegraph_overview`)**:
  - Uses `higher_graphen_projection::project_budgeted_in` directly on
    `SqliteSpaceStore` with optional `--seed`, `--depth` (default `2`),
    `--budget` (default `25`), and `--signatures`.
  - Surfaces prioritized defined hub/boundary symbols alongside explicit
    `loss_metrics` (`included / total`, `coverage_ratio`, `omitted_count`,
    `information_loss`) in **`~643` tokens** for a 6,176-symbol repository
    (**99.9%** reduction vs reading 181 `.rs` files).
- **Persistent accepted resolutions (`resolve` / `unresolve` / `resolutions` CLI & `codegraph_resolve` MCP tool)**:
  - Stores confirmed edge resolutions in `hg_accepted_resolutions` via
    `SqliteSpaceStore::{upsert_accepted_resolution, remove_accepted_resolution, list_accepted_resolutions}`.
  - Immediately materializes the definite edge and removes matching
    `possible_calls` edges so `ambiguous_call_resolution` obstructions clear
    immediately.
  - Incremental `sync` and full reindexes honor surviving accepted resolutions
    and automatically prune stale entries when either endpoint symbol is deleted.
- **SQLite schema v2 compression & batched frontier (`store-sqlite 0.10.0`)**:
  - Bumped `EXTRACTOR_VERSION = "4"` so existing v0.3.0 databases rebuild
    automatically into schema v2 (`provenance_json = NULL` for standard
    provenance, `has_undirected = 0` fast-path, batched BFS frontier reads).
  - Reduced SQLite DB size on `higher-graphen` from `74.48 MB` to **`67.72 MB`**
    (`-9.1%`).
- **Field-report hardening (`.gitignore`, dot-dirs & call-resolution precision)**:
  - File discovery now uses `ignore` to honor `.gitignore` / `.git/info/exclude`
    and skips all hidden dot-directories (e.g. `.codex/`, `.claude/`,
    `.gemini/`, `.codegraphen/`, `.git/`) by default.
  - Hardened cross-module call resolution so qualified external/stdlib calls
    (`std::fs::write`, `fs::write`), imported stdlib aliases, untyped generic
    stdlib methods (`.write()`, `.collect()`, `.any()`, `.insert()`, `.extend()`),
    and ambiguous multi-module bare calls never mis-bind as confirmed `calls`
    edges to unrelated modules — eliminating cross-module caller/impact
    contamination while preserving all true direct, multi-hop, OOP inheritance,
    and test callers.

## v0.3.0

Adopts HigherGraphen's persistent SQLite adapter (`higher-graphen-store-sqlite
0.9.1`) and adds zero-`cargo`-build prebuilt binary releases:

- **HigherGraphen SQLite adapter (`higher-graphen-store-sqlite`)**:
  - `CodeGraphDb` wraps `SqliteSpaceStore` and co-locates `indexed_files` and
    `symbol_payloads` in the same ACID transaction (`with_transaction`).
  - Incremental `sync` no longer loads the entire graph into RAM; it queries
    only changed/deleted `source_uri`s and unresolved stubs via indexed
    `SpaceReader` methods and commits one atomic `SpacePatch`.
  - `verify` runs HigherGraphen's `ModelChecker` directly on `SqliteSpaceStore`
    (**4.7x faster**: `~116 ms` → `~25 ms` on `higher-graphen`), `cycles` uses
    `find_simple_cycles_in`, and `path` uses `reachable_in`.
  - Automatic migration (`EXTRACTOR_VERSION = "3"`): legacy v0.2.x databases
    automatically rebuild into `hg_*` tables and drop old `graph_cells` /
    `graph_incidences` / `meta` tables on next `sync` / `mcp --auto-sync` /
    `hook`.
- **Prebuilt binaries (no Rust / `cargo` required)**:
  - GitHub Actions `release.yml` builds and attaches signed-with-SHA256
    archives for Linux (`x86_64`, `aarch64`), macOS (`arm64`, `x86_64`), and
    Windows (`x86_64-pc-windows-msvc`) plus `SHA256SUMS.txt`.
  - Added `install.sh` (curl-pipe-sh with SHA-256 verification) and
    `[package.metadata.binstall]` for `cargo binstall codegraphen`.
- **Performance**:
  - AI agent token consumption reduction preserved at **90.6%–99.6%**
    (**97.4%** / **97.8%** combined across 4 independent tasks on
    `higher-graphen`).

## v0.2.0

HigherGraphen-powered reasoning, recall hardening, and multi-context spec/doc
integration:

- **Recall hardening (Pillar A)**:
  - Rust `macro_invocation` token-tree scanning captures calls inside
    `assert_eq!`, `assert!`, `matches!`, `dbg!`, and nested macros (major fix
    for test-caller recall).
  - Higher-order function references (e.g. `.map(transform)`) recorded as soft
    `references` edges without creating unresolved stub noise.
  - File-local `use` alias extraction (`import_aliases`) resolves aliased
    imports with module-path matching.
  - Ambiguous calls (2–5 candidates) are preserved as `possible_calls` edges
    with `1/N` confidence instead of silently disappearing into `unresolved`
    stubs (while suppressing fanout for ultra-generic untyped trait/stdlib
    method names).
  - Trait-to-impl `implements_method` links allow `impact` to surface dynamic
    dispatch candidates.
  - `pick_best` / `pick_outcome` avoid falsely binding production calls to
    test helpers in other files.
  - `callers` now reports the count of hidden direct test callers when
    `include_tests` is `false`.
- **HigherGraphen reasoning tools (Pillar B)**:
  - `impact` / `codegraph_impact`: guaranteed impact report separating definite
    prod callers, definite test callers, non-definite candidates, spec/doc
    links (deduplicated), HigherGraphen `Obstruction`s, and
    `CompletionCandidate`s with `closed | open_with_obstructions` status.
  - `verify` / `codegraph_verify`: reachability (`forbidden`) and ordering
    (`always_before`) verification via HigherGraphen `ModelChecker` with
    concrete witness paths.
  - `audit` / `codegraph_audit`: repository-wide structural check via
    HigherGraphen `IncidenceConsistencyEngine` (`context:code -> context:test`
    mismatches, ambiguous calls, skipped files, unindexed extensions, optional
    test-coverage gaps).
- **Multi-context specs & docs (Pillar C)**:
  - Assigns HigherGraphen `Context` IDs (`context:code`, `context:test`,
    `context:spec`) to every cell.
  - Built-in Markdown (`.md`) and generic spec/DSL (`.xry`) analyzers link
    headings and declarations to code symbols via soft `corresponds_to` edges
    without polluting the `calls` graph.
  - Configurable extra extensions (e.g. `.fsl`, `.proto`, `.sql`) via
    `.codegraphen.toml` (`[spec] extensions = [...]`) or `--spec-ext`.
  - Formal model `specs/xiryu/impact_closure.xry` verified with `xiryu`
    (k-induction).

## v0.1.1

Global-mode safety fixes for machine-wide MCP and agent hook installations:

- **Lazy global MCP startup**: when launched without `--repo` / `--db` outside
  any git repository, `codegraphen mcp` no longer creates a stray
  `.codegraphen/index.db` in the current working directory. Omitting `repo` in a
  tool call returns a clear error instead, while passing `repo` works normally.
  When launched inside a git repository/worktree, that workspace is
  auto-detected as the default.
- **Git-only hook guard**: `codegraphen hook` now skips syncing (still printing
  `{}`) when the target file is outside any git repository, preventing stray
  `.codegraphen/` directories under `~` or config folders.

## v0.1.0

Initial open-source release of CodeGraphen — an incremental multi-language code
graph indexer, CLI, and stdio MCP server built on
[HigherGraphen](https://github.com/CAPHTECH/higher-graphen).

Highlights:

- **Multi-language AST analysis**: supports Rust (`.rs`), TypeScript (`.ts`,
  `.mts`, `.cts`), TSX (`.tsx`), JavaScript / JSX (`.js`, `.jsx`, `.mjs`,
  `.cjs`), Python (`.py`), Go (`.go`), Kotlin (`.kt`, `.kts`), Swift (`.swift`),
  and PHP (`.php`) via tree-sitter with language-family call-resolution
  isolation.
- **Incremental atomic sync**: SHA-256 change detection, parallel parsing,
  single atomic HigherGraphen `SpacePatch` updates, cross-file unresolved stub
  rebinding and GC, and row-level SQLite WAL diff commits.
- **Strict and `--lenient` parse modes**: fails without advancing watermarks
  on syntax errors by default; `--lenient` skips broken files while preserving
  their previous indexed state and reporting warnings.
- **Token-efficient CLI and stdio MCP server**: ranked `search`, `outline`,
  `context` (with `--signatures`), `brief`, file-grouped `callers` / `callees`,
  bidirectional SQLite BFS `path`, HigherGraphen `cycles`, and `stats`. Warm
  JSON-RPC 2.0 MCP server with `--auto-sync`.
- **Git worktree & agent hook support**: per-worktree isolated
  `.codegraphen/index.db`, WAL-safe `VACUUM INTO` auto-seeding from the main
  worktree, optional `repo` dynamic routing on all MCP tools, CLI root
  auto-discovery, and `codegraphen hook --lenient`.
- **Formal verification**: core sync protocol and symbol resolution precedence
  models verified with `xiryu` (`specs/xiryu/`).

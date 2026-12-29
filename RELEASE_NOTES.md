# Release Notes

## v0.20.0 (2026-12-29)

Adds first-class **Elixir (`.ex` / `.exs`)** language support via
`tree-sitter-elixir = "0.3"` (Apache-2.0), built with Boundary-Driven
Development (BoDD), reviewed across 19 Codex review rounds (0× P1 across Rounds
9–19), and backed by formal `xiryu` verification specs. Bumps
`EXTRACTOR_VERSION` to `"19"` so existing indexes re-extract cleanly on sync.

### Highlights

1. **Elixir Analyzer & BoDD Conformance Suite (PR #37)**:
   - Implements `ElixirAnalyzer` (`src/analyzer/elixir.rs` + cohesive submodules `elixir_ast.rs`, `elixir_decls.rs`, `elixir_directives.rs`, `elixir_expr.rs`, `elixir_patterns.rs`) against frozen `ElixirExtractor` contracts (`src/analyzer/elixir_spec.rs`).
   - Represents functions/macros/guards/delegates with canonical `name/arity`, merges multi-clause definitions sharing `(scope, ident, max_arity)`, records default-arg `min_arity` ranges, adds `+1` arity for pipe (`|>`) stages, and handles nested modules/protocols/`defimpl`/`@behaviour`/`@callback`/structs/exceptions, lexical `alias`/`import`/`require`/`use` (including grouped directives), `quote`/`unquote`/`bind_quoted`, bitstring patterns and construction, custom sigils, operators, and ExUnit test/describe/setup isolation.
   - Zero `unwrap`/`expect`/`panic!`/`todo!`/`std::fs`/`std::env`/`SystemTime` across the Elixir analyzer modules, backed by the persistent conformance suite (`src/analyzer/elixir_conformance*.rs`, `tests/elixir_conformance.rs`) and proptest determinism checks.
2. **Incremental `sync`, Rebind Parity & Host Integration (PR #37)**:
   - Bumps `EXTRACTOR_VERSION` from `"18"` to `"19"` and persists Elixir metadata (`min_arity`, `macro`, `private`, and `ref_hint` entries) in SQLite `mod_path_aliases`, eliminating full-repo disk rescans during incremental rebinding (`src/sync_elixir_meta.rs`, `src/sync_resolve_elixir.rs`, `src/sync_index_build.rs`, `src/sync_rebind.rs`).
   - Unifies incremental-vs-fresh parity across all 6 ID-preserving Elixir metadata dimensions (`min_arity`, `is_macro`, `is_test`, `exec_callable`, `is_private`, `competing_def`).
   - Adds Elixir parity across LSP helpers (`src/lsp_util.rs`), `xiryu_symhash` (`src/xiryu_symhash.rs`), SQL boundary extraction with `#` comment handling (`src/boundary.rs`, `src/boundary_sql.rs`), documentation (`README.md`), and integration tests (`tests/multi_language.rs`, `tests/pbt_and_fuzz.rs`, `tests/sync_and_query.rs`).
3. **Formal Verification (`xiryu`) & Module Modularization (PR #37)**:
   - Adds `specs/xiryu/elixir_resolution.xry` (`VERIFIED UP TO 0 STEPS (BMC)`) and `specs/xiryu/elixir_sync_rebind.xry` (`INFINITE-STEP VERIFIED (k-Induction)`).
   - Splits `elixir.rs`, `elixir_conformance.rs`, `sync.rs`, `sync_qualified.rs`, and `sync_resolve.rs` into focused submodules to pass every `scripts/check-code-quality.py` LOC ratchet (`103 files`, zero prod panics).

## v0.19.2 (2026-12-27)

Patch release hardening MCP `--preset core` dispatch and schema consistency,
unifying CLI `--repo` / `:memory:` / duplicate-argument handling, and adding
strict zero-dependency `.codegraphen.toml` validation based on comprehensive
v0.19.1 E2E QA and Codex review.

### Highlights

1. **MCP `--preset` Validation & `core` Wrapper Fixes (PR #35)**:
   - Rejects unknown `--preset` values with `InvalidInput` instead of silently falling back to `full`.
   - Resolves `core` wrapper tools once before `codegraph_sync` / `maybe_auto_sync` (`src/mcp.rs`), eliminating recursive dispatch and double `--auto-sync`.
   - Returns `InvalidInput` on unknown `mode` values for `codegraph_inspect`, `codegraph_flow`, and `codegraph_analyze`.
   - Fixes `codegraph_flow` parameter forwarding (`depth` → `max_depth` for `path`/`verify`, `include_indirect` → `include_possible` for `verify`) and `codegraph_analyze(mode="scenario")` (strips outer `mode` and honors `scenario_mode`, `ref_a`, and `ref_b`).
   - Restricts `codegraph_resolve(action="sync")` to the `core` preset (rejecting it in `full` to match schema) and adds `key` to the `core` schema (`src/mcp_schema.rs`).
2. **CLI `--repo`, `:memory:` & Argument Consistency (PR #35)**:
   - Resolves the enclosing repository/worktree root inside `resolve_db_path` (`src/main.rs`) so `--repo <subdir>` works consistently across all 15 read subcommands and `evidence --action lsp-resolve`.
   - Guards all read-only CLI commands (including `topology` via `src/cli_topology.rs`) with `verify::ensure_db_exists` through `open_cli_query_ro`, rejecting `--db :memory:` consistently with `index database not found`.
   - Rejects passing both `--repo` and a positional repository path on `sync` and `index`.
3. **Strict `.codegraphen.toml` Validation & QA Coverage (PR #35)**:
   - Adds zero-dependency `validate_config_toml`, quote-aware `strip_toml_comment`, `RepoConfig::warnings`, `load_strict`, `load_invariants_strict`, `parse_warnings`, and top-level `spec_extensions` support (`src/config.rs`, `src/sync.rs`, `src/query.rs`, `src/query_scoped.rs`).
   - Validates required `[[invariants]]` selectors (`from`/`to` for `forbidden` including default kind, `from`/`guard`/`to` for `always_before`), enforces string-array values for `spec_extensions`, `[spec].extensions`, and `[federation].linked_repos`, and detects unclosed arrays before subsequent section headers.
   - Fails closed in strict `sync`, `audit`, `audit_scoped`, and `diff_impact`; reports config warnings without incrementing `files_skipped` in `sync --lenient`; keeps `RepoConfig::load` panic-free with defaults preserved.
   - Treats Linux zombie/dead (`Z`/`X`) states in `/proc/<pid>/stat` as terminated in `tests/languages_and_lsp.rs` and adds 8 regression tests in `tests/qa_v0191_regressions.rs`.

## v0.19.1 (2026-12-27)

Patch release fixing read-only sandbox SQLite WAL handling and SQLite `file:`
URI support across CLI, MCP, federation, and verification paths, plus clearer
`codegraphen` vs `rg` / direct file-read guidance in the `README.md`
`AGENTS.md / CLAUDE.md` template.

### Highlights

1. **Read-Only Sandbox WAL Handling, Fail-Closed Sidecar Checks & Checkpointing (PR #33)**:
   - Adds dedicated read-only opening (`src/storage_open.rs`, `src/storage.rs`, `src/main.rs`, `src/mcp.rs`, `src/sync.rs`, `src/verify.rs`, `src/federation.rs`, `src/federation_discover.rs`, `src/worktree.rs`, `src/cli_topology.rs`) that avoids creating directories, `.gitignore`, or writing DDL on read-only paths.
   - Automatically falls back to SQLite `immutable=1` **only** when the parent directory is unwritable and **fail-closed** sidecar checks confirm no non-empty `-wal` or `-journal` sidecars exist (respecting explicit `immutable=0`/`false`).
   - Checkpoints WAL cleanly on write/sync paths so subsequent read-only sandbox runs (such as `codex exec -s read-only`) observe a consistent database without stale uncheckpointed WAL frames, backed by regression coverage in `tests/readonly_sandbox.rs`.
2. **SQLite `file:` URI Support Across `ensure_db_exists`, CLI & MCP (PR #33)**:
   - Adds `src/storage_uri.rs` (`parse_db_path`, `db_file_exists`, `ensure_db_exists`, percent-encoded URI synthesis) so `SqliteSpaceStore::open` never treats a `file:` URI as a nested filesystem path.
   - Honors `mode=ro`, `mode=rw`, `immutable=1`/`0`, and `:memory:` semantics consistently across CLI commands (`cycles`, `audit`, `verify`, etc.), MCP routing, federation discovery, and verification.
3. **`README.md` Agent Routing Guidance (`AGENTS.md / CLAUDE.md`) (PR #33)**:
   - Clarifies when AI coding agents should use `rg` / direct file reads directly (known files/symbols for localized edits, literal strings/comments/config keys, exact edit lines) vs `codegraphen` first (unfamiliar codebases, transitive impact, minimal test selection, architecture/topology/invariant/drift checks), along with `--preset core` guidance.

## v0.19.0 (2026-12-27)

Delivers major end-to-end performance optimizations across cold and incremental
`sync`, `diff-impact`, scoped and unscoped `audit`, `impact --summary` /
`callees`, and `--release` binary packaging — cutting total benchmark suite
wall time by **2.14×** (`65.12 s` → `30.42 s`) while preserving **100% SQLite
Schema v6 compatibility**, **zero new external dependencies**, MCP preset
counts at **`core` = 6 / `full` = 20**, and **`ReviewStatus::Unreviewed`**.

### Highlights

1. **Cold & Incremental `sync` — Eliminate $O(N^2)$ Resolution & Fresh-Build Overhead (PR #31)**:
   - Replaces quadratic symbol-resolution scans and redundant fresh-build work with indexed symbol lookups, cached crate-root matching, and streamlined sync phases (`src/sync_resolve.rs`, `src/sync_qualified.rs`, `src/sync_phases.rs`, `src/sync.rs`, `src/storage_sync.rs`).
   - Cold `sync` (2,500 files / 118K LOC): `6,974.26 ms` (358.5 files/s) → **`1,505.07 ms`** (1,661.1 files/s, **4.63× faster**); real repo (122 files): `595.70 ms` → **`447.07 ms`** (**1.33× faster**).
   - Incremental `sync` (2,500 files no-op / 1-file edit): `192.31 ms` / `909.67 ms` → **`54.14 ms`** / **`586.64 ms`** (**3.55×** / **1.55× faster**).
2. **`diff-impact` — Parallel Diff Extraction & $O(V + E)$ Tarjan Subgraph Analytics (PR #31)**:
   - Parallelizes git diff extraction with cross-extension rename/copy handling and deterministic panic propagation (`src/hg_diff_git.rs`, `src/hg_diff_impact.rs`), bounds reverse call graph loading, and computes articulation points and bridges in $O(V + E)$ (`src/subgraph_fast.rs`).
   - `diff-impact` (10 commits, `scripts/bench-ab.py`): `3,523.7 ms` → **`937.4 ms`** (**3.76× faster**).
3. **Scoped & Unscoped `audit` — Indexed Scoped SQLite Loading (PR #31)**:
   - Replaces full-space materialization with direct SQLite-indexed scoped loaders and batched metadata reads (`src/storage_scope.rs`, `src/storage_fast.rs`, `src/reasoning.rs`, `src/reasoning_scoped.rs`, `src/hg_math_cmd.rs`).
   - Scoped `audit --path` (2,500 files): `132.68 ms` → **`26.58 ms`** (**4.99× faster**); real repo (`intersecting` / `closed`): `31.59 ms` / `30.15 ms` → **`8.21 ms`** / **`7.23 ms`** (**3.85×** / **4.17× faster**); unscoped `audit` (real repo): `140.15 ms` → **`57.59 ms`** (**2.43× faster**).
4. **`impact --summary` & `callees` — Dense-Indexed Bounded Local Subgraph & Batched Reads (PR #31)**:
   - Introduces dense-indexed local subgraph expansion (`src/subgraph_fast.rs`) and batched SQLite metadata queries (`src/storage_fast.rs`, `src/storage_query.rs`) avoiding full-space scans and quadratic `BTreeMap` cloning, backed by parity and regression coverage in `tests/perf_parity.rs`.
   - `impact --summary` (real repo JSON): `85.91 ms` → **`10.31 ms`** (**8.33× faster**); 2,500 files: `184.67 ms` → **`28.20 ms`** (**6.55× faster**); `callees` (2,500 files): `16.55 ms` → **`3.00 ms`** (**5.52× faster**).
5. **Stripped `--release` Binary Profile (PR #31)**:
   - Adds `[profile.release]` (`strip = true`, `lto = "thin"`, `codegen-units = 1`, `panic = "abort"`) in `Cargo.toml`.
   - Release binary size: `40.72 MiB` (`42,695,440 B`) → **`34.50 MiB`** (`36,175,944 B`, **-6.22 MiB / -15.3%**).

## v0.18.0 (2026-12-26)

Upgrades the `higher-graphen` crate family to **`0.18.0`** and adds two new
structural topology analysis modes — **`topology curvature`** (Forman-Ricci &
bounded Ollivier-Ricci discrete curvature) and **`topology tropical`** (tropical
critical-path, sole-bottleneck, and Karp maximum cycle mean analysis) — across
both the CLI and MCP server while keeping MCP preset counts at **`core` = 6 /
`full` = 20** and strictly preserving **`ReviewStatus::Unreviewed`**.

### Highlights

1. **`higher-graphen 0.18.0` Upgrade (PR #29)**:
   - Upgrades all six `higher-graphen-*` crates (`core`, `evidence`, `projection`, `reasoning`, `store-sqlite`, `structure`) to `0.18.0`.
2. **`topology curvature` — Discrete Ricci Curvature Analysis (PR #29)**:
   - Adds `codegraphen topology curvature` supporting combinatorial Forman-Ricci (`--method forman`, default) and bounded Ollivier-Ricci (`--method ollivier|both`, `--max-nodes` clamped to `4..=64`, default `64`) to surface negative-curvature architectural bottlenecks and positive-curvature cohesive cores.
   - Supports `--level auto|crates|files` granularity selection and optional `--target` scoping.
3. **`topology tropical` — Tropical Critical-Path & Cycle-Mean Analysis (PR #29)**:
   - Adds `codegraphen topology tropical` computing DAG critical paths with `is_sole_bottleneck` witnesses and cyclic `karp_max_cycle_mean` over dependency graphs.
   - Supports `--weight coupling|unit`, `--level auto|crates|files`, and optional `--target` scoping.
4. **MCP Integration & BoDD Architecture (PR #29)**:
   - Exposes `curvature` and `tropical` analysis modes along with `method`, `level`, `weight`, and `max_nodes` parameters on MCP topology tools across both `full` and `core` presets without changing preset tool counts (`core` = 6 / `full` = 20).
   - Implements the v0.18 topology boundary and analyzers via BoDD (`src/topo_v018_spec.rs`, `src/topo_v018_conformance.rs`, `src/hg_curvature.rs`, `src/hg_tropical.rs`, `src/topo_v018_host.rs`) backed by conformance and end-to-end integration test suites.

## v0.17.0 (2026-12-26)

Adds first-class path/slice scoping (`--path <GLOB>`, `--scope-mode intersecting|closed`)
to `cycles`, `audit`, invariants, and MCP tools (`paths` / `scope_mode` in both
`full` and `core` presets), replaces global-first truncation with scoped
Tarjan+Johnson cycle enumeration, and introduces file-witnessed
`layer_order_violations` for brownfield and non-Cargo repositories — promoting
`globset = "0.4"` from a transitive dependency of `ignore` to a direct
dependency (no new crates in the dependency graph), keeping MCP preset counts at
**`core` = 6 / `full` = 20**, and strictly preserving
**`ReviewStatus::Unreviewed`**.

### Highlights

1. **Path & Slice Scoping for CLI & MCP (CAPHTECH/codegraphen#26, PR #27)**:
   - Adds repeatable `--path <GLOB>` and `--scope-mode intersecting|closed` to `cycles` and `audit` (plus scoped invariant evaluation), enabling targeted architectural gates on a single module slice without whole-repo noise.
   - Exposes `paths` and `scope_mode` parameters on the corresponding MCP tools across both `full` and `core` presets while keeping preset tool counts unchanged (`core` = 6 / `full` = 20).
   - Provides native `--path` flag compatibility for BoDD's `verify_boundary.sh` workflow.
2. **Scoped Tarjan+Johnson Cycle Enumeration (CAPHTECH/codegraphen#26, PR #27)**:
   - Evaluates strongly connected components (Tarjan) and elementary cycles (Johnson) directly within the scoped subgraph instead of filtering globally truncated results, preventing `--max-cycles` false negatives when unrelated cycles exist outside the requested slice.
3. **File-Witnessed `layer_order_violations` & Scoped `audit` / Invariants (CAPHTECH/codegraphen#26, PR #27)**:
   - Computes file-witnessed `layer_order_violations` so `audit --fail-on-layer-violation` works accurately on brownfield and non-Cargo repositories as well as Cargo workspaces.
   - Scopes `audit` summaries, evidence/assurance reporting, and cut/dual-graph invariants consistently to the selected `--path` slice and `--scope-mode`.
   - Implements the path-scoping boundary and engines via BoDD (`src/scope_spec.rs`, `src/scope_impl.rs`, `src/scope_impl_cycles.rs`, `src/scope_conformance*.rs`) and splits oversized modules to keep CI quality gates green.
   - Promotes `globset = "0.4"` (already present transitively via `ignore`) to a direct dependency in `Cargo.toml`.

## v0.16.0

Adds CI/gate-friendly non-zero exit flags, fail-closed stdlib side-effect sink
canonicalization and multi-cell verification, consistent `sync --repo` /
`index --repo` CLI options, zero-config auto-evidence & auto-federation
discovery, pure stdlib stub suppression, non-blocking WAL/VACUUM maintenance,
and splits 3 legacy monoliths — with **zero new external dependencies**, MCP
preset counts kept at **`core` = 6 / `full` = 20**, and
**`ReviewStatus::Unreviewed`** strictly preserved.

### Highlights

1. **CI Gate Exit Flags & Fail-Closed `verify` (CAPHTECH/codegraphen#22, PR #24)**:
   - `verify --fail-on-unsafe` exits `1` on `unsafe | violated | unknown` while emitting valid JSON on stdout.
   - `cycles --fail-on-cycles` exits `1` when cycles exist (with relation-type validation).
   - `audit --fail-on-layer-violation` fails closed when `math_summary` is missing or `layer_order_violations > 0`.
   - Read-only gate commands verify the index DB exists upfront with an explicit error message.
   - Canonicalizes stdlib side-effect sinks across aliases, globs (`__glob__:*`), `OpenOptions`, leading `::`, block-local `use`, and `static` initializers (extractor v18).
   - Adds multi-cell `verify` selectors (`crate:*`, `context:*`, path prefixes, `boundary:config:`, `boundary:db:`, `unresolved:*`, canonical stdlib sinks) unioning defined symbols and unresolved sinks with a strict empty-sink allowlist.
   - Implements exact unguarded-reachability BFS for `always_before` (diamond paths) and strict single-symbol resolution for `--before` guards.
   - Fixes block-scoped `local_aliases` via `CallCtx` in `src/analyzer/rust.rs` so function-local `use` never leaks into sibling functions or file-wide `import_aliases`.
   - Documents gate Known Limitations in `README.md`.
2. **CLI `--repo` Consistency (PR #24)**:
   - Renames the positional field on `index` / `sync` to `repo_path` so `sync --repo`, `index --repo`, `--repo <dir> sync`, and positional `sync <dir>` all work consistently.
3. **Hardening, Zero-Config Discovery & Monolith Splits (PR #23, PR #24)**:
   - Suppresses pure stdlib/prelude `code.unresolved` stubs while keeping external crates, side-effecting sinks, and deleted internal symbols visible (retaining incremental-vs-fresh parity).
   - Expands Rust grouped `use` declarations cleanly via `src/analyzer/rust_use.rs`.
   - Adds non-blocking WAL truncation and freelist `VACUUM` maintenance (`busy_timeout = 0`) when active SQLite readers hold locks (DB+WAL `27 MB → 8.7 MB` on `codegraphen`, `27 MB → 16.99 MB` on `higher-graphen`).
   - Adds zero-config auto-discovery for local evidence (`src/sync_auto.rs`, with exact `auto_evidence_ids` pruning and `space_id` fix) and worktree-safe, read-only sibling/path-dep federation (`src/federation_discover.rs`, opt-out via `.codegraphen.toml`).
   - Splits `src/sync.rs`, `src/storage.rs`, and `src/hg_advanced.rs` with tightened ratchets in `scripts/check-code-quality.py`, and extracts `src/hook.rs`, `src/sync_sinks.rs`, and `src/verify.rs`.

## v0.15.0

Upgrades `codegraphen` to **`higher-graphen v0.17.0`** (SQLite Schema v6),
eliminates unresolved-call noise from materialized test reachability, unifies
evidence storage onto HigherGraphen's `hg_evidence` table, and tightens
cross-repo federation with `Cargo.toml` manifest gating and comment-safe import
indexing — with **zero new external dependencies**, MCP preset counts kept at
**`core` = 6 / `full` = 20**, and **`ReviewStatus::Unreviewed`** strictly
preserved.

### Highlights

1. **Exclude `code.unresolved` targets from `codegraphen:test_reach`**:
   - Adopts `higher-graphen v0.17.0` Schema v6
     `MaterializedReachSpec::with_excluded_target_cell_types` so
     `codegraphen:test_reach` excludes `code.unresolved` from forward reach and
     BFS visit budgets while keeping reverse adjacency for accurate invalidation.
   - Auto-upgrades existing v5/v6 databases by checking
     `exclude_target_cell_types_json` for `"code.unresolved"` during open/sync.
   - Live impact on real repositories:
     - `codegraphen`: `target_unresolved` rows **`25,496 (66.0%) → 0 (0.0%)`**,
       real production reach **`13,153 → 36,824` (+180%)**.
     - `higher-graphen`: total `hg_mat_reach` rows **`52,838 → 25,548`
       (-51.6%)**, `target_unresolved` **`0 (0.0%)`**.
2. **Unify `evidence_records` into `hg_evidence`**:
   - Drops the sidecar `evidence_records` table and index from
     `SIDECAR_SCHEMA_SQL`, migrates legacy rows automatically on open
     (`migrate_legacy_evidence_records`), and routes all evidence reads/writes
     through `hg_evidence` using `higher-graphen v0.17.0`'s `&self`
     `upsert_evidence` and `list_all_evidence_records`.
   - Removes raw SQL `load_all_evidence_records` from `src/assurance.rs`.
3. **Manifest-gated, comment-safe cross-repo federation**:
   - Adds `src/federation_manifest.rs` with `Cargo.toml` dependency gating,
     comment-safe `FileImportIndex` (Rust `use` trees and inline qualified
     paths, Python, JS/TS), and `manifest_fingerprint_part`.
   - Shrinks `IGNORED_SHORT_NAMES` in `src/federation.rs` from 110 words to 10
     boilerplate words while keeping undeclared crate hits at **`0`**
     (`higher-graphen → codegraphen`: first sync **`0.076s`**, no-op sync
     **`0.011s`**, **207** mapped symbols).

## v0.14.0

Upgrades `codegraphen` to **`higher-graphen v0.16.0`** (SQLite Schema v5) and
moves core assurance, test-reachability caching, cross-repo morphism drift,
and local topology subgraph extraction onto HigherGraphen primitives — with
**zero new external dependencies**, MCP preset counts kept at **`core` = 6 /
`full` = 20**, and **`ReviewStatus::Unreviewed`** strictly preserved.

### Highlights

1. **Assurance lattice delegation & 3-state watermark freshness**:
   - Delegates `src/assurance.rs` tier/freshness/violation evaluation to
     `higher-graphen-evidence::ledger::evaluate_assurance`.
   - Preserves `SymbolFreshFileChanged` as `FreshnessState::ContextChanged`
     via `WatermarkRole::ContextHint` (still fail-closed, never auto-accepted).
2. **Materialized test reachability via `hg_mat_views` / `hg_mat_reach`**:
   - Replaces the hand-rolled `dbsp_test_reach` table and BFS/delta code
     (`-185` LOC in `src/storage.rs`) with Schema v5 view
     `codegraphen:test_reach` (priority `calls`, `source_context_id =
     context:test`, `source_cell_types = [code.function, code.method]`,
     `exclude_target_contexts = [context:test]`, `max_depth = 6`,
     `max_visited_per_source = 256`).
   - Automatically registers `codegraphen:test_reach` and drops legacy
     `dbsp_test_reach` on v4 → v5 upgraded databases even during no-op syncs.
3. **Persistent cross-repo federation (`hg_morphisms`) & functorial drift**:
   - Persists `morph:fed:*` morphisms in `hg_morphisms` during `sync`
     (removing stale entries when `[federation] linked_repos` changes) and
     runs read-only `detect_functorial_drift` inside `diff-impact` to surface
     `functorial_asymmetric_drift` obstructions and
     `federated_downstream_update` completion candidates (`Unreviewed`).
   - Uses a single bulk short-name index and WAL-aware `fed_sync_fingerprint`
     to keep federation sync fast (`higher-graphen → codegraphen`: first sync
     `4.72s → 0.066s`, no-op sync `4.54s → 0.012s`) while filtering trait-impl
     and generic short-name collisions.
4. **Bounded k-hop subgraph extraction in `topology`**:
   - Replaces full-table `calls` scans in `topology` (`sheaf`, `dowker`,
     `egraph`, `dbsp`) with `extract_k_hop_store_in` (`src/hg_math_extract.rs`),
     isolating `target` neighborhoods and propagating `truncated`.

## v0.13.0

Evolution ABCD release adding symbol-scoped contract drift hashing, SQL/Config
boundary extraction, dynamic evidence fusion (`lcov` + JSONL `trace`),
per-symbol assurance tier summaries, and multi-language on-demand LSP
disambiguation — with **zero new production dependencies**, MCP preset counts
kept at **`core` = 6 / `full` = 20**, and **`ReviewStatus::Unreviewed`**
strictly preserved across all ingested evidence and promotions:

1. **Symbol-scoped drift hashing (`target_symbol_sha256`)**:
   - `xiryu` evidence records a normalized symbol-body hash alongside the
     file-level `target_code_sha256` using each language's `tree-sitter`
     grammar to subtract comment spans while preserving every non-comment byte
     verbatim (including escaped, whitespace-only, raw, heredoc, template,
     regex, and multiline literals).
   - Fails closed to whole-file `target_code_sha256` on parse errors or
     extensions without a `tree-sitter` grammar.
   - Detects decorator/attribute edits and sibling-context changes
     (`context_changed`), and handles `.mts`/`.cts`/`.pyi` and all 13 code
     languages uniformly.
2. **SQL & Config boundary extraction (`boundary:db:*`, `boundary:config:*`)**:
   - Indexes database table and configuration/environment boundary contracts
     across supported languages, with incremental `known_tables` re-extraction
     when DDL changes and safe Rust char/byte quote handling.
3. **Dynamic evidence fusion (`lcov` & JSONL `trace`)**:
   - Ingests standard LCOV (`--format lcov`, `kind = "coverage"`) and JSONL
     execution/test traces (`--format trace`, `kind = "trace"`), flagging
     changed production targets with 0 dynamic hits (`uncovered_dynamic_target`)
     and supplementing `minimal_test_plan` with observed test edges.
   - **LCOV path policy**: Absolute `SF:` paths are accepted strictly under
     `repo_root` (normalized and canonicalized) so external, stdlib, registry,
     and vendor paths (e.g., `/rustc/...`, `/root/go/pkg/mod/...`,
     `.cargo/registry/`, `node_modules/`, `site-packages/`) cannot falsely
     attribute coverage to repository files.
4. **Per-symbol assurance tier heatmap & summary**:
   - `codegraphen evidence --action summary` (and `codegraphen audit` when
     evidence exists) reports per-symbol tiers (`unbounded_proof`,
     `bounded_check`, `executed`, `unit_tested`, `unverified`) gated fail-closed
     on spec/code/trace freshness, shared `select_latest_coverage_records`
     tie-breaking, and file/spec-level `VIOLATION` propagation (including
     `PROPERTY_VIOLATED`).
5. **Multi-language on-demand LSP discovery & safe refutation**:
   - Auto-detects language-specific stdio LSP servers per family and only
     allows definitions strictly outside `repo_root` (never `.venv/` or
     `node_modules/` copies) to refute `possible_calls` candidates.

### Upgrading (`EXTRACTOR_VERSION` `14` → `16`)

- Existing `.codegraphen/index.db` indexes built on extractor `v14` (or `v15`
  pre-release builds) automatically undergo a transactional rebuild on the next
  `sync`, `mcp --auto-sync`, or `hook` call — no manual deletion required.
- The rebuild resets LSP-promoted `calls` edges back to `possible_calls`.
  Re-run `codegraphen evidence --action lsp-resolve` after upgrading if you
  rely on LSP-disambiguated call edges.

### Known limitations

- Unmatched LCOV `SF:` paths (e.g., CI/container absolute paths outside
  `repo_root` or symlinked paths) are skipped safely without emitting an
  unmatched-count warning.
- In `boundary_sql.rs`, JS/TS regex literals containing quotes (e.g.,
  `/["']/g`) can mask SQL strings appearing later in the same scope.
- Incremental `known_tables` tracking skips DDL inside `#[cfg(test)]`;
  `EXPLAIN ANALYZE SELECT`, trigger `INSERT`, and 1-character CTEs
  (`WITH c AS`) are not currently extracted.
- If an LSP server blocks without reading stdin, the 15-second read timeout
  does not interrupt the write.
- Live LSP integration testing covers `rust-analyzer` on Linux; other LSP
  servers and Windows/macOS targets are verified via mock stdio LSP tests and
  release cross-builds.

## v0.11.1

Real-world `rust-analyzer 1.99.1` fix & precision hardening for hybrid LSP
disambiguation (`src/lsp.rs`):

1. **LSP warmup progress tracking (`wait_for_warmup`)**:
   - Declares `window.workDoneProgress` and
     `experimental.serverStatusNotification` capabilities plus
     `initializationOptions.checkOnSave = false` (skipping unnecessary
     `flycheck` cargo checks).
   - Tracks `$/progress` (`begin`/`end`) and `experimental/serverStatus`
     (`quiescent: true`) before issuing `textDocument/definition`, eliminating
     the cold-start race where `rust-analyzer` returned empty `[]` in `0.02 s`.
2. **Strict definition line guard**:
   - Filters `load_symbols_in_line_ranges` candidates to symbols strictly
     spanning `def_line1` (`start_line <= def_line1 <= end_line`) so out-of-range
     LSP locations never trigger a false-positive fallback match.
3. **Live `rust-analyzer 1.99.1` benchmark results**:
   - **`codegraphen`** (`--limit 150`): **`5.21 s`** — promoted **`109` edges**,
     cleared **`110 / 128` `possible_calls` (-85.9%)**, **`accepted = 0`**.
   - **`higher-graphen`** (`--limit 1500`): **`6.52 s`** — promoted **`712`
     edges**, cleared **`695 / 1,401` `possible_calls` (-49.6%)**,
     **`accepted = 0`** (~5 s one-time Cargo warmup + ~1.5 s for all queries).

## v0.11.0

Expands native language coverage from 9 to **13 languages** and adds
zero-daemon **on-demand hybrid LSP disambiguation** on top of
**`higher-graphen v0.14.1`** (`EXTRACTOR_VERSION` unchanged at `"13"`, no
reindex required for existing repositories):

1. **4 new native tree-sitter analyzers (9 → 13 languages, all MIT)**:
   - **Java** (`.java`): classes, interfaces, enums, records, `implements`,
     receiver type inference, JUnit `@Test` / `@ParameterizedTest`.
   - **C** (`.c`, `.h`): functions, prototypes, `typedef struct`, macros,
     `#include`, `test_*` / `*_test.c`.
   - **C++** (`.cpp`, `.cc`, `.cxx`, `.hpp`, `.hh`, `.hxx`): namespaces,
     classes, inheritance, `Foo::bar`, gtest `TEST*` — shares the `"c_cpp"`
     language family with C for seamless `.h` header interop.
   - **C#** (`.cs`): file-scoped/block namespaces, interfaces, records,
     `using`, xUnit/NUnit/MSTest `[Fact]`/`[Theory]`/`[Test]`.
2. **On-demand hybrid LSP disambiguation (`src/lsp.rs`)**:
   - Ephemeral zero-daemon stdio JSON-RPC 2.0 client (auto-detects
     `rust-analyzer`, `clangd`, `gopls`, `jdtls`, `typescript-language-server`,
     `basedpyright`/`pyright`, `csharp-ls`/`omnisharp`,
     `kotlin-language-server`, `sourcekit-lsp`, `intelephense`, or override
     with `--lsp-cmd`).
   - Queries `textDocument/definition` strictly for ambiguous `possible_calls`,
     records `EvidenceRecord` (`kind: "lsp"`), and promotes confirmed edges as
     **`source_kind: custom:lsp` / `ReviewStatus::Unreviewed`** (never forging
     `Accepted`), clearing redundant `possible_calls` atomically.
   - Exposed via `codegraphen evidence --action lsp-resolve` and integrated
     into existing MCP tools (`codegraph_analyze` / `codegraph_evidence`)
     while keeping preset counts strictly at **`core` = 6 / `full` = 20**.
3. **Formal verification & QA**:
   - Added `specs/xiryu/lsp_hybrid_disambiguation.xry`: `VERIFIED`
     (`k-induction, k=4, kernel-certified`), `xiryu meta` **3 `PASS (caught)`**,
     real SQLite 9-state trace **`CONFORMS`**.
   - Added `tests/languages_and_lsp.rs` (4-language E2E, polyglot isolation,
     deterministic mock stdio LSP) and `proptest` fuzzing for all 4 new
     analyzers (`new_analyzers_never_panic_on_arbitrary_source`).
   - Targeted v0.11.0 mutation probe: **4 / 4 killed** (`LSP-1`, `LSP-2`,
     `LSP-3`, `LANG-1`).
   - Coverage: `81.16%` regions / `81.26%` functions / `82.54%` lines
     (`csharp.rs` `79.62%`, `cpp.rs` `79.46%`, `lsp.rs` `77.08%`, `c.rs`
     `75.69%`, `java.rs` `73.54%`).
   - `sh scripts/qa.sh` passes with zero prod `.unwrap()`/`.expect()`, zero
     `rustdoc` warnings, zero `cargo deny` warnings, and **7 / 7 `xiryu` specs
     `VERIFIED`**.

## v0.10.1

Patch QA & hardening release upgrading to **`higher-graphen v0.14.1`** with
zero new production dependencies and `EXTRACTOR_VERSION` unchanged at `"13"`
(no reindex required from `v0.10.0`):

1. **Incremental sync bug fix (`src/sync.rs`)**:
   - Discovered by proptest differential oracle: removing symbols until a
     file dropped below 3 symbols left a stale `face:mod:{rel_path}` 2-cell in
     incremental sync compared with a fresh full sync. Now pruned via
     `doomed_cell_ids` with regression test
     `incremental_sync_prunes_stale_module_face`.
2. **Zero production panics & rustdoc gate (`src/hg_advanced.rs`, `src/sync.rs`)**:
   - Removed all 3 production `.unwrap()` / `.expect()` calls and fixed the
     broken `[`EGraph`]` intra-doc link.
   - Added `scripts/check-code-quality.py`, `scripts/qa.sh`, `deny.toml`
     (`bans ok, licenses ok, sources ok`, zero warnings), and enforced
     `RUSTDOCFLAGS="-D warnings"` + quality ratchets in CI.
3. **Formal verification & test coverage**:
   - Added 3 kernel-certified `k-induction` `xiryu` specs
     (`scip_promotion.xry`, `dbsp_reach_parity.xry`, `mcp_preset_dispatch.xry`),
     verified a real SQLite `CodeGraphDb` 7-state SCIP trace (`CONFORMS`),
     and added `tests/pbt_and_fuzz.rs` + `tests/cli_and_contracts.rs`
     (lifting `main.rs` line coverage `34.07% → 83.89%`, `scip.rs`
     `78.67% → 91.11%`, total `80.89% → 82.95%`).
   - Targeted mutation probe: **8 / 8 killed** across `codegraphen` and
     `higher-graphen`.

## v0.10.0

Finishes the 4 final cost-reduction & self-verifying-proof levers on top of
**`higher-graphen v0.14.0`** with zero new external dependencies and
`EXTRACTOR_VERSION` unchanged at `"13"` (no reindex required from `v0.9.0`):

1. **MCP `--preset core` (6 compact unified tools, `~731 tok` schema)**:
   - Default `--preset full` keeps all **20 tools** backward-compatible
     (`~2,419 tok`).
   - `--preset core` collapses them to 6 unified tools (`codegraph_inspect`,
     `codegraph_impact`, `codegraph_flow`, `codegraph_diff_impact`,
     `codegraph_analyze`, `codegraph_resolve`) cutting schema overhead by
     **69.8%**.
2. **Compact `diff-impact --summary` (MCP default `true`) + commit summary**:
   - Shrinks `diff-impact --commit 5605421` from **`15,384 → 4,567 chars`
     (-70.3%)** while embedding `commit_summary`, changed symbol names inside
     `file deltas`, `contract deltas`, `impacted crates`, and runnable
     `cargo test` commands.
3. **2-hop `possible_calls` E-Graph trait lifting & `impact --path`**:
   - Expands `compute_behavioral_equiv_class` 2 hops over `rev_with_impl` so
     `apply_patch_conn` surfaces `SpaceWriter::apply_space_patch`,
     `SqliteSpaceStore[SpaceWriter]::apply_space_patch`, and
     `SqliteSpaceTx::apply_space_patch` in one call (`57.69 ms`).
   - Adds `--path` / `path` target disambiguation on `impact`.
4. **Self-verifying `cut` (`to callers in cone` + `cut defs`)**:
   - Attaches direct `calls` callers of `to` inside the `s-t` cone and 1-line
     definition snippets of `min_cut` vertices (`62.25 ms` on T2).
5. **Claude Code A/B benchmark (`claude-opus-5-6`, `--preset core`, 3 tasks)**:
   - Total tokens: **`1,046,900 → 793,939 tok` (-24.2%, won 3/3 tasks)**.
   - Wall time: **`167.64 → 138.21 s` (-17.6%)**.
   - T3 (`commit 5605421`): **`-31.8% tok / -32.5% wall / -12.8% cost`** (and
     lower `cache_creation` than baseline: `67,917` vs `68,276`).
   - `codegraphen` arm progression: `v0.8.0` `1,116,669` → `v0.7.0` `976,648` →
     `v0.9.0` `878,090` → **`v0.10.0` `793,939 tok` (-28.9% vs `v0.8.0`)**.

## v0.9.0

Implements all 8 trace-driven fixes & HigherGraphen-deepening levers on top
of **`higher-graphen v0.14.0`** with zero new external dependencies and MCP
tool count kept strictly at **20** (`~2,404 tok` schema).
`EXTRACTOR_VERSION = "13"` (auto-rebuilds & `VACUUM`s existing indexes):

1. **Basename-qualified `path`/`cut`, condensed `s-t` DAG, `indirect_in_cone`**:
   - Fixes bare `(:643)` elision in `format_path` (`architecture.rs:643`) and
     qualifies duplicate/short labels in `min_cut` & `bottleneck_summary`.
   - Adds `condensed_dag` (6 paths on T2) and automatic `indirect_in_cone`
     summary on `cut` and `path` even when `include_indirect = false`.
2. **E-Graph behavioral equivalence class & runnable `cargo test` commands**:
   - Uses HigherGraphen `EGraph` to group target symbols with trait methods and
     thin wrappers (`equiv class`), lifting transitive trait dispatch callers
     (`transitive_trait_dispatch`).
   - Attaches runnable `cargo test` commands (`suggested_test_commands`) on
     `MinimalTestPlan`.
3. **Materialized DBSP `dbsp_test_reach` cache (integer surrogate PKs)**:
   - Stores reverse test reachability (`target_pk`, `test_pk`, `min_hops`,
     `has_definite`) incrementally via `SpacePatchZSetDelta` with full-rebuild
     parity (`17.41 MB` DB on `higher-graphen`, down from `30.74 MB` with text
     keys; `cold sync` `3.69 s`).
4. **SCIP primary graph promotion**:
   - `evidence --action ingest --format scip` and `sync` auto-ingest now
     promote high-confidence (`>= 0.90`) SCIP edges into primary `hg_incidences`
     via `SpacePatch`, clearing redundant `possible_calls` while keeping
     `source_kind: scip` and `ReviewStatus::Unreviewed`.
5. **Structural commit diff (`--commit <SHA>` / `commit` MCP arg)**:
   - Parses before/after git blobs to emit `file_summaries`
     (`+added ~sig ~body -removed`), `impacted_crates` (1-hop reverse
     workspace dependents via `depends_on`, `prod_callers`, and `Cargo.toml`),
     and `contract_deltas` even after subsequent line shifts.
6. **Cross-repo workspace federation (`src/federation.rs`)**:
   - Reads `[federation] linked_repos` in `.codegraphen.toml` or `--link-repo`
     / `linked_repos`, building a HigherGraphen `Morphism`
     (`ReviewStatus::Unreviewed`) to surface downstream callers.
7. **Claude Code A/B benchmark (`claude-opus-5-6`, 3 tasks)**:
   - **Won 3/3 tasks on BOTH total tokens AND wall time**:
     - T1: `318,925 → 307,919 tok` (**-3.5%**) / `43.91 → 30.58 s` (**-30.4%**)
     - T2: `228,216 → 198,805 tok` (**-12.9%**) / `30.16 → 28.27 s` (**-6.3%**, `Bash` `5 → 2`)
     - T3: `415,775 → 371,366 tok` (**-10.7%**) / `70.23 → 54.09 s` (**-23.0%**)
     - **Total**: `962,916 → 878,090 tok` (**-8.8%**) / `144.30 → 112.94 s` (**-21.7%**);
       `codegraphen` arm improved **`1,116,669 (v0.8.0) → 878,090 tok (-21.4%)`**.

## v0.8.0

Upgrades to **`higher-graphen v0.14.0`**, adds a zero-dependency pure-Rust
binary SCIP protobuf wire decoder (`index.scip`), true incremental Z-set
`symbol_metrics` updates, Axis A real-agent trace fixes (`FromStr`/`TryFrom`/
`impl Trait`/`dyn Trait` indirect capture, `SoundnessCertificate`,
`path`/`cut --include-indirect`, 1-line `bottleneck_summary` on `path`, inline
`contract_deltas` on `diff-impact`), and Axis B mathematical kernels (typed
effect/layer/lock cellular sheaf, Dowker homology, E-Graph quotient space,
temporal co-change hypergraph, DBSP incremental TC) while keeping the MCP
tool count at **20** (`~2,365 tok` schema). `EXTRACTOR_VERSION = "12"`
(auto-rebuilds & `VACUUM`s existing indexes):

1. **Zero-dep binary SCIP decoder & true incremental Z-set metrics**:
   - `src/scip.rs`: decodes binary protobuf `index.scip` (`Document`,
     `Occurrence`, `SymbolInformation`, `Relationship`) with zero new crate
     dependencies; auto-ingests `.codegraphen/index.scip` during `sync` and
     adds `format: "scip"` to `codegraph_evidence`.
   - `apply_zset_metric_delta_sql`: updates `symbol_metrics` (`in_deg`,
     `out_deg`, `two_hop_in` incl. 1-hop outgoing expansion) incrementally on
     non-reset syncs with exact parity against full reindex.
2. **Axis A — fewer fallback `Bash` reads**:
   - Captures Rust `.parse::<T>()`, `from_str`, `try_from`, `try_into`,
     `impl Trait`, and `dyn Trait` indirect sites as candidate references.
   - Adds `SoundnessCertificate` on `impact` and `cut`.
   - Adds `--include-indirect` / `include_indirect` on `path` and `cut`, plus
     a compact 1-line `bottleneck_summary` (`min_cut`, `art`, `bridges`) on
     multi-hop reachable `path` results (`40.54 ms` on `T2`).
   - Adds inline `contract_deltas` (changed `pub fn`/`struct`/`enum`/`trait`/
     DDL lines) on `diff-impact` (`134.63 ms` on `HEAD~1`, 74 targets).
3. **Axis B — HigherGraphen v0.14.0 math kernels (MCP stays 20 tools)**:
   - Upgrades `topology sheaf` to function-level non-constant typed
     effect/layer/lock cellular sheaf (`EFFECT_IO`, `EFFECT_DB`, `EFFECT_UNSAFE`,
     `EFFECT_PANIC`, layer monotonicity, lock-order cycle detection; `24.55 ms`).
   - Adds `dowker` (`H_0/H_1/H_2`, `23.28 ms`), `egraph` (congruence-closure
     quotient, `24->11` cells, `25.42 ms`), `cochange` (temporal co-change
     hypergraph with PMI & explicit `association_only`/`Unreviewed` caveat,
     `16.45 ms`), and `dbsp` (bounded incremental transitive closure
     insert/delete `parity=true`, `24.88 ms`) modes to `codegraph_topology`.
4. **Benchmarks & Claude Code A/B (`claude-opus-5-6`, 3 tasks)**:
   - DB size (`higher-graphen`, 357 files / 6,637 defined / 32,392 incidences):
     **`16.43 MB`**, noop sync **`11.44 ms`**, `overview symbols` **`5.39 ms`**,
     `diff-impact HEAD~1 d3` **`134.63 ms`**.
   - **T3 (`commit 5605421`)**: **`698,360 → 425,611 tok` (-39.1% tok /
     -14.4% cost / -60.8% wall / -8 turns)**.
   - **T2 `codegraphen` arm** improved `354,014 → 294,354 tok` (`-16.9%`,
     `11 → 9 turns`) vs `v0.7.0`.
   - **Total (3 tasks)**: `1,214,181 → 1,116,669 tok` (**-8.0% tok / -7.6%
     cost / -39.2% wall / -3 turns**; single-run variance on T1/T2 baselines).

## v0.7.0

Upgrades to **`higher-graphen v0.13.0`** (adding `higher-graphen-evidence`),
wires higher-order `#[cfg(...)]` contexts, Dimension-2 `code.module_face`
2-cells, precomputed `symbol_metrics` (**69.7× faster `overview symbols`**),
and 3 new CLI/MCP tools (`codegraph_scenario`, `codegraph_topology`,
`codegraph_evidence`; 20 tools total). `EXTRACTOR_VERSION = "11"` (auto-rebuilds
& `VACUUM`s existing indexes):

1. **Higher-order extraction & fast `symbol_metrics` cache**:
   - Extracts Rust `#[cfg(feature = "...")]`, `#[cfg(target_os = "...")]`, and
     `#[cfg(test)]` attributes into `hg_cell_contexts` (`context:cfg:*`).
   - Materializes compact Dimension-2 `code.module_face` 2-cells bound to
     file 1-cells (removed safely before boundary files during incremental sync).
   - Adds `symbol_metrics` (degree + 2-hop fan-in cache) and `evidence_records`
     sidecar tables; invokes `SpacePatch::to_zset_delta` on incremental sync.
   - `overview symbols`: **`194.58 → 2.79 ms` (69.7× faster)**!
   - `higher-graphen` DB size (346 files / 8,236 defined / 31,881 incidences):
     **`16.23 MB`** (including new 2-cells, `#[cfg]` contexts, and sidecars).
2. **Upgraded `diff-impact`, `impact`, `overview`, and `audit`**:
   - `diff-impact`: Local PPR caller ranking, `WhyProvenance` minimal witness
     chains (`why:`), submodular knapsack + Pareto frontier tradeoff note, and
     optional `--topology` persistence drift (Bottleneck / Wasserstein-1).
   - `impact`: non-redundant batch VOI observation planning (`plan_batch_voi`).
   - `overview`: `--mode mdl` lossless supernode compression (`173.0 → 135.0
     bits`, ratio `0.78` on `apply_patch`), plus Local PPR `custom_scores` for
     seeded `symbols` views.
   - `audit`: compact Hodge gradient/curl ratio, FCA duplicate-responsibility
     clusters, cellular sheaf `H^1`, crate layer order violations, spec links,
     and evidence count (`65.30 ms`, `323 tok`).
3. **3 new CLI/MCP tools (total 20 tools, `~2,324 tok` schema)**:
   - `codegraph_scenario` (`what-if` DPO dangling check / `conflicts` critical
     pairs across concurrent git refs; `3.86 ms`).
   - `codegraph_topology` (`homology|hodge|sheaf|fca|mdl|slice|zset`;
     `0.36–20.33 ms`).
   - `codegraph_evidence` (`ingest` LCOV / SCIP-JSON / LSP-calls / witness
     JSON & Bayesian `summary`).
4. **Claude Code A/B benchmark (`claude-opus-5-6`, 3 tasks)**:
   - **T3 (`commit 5605421` blast radius + tests)**: **`545,954 → 319,677 tok`
     (-41.4% tok / -22.1% cost / -26.4% wall / -4 turns)**.
   - **T1 (`apply_patch` impact + minimal tests)**: **`410,172 → 302,957 tok`
     (-26.1% tok / -13.7% cost / -22.0% wall)**.
   - **Total (3 tasks)**: `1,124,012 → 976,648 tok` (**-13.1% tok / -7.5%
     cost / -12.8% wall**; T2 had single-run variance on baseline 7 turns vs
     11 turns).

## v0.6.0

Upgrades to **`higher-graphen v0.12.0`** (Schema v3 integer surrogate keys,
WAL cold-open retry, and exact `s-t` path-intersection `cut`), drops SQLite DB
size by **79.3%** vs `v0.5.2` (`68.91 → 14.28 MB`), speeds up `diff-impact`
by **3.9×–5.1×**, and cuts Claude Code T2 path/cut tokens by **55.7%**
(`EXTRACTOR_VERSION = "10"`, auto-rebuilds & `VACUUM`s existing indexes):

1. **Integer surrogate keys (`higher-graphen-store-sqlite 0.12.0` Schema v3)**:
   - Adapts all SQL queries and `find_shortest_path` bidirectional BFS to
     integer `space_pk`, `cell_pk`, `uri_pk`, `from_pk`, `to_pk` keys and
     `hg_uris` interning.
   - `higher-graphen` DB size: `68.91 MB (v0.5.2) → 33.95 MB (v0.5.3) →`
     **`14.28 MB (v0.6.0)`** (`-79.3%`; `hg_incidences` `14.94 → 2.25 MB`,
     `idx_hg_inc_to` `10.12 → 1.39 MB`, `idx_hg_inc_from` `10.35 → 1.35 MB`).
   - WAL cold-open retry eliminates `set_journal_mode_wal: database is locked`
     under simultaneous multi-process startup.
2. **Exact `s-t` path-intersection `cut` (`with_between_seeds_only(true)`)**:
   - Eliminates dead-end fan-out truncation on `cut`:
     `run_architecture_input_lift -> Id::new` now returns exact untruncated
     `subgraph: 34 cells`, 2 min-cut sets, 5 articulation points, and 20
     bridges in `30.05 ms` (cutting Claude Code T2 by **-55.7% tokens / -48.8%
     API cost / -34.7% wall time** with zero file `Read` calls).
3. **Shared `ReverseCallGraph` (2.3×–3.9× faster analysis)**:
   - Loads `calls`, `possible_calls`, `references`, and `implements_method`
     once per `impact`/`diff-impact` and shares it across `prod_callers`,
     abstract interpretation, and minimal-test selection.
   - `impact Id::new --summary`: `183.23 → 78.16 ms` (`-57.3%`).
   - `diff-impact HEAD~1 d3`: `317.39 → 81.28 ms` (`-74.4%`, `5.1×` vs `v0.5.2`).
4. **Inline VOI call-site snippet, compact `diff-impact`, tighter MCP schemas**:
   - `RecommendedObservation::site_snippet` attaches a compact 1-line source
     snippet directly on top-3 `next best check` items.
   - `format_diff_impact` summarizes `>8` targets by file and deduplicates
     `covers=[... (+N more)]` (`16,158 → 11,322 chars` on `HEAD~1`).
   - Tightened MCP tool descriptions preserve all 17 tool names/schemas while
     cutting `tools/list` overhead `2,172 → 1,891 tok` (`-12.9%`).

## v0.5.3

Compresses the SQLite index by **>50%** (speeding up both cold indexing and
every warm query) and adds a real-agent Claude Code A/B benchmark to `README.md`
(`EXTRACTOR_VERSION = "9"`, auto-rebuilds & `VACUUM`s existing indexes):

1. **Compact SQLite storage (`68.91 MB → 33.95 MB`, `-50.7%` on `higher-graphen`; `-56.6%` vs fragmented `78.25 MB`)**:
   - **Compact 80-bit `inc_id` (`i:<20-hex>`)**: Replaces verbose ~193-byte
     string incidence IDs, shrinking `hg_incidences` and all covering indexes
     dramatically (`idx_hg_inc_space_rel` `7.36 → 1.80 MB`, primary autoindex
     `6.51 → 0.99 MB`, `idx_hg_inc_to` `10.12 → 3.97 MB`).
   - **Disk-backed lazy `snippet`**: Stores `""` in `symbol_payloads.snippet`
     (`8.03 → 1.73 MB`), records canonical `hg_meta.repo_root`, and hydrates
     verbatim snippets directly from disk on `load_payload` (falling back
     cleanly to `signature` if a file was removed).
   - **Trimmed `contains` provenance & rebuild `VACUUM`**: Omits unused
     `source_local_id` on non-rebindable `contains` edges and runs best-effort
     `VACUUM;` after full rebuilds/upgrades.
2. **Faster indexing and queries**:
   - Cold full `sync` on `higher-graphen` drops `2.81 s → 2.25 s` (`-19.9%`).
   - Every warm MCP query is faster with smaller B-trees (`brief` `4.07 → 3.46 ms`,
     `verify` `31.26 → 21.99 ms`, `cut` `35.22 → 25.54 ms`,
     `impact Id::new --summary` `228.67 → 183.23 ms`,
     `diff-impact HEAD~1 d3` `417.88 → 317.39 ms`).
3. **Real AI agent A/B benchmark (`claude -p`, `claude-opus-5-6`)**:
   - Across 3 multi-file tasks on `higher-graphen`, `codegraphen v0.5.3` MCP
     won on tokens and API cost in **3/3 tasks**: **-29.6% total tokens**
     (`1.36M → 0.96M`), **-25.2% API cost** (`$2.75 → $2.06`), **-26.9%
     cache-creation tokens**, and up to **-39.9% tokens / -36.9% cost** on
     multi-hop impact analysis.

## v0.5.2

Improves `minimal tests` selection in `diff-impact` and `impact`
(`EXTRACTOR_VERSION` unchanged at `"8"`, no index rebuild required):

1. **In-memory reverse graph & adaptive deepening**:
   - Loads `calls`, `possible_calls`, and `references` edges once into an
     in-memory reverse adjacency map (eliminating nested per-node SQLite queries).
   - Starts at `initial_depth = max(depth, 6)` and automatically deepens only
     still-uncovered universe items up to `max(depth, 12)` (`auto_deepened`,
     `searched_depth`).
   - When targets still remain uncovered at `searched_depth`, prints a clear
     hint: `(pass --depth N to search deeper)`.
2. **Co-changed test prioritization**:
   - `diff-impact --git-diff` extracts tests touched in the same diff (and
     callables inside modified dedicated test files) and selects them in Tier 0
     before any other tests, tagging them with `[changed]` (`co_changed: true`).
   - If a co-changed test has no static link to the changed symbols (e.g.
     CLI/fixture/macro tests), retains up to 3 sorted co-changed tests within
     the budget so regression tests are never dropped.
3. **Monotonic distance-tiered coverage selection**:
   - Replaces single-pass raw-weight greedy selection with 5 monotonic tiers on
     HigherGraphen's `WeightedCoverageSelector`:
     - Tier 0: co-changed tests (`git diff`)
     - Tier 1: close definite tests (`d <= 2`, `calls` only)
     - Tier 2: near tests (`d <= 4`)
     - Tier 3: medium tests (`d <= 6`)
     - Tier 4: deep fallback (`d <= searched_depth`) only for still-uncovered items
   - Raising `--depth` (e.g. `6 -> 15`) never replaces close or co-changed
     focused tests with a distant catch-all test.

## v0.5.1

Fixes 4 field-report findings on `v0.5.0` (`EXTRACTOR_VERSION = "8"`,
auto-rebuilds existing indexes):

1. **`callers` reports omitted non-definite candidates**:
   - Added `count_direct_candidate_callers` and `callers_with_notes` so CLI
     `callers` and MCP `codegraph_callers` print
     `(+N non-definite candidate caller(s) omitted; use \`impact\` to inspect)`
     when unknown-receiver `.f()`, `references`, trait dispatch, or unresolved
     same-name calls exist.
2. **Value-less `diff-impact --git-diff`**:
   - Configured `--git-diff` with `num_args = 0..=1, default_missing_value = ""`
     and merged both unstaged and staged (`--cached`) diffs when no ref is
     supplied.
3. **Deeper, balanced `minimal tests` selection**:
   - Preloads test IDs once, raises reverse depth to `max_depth.max(6)` and
     per-target node cap to `2,000`, traverses `possible_calls` and
     `references` (at step cost `3` vs `1` for definite `calls`), caps
     additional depth-1 prod callers in the universe at `30` (weight `2` vs `10`
     for direct targets), and reports `targets X/Y` alongside weight coverage.
4. **VOI `next best check` non-zero `gain` & honest candidate confidence**:
   - Single-candidate `possible_calls` / soft edges now carry `0.50` confidence
     instead of `0.95`, and `recommend_next_observations` uses
     `posterior = 0.999` with priors clamped (`references <= 0.75`, others
     `<= 0.90`) so confirming any non-definite candidate yields strictly
     positive `expected_information_gain`.

## v0.5.0

Unlocks all five previously unused HigherGraphen reasoning/structural engines,
adds hierarchical `crate -> file -> symbol` zoom with native HG filtering, and
fixes 4 real-world Rust accuracy/UX findings (`higher-graphen v0.11.0`,
`EXTRACTOR_VERSION = "7"`, auto-rebuilds existing indexes):

### 5 HigherGraphen Engines Unlocked
- **Minimal test set selection (`coverage::WeightedCoverageSelector`)**:
  - `diff-impact` (and `impact --tests-minimal` / hubs with `>5` test callers)
    computes the minimal set of tests covering changed symbols (weight 10) and
    depth-1 production callers (weight 3), surfacing any `uncovered` targets.
    Empirical check on `higher-graphen`: `Id::new` shrinks `222 -> 11` tests
    (95.0% fewer tests); `CompletionReviewRequest::new` +
    `run_architecture_input_lift` shrinks `16 -> 2` tests (87.5% fewer).
- **Value-of-Information next observation (`uncertainty::score_multi_claim_information_gain`)**:
  - Ranks non-definite candidates (`possible_calls`, `references`,
    `trait_dispatch`, `unresolved_call:...`) by entropy reduction vs inspection
    cost and upstream fan-in, surfacing top 3 `next best check` sites directly
    in `impact` and `diff-impact`.
- **Multi-hop abstract interpretation (`abstract_interpretation::run_fixpoint` + `demote_definite`)**:
  - Propagates `definite` vs `possible` reachability backwards across
    non-definite edges so multi-hop `possible callers (multi-hop)` surface
    with honest `soundness: sound|unknown` and explicit `loss_regions`.
- **Unified `diff-impact` & 2-seed bounded `cut` (`subgraph::analyze_subgraph_in`)**:
  - New CLI `codegraphen diff-impact [--targets ...] [--git-diff [REF]]` /
    MCP `codegraph_diff_impact` combines all 5 HG engines in one call with
    `preferred_context_ids` (prod-first) and `excluded_cell_types`.
  - New CLI `codegraphen cut <FROM> <TO>` / MCP `codegraph_cut` reports
    bounded minimum vertex-cut sets, articulation points, and bridge counts
    (independent of lexicographic seed order).
- **Architecture invariants (`.codegraphen.toml` `[[invariants]]`) & spec correspondence (`correspondence`)**:
  - Evaluates `forbidden`, `always_before` (`ModelChecker`), and `acyclic`
    (`find_simple_cycles_in`) rules in `audit` and `diff-impact` with witness
    paths.
  - Surfaces structural code ↔ spec ↔ test overlap/drift findings via
    `derive_correspondence_candidates`.

### Hierarchical Zoom & Native HG Filtering
- Promotes `file:<rel_path>` to `Dimension(1)`, adds `Dimension(2)`
  `crate:<group>` cells and aggregated cross-file/cross-crate `depends_on`
  edges (`higher-graphen` cold index: `79 MB -> 69 MB`, `2.6s`).
- `overview --level <symbols|files|crates|auto>` / MCP
  `codegraph_overview(level=...)` uses native `BudgetedProjectionInput`
  dimension/type filters (eliminating the `unresolved_total` over-fetch hack).

### 4 Field-Report Fixes
1. **Unknown-receiver `.f()` calls (`Command::args` -> `Scratch::args`)**:
   - Infers constructor/builder/unit-struct receiver types (`Command::new().args()`,
     `let c = Checker;`), expands `is_stdlib_concrete_type` &
     `is_generic_method_name` (`args`, `arg`, `env`, `output`, `status`, ...),
     blocks production-to-test method binding, and routes unknown-receiver &
     single-letter generic-param Rust `.f()` calls strictly to `possible_calls`
     candidates (never confirmed `calls`).
2. **`#[path = "..."] mod x;` resolution**:
   - Persists declared `#[path = "..."]` aliases in `mod_path_aliases` and
     resolves relative / `crate::` calls like `product::product_source()` and
     `cases::rejected_domain()` across incremental syncs.
3. **`--summary` production callers upfront & prod-first `boundary`**:
   - Keeps `prod callers (N):` visible upfront in `--summary` mode whenever
     `N <= DEFAULT_IMPACT_MAX_CALLERS`, passes `preferred_context_ids` to HG
     `analyze_subgraph_in`, and seeds prod boundaries ahead of test boundaries.
4. **Function values in `.map`/`.and_then`/`.any`, macros & inline `mod`**:
   - Fixes inline `mod` free functions (`owner_type.is_some()` instead of
     `scope_prefix.is_some()`), handles `Self::` value refs, and extracts bare
     and scoped function-value references inside macro token trees
     (`assert!`, `assert_eq!`, `json!`, etc.).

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

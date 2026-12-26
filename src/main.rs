//! CLI entrypoint for `codegraphen`.

use clap::{Parser, Subcommand};
use codegraphen::{
    format, hook, mcp, scope_spec::CycleScopeMode, sync_repository_with_options, verify, worktree,
    AnalyzerRegistry, CodeGraphQuery, Result, SyncOptions, DEFAULT_IMPACT_MAX_CALLERS,
};
use std::path::{Path, PathBuf};

#[derive(Debug, Parser)]
#[command(
    name = "codegraphen",
    version,
    about = "Incremental code graph CLI & MCP server built on HigherGraphen"
)]
struct Cli {
    /// Path to the SQLite index database (defaults to `<repo>/.codegraphen/index.db`).
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    /// Target repository root (used to locate `.codegraphen/index.db` and for MCP `--auto-sync`).
    #[arg(long, global = true)]
    repo: Option<PathBuf>,
    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Index a repository directory (same incremental engine as sync).
    Index {
        /// Repository root directory (defaults to `--repo` or `.`).
        #[arg(value_name = "REPO")]
        repo_path: Option<PathBuf>,
        /// Skip files with syntax or UTF-8 errors instead of failing the sync.
        #[arg(long)]
        lenient: bool,
        /// Additional spec/DSL file extensions (without dot) to index in `context:spec`.
        #[arg(long = "spec-ext", value_delimiter = ',')]
        spec_ext: Vec<String>,
    },
    /// Incrementally synchronize changes in a repository directory.
    Sync {
        /// Repository root directory (defaults to `--repo` or `.`).
        #[arg(value_name = "REPO")]
        repo_path: Option<PathBuf>,
        /// Skip files with syntax or UTF-8 errors instead of failing the sync.
        #[arg(long)]
        lenient: bool,
        /// Additional spec/DSL file extensions (without dot) to index in `context:spec`.
        #[arg(long = "spec-ext", value_delimiter = ',')]
        spec_ext: Vec<String>,
    },
    /// Search symbols by ranked substring match.
    Search {
        /// Search pattern.
        pattern: String,
        /// Optional symbol kind filter (e.g. function, method, struct, trait, spec_section).
        #[arg(long)]
        kind: Option<String>,
        /// Optional substring filter against repository-relative file path.
        #[arg(long)]
        path: Option<String>,
        /// Optional HigherGraphen context filter (`code`, `test`, `spec`).
        #[arg(long)]
        context: Option<String>,
        /// Include unresolved placeholder cells in search results.
        #[arg(long)]
        include_unresolved: bool,
        /// Include full `sym:...` cell IDs in text output.
        #[arg(long)]
        show_ids: bool,
        /// Maximum number of results.
        #[arg(long, default_value_t = 30)]
        limit: usize,
    },
    /// List symbols defined in a source file ordered by line number.
    Outline {
        /// Repository-relative file path or unique suffix.
        path: String,
        /// Show signature lines instead of `kind name`.
        #[arg(long)]
        signatures: bool,
    },
    /// Show verbatim snippet (or signature) and grouped relations for one or more symbols.
    Context {
        /// One or more cell identifiers or short symbol names.
        #[arg(required = true)]
        targets: Vec<String>,
        /// Show only signature lines instead of full verbatim bodies.
        #[arg(long)]
        signatures: bool,
        /// Include unresolved placeholder relations (e.g. stdlib calls).
        #[arg(long)]
        include_unresolved: bool,
        /// Include test callers (from test files and `#[cfg(test)]` modules).
        #[arg(long)]
        include_tests: bool,
    },
    /// Combined snippet, immediate relations, and multi-hop callers in one call.
    Brief {
        /// Full cell identifier or short symbol name.
        target: String,
        /// Maximum caller hop depth.
        #[arg(long, default_value_t = 2)]
        depth: usize,
        /// Show only signature line instead of full verbatim body.
        #[arg(long)]
        signatures: bool,
        /// Include test callers.
        #[arg(long)]
        include_tests: bool,
    },
    /// Expand N-hop callers (reverse impact graph) grouped by file.
    Callers {
        /// Full cell identifier or short symbol name.
        target: String,
        /// Maximum hop depth to expand.
        #[arg(long, default_value_t = 3)]
        depth: usize,
        /// Relation type to traverse.
        #[arg(long, default_value = "calls")]
        relation: String,
        /// Include test files and `#[cfg(test)]` modules in caller results.
        #[arg(long)]
        include_tests: bool,
    },
    /// Expand N-hop callees (forward call graph) grouped by file.
    Callees {
        /// Full cell identifier or short symbol name.
        target: String,
        /// Maximum hop depth to expand.
        #[arg(long, default_value_t = 3)]
        depth: usize,
        /// Relation type to traverse.
        #[arg(long, default_value = "calls")]
        relation: String,
        /// Include unresolved placeholder callees.
        #[arg(long)]
        include_unresolved: bool,
    },
    /// Find the shortest directed path between two symbols or cell IDs.
    Path {
        /// Source cell identifier or short symbol name.
        from: String,
        /// Target cell identifier or short symbol name.
        to: String,
        /// Relation type to traverse.
        #[arg(long, default_value = "calls")]
        relation: String,
        /// Maximum traversal depth.
        #[arg(long, default_value_t = 12)]
        max_depth: usize,
        /// Include indirect edges (`possible_calls`, `implements_method`).
        #[arg(long)]
        include_indirect: bool,
    },
    /// Find simple directed cycles over a relation type.
    Cycles {
        /// Relation type to inspect.
        #[arg(long, default_value = "calls")]
        relation: String,
        /// Maximum number of cycles to report.
        #[arg(long, default_value_t = 20)]
        max_cycles: usize,
        /// Exit with non-zero status when one or more cycles are detected.
        #[arg(long)]
        fail_on_cycles: bool,
        /// Repeatable repository-relative file or directory glob(s) scoping cycle detection.
        #[arg(long = "path")]
        paths: Vec<String>,
        /// Scope matching mode when `--path` is set (`intersecting` or `closed`).
        #[arg(long = "scope-mode", default_value_t = CycleScopeMode::Intersecting)]
        scope_mode: CycleScopeMode,
    },
    /// Show summary statistics for the indexed graph.
    Stats,
    /// Compute a guaranteed HigherGraphen impact report (prod/test callers, candidates, specs, obstructions).
    Impact {
        /// Full cell identifier or short symbol name.
        target: String,
        /// Maximum reverse caller hop depth.
        #[arg(long, default_value_t = 3)]
        depth: usize,
        /// Maximum definite callers before switching to dominator summarization.
        #[arg(long, default_value_t = DEFAULT_IMPACT_MAX_CALLERS)]
        max_callers: usize,
        /// Always render compact dominator & boundary summary instead of full raw callers.
        #[arg(long)]
        summary: bool,
        /// Force weighted set-cover minimal test plan even when test fan-in is small.
        #[arg(long)]
        tests_minimal: bool,
        /// Optional repository-relative path substring to disambiguate target symbol.
        #[arg(long)]
        path: Option<String>,
        /// Optional linked repository path for federated downstream caller lookup.
        #[arg(long = "link-repo")]
        link_repos: Vec<String>,
    },
    /// Unified change-set impact across explicit targets or `git diff` using all 5 HigherGraphen engines.
    DiffImpact {
        /// Comma-separated or repeated target symbols (omit to read `git diff`).
        #[arg(long, value_delimiter = ',')]
        targets: Vec<String>,
        /// Optional git ref for `git diff <REF>` when `--targets` is empty (omit value for staged+unstaged diff).
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        git_diff: Option<String>,
        /// Optional commit SHA or `A..B` range for structural commit blast-radius analysis.
        #[arg(long)]
        commit: Option<String>,
        /// Maximum traversal depth.
        #[arg(long, default_value_t = 3)]
        depth: usize,
        /// Optional maximum number of tests selected by weighted set cover.
        #[arg(long)]
        max_tests: Option<usize>,
        /// Include finite homology and persistence drift summary.
        #[arg(long)]
        topology: bool,
        /// Emit compact summary output without verbose `covers=[...]` arrays.
        #[arg(long)]
        summary: bool,
        /// Optional linked repository path for federated downstream caller lookup.
        #[arg(long = "link-repo")]
        link_repos: Vec<String>,
    },
    /// Compute bounded minimum vertex-cut sets and articulation points separating two symbols.
    Cut {
        /// Source symbol cell ID or short name.
        from: String,
        /// Target symbol cell ID or short name.
        to: String,
        /// Maximum forward traversal depth.
        #[arg(long, default_value_t = 8)]
        depth: usize,
        /// Include indirect edges (`possible_calls`, `implements_method`).
        #[arg(long)]
        include_indirect: bool,
    },
    /// Compute a budgeted hierarchical overview powered by HigherGraphen projection.
    Overview {
        /// Optional seed symbol cell ID or short name to scope the neighborhood.
        #[arg(long)]
        seed: Option<String>,
        /// Maximum BFS depth when `--seed` is provided.
        #[arg(long, default_value_t = 2)]
        depth: usize,
        /// Maximum number of prioritized symbols to include.
        #[arg(long, default_value_t = 25)]
        budget: usize,
        /// Hierarchy zoom level (`symbols`, `files`, `crates`, or `auto`).
        #[arg(long)]
        level: Option<String>,
        /// Show signature lines instead of `kind name`.
        #[arg(long)]
        signatures: bool,
        /// Overview mode (`budgeted` default or `mdl` supernode compression).
        #[arg(long)]
        mode: Option<String>,
    },
    /// Persist an accepted call/relation resolution and immediately upgrade the graph edge.
    Resolve {
        /// Caller cell identifier or short symbol name.
        #[arg(long)]
        from: String,
        /// Resolved callee cell identifier or short symbol name.
        #[arg(long)]
        target: String,
        /// Relation type to resolve.
        #[arg(long, default_value = "calls")]
        relation: String,
        /// Optional human or workflow review notes.
        #[arg(long)]
        notes: Option<String>,
    },
    /// Remove a previously persisted accepted resolution and its materialized edge.
    Unresolve {
        /// Caller cell identifier or short symbol name (required unless `--key` is set).
        #[arg(long)]
        from: Option<String>,
        /// Target cell identifier or short symbol name (required unless `--key` is set).
        #[arg(long)]
        target: Option<String>,
        /// Relation type of the resolution.
        #[arg(long, default_value = "calls")]
        relation: String,
        /// Optional direct resolution key to remove.
        #[arg(long)]
        key: Option<String>,
    },
    /// List persisted accepted resolutions in `hg_accepted_resolutions`.
    Resolutions {
        /// Optional caller symbol filter.
        #[arg(long)]
        from: Option<String>,
        /// Optional relation type filter.
        #[arg(long)]
        relation: Option<String>,
    },
    /// Verify reachability (`forbidden`) or ordering (`always_before`) over call & boundary edges.
    Verify {
        /// Entry symbol cell ID, short name, or selector (`crate:<name>`, `context:*`, path prefix).
        #[arg(long)]
        from: String,
        /// Optional required guard symbol/selector that must precede `--target` on all paths.
        #[arg(long)]
        before: Option<String>,
        /// Forbidden sink/target (symbol, `boundary:config:`, `boundary:db:`, `unresolved:*`, or stdlib sink like `std::fs::` / `Command::new`).
        #[arg(long)]
        target: String,
        /// Maximum path depth explored.
        #[arg(long, default_value_t = 12)]
        max_depth: usize,
        /// Include ambiguous `possible_calls` edges during verification.
        #[arg(long)]
        include_possible: bool,
        /// Exit with non-zero status when status is `unsafe`, `violated`, or `unknown`.
        #[arg(long)]
        fail_on_unsafe: bool,
    },
    /// Run a HigherGraphen `IncidenceConsistencyEngine` audit across the repository.
    Audit {
        /// Emit `UncoveredRegion` obstructions for production callables without test callers.
        #[arg(long)]
        check_test_coverage: bool,
        /// Exit with non-zero status when `math_summary.layer_order_violations > 0`.
        #[arg(long)]
        fail_on_layer_violation: bool,
        /// Repeatable repository-relative file or directory glob(s) scoping the audit.
        #[arg(long = "path")]
        paths: Vec<String>,
        /// Scope matching mode when `--path` is set (`intersecting` or `closed`).
        #[arg(long = "scope-mode", default_value_t = CycleScopeMode::Intersecting)]
        scope_mode: CycleScopeMode,
    },
    /// Run a warm JSON-RPC 2.0 MCP server over stdio.
    Mcp {
        /// Automatically run fast incremental sync before read tools when `--repo` is set.
        #[arg(long)]
        auto_sync: bool,
        /// Skip files with syntax or UTF-8 errors during auto-sync and default `codegraph_sync`.
        #[arg(long)]
        lenient: bool,
        /// Tool schema preset: `full` (20 tools, default) or `core` (6 compact unified tools).
        #[arg(long, default_value = "full")]
        preset: String,
    },
    /// Run DPO `what-if` or concurrent branch `conflicts` critical-pair analysis.
    Scenario {
        /// Submode: `what-if` or `conflicts`.
        #[arg(long, default_value = "what-if")]
        mode: String,
        /// Target symbol for `what-if` removal simulation.
        #[arg(long)]
        target: Option<String>,
        /// Base git ref A for `conflicts`.
        #[arg(long)]
        ref_a: Option<String>,
        /// Base git ref B for `conflicts`.
        #[arg(long)]
        ref_b: Option<String>,
    },
    /// Run HigherGraphen topology/math analysis (`homology|hodge|sheaf|fca|mdl|slice|zset|dowker|egraph|cochange|dbsp`).
    Topology {
        /// Analysis kind (`homology`, `hodge`, `sheaf`, `fca`, `mdl`, `slice`, `zset`, `dowker`, `egraph`, `cochange`, `dbsp`).
        analysis: String,
        /// Optional target symbol (for `mdl` or `slice`).
        #[arg(long)]
        target: Option<String>,
        /// Optional base git ref (for `homology` drift).
        #[arg(long)]
        base_ref: Option<String>,
        /// High-sensitivity sources for noninterference check (`slice` mode).
        #[arg(long = "high-source", value_delimiter = ',')]
        high_sources: Vec<String>,
        /// Low-sensitivity sinks for noninterference check (`slice` mode).
        #[arg(long = "low-sink", value_delimiter = ',')]
        low_sinks: Vec<String>,
        /// Sanitizer symbols blocking taint flow (`slice` mode).
        #[arg(long = "sanitizer", value_delimiter = ',')]
        sanitizers: Vec<String>,
        /// Maximum output items / subgraph cap.
        #[arg(long, default_value_t = 24)]
        limit: usize,
    },
    /// Ingest LCOV/SCIP/witness/xiryu evidence, run on-demand LSP disambiguation, or summarize records.
    Evidence {
        /// Action: `ingest`, `summary`, or `lsp-resolve`.
        #[arg(long, default_value = "summary")]
        action: String,
        /// Format for `ingest`: `lcov`, `trace`, `scip`, `scip-json`, `lsp-calls`, `witness`, or `xiryu`.
        #[arg(long)]
        format: Option<String>,
        /// Input file path for `ingest`.
        #[arg(long)]
        path: Option<PathBuf>,
        /// Optional target symbol filter for `lsp-resolve`.
        #[arg(long)]
        target: Option<String>,
        /// Optional explicit LSP server command override for `lsp-resolve`.
        #[arg(long = "lsp-cmd")]
        lsp_cmd: Option<String>,
        /// Maximum items shown in summary.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Agent lifecycle hook handler: reads hook JSON from stdin, resolves the edited file's
    /// git worktree root, incrementally syncs its index, and prints `{}`.
    Hook {
        /// Skip files with syntax or UTF-8 errors instead of failing.
        #[arg(long)]
        lenient: bool,
    },
}

fn resolve_db_path(explicit_db: Option<&Path>, repo: Option<&Path>) -> PathBuf {
    if let Some(db) = explicit_db {
        return db.to_path_buf();
    }
    if let Some(root) = repo {
        return root.join(".codegraphen").join("index.db");
    }
    if let Ok(cwd) = std::env::current_dir() {
        if let Some(root) = worktree::find_repo_root(&cwd) {
            return root.join(".codegraphen").join("index.db");
        }
    }
    PathBuf::from(".codegraphen").join("index.db")
}

fn resolve_sync_repo(explicit_repo: Option<PathBuf>) -> PathBuf {
    if let Some(root) = explicit_repo {
        return worktree::resolve_repo_root(&root);
    }
    std::env::current_dir()
        .ok()
        .and_then(|cwd| worktree::find_repo_root(&cwd))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn main() {
    if let Err(err) = run() {
        eprintln!("codegraphen error: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let registry = AnalyzerRegistry::with_defaults();

    match cli.command {
        Command::Index {
            repo_path,
            lenient,
            spec_ext,
        }
        | Command::Sync {
            repo_path,
            lenient,
            spec_ext,
        } => {
            let repo_root = resolve_sync_repo(repo_path.or(cli.repo));
            let db_path = resolve_db_path(cli.db.as_deref(), Some(&repo_root));
            let report = sync_repository_with_options(
                &repo_root,
                &db_path,
                &registry,
                SyncOptions {
                    lenient,
                    spec_extensions: spec_ext,
                },
            )?;
            if cli.json {
                print_json(&report)?;
            } else {
                let seeded_part = if report.seeded_from_main {
                    " | seeded"
                } else {
                    ""
                };
                let reindexed_part = if report.reindexed { " | reindexed" } else { "" };
                let skipped_part = if report.files_skipped > 0 {
                    format!(" | skipped: {}", report.files_skipped)
                } else {
                    String::new()
                };
                println!(
                    "files: +{} ~{} -{} (={} unchanged) | cells: +{} ~{} -{} | incidences: +{} ~{} -{} | unresolved: {}{}{}{}",
                    report.files_added,
                    report.files_modified,
                    report.files_deleted,
                    report.files_unchanged,
                    report.cells_added,
                    report.cells_updated,
                    report.cells_removed,
                    report.incidences_added,
                    report.incidences_updated,
                    report.incidences_removed,
                    report.unresolved_cells,
                    seeded_part,
                    reindexed_part,
                    skipped_part
                );
                for warn in &report.parse_warnings {
                    println!("  warn {}: {}", warn.rel_path, warn.reason);
                }
            }
        }
        Command::Search {
            pattern,
            kind,
            path,
            context,
            include_unresolved,
            show_ids,
            limit,
        } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            let hits = query.search_in_context(
                &pattern,
                kind.as_deref(),
                path.as_deref(),
                context.as_deref(),
                include_unresolved,
                limit,
            )?;
            if cli.json {
                print_json(&hits)?;
            } else {
                println!("{}", format::format_search(&hits, show_ids));
            }
        }
        Command::Outline { path, signatures } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            let (resolved, items) = query.outline(&path)?;
            if cli.json {
                print_json(&items)?;
            } else {
                println!("{}", format::format_outline(&resolved, &items, signatures));
            }
        }
        Command::Context {
            targets,
            signatures,
            include_unresolved,
            include_tests,
        } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            let contexts = query.context_many(&targets, include_unresolved, include_tests)?;
            if cli.json {
                if contexts.len() == 1 {
                    print_json(&contexts[0])?;
                } else {
                    print_json(&contexts)?;
                }
            } else {
                let parts: Vec<String> = contexts
                    .iter()
                    .map(|ctx| format::format_context(ctx, signatures))
                    .collect();
                println!("{}", parts.join("\n---\n"));
            }
        }
        Command::Brief {
            target,
            depth,
            signatures,
            include_tests,
        } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            let brief = query.brief(&target, depth, include_tests)?;
            if cli.json {
                print_json(&brief)?;
            } else {
                println!("{}", format::format_brief(&brief, signatures));
            }
        }
        Command::Callers {
            target,
            depth,
            relation,
            include_tests,
        } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            let (nodes, omitted_tests, omitted_candidates) =
                query.callers_with_notes(&target, &relation, depth, include_tests)?;
            if cli.json {
                print_json(&nodes)?;
            } else {
                println!(
                    "{}",
                    format::format_hops_grouped_with_notes(
                        &nodes,
                        omitted_tests,
                        omitted_candidates
                    )
                );
            }
        }
        Command::Callees {
            target,
            depth,
            relation,
            include_unresolved,
        } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            let nodes = query.callees(&target, &relation, depth, include_unresolved)?;
            if cli.json {
                print_json(&nodes)?;
            } else {
                println!("{}", format::format_hops_grouped(&nodes));
            }
        }
        Command::Path {
            from,
            to,
            relation,
            max_depth,
            include_indirect,
        } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            let result =
                query.path_with_options(&from, &to, &relation, max_depth, include_indirect)?;
            if cli.json {
                print_json(&result)?;
            } else {
                println!("{}", format::format_path(&result));
            }
        }
        Command::Cycles {
            relation,
            max_cycles,
            fail_on_cycles,
            paths,
            scope_mode,
        } => {
            verify::validate_relation_type(&relation)?;
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            verify::ensure_db_exists(&db_path)?;
            let query = CodeGraphQuery::open(&db_path)?;
            let cycles = query.cycles_scoped(&relation, max_cycles, &paths, scope_mode)?;
            if cli.json {
                print_json(&cycles)?;
            } else {
                if paths.is_empty() {
                    println!("cycles found: {}", cycles.len());
                } else {
                    println!(
                        "cycles found: {} (scope: [{}], mode: {})",
                        cycles.len(),
                        paths.join(", "),
                        scope_mode
                    );
                }
                for cycle in &cycles {
                    println!("  {}", cycle.vertex_cell_ids.join(" -> "));
                }
            }
            if fail_on_cycles && !cycles.is_empty() {
                std::process::exit(1);
            }
        }
        Command::Stats => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            let stats = query.stats()?;
            if cli.json {
                print_json(&stats)?;
            } else {
                println!(
                    "files: {} | defined_cells: {} | unresolved_cells: {} | incidences: {} | payloads: {}",
                    stats.files,
                    stats.defined_cells,
                    stats.unresolved_cells,
                    stats.incidences,
                    stats.payloads
                );
            }
        }
        Command::Impact {
            target,
            depth,
            max_callers,
            summary,
            tests_minimal,
            path,
            link_repos,
        } => {
            let repo_root = cli
                .repo
                .clone()
                .map(|r| worktree::resolve_repo_root(&r))
                .or_else(|| {
                    std::env::current_dir()
                        .ok()
                        .and_then(|cwd| worktree::find_repo_root(&cwd))
                });
            let db_path = resolve_db_path(cli.db.as_deref(), repo_root.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            let report = query.impact_filtered(
                &target,
                path.as_deref(),
                depth,
                Some(max_callers),
                summary,
                tests_minimal,
                repo_root.as_deref(),
                &link_repos,
            )?;
            if cli.json {
                print_json(&report)?;
            } else {
                println!("{}", format::format_impact(&report));
            }
        }
        Command::DiffImpact {
            targets,
            git_diff,
            commit,
            depth,
            max_tests,
            topology,
            summary,
            link_repos,
        } => {
            let repo_root = cli
                .repo
                .clone()
                .map(|r| worktree::resolve_repo_root(&r))
                .or_else(|| {
                    std::env::current_dir()
                        .ok()
                        .and_then(|cwd| worktree::find_repo_root(&cwd))
                });
            let db_path = resolve_db_path(cli.db.as_deref(), repo_root.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            let report = query.diff_impact_full(
                repo_root.as_deref(),
                &targets,
                git_diff.as_deref(),
                commit.as_deref(),
                depth,
                max_tests,
                topology,
                &link_repos,
            )?;
            if cli.json {
                print_json(&report)?;
            } else if summary {
                println!("{}", format::format_diff_impact_compact(&report));
            } else {
                println!("{}", format::format_diff_impact(&report));
            }
        }
        Command::Cut {
            from,
            to,
            depth,
            include_indirect,
        } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            let report = query.cut_with_options(&from, &to, depth, include_indirect)?;
            if cli.json {
                print_json(&report)?;
            } else {
                println!("{}", format::format_cut(&report));
            }
        }
        Command::Overview {
            seed,
            depth,
            budget,
            level,
            signatures,
            mode,
        } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            if mode.as_deref() == Some("mdl") {
                let mdl = query.overview_mdl(seed.as_deref(), budget.max(12))?;
                if cli.json {
                    print_json(&mdl)?;
                } else {
                    println!("{}", format::format_mdl_overview(&mdl));
                }
            } else {
                let report =
                    query.overview_with_level(seed.as_deref(), depth, budget, level.as_deref())?;
                if cli.json {
                    print_json(&report)?;
                } else {
                    println!("{}", format::format_overview(&report, signatures));
                }
            }
        }
        Command::Scenario {
            mode,
            target,
            ref_a,
            ref_b,
        } => {
            let repo_root = cli
                .repo
                .clone()
                .map(|r| worktree::resolve_repo_root(&r))
                .or_else(|| {
                    std::env::current_dir()
                        .ok()
                        .and_then(|cwd| worktree::find_repo_root(&cwd))
                });
            let db_path = resolve_db_path(cli.db.as_deref(), repo_root.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            let report = query.scenario(
                repo_root.as_deref(),
                &mode,
                target.as_deref(),
                ref_a.as_deref(),
                ref_b.as_deref(),
            )?;
            if cli.json {
                print_json(&report)?;
            } else {
                println!("{}", format::format_scenario(&report));
            }
        }
        Command::Topology {
            analysis,
            target,
            base_ref,
            high_sources,
            low_sinks,
            sanitizers,
            limit,
        } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            let report = query.topology(
                &analysis,
                target.as_deref(),
                base_ref.as_deref(),
                &high_sources,
                &low_sinks,
                &sanitizers,
                limit,
            )?;
            if cli.json {
                print_json(&report)?;
            } else {
                println!("{}", format::format_topology(&report));
            }
        }
        Command::Evidence {
            action,
            format,
            path,
            target,
            lsp_cmd,
            limit,
        } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let mut query = CodeGraphQuery::open(&db_path)?;
            let report = if action == "lsp-resolve" {
                let repo_root = resolve_sync_repo(cli.repo.clone());
                query.lsp_disambiguate(&repo_root, target.as_deref(), lsp_cmd.as_deref(), limit)?
            } else {
                query.evidence_mut(&action, format.as_deref(), path.as_deref(), limit)?
            };
            if cli.json {
                print_json(&report)?;
            } else {
                println!("{}", format::format_evidence(&report));
            }
            if action == "lsp-resolve" && codegraphen::lsp::has_lsp_startup_failure(&report) {
                std::process::exit(1);
            }
        }
        Command::Resolve {
            from,
            target,
            relation,
            notes,
        } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let mut query = CodeGraphQuery::open(&db_path)?;
            let res = query.accept_resolution(&from, &target, &relation, notes.as_deref())?;
            if cli.json {
                print_json(&res)?;
            } else {
                println!("{}", format::format_resolution_mutation(&res));
            }
        }
        Command::Unresolve {
            from,
            target,
            relation,
            key,
        } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let mut query = CodeGraphQuery::open(&db_path)?;
            let res = query.remove_resolution(
                from.as_deref(),
                target.as_deref(),
                &relation,
                key.as_deref(),
            )?;
            if cli.json {
                print_json(&res)?;
            } else {
                println!("{}", format::format_resolution_mutation(&res));
            }
        }
        Command::Resolutions { from, relation } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            let records = query.list_resolutions(from.as_deref(), relation.as_deref())?;
            if cli.json {
                print_json(&records)?;
            } else {
                println!("{}", format::format_resolutions(&records));
            }
        }
        Command::Verify {
            from,
            before,
            target,
            max_depth,
            include_possible,
            fail_on_unsafe,
        } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            verify::ensure_db_exists(&db_path)?;
            let query = CodeGraphQuery::open(&db_path)?;
            let report = query.verify(
                &from,
                before.as_deref(),
                &target,
                max_depth,
                include_possible,
            )?;
            if cli.json {
                print_json(&report)?;
            } else {
                println!("{}", format::format_verify(&report));
            }
            if fail_on_unsafe && matches!(report.status.as_str(), "unsafe" | "violated" | "unknown")
            {
                std::process::exit(1);
            }
        }
        Command::Audit {
            check_test_coverage,
            fail_on_layer_violation,
            paths,
            scope_mode,
        } => {
            let repo_root = cli
                .repo
                .clone()
                .map(|r| worktree::resolve_repo_root(&r))
                .or_else(|| {
                    std::env::current_dir()
                        .ok()
                        .and_then(|cwd| worktree::find_repo_root(&cwd))
                });
            let db_path = resolve_db_path(cli.db.as_deref(), repo_root.as_deref());
            verify::ensure_db_exists(&db_path)?;
            let query = CodeGraphQuery::open(&db_path)?;
            let report = query.audit_scoped(
                repo_root.as_deref(),
                check_test_coverage,
                &paths,
                scope_mode,
            )?;
            if cli.json {
                print_json(&report)?;
            } else {
                println!("{}", format::format_audit(&report));
            }
            if fail_on_layer_violation
                && report
                    .math_summary
                    .as_ref()
                    .is_none_or(|m| m.layer_order_violations > 0)
            {
                std::process::exit(1);
            }
        }
        Command::Mcp {
            auto_sync,
            lenient,
            preset,
        } => {
            let default_repo = if let Some(repo) = cli.repo.as_deref() {
                Some(worktree::resolve_repo_root(repo))
            } else if cli.db.is_none() {
                std::env::current_dir()
                    .ok()
                    .and_then(|cwd| worktree::find_repo_root(&cwd))
            } else {
                None
            };
            let db_path = resolve_db_path(cli.db.as_deref(), default_repo.as_deref());
            mcp::run_stdio_server_with_preset(
                &db_path,
                cli.db.is_some(),
                default_repo.as_deref(),
                auto_sync,
                lenient,
                &preset,
            )?;
        }
        Command::Hook { lenient } => {
            hook::run_hook(cli.db.as_deref(), cli.repo.as_deref(), lenient, &registry);
        }
    }
    Ok(())
}

fn print_json<T: serde::Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

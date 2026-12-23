//! CLI entrypoint for `codegraphen`.

use clap::{Parser, Subcommand};
use codegraphen::{
    format, mcp, sync_repository_with_options, worktree, AnalyzerRegistry, CodeGraphQuery, Result,
    SyncOptions,
};
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Debug, Parser)]
#[command(
    name = "codegraphen",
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
        repo: Option<PathBuf>,
        /// Skip files with syntax or UTF-8 errors instead of failing the sync.
        #[arg(long)]
        lenient: bool,
    },
    /// Incrementally synchronize changes in a repository directory.
    Sync {
        /// Repository root directory (defaults to `--repo` or `.`).
        repo: Option<PathBuf>,
        /// Skip files with syntax or UTF-8 errors instead of failing the sync.
        #[arg(long)]
        lenient: bool,
    },
    /// Search symbols by ranked substring match.
    Search {
        /// Search pattern.
        pattern: String,
        /// Optional symbol kind filter (e.g. function, method, struct, trait).
        #[arg(long)]
        kind: Option<String>,
        /// Optional substring filter against repository-relative file path.
        #[arg(long)]
        path: Option<String>,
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
    },
    /// Find simple directed cycles over a relation type.
    Cycles {
        /// Relation type to inspect.
        #[arg(long, default_value = "calls")]
        relation: String,
        /// Maximum number of cycles to report.
        #[arg(long, default_value_t = 20)]
        max_cycles: usize,
    },
    /// Show summary statistics for the indexed graph.
    Stats,
    /// Run a warm JSON-RPC 2.0 MCP server over stdio.
    Mcp {
        /// Automatically run fast incremental sync before read tools when `--repo` is set.
        #[arg(long)]
        auto_sync: bool,
        /// Skip files with syntax or UTF-8 errors during auto-sync and default `codegraph_sync`.
        #[arg(long)]
        lenient: bool,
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
        Command::Index { repo, lenient } | Command::Sync { repo, lenient } => {
            let repo_root = resolve_sync_repo(repo.or(cli.repo));
            let db_path = resolve_db_path(cli.db.as_deref(), Some(&repo_root));
            let report = sync_repository_with_options(
                &repo_root,
                &db_path,
                &registry,
                SyncOptions { lenient },
            )?;
            if cli.json {
                print_json(&report)?;
            } else {
                let seeded_part = if report.seeded_from_main {
                    " | seeded"
                } else {
                    ""
                };
                let skipped_part = if report.files_skipped > 0 {
                    format!(" | skipped: {}", report.files_skipped)
                } else {
                    String::new()
                };
                println!(
                    "files: +{} ~{} -{} (={} unchanged) | cells: +{} ~{} -{} | incidences: +{} ~{} -{} | unresolved: {}{}{}",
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
            include_unresolved,
            show_ids,
            limit,
        } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            let hits = query.search(
                &pattern,
                kind.as_deref(),
                path.as_deref(),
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
            let nodes = query.callers(&target, &relation, depth, include_tests)?;
            if cli.json {
                print_json(&nodes)?;
            } else {
                println!("{}", format::format_hops_grouped(&nodes));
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
        } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            let result = query.path(&from, &to, &relation, max_depth)?;
            if cli.json {
                print_json(&result)?;
            } else {
                println!("{}", format::format_path(&result));
            }
        }
        Command::Cycles {
            relation,
            max_cycles,
        } => {
            let db_path = resolve_db_path(cli.db.as_deref(), cli.repo.as_deref());
            let query = CodeGraphQuery::open(&db_path)?;
            let cycles = query.cycles(&relation, max_cycles)?;
            if cli.json {
                print_json(&cycles)?;
            } else {
                println!("cycles found: {}", cycles.len());
                for cycle in cycles {
                    println!("  {}", cycle.vertex_cell_ids.join(" -> "));
                }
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
        Command::Mcp { auto_sync, lenient } => {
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
            mcp::run_stdio_server_with_config(
                &db_path,
                cli.db.is_some(),
                default_repo.as_deref(),
                auto_sync,
                lenient,
            )?;
        }
        Command::Hook { lenient } => {
            run_hook(cli.db.as_deref(), cli.repo.as_deref(), lenient, &registry);
        }
    }
    Ok(())
}

fn run_hook(
    explicit_db: Option<&Path>,
    fallback_repo: Option<&Path>,
    lenient: bool,
    registry: &AnalyzerRegistry,
) {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let target_path = extract_hook_target_path(&input)
        .or_else(|| fallback_repo.map(Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok());

    if let Some(path) = target_path {
        let maybe_repo_root = if fallback_repo.is_some() || explicit_db.is_some() {
            Some(worktree::resolve_repo_root(&path))
        } else {
            worktree::find_repo_root(&path)
        };
        if let Some(repo_root) = maybe_repo_root {
            let db_path = explicit_db
                .map(Path::to_path_buf)
                .unwrap_or_else(|| repo_root.join(".codegraphen").join("index.db"));
            if let Err(err) = sync_repository_with_options(
                &repo_root,
                &db_path,
                registry,
                SyncOptions { lenient },
            ) {
                eprintln!("codegraphen hook warning: {err}");
            }
        }
    }
    println!("{{}}");
}

fn extract_hook_target_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let candidates = [
        val.pointer("/toolCall/args/Path"),
        val.pointer("/toolCall/args/path"),
        val.pointer("/toolCall/args/file_path"),
        val.pointer("/toolCall/args/TargetFile"),
        val.pointer("/tool_input/file_path"),
        val.pointer("/tool_input/path"),
        val.get("cwd"),
        val.pointer("/workspacePaths/0"),
    ];
    let found = candidates
        .into_iter()
        .flatten()
        .find_map(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    found
}

fn print_json<T: serde::Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

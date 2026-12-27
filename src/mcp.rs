//! Zero-dependency JSON-RPC 2.0 stdio MCP server keeping warm SQLite connections
//! per repository / git worktree.

use crate::analyzer::AnalyzerRegistry;
use crate::error::{CodeGraphenError, Result};
use crate::format;
use crate::query::CodeGraphQuery;
use crate::reasoning::DEFAULT_IMPACT_MAX_CALLERS;
use crate::sync::{sync_repository_with_options, SyncOptions};
use crate::worktree;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

/// Runs a blocking MCP stdio server over newline-delimited JSON-RPC 2.0 messages.
pub fn run_stdio_server(
    db_path: &Path,
    default_repo: Option<&Path>,
    auto_sync: bool,
) -> Result<()> {
    run_stdio_server_with_options(db_path, default_repo, auto_sync, false)
}

/// Runs a blocking MCP stdio server with configurable default lenient parse mode.
pub fn run_stdio_server_with_options(
    db_path: &Path,
    default_repo: Option<&Path>,
    auto_sync: bool,
    lenient: bool,
) -> Result<()> {
    run_stdio_server_with_config(db_path, false, default_repo, auto_sync, lenient)
}

/// Runs a blocking MCP stdio server with explicit DB override and multi-worktree routing.
pub fn run_stdio_server_with_config(
    db_path: &Path,
    explicit_db: bool,
    default_repo: Option<&Path>,
    auto_sync: bool,
    lenient: bool,
) -> Result<()> {
    run_stdio_server_with_preset(
        db_path,
        explicit_db,
        default_repo,
        auto_sync,
        lenient,
        "full",
    )
}

/// Runs a blocking MCP stdio server with selectable tool preset (`"full"` = 20 tools, `"core"` = 6 tools).
pub fn run_stdio_server_with_preset(
    db_path: &Path,
    explicit_db: bool,
    default_repo: Option<&Path>,
    auto_sync: bool,
    lenient: bool,
    preset: &str,
) -> Result<()> {
    let mut queries = BTreeMap::new();
    if explicit_db && crate::storage_open::db_file_exists(db_path) {
        if let Ok(opened) = CodeGraphQuery::open_read_only(db_path) {
            if !opened.is_immutable() {
                queries.insert(db_path.to_path_buf(), opened);
            }
        }
    }
    let normalized_preset = match preset.trim().to_ascii_lowercase().as_str() {
        "core" => "core".to_owned(),
        "full" => "full".to_owned(),
        _ => {
            return Err(CodeGraphenError::InvalidInput(format!(
                "invalid MCP preset {preset:?}: expected \"full\" or \"core\""
            )));
        }
    };
    let mut state = ServerState {
        default_db_path: db_path.to_path_buf(),
        explicit_db,
        default_repo: default_repo.map(worktree::resolve_repo_root),
        auto_sync,
        lenient,
        preset: normalized_preset,
        registry: AnalyzerRegistry::with_defaults(),
        queries,
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut writer = io::BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(val) => val,
            Err(err) => {
                write_json_line(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": { "code": -32700, "message": format!("parse error: {err}") }
                    }),
                )?;
                continue;
            }
        };

        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);

        // Notifications have no `id` and expect no response.
        let Some(req_id) = id else {
            continue;
        };

        let response = match method {
            "initialize" => {
                let requested = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("2024-11-05");
                let protocol = if matches!(requested, "2024-11-05" | "2025-03-26" | "2025-06-18") {
                    requested
                } else {
                    "2024-11-05"
                };
                json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocolVersion": protocol,
                        "capabilities": { "tools": {} },
                        "serverInfo": {
                            "name": "codegraphen",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    }
                })
            }
            "ping" => json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "tools": if state.preset == "core" {
                        crate::mcp_schema::core_tool_definitions()
                    } else {
                        crate::mcp_schema::tool_definitions()
                    }
                }
            }),
            "tools/call" => handle_tool_call(&mut state, req_id, &params),
            other => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32601, "message": format!("method not found: {other}") }
            }),
        };

        write_json_line(&mut writer, &response)?;
    }

    Ok(())
}

struct ServerState {
    default_db_path: PathBuf,
    explicit_db: bool,
    default_repo: Option<PathBuf>,
    auto_sync: bool,
    lenient: bool,
    preset: String,
    registry: AnalyzerRegistry,
    queries: BTreeMap<PathBuf, CodeGraphQuery>,
}

fn write_json_line(writer: &mut impl Write, value: &Value) -> Result<()> {
    serde_json::to_writer(&mut *writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

fn handle_tool_call(state: &mut ServerState, req_id: Value, params: &Value) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let result = dispatch_tool(state, name, &args);
    match result {
        Ok(text) => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "content": [{ "type": "text", "text": text }],
                "isError": false
            }
        }),
        Err(err) => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "content": [{ "type": "text", "text": err.to_string() }],
                "isError": true
            }
        }),
    }
}

fn resolve_target(state: &ServerState, args: &Value) -> Result<(Option<PathBuf>, PathBuf)> {
    if let Some(raw_repo) = opt_str(args, "repo") {
        let repo_root = worktree::resolve_repo_root(Path::new(raw_repo));
        let use_default_db = (state.explicit_db && state.default_repo.is_none())
            || state
                .default_repo
                .as_ref()
                .is_some_and(|def| worktree::same_path(def, &repo_root));
        let db_path = if use_default_db {
            state.default_db_path.clone()
        } else {
            repo_root.join(".codegraphen").join("index.db")
        };
        return Ok((Some(repo_root), db_path));
    }
    if state.default_repo.is_some() || state.explicit_db {
        return Ok((state.default_repo.clone(), state.default_db_path.clone()));
    }
    Err(CodeGraphenError::InvalidInput(
        "missing `repo` argument (pass the repository or git worktree path)".to_owned(),
    ))
}

fn evict_cached_ro_if_disk(state: &mut ServerState, target_db: &Path) {
    let is_mem = crate::storage_open::parse_db_path(target_db).is_ok_and(|p| p.is_memory);
    if !is_mem
        && state
            .queries
            .get(target_db)
            .is_some_and(CodeGraphQuery::is_read_only)
    {
        state.queries.remove(target_db);
    }
}

fn maybe_auto_sync(
    state: &mut ServerState,
    target_repo: Option<&Path>,
    target_db: &Path,
) -> Result<()> {
    if !state.auto_sync {
        return Ok(());
    }
    let Some(repo) = target_repo else {
        return Ok(());
    };
    evict_cached_ro_if_disk(state, target_db);
    let report = sync_repository_with_options(
        repo,
        target_db,
        &state.registry,
        SyncOptions {
            lenient: state.lenient,
            spec_extensions: Vec::new(),
        },
    )?;
    if report.seeded_from_main
        || report.files_added > 0
        || report.files_modified > 0
        || report.files_deleted > 0
        || !state.queries.contains_key(target_db)
    {
        state.queries.insert(
            target_db.to_path_buf(),
            CodeGraphQuery::open_read_only(target_db)?,
        );
    }
    Ok(())
}

fn query_for<'a>(state: &'a mut ServerState, target_db: &Path) -> Result<&'a CodeGraphQuery> {
    let needs_open = state
        .queries
        .get(target_db)
        .is_none_or(CodeGraphQuery::is_immutable);
    if needs_open {
        let opened = CodeGraphQuery::open_read_only(target_db)?;
        state.queries.insert(target_db.to_path_buf(), opened);
    }
    state
        .queries
        .get(target_db)
        .ok_or_else(|| CodeGraphenError::InvalidInput("failed to open query cache".to_owned()))
}

fn query_for_mut<'a>(
    state: &'a mut ServerState,
    target_db: &Path,
) -> Result<&'a mut CodeGraphQuery> {
    let needs_rw = state
        .queries
        .get(target_db)
        .is_none_or(CodeGraphQuery::is_read_only);
    if needs_rw {
        evict_cached_ro_if_disk(state, target_db);
        let opened = CodeGraphQuery::open_read_write(target_db)?;
        state.queries.insert(target_db.to_path_buf(), opened);
    }
    state
        .queries
        .get_mut(target_db)
        .ok_or_else(|| CodeGraphenError::InvalidInput("failed to open query cache".to_owned()))
}

fn resolve_core_dispatch<'a>(
    name: &'a str,
    args: &'a Value,
    is_core: bool,
) -> Result<(&'a str, std::borrow::Cow<'a, Value>)> {
    use std::borrow::Cow;
    match name {
        "codegraph_resolve" if is_core && opt_str(args, "action") == Some("sync") => {
            Ok(("codegraph_sync", Cow::Borrowed(args)))
        }
        "codegraph_inspect" => {
            let mode = opt_str(args, "mode").unwrap_or("brief");
            let mapped = match mode {
                "search" => "codegraph_search",
                "outline" => "codegraph_outline",
                "context" => "codegraph_context",
                "brief" => "codegraph_brief",
                other => {
                    return Err(CodeGraphenError::InvalidInput(format!(
                        "invalid `mode` {other:?} for codegraph_inspect: expected \"search\", \"outline\", \"brief\", or \"context\""
                    )));
                }
            };
            Ok((mapped, Cow::Borrowed(args)))
        }
        "codegraph_flow" => {
            let mode = opt_str(args, "mode").unwrap_or("path");
            match mode {
                "cut" => Ok(("codegraph_cut", Cow::Borrowed(args))),
                "cycles" => Ok(("codegraph_cycles", Cow::Borrowed(args))),
                "path" => {
                    if args.get("depth").is_some() && args.get("max_depth").is_none() {
                        let mut cloned = args.clone();
                        if let (Some(map), Some(depth)) =
                            (cloned.as_object_mut(), args.get("depth").cloned())
                        {
                            map.insert("max_depth".to_owned(), depth);
                        }
                        return Ok(("codegraph_path", Cow::Owned(cloned)));
                    }
                    Ok(("codegraph_path", Cow::Borrowed(args)))
                }
                "verify" => {
                    let copy_depth = args.get("depth").is_some() && args.get("max_depth").is_none();
                    let copy_ind = args.get("include_indirect").is_some()
                        && args.get("include_possible").is_none();
                    if copy_depth || copy_ind {
                        let mut cloned = args.clone();
                        if let Some(map) = cloned.as_object_mut() {
                            if copy_depth {
                                if let Some(depth) = args.get("depth").cloned() {
                                    map.insert("max_depth".to_owned(), depth);
                                }
                            }
                            if copy_ind {
                                if let Some(ind) = args.get("include_indirect").cloned() {
                                    map.insert("include_possible".to_owned(), ind);
                                }
                            }
                        }
                        return Ok(("codegraph_verify", Cow::Owned(cloned)));
                    }
                    Ok(("codegraph_verify", Cow::Borrowed(args)))
                }
                other => Err(CodeGraphenError::InvalidInput(format!(
                    "invalid `mode` {other:?} for codegraph_flow: expected \"path\", \"cut\", \"cycles\", or \"verify\""
                ))),
            }
        }
        "codegraph_analyze" => {
            let mode = opt_str(args, "mode").unwrap_or("overview");
            match mode {
                "overview" => Ok(("codegraph_overview", Cow::Borrowed(args))),
                "audit" => Ok(("codegraph_audit", Cow::Borrowed(args))),
                "topology" => Ok(("codegraph_topology", Cow::Borrowed(args))),
                "evidence" => Ok(("codegraph_evidence", Cow::Borrowed(args))),
                "stats" => Ok(("codegraph_stats", Cow::Borrowed(args))),
                "scenario" => {
                    let mut cloned = args.clone();
                    if let Some(map) = cloned.as_object_mut() {
                        map.remove("mode");
                        if let Some(sm) = opt_str(args, "scenario_mode") {
                            map.insert("mode".to_owned(), Value::String(sm.to_owned()));
                        } else if opt_str(args, "target").is_none()
                            && (opt_str(args, "ref_a").is_some()
                                || opt_str(args, "ref_b").is_some())
                        {
                            map.insert("mode".to_owned(), Value::String("conflicts".to_owned()));
                        }
                    }
                    Ok(("codegraph_scenario", Cow::Owned(cloned)))
                }
                other => Err(CodeGraphenError::InvalidInput(format!(
                    "invalid `mode` {other:?} for codegraph_analyze: expected \"overview\", \"audit\", \"topology\", \"scenario\", \"evidence\", or \"stats\""
                ))),
            }
        }
        _ => Ok((name, Cow::Borrowed(args))),
    }
}

fn dispatch_tool(state: &mut ServerState, name: &str, args: &Value) -> Result<String> {
    let is_core = state.preset == "core";
    let (name, args_cow) = resolve_core_dispatch(name, args, is_core)?;
    let args = args_cow.as_ref();
    let (target_repo, target_db) = resolve_target(state, args)?;

    if name == "codegraph_sync" {
        let repo = target_repo.ok_or_else(|| {
            CodeGraphenError::InvalidInput(
                "missing `repo` argument and no default --repo configured".to_owned(),
            )
        })?;
        let lenient = opt_bool(args, "lenient", state.lenient);
        let spec_extensions = args
            .get("spec_extensions")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        evict_cached_ro_if_disk(state, &target_db);
        let report = sync_repository_with_options(
            &repo,
            &target_db,
            &state.registry,
            SyncOptions {
                lenient,
                spec_extensions,
            },
        )?;
        state.queries.insert(
            target_db.clone(),
            CodeGraphQuery::open_read_only(&target_db)?,
        );
        let mut msg = format!(
            "files: +{} ~{} -{} (={} unchanged) | cells: +{} ~{} -{} | incidences: +{} ~{} -{} | unresolved: {}",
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
            report.unresolved_cells
        );
        if report.seeded_from_main {
            msg.push_str(" | seeded");
        }
        if report.reindexed {
            msg.push_str(" | reindexed");
        }
        if report.files_skipped > 0 {
            msg.push_str(&format!(" | skipped: {}", report.files_skipped));
        }
        for warn in &report.parse_warnings {
            msg.push_str(&format!("\n  warn {}: {}", warn.rel_path, warn.reason));
        }
        return Ok(msg);
    }

    maybe_auto_sync(state, target_repo.as_deref(), &target_db)?;

    if name == "codegraph_resolve" {
        let action = req_str(args, "action")?;
        if action == "list" {
            let query = query_for(state, &target_db)?;
            let from = opt_str(args, "from");
            let relation = opt_str(args, "relation");
            let records = query.list_resolutions(from, relation)?;
            return Ok(format::format_resolutions(&records));
        }
        let query = query_for_mut(state, &target_db)?;
        return match action {
            "accept" => {
                let from = req_str(args, "from")?;
                let target = req_str(args, "target")?;
                let relation = opt_str(args, "relation").unwrap_or("calls");
                let notes = opt_str(args, "notes");
                let res = query.accept_resolution(from, target, relation, notes)?;
                Ok(format::format_resolution_mutation(&res))
            }
            "remove" => {
                let from = opt_str(args, "from");
                let target = opt_str(args, "target");
                let relation = opt_str(args, "relation").unwrap_or("calls");
                let key = opt_str(args, "key");
                let res = query.remove_resolution(from, target, relation, key)?;
                Ok(format::format_resolution_mutation(&res))
            }
            other => Err(CodeGraphenError::InvalidInput(format!(
                "invalid `action` {other:?}: expected {}",
                if is_core {
                    "\"accept\", \"remove\", \"list\", or \"sync\""
                } else {
                    "\"accept\", \"remove\", or \"list\""
                }
            ))),
        };
    }

    if name == "codegraph_evidence" {
        let action = opt_str(args, "action").unwrap_or("summary");
        let fmt = opt_str(args, "format");
        let path = opt_str(args, "path").map(Path::new);
        let target = opt_str(args, "target");
        let lsp_cmd = opt_str(args, "lsp_cmd");
        let limit = opt_usize(args, "limit", 20);
        let report = if action == "lsp-resolve" {
            let repo_root = target_repo
                .clone()
                .or_else(|| {
                    query_for(state, &target_db)
                        .ok()
                        .and_then(|q| q.repo_root().ok().flatten())
                        .map(PathBuf::from)
                })
                .unwrap_or_else(|| PathBuf::from("."));
            let query = query_for_mut(state, &target_db)?;
            query.lsp_disambiguate(&repo_root, target, lsp_cmd, limit)?
        } else if action == "ingest" {
            let query = query_for_mut(state, &target_db)?;
            query.evidence_mut(action, fmt, path, limit)?
        } else {
            let query = query_for(state, &target_db)?;
            query.evidence(action, fmt, path, limit)?
        };
        return Ok(format::format_evidence(&report));
    }

    let query = query_for(state, &target_db)?;

    match name {
        "codegraph_search" => {
            let pattern = req_str(args, "pattern")?;
            let kind = opt_str(args, "kind");
            let path = opt_str(args, "path");
            let context = opt_str(args, "context");
            let include_unresolved = opt_bool(args, "include_unresolved", false);
            let limit = opt_usize(args, "limit", 30);
            let hits =
                query.search_in_context(pattern, kind, path, context, include_unresolved, limit)?;
            Ok(format::format_search(&hits, false))
        }
        "codegraph_context" => {
            let targets = extract_targets(args)?;
            let signatures_only = opt_bool(args, "signatures_only", false);
            let include_unresolved = opt_bool(args, "include_unresolved", false);
            let include_tests = opt_bool(args, "include_tests", false);
            let contexts = query.context_many(&targets, include_unresolved, include_tests)?;
            let rendered: Vec<String> = contexts
                .iter()
                .map(|ctx| format::format_context(ctx, signatures_only))
                .collect();
            Ok(rendered.join("\n---\n"))
        }
        "codegraph_brief" => {
            let target = req_str(args, "target")?;
            let depth = opt_usize(args, "depth", 2);
            let signatures_only = opt_bool(args, "signatures_only", false);
            let include_tests = opt_bool(args, "include_tests", false);
            let brief = query.brief(target, depth, include_tests)?;
            Ok(format::format_brief(&brief, signatures_only))
        }
        "codegraph_callers" => {
            let target = req_str(args, "target")?;
            let depth = opt_usize(args, "depth", 3);
            let relation = opt_str(args, "relation").unwrap_or("calls");
            let include_tests = opt_bool(args, "include_tests", false);
            let (nodes, omitted_tests, omitted_candidates) =
                query.callers_with_notes(target, relation, depth, include_tests)?;
            Ok(format::format_hops_grouped_with_notes(
                &nodes,
                omitted_tests,
                omitted_candidates,
            ))
        }
        "codegraph_callees" => {
            let target = req_str(args, "target")?;
            let depth = opt_usize(args, "depth", 3);
            let relation = opt_str(args, "relation").unwrap_or("calls");
            let include_unresolved = opt_bool(args, "include_unresolved", false);
            let nodes = query.callees(target, relation, depth, include_unresolved)?;
            Ok(format::format_hops_grouped(&nodes))
        }
        "codegraph_path" => {
            let from = req_str(args, "from")?;
            let to = req_str(args, "to")?;
            let relation = opt_str(args, "relation").unwrap_or("calls");
            let max_depth = opt_usize(args, "max_depth", 12);
            let include_indirect = opt_bool(args, "include_indirect", false);
            let result =
                query.path_with_options(from, to, relation, max_depth, include_indirect)?;
            Ok(format::format_path(&result))
        }
        "codegraph_cycles" => {
            let relation = opt_str(args, "relation").unwrap_or("calls");
            crate::verify::validate_relation_type(relation)?;
            let max_cycles = opt_usize(args, "max_cycles", 20);
            let paths = opt_scope_paths(args)?;
            let scope_mode = opt_scope_mode(args)?;
            let cycles = query.cycles_scoped(relation, max_cycles, &paths, scope_mode)?;
            if cycles.is_empty() {
                return Ok("no cycles found".to_owned());
            }
            let lines: Vec<String> = cycles
                .into_iter()
                .map(|c| c.vertex_cell_ids.join(" -> "))
                .collect();
            Ok(lines.join("\n"))
        }
        "codegraph_outline" => {
            let path = req_str(args, "path")?;
            let signatures_only = opt_bool(args, "signatures_only", false);
            let (resolved, items) = query.outline(path)?;
            Ok(format::format_outline(&resolved, &items, signatures_only))
        }
        "codegraph_stats" => {
            let stats = query.stats()?;
            Ok(format!(
                "files: {} | defined_cells: {} | unresolved_cells: {} | incidences: {} | payloads: {}",
                stats.files,
                stats.defined_cells,
                stats.unresolved_cells,
                stats.incidences,
                stats.payloads
            ))
        }
        "codegraph_impact" => {
            let target = req_str(args, "target")?;
            let path_filter = opt_str(args, "path");
            let depth = opt_usize(args, "depth", 3);
            let max_callers = opt_usize(args, "max_callers", DEFAULT_IMPACT_MAX_CALLERS);
            let summary = opt_bool(args, "summary", false);
            let tests_minimal = opt_bool(args, "tests_minimal", false);
            let linked_repos = opt_str_vec(args, "linked_repos");
            let report = query.impact_filtered(
                target,
                path_filter,
                depth,
                Some(max_callers),
                summary,
                tests_minimal,
                target_repo.as_deref(),
                &linked_repos,
            )?;
            Ok(format::format_impact(&report))
        }
        "codegraph_diff_impact" => {
            let targets: Vec<String> = args
                .get("targets")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let git_ref = opt_str(args, "git_diff");
            let commit = opt_str(args, "commit");
            let depth = opt_usize(args, "depth", 3);
            let max_tests = args
                .get("max_tests")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let summary = opt_bool(args, "summary", true);
            let linked_repos = opt_str_vec(args, "linked_repos");
            let report = query.diff_impact_full(
                target_repo.as_deref(),
                &targets,
                git_ref,
                commit,
                depth,
                max_tests,
                false,
                &linked_repos,
            )?;
            if summary {
                Ok(format::format_diff_impact_compact(&report))
            } else {
                Ok(format::format_diff_impact(&report))
            }
        }
        "codegraph_cut" => {
            let from = req_str(args, "from")?;
            let to = req_str(args, "to")?;
            let depth = opt_usize(args, "depth", 8);
            let include_indirect = opt_bool(args, "include_indirect", false);
            let report = query.cut_with_options(from, to, depth, include_indirect)?;
            Ok(format::format_cut(&report))
        }
        "codegraph_overview" => {
            let seed = opt_str(args, "seed");
            let depth = opt_usize(args, "depth", 2);
            let budget = opt_usize(args, "budget", 25);
            let level = opt_str(args, "level");
            let signatures_only =
                opt_bool(args, "signatures_only", false) || opt_bool(args, "signatures", false);
            let report = query.overview_with_level(seed, depth, budget, level)?;
            Ok(format::format_overview(&report, signatures_only))
        }
        "codegraph_verify" => {
            let from = req_str(args, "from")?;
            let before = opt_str(args, "before");
            let target = req_str(args, "target")?;
            let max_depth = opt_usize(args, "max_depth", 12);
            let include_possible = opt_bool(args, "include_possible", false);
            let report = query.verify(from, before, target, max_depth, include_possible)?;
            Ok(format::format_verify(&report))
        }
        "codegraph_audit" => {
            let check_test_coverage = opt_bool(args, "check_test_coverage", false);
            let paths = opt_scope_paths(args)?;
            let scope_mode = opt_scope_mode(args)?;
            let report = query.audit_scoped(
                target_repo.as_deref(),
                check_test_coverage,
                &paths,
                scope_mode,
            )?;
            Ok(format::format_audit(&report))
        }
        "codegraph_scenario" => {
            let mode = opt_str(args, "mode").unwrap_or("what-if");
            let target = opt_str(args, "target");
            let ref_a = opt_str(args, "ref_a");
            let ref_b = opt_str(args, "ref_b");
            let report = query.scenario(target_repo.as_deref(), mode, target, ref_a, ref_b)?;
            Ok(format::format_scenario(&report))
        }
        "codegraph_topology" => {
            let analysis = req_str(args, "analysis")?;
            let opts = crate::topo_v018_host::TopologyOptions {
                analysis: analysis.to_owned(),
                target: opt_str(args, "target").map(str::to_owned),
                base_ref: opt_str(args, "base_ref").map(str::to_owned),
                high_sources: opt_str_vec(args, "high_sources"),
                low_sinks: opt_str_vec(args, "low_sinks"),
                sanitizers: opt_str_vec(args, "sanitizers"),
                limit: opt_usize(args, "limit", 24),
                method: opt_str(args, "method").map(str::to_owned),
                level: opt_str(args, "level").map(str::to_owned),
                weight: opt_str(args, "weight").map(str::to_owned),
                max_nodes: args
                    .get("max_nodes")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize),
            };
            let report = query.topology_with_options(&opts)?;
            Ok(format::format_topology(&report))
        }

        other => Err(CodeGraphenError::InvalidInput(format!(
            "unknown tool: {other}"
        ))),
    }
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| CodeGraphenError::InvalidInput(format!("missing required string `{key}`")))
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn opt_bool(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn opt_usize(args: &Value, key: &str, default: usize) -> usize {
    args.get(key)
        .and_then(Value::as_u64)
        .map_or(default, |v| v as usize)
}

fn opt_str_vec(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn opt_scope_paths(args: &Value) -> Result<Vec<String>> {
    let Some(val) = args.get("paths") else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let Some(arr) = val.as_array() else {
        return Err(CodeGraphenError::InvalidInput(
            "`paths` must be an array of glob strings".to_owned(),
        ));
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(CodeGraphenError::InvalidInput(
                "`paths` entries must be strings".to_owned(),
            ));
        };
        out.push(s.to_owned());
    }
    Ok(out)
}

fn opt_scope_mode(args: &Value) -> Result<crate::scope_spec::CycleScopeMode> {
    let Some(val) = args.get("scope_mode") else {
        return Ok(crate::scope_spec::CycleScopeMode::Intersecting);
    };
    if val.is_null() {
        return Ok(crate::scope_spec::CycleScopeMode::Intersecting);
    }
    let Some(raw) = val.as_str() else {
        return Err(CodeGraphenError::InvalidInput(
            "`scope_mode` must be \"intersecting\" or \"closed\"".to_owned(),
        ));
    };
    Ok(raw.parse::<crate::scope_spec::CycleScopeMode>()?)
}

fn extract_targets(args: &Value) -> Result<Vec<String>> {
    if let Some(val) = args.get("targets") {
        if let Some(single) = val.as_str() {
            return Ok(vec![single.to_owned()]);
        }
        if let Some(arr) = val.as_array() {
            let targets: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            if !targets.is_empty() {
                return Ok(targets);
            }
        }
    }
    if let Some(single) = opt_str(args, "target") {
        return Ok(vec![single.to_owned()]);
    }
    Err(CodeGraphenError::InvalidInput(
        "missing `targets` (string or array of strings)".to_owned(),
    ))
}

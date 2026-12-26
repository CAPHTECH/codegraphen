//! HigherGraphen `ModelChecker` property verification with multi-cell selectors,
//! boundary leak detection (`reads_config`, `reads_table`, `writes_table`), exact
//! unguarded-path BFS for `always_before`, and canonical stdlib side-effect sink matching.

use crate::error::Result;
use crate::model::VerifyReport;
use crate::reasoning::graph_path_cell_ids;
use crate::storage::CodeGraphDb;
use crate::sync_rules::is_stdlib_side_effect_sink;
use higher_graphen_core::Id;
use higher_graphen_reasoning::model_checking::{
    ModelChecker, ModelCheckingOptions, ModelCheckingQuery, SafetyStatus,
};
use rusqlite::params;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const KNOWN_SINK_PREFIXES: &[&str] = &[
    "std::fs::",
    "std::env::",
    "std::process::",
    "std::net::",
    "std::io::",
    "std::time::SystemTime::",
    "std::time::Instant::",
    "std::thread::",
    "fs::",
    "env::",
    "process::",
    "net::",
    "SystemTime::",
    "Instant::",
    "Command::",
    "File::",
    "OpenOptions::",
    "TcpStream::",
    "TcpListener::",
    "UdpSocket::",
];

const KNOWN_SINK_CALLS: &[&str] = &[
    "std::time::SystemTime::now",
    "std::time::Instant::now",
    "std::env::var",
    "std::env::var_os",
    "std::env::vars",
    "std::env::vars_os",
    "std::env::set_var",
    "std::env::remove_var",
    "std::env::args",
    "std::env::current_dir",
    "std::fs::write",
    "std::fs::read",
    "std::fs::read_to_string",
    "std::fs::remove_file",
    "std::fs::remove_dir",
    "std::fs::remove_dir_all",
    "std::fs::create_dir",
    "std::fs::create_dir_all",
    "std::fs::copy",
    "std::fs::rename",
    "std::fs::metadata",
    "std::fs::File::open",
    "std::fs::File::create",
    "std::fs::OpenOptions::new",
    "std::process::Command::new",
    "std::process::exit",
    "std::process::abort",
    "std::net::TcpStream::connect",
    "std::net::TcpListener::bind",
    "std::net::UdpSocket::bind",
    "std::io::stdin",
    "std::io::stdout",
    "std::io::stderr",
    "std::thread::spawn",
    "std::thread::sleep",
    "SystemTime::now",
    "Instant::now",
    "env::var",
    "env::var_os",
    "env::vars",
    "fs::write",
    "fs::read",
    "fs::read_to_string",
    "fs::remove_file",
    "fs::remove_dir_all",
    "File::open",
    "File::create",
    "OpenOptions::new",
    "Command::new",
    "TcpStream::connect",
    "TcpListener::bind",
    "UdpSocket::bind",
];

fn canonical_sink_selector(raw: &str) -> String {
    let t = raw.trim().trim_start_matches("::");
    const HEAD_MAP: &[(&str, &str)] = &[
        ("SystemTime::", "std::time::SystemTime::"),
        ("Instant::", "std::time::Instant::"),
        ("Command::", "std::process::Command::"),
        ("OpenOptions::", "std::fs::OpenOptions::"),
        ("File::", "std::fs::File::"),
        ("TcpStream::", "std::net::TcpStream::"),
        ("TcpListener::", "std::net::TcpListener::"),
        ("UdpSocket::", "std::net::UdpSocket::"),
        ("fs::", "std::fs::"),
        ("env::", "std::env::"),
        ("process::", "std::process::"),
        ("net::", "std::net::"),
    ];
    for (short, full) in HEAD_MAP {
        if let Some(rest) = t.strip_prefix(short) {
            return format!("{full}{rest}");
        }
    }
    t.to_owned()
}

fn is_valid_boundary_selector(raw: &str) -> bool {
    let t = raw.trim();
    t == "boundary:"
        || t == "boundary:config:"
        || t == "boundary:db:"
        || t.strip_prefix("boundary:config:")
            .is_some_and(|s| !s.is_empty())
        || t.strip_prefix("boundary:db:")
            .is_some_and(|s| !s.is_empty())
}

fn is_valid_empty_sink_selector(raw: &str) -> bool {
    let t = raw.trim().trim_start_matches("::");
    if is_valid_boundary_selector(t)
        || matches!(
            t,
            "unresolved:" | "unresolved:calls:" | "unresolved:imports:"
        )
    {
        return true;
    }
    if let Some(rest) = t.strip_prefix("unresolved:calls:") {
        return KNOWN_SINK_PREFIXES.contains(&rest) || KNOWN_SINK_CALLS.contains(&rest);
    }
    KNOWN_SINK_PREFIXES.contains(&t) || KNOWN_SINK_CALLS.contains(&t)
}

fn is_multi_cell_selector(raw: &str) -> bool {
    let t = raw.trim();
    t.starts_with("crate:")
        || t.starts_with("context:")
        || t.contains('/')
        || t.ends_with(".rs")
        || t.ends_with(".ts")
        || t.ends_with(".py")
        || is_valid_boundary_selector(t)
        || t.starts_with("unresolved:")
}

fn query_boundary_cells(db: &CodeGraphDb, raw: &str) -> Result<Vec<String>> {
    let t = raw.trim();
    let conn = db.space_store().connection();
    if t.ends_with(':') {
        let mut stmt = conn.prepare(
            "SELECT cell_id FROM hg_cells
             WHERE cell_type IN ('boundary.config', 'boundary.db')
               AND substr(cell_id, 1, length(?1)) = ?1
             ORDER BY cell_id",
        )?;
        let rows = stmt.query_map(params![t], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    } else {
        let mut stmt = conn.prepare(
            "SELECT cell_id FROM hg_cells
             WHERE cell_type IN ('boundary.config', 'boundary.db')
               AND cell_id = ?1
             ORDER BY cell_id",
        )?;
        let rows = stmt.query_map(params![t], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }
}

fn query_unresolved_cells(db: &CodeGraphDb, raw: &str) -> Result<Vec<String>> {
    let t = raw.trim();
    let conn = db.space_store().connection();
    if t.ends_with(':') {
        let mut stmt = conn.prepare(
            "SELECT cell_id FROM hg_cells
             WHERE cell_type = 'code.unresolved'
               AND substr(cell_id, 1, length(?1)) = ?1
             ORDER BY cell_id",
        )?;
        let rows = stmt.query_map(params![t], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    } else {
        let mut stmt = conn.prepare(
            "SELECT cell_id FROM hg_cells
             WHERE cell_type = 'code.unresolved'
               AND cell_id = ?1
             ORDER BY cell_id",
        )?;
        let rows = stmt.query_map(params![t], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }
}

fn tail_two_segments(raw: &str) -> String {
    let segs: Vec<&str> = raw.split("::").filter(|s| !s.is_empty()).collect();
    if segs.len() >= 2 {
        format!("{}::{}", segs[segs.len() - 2], segs[segs.len() - 1])
    } else {
        raw.to_owned()
    }
}

fn query_sink_cells(db: &CodeGraphDb, raw: &str) -> Result<Vec<String>> {
    let t = raw.trim().trim_start_matches("::");
    let canon = canonical_sink_selector(t);
    let conn = db.space_store().connection();
    if t.ends_with("::") {
        let full_pref = canon.clone();
        let short_mod = t.trim_end_matches("::");
        let tail_mod = short_mod.rsplit("::").next().unwrap_or(short_mod);
        let tail_pref = format!("{tail_mod}::");
        let mut stmt = conn.prepare(
            "SELECT cell_id FROM hg_cells
             WHERE cell_type = 'code.unresolved'
               AND (substr(label, 1, length(?1)) = ?1
                    OR substr(label, 1, length(?2)) = ?2
                    OR substr(label, 1, length(?3)) = ?3)
             ORDER BY cell_id",
        )?;
        let rows = stmt.query_map(params![full_pref, t, tail_pref], |r| r.get::<_, String>(0))?;
        return rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into);
    }
    let tail2 = tail_two_segments(t);
    let cid_canon = format!("unresolved:calls:{canon}");
    let cid_raw = format!("unresolved:calls:{t}");
    let cid_tail = format!("unresolved:calls:{tail2}");
    let mut stmt = conn.prepare(
        "SELECT cell_id FROM hg_cells
         WHERE cell_type = 'code.unresolved'
           AND (label = ?1 OR label = ?2 OR label = ?3
                OR cell_id = ?4 OR cell_id = ?5 OR cell_id = ?6)
         ORDER BY cell_id",
    )?;
    let rows = stmt.query_map(
        params![canon, t, tail2, cid_canon, cid_raw, cid_tail],
        |r| r.get::<_, String>(0),
    )?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

fn query_defined_matching_cells(db: &CodeGraphDb, raw: &str) -> Result<Vec<String>> {
    let suffix = format!("::{raw}");
    let mut stmt = db.space_store().connection().prepare(
        "SELECT cell_id FROM hg_cells
         WHERE cell_type IN ('code.function', 'code.method', 'code.const')
           AND (label = ?1
                OR (length(label) > length(?2)
                    AND substr(label, length(label) - length(?2) + 1) = ?2))
         ORDER BY cell_id",
    )?;
    let rows = stmt.query_map(params![raw, suffix], |r| r.get::<_, String>(0))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

fn resolve_target_cells(db: &CodeGraphDb, raw: &str) -> Result<(Vec<String>, bool)> {
    let trimmed = raw.trim();
    if is_valid_boundary_selector(trimmed) {
        return Ok((query_boundary_cells(db, trimmed)?, true));
    }
    if trimmed.starts_with("unresolved:") {
        let allow_empty = is_valid_empty_sink_selector(trimmed);
        return Ok((query_unresolved_cells(db, trimmed)?, allow_empty));
    }
    // Always check ALL defined symbols first (including ambiguous multi-match `Command::new`, R2).
    let mut combined = BTreeSet::new();
    if is_multi_cell_selector(trimmed) {
        for id in db.resolve_selector_cells(trimmed)? {
            combined.insert(id);
        }
    } else if let Ok(exact) = db.resolve_target_cell(trimmed) {
        combined.insert(exact);
    } else {
        for id in query_defined_matching_cells(db, trimmed)? {
            combined.insert(id);
        }
    }
    let sink_like =
        is_valid_empty_sink_selector(trimmed) || is_stdlib_side_effect_sink(trimmed, trimmed, None);
    if sink_like || trimmed.ends_with("::") {
        for id in query_sink_cells(db, trimmed)? {
            combined.insert(id);
        }
    }
    let allow_empty = is_valid_empty_sink_selector(trimmed);
    Ok((combined.into_iter().collect(), allow_empty))
}

fn resolve_cells(db: &CodeGraphDb, raw: &str, strict_single: bool) -> Result<Vec<String>> {
    let trimmed = raw.trim();
    if is_multi_cell_selector(trimmed) {
        let found = db.resolve_selector_cells(trimmed)?;
        if !found.is_empty() {
            return Ok(found);
        }
    }
    if strict_single {
        return Ok(vec![db.resolve_target_cell(trimmed)?]);
    }
    if let Ok(exact) = db.resolve_target_cell(trimmed) {
        return Ok(vec![exact]);
    }
    db.resolve_selector_cells(trimmed)
}

/// Counts `possible_calls` edges exiting any cell in `visited` to warn when an
/// unreached verdict excluded ambiguous edges.
fn count_omitted_possible_edges(db: &CodeGraphDb, space_id: &Id, visited: &[Id]) -> Result<usize> {
    if visited.is_empty() {
        return Ok(0);
    }
    let mut stmt = db.space_store().connection().prepare(
        "SELECT count(*) FROM hg_incidences i
         JOIN hg_spaces s ON s.space_pk = i.space_pk
         JOIN hg_cells cf ON cf.cell_pk = i.from_pk
         WHERE s.space_id = ?1 AND cf.cell_id = ?2 AND i.relation_type = 'possible_calls'",
    )?;
    let mut total = 0usize;
    for vid in visited {
        let c: i64 = stmt.query_row(params![space_id.as_str(), vid.as_str()], |r| r.get(0))?;
        total += c.max(0) as usize;
    }
    Ok(total)
}

fn append_gate_notes(
    db: &CodeGraphDb,
    space_id: &Id,
    visited: &[Id],
    include_possible: bool,
    status: &str,
    msg: &mut String,
) {
    if !include_possible && matches!(status, "safe" | "satisfied") {
        if let Ok(n) = count_omitted_possible_edges(db, space_id, visited) {
            if n > 0 {
                msg.push_str(&format!(
                    " (note: {n} ambiguous possible_calls edge(s) were not traversed; re-run with --include-possible)"
                ));
            }
        }
    }
    if let Ok(skipped) = db.load_skipped_files() {
        if !skipped.is_empty() {
            msg.push_str(&format!(
                " (warning: {} file(s) were skipped during lenient sync)",
                skipped.len()
            ));
        }
    }
}

struct AlwaysBeforeOutcome {
    status: String,
    witness: Option<Vec<String>>,
    visited: Vec<Id>,
    edges_len: usize,
}

/// Exact unguarded-reachability BFS for `always_before` (`from -> target` without passing `guard`).
/// Avoids the upstream visited-set bug where a guarded path masked an unguarded diamond path (H5).
fn check_always_before_exact(
    db: &CodeGraphDb,
    space_id: &Id,
    from_ids: &[String],
    guard_ids: &BTreeSet<String>,
    target_ids: &BTreeSet<String>,
    max_depth: usize,
    include_possible: bool,
) -> Result<AlwaysBeforeOutcome> {
    let mut rels = vec!["calls", "reads_config", "reads_table", "writes_table"];
    if include_possible {
        rels.push("possible_calls");
    }
    let edges = db.load_typed_edges_by_types(&rels)?;
    let mut adj: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (src, dst, _, _) in edges {
        adj.entry(src).or_default().push(dst);
    }

    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut parent: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    let mut hit_depth_limit = false;

    for start in from_ids {
        if guard_ids.contains(start) {
            visited.insert(start.clone());
            continue;
        }
        if target_ids.contains(start) {
            let v_ids = visited
                .iter()
                .filter_map(|s| Id::new(s.clone()).ok())
                .collect();
            return Ok(AlwaysBeforeOutcome {
                status: "violated".to_owned(),
                witness: Some(vec![start.clone()]),
                visited: v_ids,
                edges_len: 0,
            });
        }
        if visited.insert(start.clone()) {
            parent.insert(start.clone(), None);
            queue.push_back((start.clone(), 0));
        }
    }

    while let Some((cur, depth)) = queue.pop_front() {
        let Some(nexts) = adj.get(&cur) else {
            continue;
        };
        if depth >= max_depth {
            if nexts.iter().any(|n| !guard_ids.contains(n)) {
                hit_depth_limit = true;
            }
            continue;
        }
        for nxt in nexts {
            if guard_ids.contains(nxt) {
                continue;
            }
            if target_ids.contains(nxt) {
                let mut path = vec![nxt.clone()];
                let mut trace = Some(cur.clone());
                while let Some(node) = trace {
                    path.push(node.clone());
                    trace = parent.get(&node).cloned().flatten();
                }
                path.reverse();
                let edges_len = path.len().saturating_sub(1);
                let v_ids = visited
                    .iter()
                    .filter_map(|s| Id::new(s.clone()).ok())
                    .collect();
                return Ok(AlwaysBeforeOutcome {
                    status: "violated".to_owned(),
                    witness: Some(path),
                    visited: v_ids,
                    edges_len,
                });
            }
            if visited.insert(nxt.clone()) {
                parent.insert(nxt.clone(), Some(cur.clone()));
                queue.push_back((nxt.clone(), depth + 1));
            }
        }
    }

    let _ = space_id;
    let v_ids: Vec<Id> = visited
        .into_iter()
        .filter_map(|s| Id::new(s).ok())
        .collect();
    let status = if hit_depth_limit {
        "unknown"
    } else {
        "satisfied"
    };
    Ok(AlwaysBeforeOutcome {
        status: status.to_owned(),
        witness: None,
        visited: v_ids,
        edges_len: 0,
    })
}

/// Verifies a reachability (`forbidden`) or ordering (`always_before`) property over
/// the indexed call & boundary graph.
pub fn verify_property(
    db: &CodeGraphDb,
    space_id: &Id,
    from: &str,
    before: Option<&str>,
    target: &str,
    max_depth: usize,
    include_possible: bool,
) -> Result<VerifyReport> {
    let from_id_strs = resolve_cells(db, from, false)?;
    if from_id_strs.is_empty() {
        let _ = db.resolve_target_cell(from)?;
    }
    let (target_id_strs, allow_empty_sink) = resolve_target_cells(db, target)?;
    if target_id_strs.is_empty() && !allow_empty_sink {
        let _ = db.resolve_target_cell(target)?;
    }
    let from_label = if from_id_strs.len() == 1 {
        from_id_strs[0].clone()
    } else {
        from.trim().to_owned()
    };
    let guard_id_strs = if let Some(guard_query) = before {
        let ids = resolve_cells(db, guard_query, true)?;
        if ids.is_empty() {
            let _ = db.resolve_target_cell(guard_query)?;
        }
        ids
    } else {
        Vec::new()
    };

    if target_id_strs.is_empty() && allow_empty_sink {
        let (mode, status) = if before.is_some() {
            ("always_before", "satisfied")
        } else {
            ("forbidden", "safe")
        };
        let mut message =
            "Forbidden sink/boundary selector matched 0 cells in the indexed graph.".to_owned();
        append_gate_notes(db, space_id, &[], include_possible, status, &mut message);
        return Ok(VerifyReport {
            mode: mode.to_owned(),
            status: status.to_owned(),
            from_id: from_label,
            checked_target_ids: Vec::new(),
            guard_ids: guard_id_strs,
            witness_nodes: Vec::new(),
            explored_states: 0,
            explored_edges: 0,
            message,
        });
    }

    if before.is_some() {
        let guard_set: BTreeSet<String> = guard_id_strs.iter().cloned().collect();
        let target_set: BTreeSet<String> = target_id_strs.iter().cloned().collect();
        let AlwaysBeforeOutcome {
            status,
            witness: witness_opt,
            visited: visited_ids,
            edges_len,
        } = check_always_before_exact(
            db,
            space_id,
            &from_id_strs,
            &guard_set,
            &target_set,
            max_depth,
            include_possible,
        )?;
        let witness_nodes = match witness_opt {
            Some(ids) if !ids.is_empty() => db.load_path_nodes(&ids)?,
            _ => Vec::new(),
        };
        let mut message = match status.as_str() {
            "violated" => "Found an unguarded path reaching target without guard.".to_owned(),
            "unknown" => "Depth bound exhausted before proving all paths are guarded.".to_owned(),
            _ => "All explored paths satisfy the ordering invariant.".to_owned(),
        };
        append_gate_notes(
            db,
            space_id,
            &visited_ids,
            include_possible,
            &status,
            &mut message,
        );
        return Ok(VerifyReport {
            mode: "always_before".to_owned(),
            status,
            from_id: from_label,
            checked_target_ids: target_id_strs,
            guard_ids: guard_id_strs,
            witness_nodes,
            explored_states: visited_ids.len(),
            explored_edges: edges_len,
            message,
        });
    }

    let from_ids: Vec<Id> = from_id_strs
        .iter()
        .map(|s| Id::new(s.clone()))
        .collect::<std::result::Result<_, _>>()?;
    let target_ids: Vec<Id> = target_id_strs
        .iter()
        .map(|s| Id::new(s.clone()))
        .collect::<std::result::Result<_, _>>()?;
    let mut options = ModelCheckingOptions::default()
        .with_max_depth(max_depth)
        .with_relation_type("calls")
        .with_relation_type("reads_config")
        .with_relation_type("reads_table")
        .with_relation_type("writes_table");
    if include_possible {
        options = options.with_relation_type("possible_calls");
    }
    let checker = ModelChecker::new(db.space_store());
    let query =
        ModelCheckingQuery::new(space_id.clone(), from_ids, target_ids).with_options(options);
    let report = checker.check(&query)?;
    let status = match report.status {
        SafetyStatus::Safe => "safe",
        SafetyStatus::Unsafe => "unsafe",
        SafetyStatus::Unknown => "unknown",
    }
    .to_owned();
    let witness_ids: Vec<String> = report
        .witness
        .as_ref()
        .map(|w| graph_path_cell_ids(&w.path))
        .unwrap_or_default();
    let witness_nodes = if witness_ids.is_empty() {
        Vec::new()
    } else {
        db.load_path_nodes(&witness_ids)?
    };
    let mut message = match report.status {
        SafetyStatus::Safe => "Target is unreachable within the explored graph.".to_owned(),
        SafetyStatus::Unsafe => "Found a path reaching the forbidden target.".to_owned(),
        SafetyStatus::Unknown => report
            .unknown_reason
            .clone()
            .unwrap_or_else(|| "Depth bound exhausted before proving unreachability.".to_owned()),
    };
    append_gate_notes(
        db,
        space_id,
        &report.visited_cell_ids,
        include_possible,
        &status,
        &mut message,
    );
    Ok(VerifyReport {
        mode: "forbidden".to_owned(),
        status,
        from_id: from_label,
        checked_target_ids: target_id_strs,
        guard_ids: Vec::new(),
        witness_nodes,
        explored_states: report.visited_cell_ids.len(),
        explored_edges: report.witness.as_ref().map_or(0, |w| w.path.steps.len()),
        message,
    })
}

/// Ensures the SQLite index database exists before running a read-only gate command.
pub fn ensure_db_exists(db_path: &std::path::Path) -> Result<()> {
    if !db_path.is_file() {
        return Err(crate::CodeGraphenError::InvalidInput(format!(
            "index database not found at {}; run `codegraphen sync` first",
            db_path.display()
        )));
    }
    Ok(())
}

/// Validates a `--relation` argument for gate commands such as `cycles`.
pub fn validate_relation_type(rel: &str) -> Result<()> {
    const KNOWN: &[&str] = &[
        "calls",
        "possible_calls",
        "imports",
        "depends_on",
        "implements",
        "implements_method",
        "extends",
        "references",
        "contains",
        "corresponds_to",
        "reads_table",
        "writes_table",
        "reads_config",
    ];
    if !KNOWN.contains(&rel) {
        return Err(crate::CodeGraphenError::InvalidInput(format!(
            "unknown relation type {rel:?}; expected one of: {}",
            KNOWN.join(", ")
        )));
    }
    Ok(())
}

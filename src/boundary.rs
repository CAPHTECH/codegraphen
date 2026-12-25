//! High-precision system boundary extraction (SQL tables, HTTP/API routes,
//! and config/env keys) modeled as HigherGraphen cells in `context:db`,
//! `context:api`, and `context:config`.

use crate::boundary_sql::{
    extract_create_tables, extract_sql_tables, extract_string_literals, strip_comments,
};
use crate::error::Result;
use crate::model::{ExtractedFile, RelationEdge, SpecLink};
use crate::storage::{is_test_rel_path, CodeGraphDb};
use crate::sync::compact_inc_id;
use higher_graphen_core::{Confidence, Id, Provenance, SourceKind, SourceRef};
use higher_graphen_structure::space::{
    Cell, CellQuery, Incidence, IncidenceOrientation, SpaceReader, TraversalDirection,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

/// Synthetic `SourceRef.uri` assigned to `boundary:*` cells.
pub const BOUNDARY_SOURCE_URI: &str = "codegraphen://boundary";
/// HigherGraphen context for database table boundaries.
pub const CONTEXT_DB: &str = "context:db";
/// HigherGraphen context for HTTP/API endpoint boundaries.
pub const CONTEXT_API: &str = "context:api";
/// HigherGraphen context for config/environment variable boundaries.
pub const CONTEXT_CONFIG: &str = "context:config";

const BOUNDARY_REL_TYPES: [&str; 5] = [
    "reads_table",
    "writes_table",
    "reads_config",
    "serves_endpoint",
    "calls_endpoint",
];
const CARGO_ENV_EXCLUDES: &[&str] = &[
    "OUT_DIR",
    "TARGET",
    "HOST",
    "PROFILE",
    "OPT_LEVEL",
    "NUM_JOBS",
    "DEBUG",
    "DEP",
];

/// Category of an extracted system boundary.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum BoundaryKind {
    /// Relational database table (`boundary:db:<table>`).
    Db,
    /// HTTP/API route or endpoint (`boundary:api:<route>`).
    Api,
    /// Environment/configuration key (`boundary:config:<KEY>`).
    Config,
}

impl BoundaryKind {
    /// HigherGraphen `cell_type` string.
    #[must_use]
    pub fn cell_type(self) -> &'static str {
        match self {
            Self::Db => "boundary.db",
            Self::Api => "boundary.api",
            Self::Config => "boundary.config",
        }
    }

    /// HigherGraphen context ID string.
    #[must_use]
    pub fn context_id(self) -> &'static str {
        match self {
            Self::Db => CONTEXT_DB,
            Self::Api => CONTEXT_API,
            Self::Config => CONTEXT_CONFIG,
        }
    }

    /// Canonical cell ID prefix.
    #[must_use]
    pub fn prefix(self) -> &'static str {
        match self {
            Self::Db => "boundary:db:",
            Self::Api => "boundary:api:",
            Self::Config => "boundary:config:",
        }
    }
}

/// One extracted boundary edge referencing a source symbol.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct BoundaryHit {
    /// Calling/owning cell ID in the code file.
    pub from_id: String,
    /// Boundary category.
    pub kind: BoundaryKind,
    /// Normalized table name, route path, or env key.
    pub key: String,
    /// Relation type (`reads_table`, `writes_table`, `reads_config`, `serves_endpoint`, `calls_endpoint`).
    pub relation_type: &'static str,
    /// 1-based line number of the occurrence.
    pub line: usize,
}

/// Extracts all system boundary hits from a single source file.
#[must_use]
pub fn extract_file_boundaries(
    extracted: &ExtractedFile,
    source: &str,
    known_tables: &BTreeSet<String>,
) -> Vec<BoundaryHit> {
    if is_ignored_language(&extracted.language) || is_test_rel_path(&extracted.rel_path) {
        return Vec::new();
    }
    let clean = strip_comments(source, &extracted.language);
    let mut hits = Vec::new();
    let mut seen = BTreeSet::new();
    let mut record = |kind: BoundaryKind, key: String, rel: &'static str, line: usize| {
        let Some((from_id, is_test)) = enclosing_symbol(extracted, line) else {
            return;
        };
        if is_test || !seen.insert((from_id.clone(), kind, key.clone(), rel)) {
            return;
        }
        hits.push(BoundaryHit {
            from_id,
            kind,
            key,
            relation_type: rel,
            line,
        });
    };
    for (line, lit) in extract_string_literals(&clean, &extracted.language) {
        for (table, rel) in extract_sql_tables(&lit, known_tables) {
            record(BoundaryKind::Db, table, rel, line);
        }
    }
    for (line, key) in extract_env_keys(&clean, &extracted.language) {
        record(BoundaryKind::Config, key, "reads_config", line);
    }
    for (line, route, rel) in extract_api_routes(&clean, &extracted.language) {
        record(BoundaryKind::Api, route, rel, line);
    }
    hits
}

/// Collects table names declared via `CREATE TABLE` in `source`.
#[must_use]
pub fn collect_declared_tables(source: &str, language: &str) -> BTreeSet<String> {
    if is_ignored_language(language) {
        return BTreeSet::new();
    }
    let clean = strip_comments(source, language);
    let mut tables = BTreeSet::new();
    for (_, lit) in extract_string_literals(&clean, language) {
        for (table, _) in extract_create_tables(&lit) {
            tables.insert(table);
        }
    }
    tables
}

/// Reconciles `boundary:*` cells and edges into the active sync patch, pruning orphaned cells.
#[allow(clippy::too_many_arguments)]
pub(crate) fn reconcile_boundaries(
    db: &CodeGraphDb,
    space_id: &Id,
    parsed_files: &[ExtractedFile],
    sources_by_path: &BTreeMap<&str, &str>,
    needs_full_reindex: bool,
    drop_inc_ids: &BTreeSet<Id>,
    doomed_cell_ids: &mut BTreeSet<Id>,
    new_incidences: &mut BTreeMap<Id, Incidence>,
) -> Result<Vec<Cell>> {
    let mut known_tables = BTreeSet::new();
    let existing = if needs_full_reindex {
        Vec::new()
    } else {
        db.space_store().query_cells_view(
            &CellQuery::new()
                .in_space(space_id.clone())
                .with_source_uri(BOUNDARY_SOURCE_URI),
        )?
    };
    for cell in &existing {
        if let Some(tbl) = cell.id.as_str().strip_prefix("boundary:db:") {
            known_tables.insert(tbl.to_owned());
        }
    }
    for extracted in parsed_files {
        if !is_test_rel_path(&extracted.rel_path) {
            if let Some(src) = sources_by_path.get(extracted.rel_path.as_str()) {
                known_tables.extend(collect_declared_tables(src, &extracted.language));
            }
        }
    }
    let mut boundary_cells: BTreeMap<Id, Cell> = BTreeMap::new();
    let mut touched_ids: BTreeSet<Id> = BTreeSet::new();
    let boundary_prov = Provenance::new(
        SourceRef::new(SourceKind::Code).with_uri(BOUNDARY_SOURCE_URI)?,
        Confidence::ONE,
    );
    for extracted in parsed_files {
        let Some(src) = sources_by_path.get(extracted.rel_path.as_str()) else {
            continue;
        };
        for hit in extract_file_boundaries(extracted, src, &known_tables) {
            let from_id = Id::new(hit.from_id.clone())?;
            let (cell_id, label) = make_boundary_id(hit.kind, &hit.key)?;
            let ctx_id = Id::new(hit.kind.context_id())?;
            touched_ids.insert(cell_id.clone());
            boundary_cells.entry(cell_id.clone()).or_insert_with(|| {
                Cell::new(cell_id.clone(), space_id.clone(), 0, hit.kind.cell_type())
                    .with_label(label)
                    .with_context(ctx_id)
                    .with_provenance(boundary_prov.clone())
            });
            let inc_id = compact_inc_id(&format!(
                "inc:{}:{}:{}->{}",
                extracted.rel_path, hit.relation_type, hit.from_id, cell_id
            ))?;
            let prov = Provenance::new(
                SourceRef::new(SourceKind::Code)
                    .with_uri(&extracted.rel_path)?
                    .with_source_local_id(&hit.key)?,
                Confidence::ONE,
            );
            new_incidences.insert(
                inc_id.clone(),
                Incidence::new(
                    inc_id,
                    space_id.clone(),
                    from_id,
                    cell_id,
                    hit.relation_type.to_owned(),
                    IncidenceOrientation::Directed,
                )
                .with_provenance(prov),
            );
        }
    }
    if !needs_full_reindex {
        for cell in existing {
            if touched_ids.contains(&cell.id) {
                continue;
            }
            let remaining = db.space_store().incident_edges(
                space_id,
                &cell.id,
                TraversalDirection::Incoming,
                &[],
            )?;
            if !remaining.iter().any(|inc| !drop_inc_ids.contains(&inc.id)) {
                doomed_cell_ids.insert(cell.id);
            }
        }
    }
    Ok(boundary_cells.into_values().collect())
}

/// Loads `context:spec` `corresponds_to` links for `impact`.
pub(crate) fn load_spec_references(db: &CodeGraphDb, target_id: &str) -> Result<Vec<SpecLink>> {
    let mut spec_references = Vec::new();
    let mut seen_specs = BTreeSet::new();
    for (sid, kind, label, rel, rel_path, start_line, _conf, _is_test, ctx) in
        db.load_typed_incoming(target_id, &["corresponds_to"])?
    {
        if ctx == "context:spec" && seen_specs.insert(sid.clone()) {
            spec_references.push(SpecLink {
                id: sid,
                kind,
                label,
                rel_path,
                start_line,
                relation_type: rel,
            });
        }
    }
    Ok(spec_references)
}

/// Collects compact boundary contract lines for `impact` and `diff-impact`.
pub(crate) fn collect_boundary_contracts(
    db: &CodeGraphDb,
    space_id: &Id,
    target_ids: &[String],
    max_items: usize,
) -> Result<Vec<String>> {
    let rels: Vec<String> = BOUNDARY_REL_TYPES.iter().map(|s| (*s).to_owned()).collect();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for tid in target_ids {
        let Ok(cid) = Id::new(tid.clone()) else {
            continue;
        };
        let edges =
            db.space_store()
                .incident_edges(space_id, &cid, TraversalDirection::Outgoing, &rels)?;
        if edges.is_empty() {
            continue;
        }
        let caller = if target_ids.len() > 1 {
            db.load_cell_info(tid)?
                .map(|i| i.label)
                .unwrap_or_else(|| tid.clone())
        } else {
            String::new()
        };
        for inc in edges {
            let label = db
                .load_cell_info(&inc.to_cell_id.to_string())?
                .map(|i| i.label)
                .unwrap_or_else(|| inc.to_cell_id.to_string());
            let entry = if caller.is_empty() {
                format!("{} {label}", inc.relation_type)
            } else {
                format!("{} {label} ({caller})", inc.relation_type)
            };
            if seen.insert(entry.clone()) {
                out.push(entry);
            }
        }
    }
    out.sort();
    out.truncate(max_items.max(1));
    Ok(out)
}

/// Formats grouped incoming/outgoing edges for `context`, omitting `(unresolved)` for boundaries.
pub(crate) fn append_grouped_edges(
    out: &mut String,
    dir_label: &str,
    edges: &[RelationEdge],
    self_path: Option<&str>,
) {
    if edges.is_empty() {
        return;
    }
    let mut by_rel: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for edge in edges {
        let item = if edge.peer_id.starts_with("boundary:") {
            edge.peer_label.clone()
        } else {
            let loc = match (edge.peer_path.as_deref(), edge.peer_line) {
                (Some(p), Some(line)) if self_path == Some(p) => format!(":{line}"),
                (Some(p), Some(line)) => format!("{p}:{line}"),
                _ => "unresolved".to_owned(),
            };
            format!("{} ({loc})", edge.peer_label)
        };
        by_rel
            .entry(edge.relation_type.as_str())
            .or_default()
            .push(item);
    }
    for (rel, items) in by_rel {
        let _ = write!(out, "\n{dir_label} {rel}: {}", items.join(", "));
    }
}

/// Appends a compact `boundaries (N):` section only when non-empty.
pub(crate) fn append_boundaries_section(out: &mut String, boundaries: &[String], limit: usize) {
    if boundaries.is_empty() {
        return;
    }
    let _ = write!(out, "\nboundaries ({}):", boundaries.len());
    for line in boundaries.iter().take(limit) {
        let _ = write!(out, "\n  {line}");
    }
    if boundaries.len() > limit {
        let _ = write!(out, "\n  (+{} more)", boundaries.len() - limit);
    }
}

fn is_ignored_language(language: &str) -> bool {
    matches!(language, "markdown" | "spec" | "json" | "toml" | "yaml")
}

fn enclosing_symbol(extracted: &ExtractedFile, line: usize) -> Option<(String, bool)> {
    if let Some(sym) = extracted
        .symbols
        .iter()
        .filter(|s| s.kind.as_str() != "file" && s.start_line <= line && line <= s.end_line)
        .min_by_key(|s| (s.end_line.saturating_sub(s.start_line), s.id.as_str()))
    {
        return Some((sym.id.clone(), sym.is_test));
    }
    extracted
        .symbols
        .iter()
        .find(|s| s.kind.as_str() == "file")
        .map(|s| (s.id.clone(), s.is_test))
}

fn make_boundary_id(kind: BoundaryKind, key: &str) -> Result<(Id, String)> {
    let label = format!("{}{key}", kind.prefix());
    if let Ok(id) = Id::new(label.clone()) {
        return Ok((id, label));
    }
    let safe: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':') {
                c
            } else {
                '_'
            }
        })
        .collect();
    Ok((Id::new(format!("{}{safe}", kind.prefix()))?, label))
}

fn extract_env_keys(clean: &str, language: &str) -> Vec<(usize, String)> {
    let pat_str = match language {
        "rust" => "env::var( env::var_os( option_env!( env!(",
        "python" => "os.environ[ os.environ.get( os.getenv(",
        "javascript" | "typescript" | "tsx" => "process.env[ process.env. import.meta.env.",
        "go" => "os.Getenv( os.LookupEnv(",
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for (idx, line_str) in clean.lines().enumerate() {
        for pat in pat_str.split_ascii_whitespace() {
            let mut offset = 0;
            while let Some(pos) = line_str[offset..].find(pat) {
                let abs = offset + pos;
                offset = abs + pat.len();
                if matches!(line_str[..abs].chars().next_back(), Some(c) if c.is_ascii_alphanumeric() || c == '_')
                {
                    continue;
                }
                let rest = &line_str[abs + pat.len()..];
                let key = if pat.ends_with('.') {
                    take_env_ident(rest)
                } else {
                    take_quoted_arg(rest, true)
                };
                if let Some(k) = key.filter(|k| is_valid_env_key(k, language, pat)) {
                    out.push((idx + 1, k));
                }
            }
        }
    }
    out
}

fn take_env_ident(rest: &str) -> Option<String> {
    let end = rest
        .bytes()
        .position(|b| !b.is_ascii_alphanumeric() && b != b'_')
        .unwrap_or(rest.len());
    (end >= 2).then(|| rest[..end].to_owned())
}

fn take_quoted_arg(rest: &str, strict_close: bool) -> Option<String> {
    let trimmed = rest.trim_start();
    let quote = trimmed.as_bytes().first().copied()?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let body = &trimmed[1..];
    let end = body.bytes().position(|b| b == quote)?;
    if strict_close {
        let after = body[end + 1..].trim_start().as_bytes().first().copied();
        if !matches!(after, Some(b']' | b')' | b',')) {
            return None;
        }
    }
    Some(body[..end].to_owned())
}

fn is_valid_env_key(key: &str, language: &str, pat: &str) -> bool {
    let bytes = key.as_bytes();
    if !(2..=64).contains(&key.len())
        || !bytes[0].is_ascii_uppercase()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
    {
        return false;
    }
    !(language == "rust"
        && pat.ends_with("!(")
        && (key.starts_with("CARGO_") || CARGO_ENV_EXCLUDES.contains(&key)))
}

fn extract_api_routes(clean: &str, language: &str) -> Vec<(usize, String, &'static str)> {
    let groups: &[(&str, &'static str)] = match language {
        "rust" => &[(
            ".route( #[get( #[post( #[put( #[delete( #[patch( #[head(",
            "serves_endpoint",
        )],
        "python" => &[
            ("@app.get( @app.post( @app.put( @app.delete( @app.patch( @app.route( @app.api_route( @router.get( @router.post( @router.put( @router.delete( @router.patch( @router.route( @router.api_route( @bp.route( @blueprint.route(", "serves_endpoint"),
            ("requests.get( requests.post( requests.put( requests.delete( requests.patch( httpx.get( httpx.post( httpx.put( httpx.delete( httpx.patch(", "calls_endpoint"),
        ],
        "javascript" | "typescript" | "tsx" => &[
            ("app.get( app.post( app.put( app.delete( app.patch( app.all( router.get( router.post( router.put( router.delete( router.patch( router.all( server.get( server.post( server.put( server.delete( server.patch(", "serves_endpoint"),
            ("fetch( axios.get( axios.post( axios.put( axios.delete( axios.patch(", "calls_endpoint"),
        ],
        "go" => &[(
            "HandleFunc( .Handle( .GET( .POST( .PUT( .DELETE( .PATCH(",
            "serves_endpoint",
        )],
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for (idx, line_str) in clean.lines().enumerate() {
        for (pat_str, rel) in groups {
            for pat in pat_str.split_ascii_whitespace() {
                let mut offset = 0;
                while let Some(pos) = line_str[offset..].find(pat) {
                    let abs = offset + pos;
                    offset = abs + pat.len();
                    if !matches!(pat.as_bytes().first(), Some(b'.' | b'#' | b'@'))
                        && matches!(line_str[..abs].chars().next_back(), Some(c) if c.is_ascii_alphanumeric() || c == '_')
                    {
                        continue;
                    }
                    let rest = &line_str[abs + pat.len()..];
                    if let Some(route) =
                        take_quoted_arg(rest, false).and_then(|s| normalize_api_route(&s, rel))
                    {
                        out.push((idx + 1, route, *rel));
                    }
                }
            }
        }
    }
    out
}

fn normalize_api_route(raw: &str, rel: &str) -> Option<String> {
    let base = raw.split(['?', '#']).next().unwrap_or(raw);
    let ok_prefix = base.starts_with('/')
        || (rel == "calls_endpoint"
            && (base.starts_with("http://") || base.starts_with("https://")));
    if !ok_prefix || base.is_empty() || base.len() > 128 {
        return None;
    }
    if ["/tmp/", "/dev/", "/proc/", "/etc/", "/var/", "/usr/"]
        .iter()
        .any(|p| base.starts_with(p))
    {
        return None;
    }
    if !base.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'/' | b'_' | b'.' | b':' | b'{' | b'}' | b'-' | b'*' | b'<' | b'>' | b'+'
            )
    }) {
        return None;
    }
    let trimmed = if base.len() > 1 && base.ends_with('/') {
        &base[..base.len() - 1]
    } else {
        base
    };
    Some(trimmed.to_owned())
}

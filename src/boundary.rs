//! Heuristic system boundary extraction (SQL tables and config/env keys)
//! modeled as HigherGraphen cells in `context:db` and `context:config`.

use crate::boundary_sql::{
    extract_create_tables, extract_sql_tables, extract_string_literals, strip_comments,
};
use crate::error::Result;
use crate::model::{ExtractedFile, RelationEdge, SpecLink};
use crate::storage::{is_test_rel_path, CodeGraphDb, IndexedFileRecord};
use crate::sync::compact_inc_id;
use higher_graphen_core::{Confidence, Id, Provenance, SourceKind, SourceRef};
use higher_graphen_structure::space::{
    Cell, CellQuery, Incidence, IncidenceOrientation, IncidenceQuery, SpaceReader,
    TraversalDirection,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::Path;

/// Synthetic `SourceRef.uri` assigned to `boundary:*` cells.
pub const BOUNDARY_SOURCE_URI: &str = "codegraphen://boundary";
/// HigherGraphen context for database table boundaries.
pub const CONTEXT_DB: &str = "context:db";
/// HigherGraphen context for config/environment variable boundaries.
pub const CONTEXT_CONFIG: &str = "context:config";

const BOUNDARY_REL_TYPES: [&str; 3] = ["reads_table", "writes_table", "reads_config"];
const DDL_LOCAL_ID_PREFIX: &str = "ddl:";

/// Category of an extracted system boundary (`Db` or `Config`).
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum BoundaryKind {
    /// Relational database table (`boundary:db:<table>`).
    Db,
    /// Environment/configuration key (`boundary:config:<KEY>`).
    Config,
}

impl BoundaryKind {
    /// HigherGraphen `cell_type`, context ID, and canonical prefix.
    #[must_use]
    pub fn cell_type(self) -> &'static str {
        if self == Self::Db {
            "boundary.db"
        } else {
            "boundary.config"
        }
    }
    /// HigherGraphen context ID string.
    #[must_use]
    pub fn context_id(self) -> &'static str {
        if self == Self::Db {
            CONTEXT_DB
        } else {
            CONTEXT_CONFIG
        }
    }
    /// Canonical cell ID prefix.
    #[must_use]
    pub fn prefix(self) -> &'static str {
        if self == Self::Db {
            "boundary:db:"
        } else {
            "boundary:config:"
        }
    }
}

/// One extracted boundary edge referencing a source symbol.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct BoundaryHit {
    /// Owning symbol cell ID.
    pub from_id: String,
    /// Boundary category.
    pub kind: BoundaryKind,
    /// Normalized table name or env key.
    pub key: String,
    /// Relation type (`reads_table`, `writes_table`, `reads_config`).
    pub relation_type: &'static str,
    /// 1-based line number of the occurrence.
    pub line: usize,
}

type Span = (String, usize, usize, bool);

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
    extract_file_hits(extracted, source, known_tables)
        .into_iter()
        .map(|(h, _)| h)
        .collect()
}

fn extract_file_hits(
    ex: &ExtractedFile,
    source: &str,
    known: &BTreeSet<String>,
) -> Vec<(BoundaryHit, bool)> {
    let spans: Vec<Span> = ex
        .symbols
        .iter()
        .filter(|s| s.kind.as_str() != "file")
        .map(|s| (s.id.clone(), s.start_line, s.end_line, s.is_test))
        .collect();
    let fsym = ex
        .symbols
        .iter()
        .find(|s| s.kind.as_str() == "file")
        .map(|s| (s.id.as_str(), s.is_test));
    let clean = strip_comments(source, &ex.language);
    let mut hits = extract_sql_hits(&clean, &ex.language, &spans, fsym, known);
    let mut seen = BTreeSet::new();
    for (line, key) in extract_env_keys(&clean, &ex.language) {
        if let Some((from_id, false)) = enclosing_symbol(&spans, fsym, line) {
            if seen.insert((from_id.clone(), key.clone())) {
                hits.push((
                    BoundaryHit {
                        from_id,
                        kind: BoundaryKind::Config,
                        key,
                        relation_type: "reads_config",
                        line,
                    },
                    false,
                ));
            }
        }
    }
    hits
}

fn extract_sql_hits(
    clean: &str,
    lang: &str,
    spans: &[Span],
    fsym: Option<(&str, bool)>,
    known: &BTreeSet<String>,
) -> Vec<(BoundaryHit, bool)> {
    let mut hits: Vec<(BoundaryHit, bool)> = Vec::new();
    let mut seen: BTreeMap<(String, String, &'static str), usize> = BTreeMap::new();
    for (line, lit) in extract_string_literals(clean, lang) {
        let ddl: BTreeSet<String> = extract_create_tables(&lit)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        for (key, rel) in extract_sql_tables(&lit, known) {
            let Some((from_id, false)) = enclosing_symbol(spans, fsym, line) else {
                continue;
            };
            let is_ddl = rel == "writes_table" && ddl.contains(&key);
            if let Some(&i) = seen.get(&(from_id.clone(), key.clone(), rel)) {
                hits[i].1 |= is_ddl;
                continue;
            }
            seen.insert((from_id.clone(), key.clone(), rel), hits.len());
            hits.push((
                BoundaryHit {
                    from_id,
                    kind: BoundaryKind::Db,
                    key,
                    relation_type: rel,
                    line,
                },
                is_ddl,
            ));
        }
    }
    hits
}

/// Collects table names declared via `CREATE TABLE` in `source`.
#[must_use]
pub fn collect_declared_tables(source: &str, language: &str) -> BTreeSet<String> {
    if is_ignored_language(language) {
        return BTreeSet::new();
    }
    extract_string_literals(&strip_comments(source, language), language)
        .into_iter()
        .flat_map(|(_, lit)| extract_create_tables(&lit).into_iter().map(|(t, _)| t))
        .collect()
}

/// Inputs for reconciling `boundary:*` cells and edges during sync.
pub(crate) struct BoundarySyncCtx<'a> {
    pub db: &'a CodeGraphDb,
    pub space_id: &'a Id,
    pub repo_root: &'a Path,
    pub existing_files: &'a BTreeMap<String, IndexedFileRecord>,
    pub deleted_set: &'a BTreeSet<&'a str>,
    pub replaced_uris: &'a BTreeSet<&'a str>,
    pub parsed_files: &'a [ExtractedFile],
    pub sources_by_path: &'a BTreeMap<&'a str, &'a str>,
    pub needs_full_reindex: bool,
}

/// Reconciles `boundary:*` cells and edges into the active sync patch, pruning orphaned cells
/// and re-extracting unchanged files when declared `CREATE TABLE` names change.
pub(crate) fn reconcile_boundaries(
    ctx: &BoundarySyncCtx<'_>,
    drop_inc_ids: &mut BTreeSet<Id>,
    doomed_cell_ids: &mut BTreeSet<Id>,
    new_incidences: &mut BTreeMap<Id, Incidence>,
) -> Result<Vec<Cell>> {
    let sp = ctx.space_id;
    let store = ctx.db.space_store();
    let existing = if ctx.needs_full_reindex {
        Vec::new()
    } else {
        let q = CellQuery::new()
            .in_space(sp.clone())
            .with_source_uri(BOUNDARY_SOURCE_URI);
        store.query_cells_view(&q)?
    };
    let mut old_decl = BTreeSet::new();
    let writes = ["writes_table".to_owned()];
    for c in &existing {
        if let Some(t) = c.id.as_str().strip_prefix("boundary:db:") {
            let incs = store.incident_edges(sp, &c.id, TraversalDirection::Incoming, &writes)?;
            if incs.iter().any(is_ddl_inc) {
                old_decl.insert(t.to_owned());
            }
        }
    }
    let parsed_ddl = ctx.parsed_files.iter().any(|ex| {
        !is_test_rel_path(&ex.rel_path)
            && ctx
                .sources_by_path
                .get(ex.rel_path.as_str())
                .is_some_and(|s| !collect_declared_tables(s, &ex.language).is_empty())
    });
    let dropped_ddl = !ctx.needs_full_reindex && has_dropped_ddl(ctx)?;
    let known = if parsed_ddl || dropped_ddl {
        all_declared_tables(ctx)
    } else {
        old_decl.clone()
    };

    let mut cells: BTreeMap<Id, Cell> = BTreeMap::new();
    let mut touched = BTreeSet::new();
    let bprov = Provenance::new(
        SourceRef::new(SourceKind::Code).with_uri(BOUNDARY_SOURCE_URI)?,
        Confidence::ONE,
    );
    let mut emit = |rel: &str, h: BoundaryHit, ddl: bool| -> Result<()> {
        let (cid, label) = make_boundary_id(h.kind, &h.key)?;
        touched.insert(cid.clone());
        if !cells.contains_key(&cid) {
            let ctx_id = Id::new(h.kind.context_id())?;
            cells.insert(
                cid.clone(),
                Cell::new(cid.clone(), sp.clone(), 0, h.kind.cell_type())
                    .with_label(label)
                    .with_context(ctx_id)
                    .with_provenance(bprov.clone()),
            );
        }
        let iid = compact_inc_id(&format!(
            "inc:{rel}:{}:{}->{cid}",
            h.relation_type, h.from_id
        ))?;
        let lid = if ddl {
            format!("{DDL_LOCAL_ID_PREFIX}{}", h.key)
        } else {
            h.key
        };
        let prov = Provenance::new(
            SourceRef::new(SourceKind::Code)
                .with_uri(rel)?
                .with_source_local_id(&lid)?,
            Confidence::ONE,
        );
        new_incidences.insert(
            iid.clone(),
            Incidence::new(
                iid,
                sp.clone(),
                Id::new(h.from_id)?,
                cid,
                h.relation_type.to_owned(),
                IncidenceOrientation::Directed,
            )
            .with_provenance(prov),
        );
        Ok(())
    };

    for ex in ctx.parsed_files {
        let Some(src) = ctx.sources_by_path.get(ex.rel_path.as_str()) else {
            continue;
        };
        if !is_ignored_language(&ex.language) && !is_test_rel_path(&ex.rel_path) {
            for (h, ddl) in extract_file_hits(ex, src, &known) {
                emit(&ex.rel_path, h, ddl)?;
            }
        }
    }
    if !ctx.needs_full_reindex {
        reextract_unchanged_db(ctx, &old_decl, &known, drop_inc_ids, &mut emit)?;
        for cell in existing {
            if !touched.contains(&cell.id)
                && !store
                    .incident_edges(sp, &cell.id, TraversalDirection::Incoming, &[])?
                    .iter()
                    .any(|i| !drop_inc_ids.contains(&i.id))
            {
                doomed_cell_ids.insert(cell.id);
            }
        }
    }
    Ok(cells.into_values().collect())
}

fn is_ddl_inc(inc: &Incidence) -> bool {
    let lid = inc
        .provenance
        .as_ref()
        .and_then(|p| p.source.source_local_id.as_deref());
    inc.relation_type == "writes_table"
        && inc.to_cell_id.as_str().starts_with("boundary:db:")
        && lid.is_some_and(|s| s.starts_with(DDL_LOCAL_ID_PREFIX))
}

fn has_dropped_ddl(ctx: &BoundarySyncCtx<'_>) -> Result<bool> {
    let store = ctx.db.space_store();
    for u in ctx.deleted_set.iter().chain(ctx.replaced_uris.iter()) {
        if is_test_rel_path(u) {
            continue;
        }
        let q = IncidenceQuery::new()
            .in_space(ctx.space_id.clone())
            .with_source_uri(*u);
        if store.query_incidences_view(&q)?.iter().any(is_ddl_inc) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_unchanged_nontest(ctx: &BoundarySyncCtx<'_>, rel: &str, lang: &str) -> bool {
    !ctx.deleted_set.contains(rel)
        && !ctx.replaced_uris.contains(rel)
        && !is_test_rel_path(rel)
        && !is_ignored_language(lang)
}

fn all_declared_tables(ctx: &BoundarySyncCtx<'_>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for ex in ctx.parsed_files {
        if let Some(src) = (!is_test_rel_path(&ex.rel_path))
            .then(|| ctx.sources_by_path.get(ex.rel_path.as_str()).copied())
            .flatten()
        {
            out.extend(collect_declared_tables(src, &ex.language));
        }
    }
    for (rel, rec) in ctx.existing_files {
        if !is_unchanged_nontest(ctx, rel, &rec.language) {
            continue;
        }
        let Ok(b) = std::fs::read(ctx.repo_root.join(rel)) else {
            continue;
        };
        if contains_ci(&b, b"create", false) && contains_ci(&b, b"table", false) {
            if let Ok(src) = std::str::from_utf8(&b) {
                out.extend(collect_declared_tables(src, &rec.language));
            }
        }
    }
    out
}

fn reextract_unchanged_db(
    ctx: &BoundarySyncCtx<'_>,
    old_decl: &BTreeSet<String>,
    new_decl: &BTreeSet<String>,
    drop_inc_ids: &mut BTreeSet<Id>,
    emit: &mut impl FnMut(&str, BoundaryHit, bool) -> Result<()>,
) -> Result<()> {
    let added: Vec<&str> = new_decl.difference(old_decl).map(String::as_str).collect();
    let removed: Vec<&str> = old_decl.difference(new_decl).map(String::as_str).collect();
    if added.is_empty() && removed.is_empty() {
        return Ok(());
    }
    let store = ctx.db.space_store();
    let mut affected = BTreeSet::new();
    for tbl in removed {
        if let Ok((cid, _)) = make_boundary_id(BoundaryKind::Db, tbl) {
            for inc in
                store.incident_edges(ctx.space_id, &cid, TraversalDirection::Incoming, &[])?
            {
                if let Some(u) = inc
                    .provenance
                    .as_ref()
                    .and_then(|p| p.source.uri.as_deref())
                {
                    if ctx
                        .existing_files
                        .get(u)
                        .is_some_and(|r| is_unchanged_nontest(ctx, u, &r.language))
                    {
                        affected.insert(u.to_owned());
                    }
                }
            }
        }
    }
    if !added.is_empty() {
        for (rel, rec) in ctx.existing_files {
            if !affected.contains(rel)
                && is_unchanged_nontest(ctx, rel, &rec.language)
                && std::fs::read(ctx.repo_root.join(rel))
                    .is_ok_and(|b| added.iter().any(|t| contains_ci(&b, t.as_bytes(), true)))
            {
                affected.insert(rel.clone());
            }
        }
    }
    for rel in affected {
        let Some(rec) = ctx.existing_files.get(&rel) else {
            continue;
        };
        let q = IncidenceQuery::new()
            .in_space(ctx.space_id.clone())
            .with_source_uri(&rel);
        drop_inc_ids.extend(
            store
                .query_incidences_view(&q)?
                .into_iter()
                .filter(|i| i.to_cell_id.as_str().starts_with("boundary:db:"))
                .map(|i| i.id),
        );
        let Ok(src) = std::fs::read_to_string(ctx.repo_root.join(&rel)) else {
            continue;
        };
        let spans: Vec<Span> = ctx
            .db
            .load_file_outline(&rel)?
            .1
            .into_iter()
            .map(|s| (s.id, s.start_line, s.end_line, s.is_test))
            .collect();
        let fid = format!("file:{rel}");
        for (h, ddl) in extract_sql_hits(
            &strip_comments(&src, &rec.language),
            &rec.language,
            &spans,
            Some((&fid, false)),
            new_decl,
        ) {
            emit(&rel, h, ddl)?;
        }
    }
    Ok(())
}

fn contains_ci(hay: &[u8], needle: &[u8], word: bool) -> bool {
    let wb = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    !needle.is_empty()
        && hay.windows(needle.len()).enumerate().any(|(i, w)| {
            w.eq_ignore_ascii_case(needle)
                && (!word
                    || ((i == 0 || !wb(hay[i - 1]))
                        && (i + needle.len() == hay.len() || !wb(hay[i + needle.len()]))))
        })
}

/// Loads `context:spec` `corresponds_to` links for `impact`.
pub(crate) fn load_spec_references(db: &CodeGraphDb, target_id: &str) -> Result<Vec<SpecLink>> {
    let mut seen = BTreeSet::new();
    let rows = db.load_typed_incoming(target_id, &["corresponds_to"])?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, kind, label, rt, rp, sl, _, _, ctx)| {
            (ctx == "context:spec" && seen.insert(id.clone())).then_some(SpecLink {
                id,
                kind,
                label,
                rel_path: rp,
                start_line: sl,
                relation_type: rt,
            })
        })
        .collect())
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

fn enclosing_symbol(
    spans: &[Span],
    file_sym: Option<(&str, bool)>,
    line: usize,
) -> Option<(String, bool)> {
    spans
        .iter()
        .filter(|(_, s, e, _)| *s <= line && line <= *e)
        .min_by_key(|(id, s, e, _)| (e.saturating_sub(*s), id.as_str()))
        .map(|(id, _, _, is_test)| (id.clone(), *is_test))
        .or_else(|| file_sym.map(|(id, is_test)| (id.to_owned(), is_test)))
}

fn make_boundary_id(kind: BoundaryKind, key: &str) -> Result<(Id, String)> {
    let label = format!("{}{key}", kind.prefix());
    if let Ok(id) = Id::new(label.clone()) {
        return Ok((id, label));
    }
    let ok = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':');
    let safe: String = key.chars().map(|c| if ok(c) { c } else { '_' }).collect();
    Ok((Id::new(format!("{}{safe}", kind.prefix()))?, label))
}

fn extract_env_keys(clean: &str, language: &str) -> Vec<(usize, String)> {
    let pat_str = match language {
        "rust" => "env::var( env::var_os( option_env!( env!(",
        "python" => "os.environ[ os.environ.get( os.getenv(",
        "javascript" | "typescript" | "tsx" => "process.env[ process.env. import.meta.env.",
        "go" => "os.Getenv( os.LookupEnv(",
        "elixir" => "System.get_env( System.fetch_env( System.fetch_env!(",
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for (idx, line) in clean.lines().enumerate() {
        for pat in pat_str.split_ascii_whitespace() {
            let mut off = 0;
            while let Some(pos) = line[off..].find(pat) {
                let abs = off + pos;
                off = abs + pat.len();
                let prev_ident = matches!(line[..abs].chars().next_back(), Some(c) if c.is_ascii_alphanumeric() || c == '_');
                let rest = &line[off..];
                let py_write = language == "python"
                    && pat == "os.environ["
                    && rest.find(']').is_some_and(|c| {
                        let a = rest[c + 1..].trim_start().as_bytes();
                        a.first() == Some(&b'=') && a.get(1) != Some(&b'=')
                    });
                if prev_ident || py_write {
                    continue;
                }
                let key = if pat.ends_with('.') {
                    let e = rest
                        .bytes()
                        .position(|b| !b.is_ascii_alphanumeric() && b != b'_')
                        .unwrap_or(rest.len());
                    (e >= 2).then(|| rest[..e].to_owned())
                } else {
                    take_quoted_arg(rest)
                };
                if let Some(k) = key.filter(|k| is_valid_env_key(k, language, pat)) {
                    out.push((idx + 1, k));
                }
            }
        }
    }
    out
}

fn take_quoted_arg(rest: &str) -> Option<String> {
    let trimmed = rest.trim_start();
    let quote = trimmed
        .as_bytes()
        .first()
        .copied()
        .filter(|&q| q == b'"' || q == b'\'')?;
    let body = &trimmed[1..];
    let end = body.bytes().position(|b| b == quote)?;
    let after = body[end + 1..].trim_start().as_bytes().first().copied();
    matches!(after, Some(b']' | b')' | b',')).then(|| body[..end].to_owned())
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
    !(language == "rust" && pat.ends_with("!(") && (key.starts_with("CARGO_") || is_cargo_env(key)))
}

fn is_cargo_env(k: &str) -> bool {
    matches!(
        k,
        "OUT_DIR" | "TARGET" | "HOST" | "PROFILE" | "OPT_LEVEL" | "NUM_JOBS" | "DEBUG" | "DEP"
    )
}

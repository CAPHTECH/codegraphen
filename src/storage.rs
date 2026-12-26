//! Transactional SQLite persistence powered by `higher-graphen-store-sqlite`
//! with co-located `codegraphen` domain tables (`indexed_files`, `symbol_payloads`)
//! and single-JOIN queries avoiding N+1 overhead.

use crate::error::{CodeGraphenError, Result};

use crate::model::{HopNode, SymbolPayload};

use higher_graphen_core::{Confidence, Id, Provenance, SourceKind, SourceRef};

use higher_graphen_store_sqlite::SqliteSpaceStore;

use higher_graphen_structure::space::{Incidence, IncidenceOrientation};

use rusqlite::{params, OptionalExtension};

use std::collections::{BTreeMap, BTreeSet};

use std::path::Path;

use std::str::FromStr;

/// Synthetic `SourceRef.uri` assigned to incidences materialized from accepted resolutions.
pub const ACCEPTED_RESOLUTION_URI: &str = "codegraphen://accepted";

/// Tracked file watermark stored in SQLite.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexedFileRecord {
    /// Repository-relative POSIX path.
    pub rel_path: String,
    /// SHA-256 hex digest of the indexed file bytes.
    pub sha256: String,
    /// Analyzer language identifier.
    pub language: String,
}

/// Cell metadata loaded from normalized `hg_cells` storage.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CellInfo {
    /// HigherGraphen cell identifier.
    pub id: String,
    /// HigherGraphen cell type.
    pub cell_type: String,
    /// Display label.
    pub label: String,
    /// Whether this cell is an unresolved placeholder.
    pub is_unresolved: bool,
    /// Whether this cell belongs to test code.
    pub is_test: bool,
}

/// Lightweight symbol row used to construct `SymbolIndex` without deserializing full graph state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SymbolIndexRow {
    /// HigherGraphen cell identifier.
    pub cell_id: String,
    /// HigherGraphen cell type.
    pub cell_type: String,
    /// Qualified symbol label.
    pub label: String,
    /// Repository-relative file URI.
    pub source_uri: String,
    /// Whether this symbol belongs to test code.
    pub is_test: bool,
}

/// SQL expression computing a cell's primary HigherGraphen context ID.
pub(crate) const CONTEXT_ID_EXPR: &str = "COALESCE((SELECT cc.context_id FROM hg_cell_contexts cc WHERE cc.cell_pk = c.cell_pk ORDER BY cc.context_id LIMIT 1), 'context:code')";

/// SQL expression computing whether a cell is an unresolved placeholder (requires `LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk`).
pub(crate) const IS_UNRESOLVED_EXPR: &str =
    "(COALESCE(u.uri, '') = 'codegraphen://unresolved' OR c.cell_type = 'code.unresolved')";
/// SQL expression computing whether a cell belongs to test code.
pub(crate) const IS_TEST_EXPR: &str = "COALESCE(p.is_test, CASE WHEN EXISTS (SELECT 1 FROM hg_cell_contexts cc WHERE cc.cell_pk = c.cell_pk AND cc.context_id = 'context:test') THEN 1 ELSE 0 END)";

/// Local SQLite database backing `codegraphen`, wrapping HigherGraphen's [`SqliteSpaceStore`].
pub struct CodeGraphDb {
    pub(crate) store: SqliteSpaceStore,
}

const SIDECAR_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS indexed_files (
    rel_path TEXT PRIMARY KEY,
    sha256 TEXT NOT NULL,
    language TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS symbol_payloads (

    cell_id TEXT PRIMARY KEY,

    rel_path TEXT NOT NULL,

    language TEXT NOT NULL,

    kind TEXT NOT NULL,

    name TEXT NOT NULL,

    qualified_name TEXT NOT NULL,

    start_line INTEGER NOT NULL,

    end_line INTEGER NOT NULL,

    signature TEXT NOT NULL,

    snippet TEXT NOT NULL,

    is_test INTEGER NOT NULL DEFAULT 0

);

CREATE TABLE IF NOT EXISTS mod_path_aliases (

    declaring_file TEXT NOT NULL,

    mod_name TEXT NOT NULL,

    target_rel_path TEXT NOT NULL,

    PRIMARY KEY (declaring_file, mod_name)

);

CREATE TABLE IF NOT EXISTS symbol_metrics (

    cell_id TEXT PRIMARY KEY,

    in_deg INTEGER NOT NULL DEFAULT 0,

    out_deg INTEGER NOT NULL DEFAULT 0,

    two_hop_in INTEGER NOT NULL DEFAULT 0

);

CREATE INDEX IF NOT EXISTS idx_symbol_payloads_rel_path ON symbol_payloads(rel_path);

";

impl CodeGraphDb {
    /// Opens or creates the SQLite database at `path` and ensures both `hg_*`
    /// and `codegraphen` sidecar tables exist without acquiring write locks when
    /// the database is already initialized.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                if !parent.exists() {
                    std::fs::create_dir_all(parent)?;
                }
                if !parent.join(".gitignore").exists() {
                    ensure_self_gitignore(parent)?;
                }
            }
        }
        let mut store = SqliteSpaceStore::open(path)?;
        if !sidecar_schema_ready(store.connection())? {
            store.with_transaction(|tx| {
                if sidecar_schema_ready(tx.connection()).map_err(to_storage_err)? {
                    return Ok(());
                }
                tx.connection()
                    .execute_batch(SIDECAR_SCHEMA_SQL)
                    .map_err(|err| {
                        higher_graphen_core::CoreError::storage_failure(
                            "sidecar_schema",
                            err.to_string(),
                        )
                    })?;
                ensure_column(
                    tx.connection(),
                    "symbol_payloads",
                    "is_test",
                    "INTEGER NOT NULL DEFAULT 0",
                )
                .map_err(to_storage_err)?;
                migrate_legacy_evidence_records(tx.connection()).map_err(to_storage_err)?;
                Ok(())
            })?;
        }
        Ok(Self { store })
    }
    /// Returns a shared reference to the underlying HigherGraphen [`SqliteSpaceStore`].
    #[must_use]
    pub fn space_store(&self) -> &SqliteSpaceStore {
        &self.store
    }
    /// Returns a mutable reference to the underlying HigherGraphen [`SqliteSpaceStore`].
    #[must_use]
    pub fn space_store_mut(&mut self) -> &mut SqliteSpaceStore {
        &mut self.store
    }
    /// Returns true when the database has completed at least one committed sync.
    pub fn has_snapshot(&self) -> Result<bool> {
        if self.store.get_meta("initialized")?.is_some() {
            return Ok(true);
        }
        let count: i64 =
            self.store
                .connection()
                .query_row("SELECT COUNT(*) FROM hg_cells", [], |row| row.get(0))?;
        if count > 0 {
            return Ok(true);
        }
        // Detect legacy v0.2 databases so `sync` triggers a clean migration rebuild.
        let has_legacy: Option<i64> = self
            .store
            .connection()
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'graph_cells'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if has_legacy.is_some() {
            let legacy_count: i64 = self.store.connection().query_row(
                "SELECT COUNT(*) FROM graph_cells",
                [],
                |row| row.get(0),
            )?;
            return Ok(legacy_count > 0);
        }
        Ok(false)
    }
    /// Returns the stored extractor format version, if present in `hg_meta`.
    pub fn load_extractor_version(&self) -> Result<Option<String>> {
        Ok(self.store.get_meta("extractor_version")?)
    }
    /// Loads all indexed file watermarks keyed by repository-relative path.
    pub fn load_indexed_files(&self) -> Result<BTreeMap<String, IndexedFileRecord>> {
        let mut stmt = self
            .store
            .connection()
            .prepare("SELECT rel_path, sha256, language FROM indexed_files ORDER BY rel_path")?;
        let rows = stmt.query_map([], |row| {
            Ok(IndexedFileRecord {
                rel_path: row.get(0)?,
                sha256: row.get(1)?,
                language: row.get(2)?,
            })
        })?;
        let mut result = BTreeMap::new();
        for row in rows {
            let record = row?;
            result.insert(record.rel_path.clone(), record);
        }
        Ok(result)
    }
    /// Returns the internal integer `space_pk` for `space:codegraphen`, if initialized.
    pub(crate) fn code_space_pk(&self) -> Result<Option<i64>> {
        self.space_pk_by_str("space:codegraphen")
    }
    pub(crate) fn space_pk_by_str(&self, space_id: &str) -> Result<Option<i64>> {
        Ok(self
            .store
            .connection()
            .query_row(
                "SELECT space_pk FROM hg_spaces WHERE space_id = ?1",
                params![space_id],
                |row| row.get(0),
            )
            .optional()?)
    }
    pub(crate) fn cell_pk_by_str(&self, cell_id: &str) -> Result<Option<i64>> {
        Ok(self
            .store
            .connection()
            .query_row(
                "SELECT cell_pk FROM hg_cells WHERE cell_id = ?1",
                params![cell_id],
                |row| row.get(0),
            )
            .optional()?)
    }
    /// Loads lightweight symbol metadata rows for `SymbolIndex` without deserializing full graph state.
    pub fn load_symbol_index_rows(&self, space_id: &Id) -> Result<Vec<SymbolIndexRow>> {
        let Some(sp_pk) = self.space_pk_by_str(space_id.as_str())? else {
            return Ok(Vec::new());
        };
        let sql = format!(
            "SELECT c.cell_id, c.cell_type, COALESCE(c.label, c.cell_id), COALESCE(u.uri, ''), {IS_TEST_EXPR}
             FROM hg_cells c
             LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE c.space_pk = ?1
               AND c.cell_type NOT IN ('code.file', 'code.unresolved')
               AND COALESCE(u.uri, '') != 'codegraphen://unresolved'
             ORDER BY c.cell_id"
        );
        let mut stmt = self.store.connection().prepare(&sql)?;
        let rows = stmt.query_map(params![sp_pk], |row| {
            Ok(SymbolIndexRow {
                cell_id: row.get(0)?,
                cell_type: row.get(1)?,
                label: row.get(2)?,
                source_uri: row.get(3)?,
                is_test: row.get::<_, i64>(4)? != 0,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
    /// Loads all incidences currently pointing at unresolved placeholder cells.
    pub fn load_unresolved_incoming_incidences(
        &self,
        space_id: &Id,
        unresolved_uri: &str,
    ) -> Result<Vec<Incidence>> {
        let Some(sp_pk) = self.space_pk_by_str(space_id.as_str())? else {
            return Ok(Vec::new());
        };
        let mut stmt = self.store.connection().prepare(
            "SELECT i.inc_id, s.space_id, cf.cell_id, ct.cell_id, i.relation_type, i.orientation, i.weight,
                    i.source_kind, ui.uri, i.source_local_id, i.confidence, i.provenance_json
             FROM hg_incidences i
             JOIN hg_spaces s ON s.space_pk = i.space_pk
             JOIN hg_cells cf ON cf.cell_pk = i.from_pk
             JOIN hg_cells ct ON ct.cell_pk = i.to_pk
             JOIN hg_uris ut ON ut.uri_pk = ct.uri_pk
             LEFT JOIN hg_uris ui ON ui.uri_pk = i.uri_pk
             WHERE i.space_pk = ?1 AND ut.uri = ?2
             ORDER BY i.inc_id",
        )?;
        let rows = stmt.query_map(params![sp_pk, unresolved_uri], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<f64>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<f64>>(10)?,
                row.get::<_, Option<String>>(11)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (
                inc_id,
                sp_id,
                from_id,
                to_id,
                rel,
                orient,
                weight,
                src_kind,
                src_uri,
                src_local,
                conf,
                prov_json,
            ) = row?;
            let orientation = if orient == "undirected" {
                IncidenceOrientation::Undirected
            } else {
                IncidenceOrientation::Directed
            };
            let provenance: Option<Provenance> = match prov_json {
                Some(raw) => serde_json::from_str(&raw).ok(),
                None => match (src_kind, conf) {
                    (Some(kind_raw), Some(conf_val)) => SourceKind::from_str(&kind_raw)
                        .ok()
                        .zip(Confidence::new(conf_val).ok())
                        .map(|(kind, confidence)| {
                            Provenance::new(
                                SourceRef {
                                    kind,
                                    uri: src_uri,
                                    title: None,
                                    captured_at: None,
                                    source_local_id: src_local,
                                },
                                confidence,
                            )
                        }),
                    _ => None,
                },
            };
            out.push(Incidence {
                id: Id::new(inc_id)?,
                space_id: Id::new(sp_id)?,
                from_cell_id: Id::new(from_id)?,
                to_cell_id: Id::new(to_id)?,
                relation_type: rel,
                orientation,
                weight,
                provenance,
            });
        }
        Ok(out)
    }
    /// Returns the set of cell identifiers currently participating in `context:test`.
    pub fn load_test_cell_ids(&self) -> Result<BTreeSet<String>> {
        let mut stmt = self.store.connection().prepare(
            "SELECT c.cell_id
             FROM hg_cell_contexts cc
             JOIN hg_cells c ON c.cell_pk = cc.cell_pk
             WHERE cc.context_id = 'context:test'",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut ids = BTreeSet::new();
        for row in rows {
            ids.insert(row?);
        }
        Ok(ids)
    }
    /// Returns all non-file symbols defined in `rel_path` (exact or unique suffix match).
    pub fn load_file_outline(&self, rel_path: &str) -> Result<(String, Vec<SymbolPayload>)> {
        let trimmed = rel_path.trim().replace('\\', "/");
        let resolved_path = self.resolve_file_path(&trimmed)?;
        let mut stmt = self.store.connection().prepare(
            "SELECT cell_id, rel_path, language, kind, name, qualified_name, start_line, end_line, signature, snippet, is_test
             FROM symbol_payloads
             WHERE rel_path = ?1 AND kind != 'file'
             ORDER BY start_line, cell_id",
        )?;
        let rows = stmt.query_map(params![resolved_path], row_to_payload)?;
        let mut items = Vec::new();
        for row in rows {
            items.push(row?);
        }
        Ok((resolved_path, items))
    }
    fn resolve_file_path(&self, query: &str) -> Result<String> {
        let exact: Option<String> = self
            .store
            .connection()
            .query_row(
                "SELECT rel_path FROM indexed_files WHERE rel_path = ?1",
                params![query],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(path) = exact {
            return Ok(path);
        }
        let suffix = format!("%/{query}");
        let mut stmt = self.store.connection().prepare(
            "SELECT rel_path FROM indexed_files WHERE rel_path LIKE ?1 ORDER BY rel_path",
        )?;
        let rows = stmt.query_map(params![suffix], |row| row.get::<_, String>(0))?;
        let mut matches = Vec::new();
        for row in rows {
            matches.push(row?);
        }
        match matches.len() {
            1 => Ok(matches.remove(0)),
            0 => Err(CodeGraphenError::InvalidInput(format!(
                "file not indexed: {query}"
            ))),
            n => Err(CodeGraphenError::InvalidInput(format!(
                "ambiguous file {query:?} ({n} matches):\n{}",
                matches
                    .iter()
                    .take(10)
                    .map(|p| format!("  - {p}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ))),
        }
    }
    /// Loads cell metadata from `hg_cells` joined with `symbol_payloads`.
    pub fn load_cell_info(&self, cell_id: &str) -> Result<Option<CellInfo>> {
        let sql = format!(
            "SELECT c.cell_id, c.cell_type, COALESCE(c.label, c.cell_id), {IS_UNRESOLVED_EXPR}, {IS_TEST_EXPR}
             FROM hg_cells c
             LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE c.cell_id = ?1"
        );
        let row = self
            .store
            .connection()
            .query_row(&sql, params![cell_id], |row| {
                Ok(CellInfo {
                    id: row.get(0)?,
                    cell_type: row.get(1)?,
                    label: row.get(2)?,
                    is_unresolved: row.get::<_, i64>(3)? != 0,
                    is_test: row.get::<_, i64>(4)? != 0,
                })
            })
            .optional()?;
        Ok(row)
    }
    /// Loads a single symbol payload row by cell identifier, lazily hydrating `snippet`
    /// from disk when stored empty and `hg_meta.repo_root` is recorded.
    pub fn load_payload(&self, cell_id: &str) -> Result<Option<SymbolPayload>> {
        let row = self
            .store
            .connection()
            .query_row(
                "SELECT cell_id, rel_path, language, kind, name, qualified_name, start_line, end_line, signature, snippet, is_test
                 FROM symbol_payloads WHERE cell_id = ?1",
                params![cell_id],
                row_to_payload,
            )
            .optional()?;
        if let Some(mut payload) = row {
            if payload.snippet.is_empty() && payload.start_line > 0 {
                let repo_root = self.load_repo_root()?;
                payload.snippet = load_snippet_from_disk(
                    repo_root.as_deref(),
                    &payload.rel_path,
                    payload.start_line,
                    payload.end_line,
                    &payload.kind,
                )
                .unwrap_or_else(|| payload.signature.clone());
            }
            return Ok(Some(payload));
        }
        Ok(None)
    }
    /// Loads all symbol payloads keyed by `cell_id`.
    pub fn load_all_payloads(&self) -> Result<BTreeMap<String, SymbolPayload>> {
        let mut stmt = self.store.connection().prepare(
            "SELECT cell_id, rel_path, language, kind, name, qualified_name, start_line, end_line, signature, snippet, is_test
             FROM symbol_payloads ORDER BY cell_id",
        )?;
        let rows = stmt.query_map([], row_to_payload)?;
        let mut out = BTreeMap::new();
        for row in rows {
            let payload = row?;
            out.insert(payload.id.clone(), payload);
        }
        Ok(out)
    }
    /// Enriches a sequence of path cell IDs with labels and file/line metadata.
    pub fn load_path_nodes(&self, cell_ids: &[String]) -> Result<Vec<crate::model::PathStepNode>> {
        let mut stmt = self.store.connection().prepare(
            "SELECT COALESCE(c.label, c.cell_id), p.rel_path, p.start_line
             FROM hg_cells c
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE c.cell_id = ?1",
        )?;
        let mut nodes = Vec::with_capacity(cell_ids.len());
        for cell_id in cell_ids {
            let row = stmt
                .query_row(params![cell_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                    ))
                })
                .optional()?;
            let (label, rel_path, start_line) =
                row.unwrap_or_else(|| (cell_id.clone(), None, None));
            nodes.push(crate::model::PathStepNode {
                id: cell_id.clone(),
                label,
                rel_path,
                start_line: start_line.map(|v| v.max(0) as usize),
            });
        }
        Ok(nodes)
    }
    /// Loads all persisted Rust `#[path = "..."] mod x;` aliases.
    pub fn load_mod_path_aliases(&self) -> Result<Vec<(String, String, String)>> {
        let mut stmt = self.store.connection().prepare(
            "SELECT declaring_file, mod_name, target_rel_path FROM mod_path_aliases ORDER BY declaring_file, mod_name",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
    /// Loads symbol cell IDs in `rel_path` whose line spans overlap any range in `ranges`.
    /// Falls back to top-level callable/symbol IDs in the file when a hunk hits no specific span.
    pub fn load_symbols_in_line_ranges(
        &self,
        rel_path: &str,
        ranges: &[(usize, usize)],
    ) -> Result<Vec<String>> {
        let mut stmt = self.store.connection().prepare(
            "SELECT cell_id, kind, start_line, end_line
             FROM symbol_payloads
             WHERE rel_path = ?1 AND kind != 'file'
             ORDER BY start_line, end_line, cell_id",
        )?;
        let rows = stmt.query_map(params![rel_path], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?.max(0) as usize,
                row.get::<_, i64>(3)?.max(0) as usize,
            ))
        })?;
        let mut matched = Vec::new();
        let mut callables = Vec::new();
        for row in rows {
            let (cid, kind, start, end) = row?;
            let is_callable = matches!(kind.as_str(), "function" | "method");
            if is_callable {
                callables.push(cid.clone());
            }
            if is_callable
                && (ranges.is_empty()
                    || ranges
                        .iter()
                        .any(|&(r_start, r_end)| start <= r_end && end >= r_start))
            {
                matched.push(cid);
            }
        }
        if matched.is_empty() {
            Ok(callables)
        } else {
            Ok(matched)
        }
    }
    /// Returns the line count `(end_line - start_line + 1)` for a symbol cell (defaults to 20).
    pub fn load_symbol_span(&self, cell_id: &str) -> Result<usize> {
        let span: Option<(i64, i64)> = self
            .store
            .connection()
            .query_row(
                "SELECT start_line, end_line FROM symbol_payloads WHERE cell_id = ?1",
                params![cell_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(span.map(|(s, e)| (e - s + 1).max(1) as usize).unwrap_or(20))
    }
    /// Loads `(from_cell_id, to_cell_id, relation_type, confidence)` for graph-level edges
    /// used by abstract interpretation, VOI, and hierarchical `depends_on` aggregation.
    pub fn load_typed_edges_by_types(
        &self,
        relation_types: &[&str],
    ) -> Result<Vec<(String, String, String, f64)>> {
        if relation_types.is_empty() {
            return Ok(Vec::new());
        }
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok(Vec::new());
        };
        let placeholders = relation_types
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT cf.cell_id, ct.cell_id, i.relation_type, COALESCE(i.confidence, 1.0)
             FROM hg_incidences i
             JOIN hg_cells cf ON cf.cell_pk = i.from_pk
             JOIN hg_cells ct ON ct.cell_pk = i.to_pk
             WHERE i.space_pk = ?1 AND i.relation_type IN ({placeholders})
             ORDER BY cf.cell_id, ct.cell_id, i.relation_type"
        );
        let mut stmt = self.store.connection().prepare(&sql)?;
        let mut params_vec: Vec<&dyn rusqlite::ToSql> =
            Vec::with_capacity(1 + relation_types.len());
        params_vec.push(&sp_pk);
        for s in relation_types {
            params_vec.push(s);
        }
        let rows = stmt.query_map(params_vec.as_slice(), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
    /// Loads all indexed `(cell_id, rel_path)` pairs for live symbol cells.
    pub fn load_all_symbol_paths(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .store
            .connection()
            .prepare("SELECT cell_id, rel_path FROM symbol_payloads ORDER BY cell_id")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
    /// Returns `(defined_cells, unresolved_cells)` counts from `hg_cells`.
    pub fn count_cells(&self) -> Result<(usize, usize)> {
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok((0, 0));
        };
        let unresolved: i64 = self.store.connection().query_row(
            "SELECT COUNT(*) FROM hg_cells c LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
             WHERE c.space_pk = ?1 AND (COALESCE(u.uri, '') = 'codegraphen://unresolved' OR c.cell_type = 'code.unresolved')",
            params![sp_pk],
            |row| row.get(0),
        )?;
        let defined: i64 = self.store.connection().query_row(
            "SELECT COUNT(*) FROM hg_cells c LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
             WHERE c.space_pk = ?1 AND c.cell_type NOT IN ('code.crate', 'code.module_face') AND NOT (COALESCE(u.uri, '') = 'codegraphen://unresolved' OR c.cell_type = 'code.unresolved')",
            params![sp_pk],
            |row| row.get(0),
        )?;
        Ok((defined.max(0) as usize, unresolved.max(0) as usize))
    }
    /// Returns the number of rows in `hg_incidences`.
    pub fn count_incidences(&self) -> Result<usize> {
        let count: i64 =
            self.store
                .connection()
                .query_row("SELECT COUNT(*) FROM hg_incidences", [], |row| row.get(0))?;
        Ok(count.max(0) as usize)
    }
    /// Returns the number of rows in `symbol_payloads`.
    pub fn count_payloads(&self) -> Result<usize> {
        let count: i64 = self.store.connection().query_row(
            "SELECT COUNT(*) FROM symbol_payloads",
            [],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
    }
    /// Enriches a single cell ID into a [`HopNode`] using `hg_cells` + `symbol_payloads`.
    pub fn load_hop_node_meta(
        &self,
        cell_id: &str,
        depth: usize,
        via_relation: String,
    ) -> Result<HopNode> {
        let sql = format!(
            "SELECT COALESCE(p.kind, CASE WHEN {IS_UNRESOLVED_EXPR} THEN 'unresolved' ELSE c.cell_type END),
                    COALESCE(c.label, c.cell_id),
                    p.rel_path,
                    p.start_line,
                    p.end_line,
                    {IS_UNRESOLVED_EXPR}
             FROM hg_cells c
             LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE c.cell_id = ?1"
        );
        let row = self
            .store
            .connection()
            .query_row(&sql, params![cell_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, i64>(5)? != 0,
                ))
            })
            .optional()?;
        let (kind, label, rel_path, start_line, end_line, unresolved) = row.unwrap_or_else(|| {
            (
                "unknown".to_owned(),
                cell_id.to_owned(),
                None,
                None,
                None,
                false,
            )
        });
        Ok(HopNode {
            id: cell_id.to_owned(),
            kind,
            label,
            rel_path,
            start_line: start_line.map(|v| v.max(0) as usize),
            end_line: end_line.map(|v| v.max(0) as usize),
            depth,
            via_relation,
            unresolved,
        })
    }
    /// Loads counts of unrecognized file extensions recorded on the last sync.
    pub fn load_unindexed_extensions(&self) -> Result<BTreeMap<String, usize>> {
        match self.store.get_meta("unindexed_extensions")? {
            Some(json) => Ok(serde_json::from_str(&json).unwrap_or_default()),
            None => Ok(BTreeMap::new()),
        }
    }
    /// Loads the list of files skipped due to parse errors on the last lenient sync.
    pub fn load_skipped_files(&self) -> Result<Vec<String>> {
        match self.store.get_meta("skipped_files")? {
            Some(json) => Ok(serde_json::from_str(&json).unwrap_or_default()),
            None => Ok(Vec::new()),
        }
    }
    /// Counts direct incoming test callers for `cell_id`.
    pub fn count_direct_test_callers(&self, cell_id: &str, relation_type: &str) -> Result<usize> {
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok(0);
        };
        let Some(c_pk) = self.cell_pk_by_str(cell_id)? else {
            return Ok(0);
        };
        let sql = format!(
            "SELECT COUNT(*)
             FROM hg_incidences i
             JOIN hg_cells c ON c.cell_pk = i.from_pk
             LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE i.space_pk = ?3 AND i.to_pk = ?1 AND i.relation_type = ?2 AND {IS_TEST_EXPR} != 0 AND NOT {IS_UNRESOLVED_EXPR}"
        );
        let count: i64 = self.store.connection().query_row(
            &sql,
            params![c_pk, relation_type, sp_pk],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
    }
    /// Counts distinct direct non-definite candidate callers (`possible_calls`, `references`,
    /// `implements_method`, `trait_dispatch`, and unresolved same-name calls) matching `impact`.
    pub fn count_direct_candidate_callers(&self, space_id: &Id, cell_id: &str) -> Result<usize> {
        let mut seen = BTreeSet::new();
        for (cid, _kind, _label, rel, _path, _line, _conf, _is_test, _ctx) in self
            .load_typed_incoming(
                cell_id,
                &["possible_calls", "references", "implements_method"],
            )?
        {
            seen.insert((cid, rel));
        }
        for trait_method_id in self.load_typed_outgoing_ids(cell_id, "implements_method")? {
            for (cid, _kind, _label, _rel, _path, _line, _conf, _is_test, _ctx) in self
                .load_typed_incoming(&trait_method_id, &["calls", "possible_calls", "references"])?
            {
                if cid != cell_id {
                    seen.insert((cid, "trait_dispatch".to_owned()));
                }
            }
        }
        if let Some(info) = self.load_cell_info(cell_id)? {
            if matches!(info.cell_type.as_str(), "code.function" | "code.method") {
                let definite_direct: BTreeSet<String> = self
                    .load_typed_incoming(cell_id, &["calls"])?
                    .into_iter()
                    .map(|(cid, ..)| cid)
                    .collect();
                let lang_family = self
                    .load_payload(cell_id)?
                    .map(|p| crate::sync::language_family_for_id(&p.language))
                    .unwrap_or("");
                for (cid, _label, ulabel, _path, _line, _is_test) in self
                    .load_unresolved_same_name_callers(
                        space_id,
                        cell_id,
                        &info.label,
                        lang_family,
                    )?
                {
                    if !definite_direct.contains(&cid) {
                        seen.insert((cid, format!("unresolved_call:{ulabel}")));
                    }
                }
            }
        }
        Ok(seen.len())
    }
    /// Loads incoming edges of specific `relation_types` with payload metadata and confidence.
    #[allow(clippy::type_complexity)]
    pub fn load_typed_incoming(
        &self,
        cell_id: &str,
        relation_types: &[&str],
    ) -> Result<
        Vec<(
            String,
            String,
            String,
            String,
            Option<String>,
            Option<usize>,
            f64,
            bool,
            String,
        )>,
    > {
        if relation_types.is_empty() {
            return Ok(Vec::new());
        }
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok(Vec::new());
        };
        let Some(c_pk) = self.cell_pk_by_str(cell_id)? else {
            return Ok(Vec::new());
        };
        let placeholders = relation_types
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 3))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT c.cell_id, COALESCE(p.kind, c.cell_type), COALESCE(c.label, c.cell_id), i.relation_type,
                    p.rel_path, p.start_line, COALESCE(i.confidence, 1.0), {IS_TEST_EXPR}, {CONTEXT_ID_EXPR}
             FROM hg_incidences i
             JOIN hg_cells c ON c.cell_pk = i.from_pk
             LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE i.space_pk = ?1 AND i.to_pk = ?2 AND i.relation_type IN ({placeholders})
               AND NOT {IS_UNRESOLVED_EXPR}
             ORDER BY i.relation_type, COALESCE(c.label, c.cell_id), c.cell_id"
        );
        let mut stmt = self.store.connection().prepare(&sql)?;
        let mut args: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(relation_types.len() + 2);
        args.push(&sp_pk);
        args.push(&c_pk);
        for rt in relation_types {
            args.push(rt);
        }
        let rows = stmt.query_map(args.as_slice(), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<i64>>(5)?.map(|v| v.max(0) as usize),
                row.get::<_, f64>(6)?,
                row.get::<_, i64>(7)? != 0,
                row.get::<_, String>(8)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
    /// Loads unresolved `calls` whose target symbol matches `target_label`'s short name
    /// (excluding stdlib paths, generic method names, mismatched uppercase type qualifiers,
    /// other language families, and callers already connected by a definite edge or resolution).
    #[allow(clippy::type_complexity)]
    pub fn load_unresolved_same_name_callers(
        &self,
        space_id: &Id,
        target_id: &str,
        target_label: &str,
        target_lang_family: &str,
    ) -> Result<Vec<(String, String, String, Option<String>, Option<usize>, bool)>> {
        let short = target_label.rsplit("::").next().unwrap_or(target_label);
        if short.len() < 3 || crate::sync::is_generic_method_name(short) {
            return Ok(Vec::new());
        }
        let target_owner_type = target_label.rsplit_once("::").and_then(|(prefix, _)| {
            let seg = prefix.rsplit("::").next().unwrap_or(prefix);
            let bare = seg.split('[').next().unwrap_or(seg).trim();
            bare.chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_uppercase())
                .then_some(bare)
        });
        let Some(sp_pk) = self.space_pk_by_str(space_id.as_str())? else {
            return Ok(Vec::new());
        };
        let Some(target_pk) = self.cell_pk_by_str(target_id)? else {
            return Ok(Vec::new());
        };
        let suffix_like = format!("%::{short}");
        let sql = format!(
            "SELECT DISTINCT c.cell_id, COALESCE(c.label, c.cell_id), COALESCE(u_stub.label, u_stub.cell_id),
                    p.rel_path, p.start_line, {IS_TEST_EXPR}, COALESCE(p.language, '')
             FROM hg_incidences i
             JOIN hg_cells u_stub ON u_stub.cell_pk = i.to_pk
             JOIN hg_cells c ON c.cell_pk = i.from_pk
             LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE i.space_pk = ?1
               AND i.relation_type = 'calls'
               AND u_stub.cell_type = 'code.unresolved'
               AND (u_stub.label = ?2 OR u_stub.label LIKE ?3)
               AND c.cell_pk != ?4
               AND NOT {IS_UNRESOLVED_EXPR}
               AND NOT EXISTS (
                   SELECT 1 FROM hg_incidences d
                   WHERE d.space_pk = ?1
                     AND d.from_pk = c.cell_pk
                     AND d.to_pk = ?4
                     AND d.relation_type = 'calls'
               )
               AND NOT EXISTS (
                   SELECT 1 FROM hg_accepted_resolutions ar
                   WHERE ar.space_id = ?5
                     AND ar.from_cell_id = c.cell_id
                     AND ar.target_cell_id = ?6
                     AND ar.relation_type = 'calls'
               )
             ORDER BY {IS_TEST_EXPR} ASC, COALESCE(p.rel_path, u.uri), COALESCE(c.label, c.cell_id), c.cell_id
             LIMIT 25"
        );
        let mut stmt = self.store.connection().prepare(&sql)?;
        let rows = stmt.query_map(
            params![
                sp_pk,
                short,
                suffix_like,
                target_pk,
                space_id.as_str(),
                target_id
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<i64>>(4)?.map(|v| v.max(0) as usize),
                    row.get::<_, i64>(5)? != 0,
                    row.get::<_, String>(6)?,
                ))
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            let (cid, clabel, ulabel, rel_path, start_line, is_test, lang) = row?;
            if ulabel.starts_with("std::")
                || ulabel.starts_with("core::")
                || ulabel.starts_with("alloc::")
            {
                continue;
            }
            if let Some((prefix, _)) = ulabel.rsplit_once("::") {
                let seg = prefix.rsplit("::").next().unwrap_or(prefix).trim();
                if seg.chars().next().is_some_and(|ch| ch.is_ascii_uppercase())
                    && target_owner_type != Some(seg)
                {
                    continue;
                }
            }
            if !target_lang_family.is_empty() && !lang.is_empty() {
                let caller_fam = crate::sync::language_family_for_id(&lang);
                if caller_fam != target_lang_family {
                    continue;
                }
            }
            out.push((cid, clabel, ulabel, rel_path, start_line, is_test));
        }
        Ok(out)
    }
    /// Loads outgoing edges of a specific `relation_type` (used for trait dispatch).
    pub fn load_typed_outgoing_ids(
        &self,
        cell_id: &str,
        relation_type: &str,
    ) -> Result<Vec<String>> {
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok(Vec::new());
        };
        let Some(c_pk) = self.cell_pk_by_str(cell_id)? else {
            return Ok(Vec::new());
        };
        let mut stmt = self.store.connection().prepare(
            "SELECT ct.cell_id
             FROM hg_incidences i
             JOIN hg_cells ct ON ct.cell_pk = i.to_pk
             WHERE i.space_pk = ?1 AND i.from_pk = ?2 AND i.relation_type = ?3
             ORDER BY ct.cell_id",
        )?;
        let rows = stmt.query_map(params![sp_pk, c_pk, relation_type], |row| row.get(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
    /// Loads defined cells and `calls` / `possible_calls` edges for repository-wide audit.
    #[allow(clippy::type_complexity)]
    pub fn load_audit_snapshot(
        &self,
    ) -> Result<(
        Vec<(String, String, String, bool, bool)>,
        Vec<(String, String, String, String, f64)>,
    )> {
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok((Vec::new(), Vec::new()));
        };
        let cell_sql = format!(
            "SELECT c.cell_id, c.cell_type, {CONTEXT_ID_EXPR}, {IS_UNRESOLVED_EXPR}, {IS_TEST_EXPR}
             FROM hg_cells c
             LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE c.space_pk = ?1
               AND NOT {IS_UNRESOLVED_EXPR}
               AND c.cell_type NOT IN ('code.file', 'code.crate', 'spec.file')
             ORDER BY c.cell_id"
        );
        let mut cell_stmt = self.store.connection().prepare(&cell_sql)?;
        let cell_rows = cell_stmt.query_map(params![sp_pk], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)? != 0,
                row.get::<_, i64>(4)? != 0,
            ))
        })?;
        let mut cells = Vec::new();
        for row in cell_rows {
            cells.push(row?);
        }

        let mut inc_stmt = self.store.connection().prepare(
            "SELECT i.inc_id, cf.cell_id, ct.cell_id, i.relation_type, COALESCE(i.confidence, 1.0)
             FROM hg_incidences i
             JOIN hg_cells cf ON cf.cell_pk = i.from_pk
             JOIN hg_cells ct ON ct.cell_pk = i.to_pk
             WHERE i.space_pk = ?1 AND i.relation_type IN ('calls', 'possible_calls')
             ORDER BY i.inc_id",
        )?;
        let inc_rows = inc_stmt.query_map(params![sp_pk], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, f64>(4)?,
            ))
        })?;
        let mut incs = Vec::new();
        for row in inc_rows {
            incs.push(row?);
        }
        Ok((cells, incs))
    }

    /// Loads directed edges with stable incidence IDs for a single `relation_type`
    /// (used by scoped cycle enumeration).
    pub fn load_edges_with_ids_by_type(
        &self,
        relation_type: &str,
    ) -> Result<Vec<crate::scope_spec::GraphEdge>> {
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok(Vec::new());
        };
        let mut stmt = self.store.connection().prepare(
            "SELECT i.inc_id, cf.cell_id, ct.cell_id
             FROM hg_incidences i
             JOIN hg_cells cf ON cf.cell_pk = i.from_pk
             JOIN hg_cells ct ON ct.cell_pk = i.to_pk
             WHERE i.space_pk = ?1 AND i.relation_type = ?2
             ORDER BY i.inc_id",
        )?;
        let rows = stmt.query_map(params![sp_pk, relation_type], |row| {
            Ok(crate::scope_spec::GraphEdge {
                id: row.get(0)?,
                from: row.get(1)?,
                to: row.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Loads `(crate_id, rel_path)` pairs from `crate:* --[contains]--> file:*` incidences.
    pub fn load_crate_file_memberships(&self) -> Result<Vec<(String, String)>> {
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok(Vec::new());
        };
        let mut stmt = self.store.connection().prepare(
            "SELECT cf.cell_id, ct.cell_id
             FROM hg_incidences i
             JOIN hg_cells cf ON cf.cell_pk = i.from_pk
             JOIN hg_cells ct ON ct.cell_pk = i.to_pk
             WHERE i.space_pk = ?1
               AND i.relation_type = 'contains'
               AND cf.cell_type = 'code.crate'
               AND ct.cell_type = 'code.file'
             ORDER BY cf.cell_id, ct.cell_id",
        )?;
        let rows = stmt.query_map(params![sp_pk], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (crate_id, file_id) = row?;
            let rel_path = file_id
                .strip_prefix("file:")
                .unwrap_or(&file_id)
                .to_owned();
            out.push((crate_id, rel_path));
        }
        Ok(out)
    }

    /// Loads defined cells (with `rel_path`) and `calls` / `possible_calls` edges
    /// for path-scoped repository audits.
    pub fn load_audit_snapshot_with_paths(
        &self,
    ) -> Result<(
        Vec<crate::scope_spec::AuditCellRecord>,
        Vec<crate::scope_spec::AuditEdgeRecord>,
    )> {
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok((Vec::new(), Vec::new()));
        };
        let cell_sql = format!(
            "SELECT c.cell_id, c.cell_type, {CONTEXT_ID_EXPR}, {IS_UNRESOLVED_EXPR}, {IS_TEST_EXPR}, p.rel_path
             FROM hg_cells c
             LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE c.space_pk = ?1
               AND NOT {IS_UNRESOLVED_EXPR}
               AND c.cell_type NOT IN ('code.file', 'code.crate', 'spec.file')
             ORDER BY c.cell_id"
        );
        let mut cell_stmt = self.store.connection().prepare(&cell_sql)?;
        let cell_rows = cell_stmt.query_map(params![sp_pk], |row| {
            Ok(crate::scope_spec::AuditCellRecord {
                cell_id: row.get(0)?,
                cell_type: row.get(1)?,
                context_id: row.get(2)?,
                is_unresolved: row.get::<_, i64>(3)? != 0,
                is_test: row.get::<_, i64>(4)? != 0,
                rel_path: row.get(5)?,
            })
        })?;
        let mut cells = Vec::new();
        for row in cell_rows {
            cells.push(row?);
        }

        let mut inc_stmt = self.store.connection().prepare(
            "SELECT i.inc_id, cf.cell_id, ct.cell_id, i.relation_type, COALESCE(i.confidence, 1.0)
             FROM hg_incidences i
             JOIN hg_cells cf ON cf.cell_pk = i.from_pk
             JOIN hg_cells ct ON ct.cell_pk = i.to_pk
             WHERE i.space_pk = ?1 AND i.relation_type IN ('calls', 'possible_calls')
             ORDER BY i.inc_id",
        )?;
        let inc_rows = inc_stmt.query_map(params![sp_pk], |row| {
            Ok(crate::scope_spec::AuditEdgeRecord {
                inc_id: row.get(0)?,
                from_id: row.get(1)?,
                to_id: row.get(2)?,
                relation_type: row.get(3)?,
                confidence: row.get(4)?,
            })
        })?;
        let mut incs = Vec::new();
        for row in inc_rows {
            incs.push(row?);
        }
        Ok((cells, incs))
    }
}

pub(crate) fn load_snippet_from_disk(
    repo_root: Option<&str>,
    rel_path: &str,
    start_line: usize,
    end_line: usize,
    kind: &str,
) -> Option<String> {
    let root = repo_root?;
    let full_path = Path::new(root).join(rel_path);
    let content = std::fs::read_to_string(full_path).ok()?;
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return None;
    }
    let start_idx = start_line.saturating_sub(1);
    if start_idx >= lines.len() {
        return None;
    }
    let end_idx = end_line.max(start_line).min(lines.len());
    let raw = lines[start_idx..end_idx].join("\n");
    if raw.is_empty() {
        return None;
    }
    let max_chars = if kind == "file" { 8000 } else { 4000 };
    Some(crate::analyzer::common::truncate_snippet(&raw, max_chars))
}

pub(crate) fn to_storage_err(err: CodeGraphenError) -> higher_graphen_core::CoreError {
    higher_graphen_core::CoreError::storage_failure("sidecar_schema", err.to_string())
}

fn sidecar_schema_ready(conn: &rusqlite::Connection) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE (type = 'table' AND name IN ('indexed_files', 'symbol_payloads', 'mod_path_aliases', 'symbol_metrics'))
            OR (type = 'index' AND name IN ('idx_symbol_payloads_rel_path'))",
        [],
        |row| row.get(0),
    )?;
    if count < 5 {
        return Ok(false);
    }
    let has_legacy_ev: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'evidence_records' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if has_legacy_ev.is_some() {
        return Ok(false);
    }
    let mut stmt = conn.prepare("PRAGMA table_info(symbol_payloads)")?;
    let has_is_test = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .any(|name| name.is_ok_and(|n| n == "is_test"));
    Ok(has_is_test)
}

fn migrate_legacy_evidence_records(conn: &rusqlite::Connection) -> Result<()> {
    let has_legacy: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'evidence_records' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if has_legacy.is_none() {
        return Ok(());
    }
    conn.execute_batch(
        "INSERT OR IGNORE INTO hg_evidence (
             space_id, evidence_id, kind, subject_cell_id, target_cell_id,
             verdict, scope, confidence, observation_count, review_status,
             source_uri, recorded_at, watermarks_json, propagation_scopes_json, witness_json
         )
         SELECT
             'space:codegraphen', evidence_id, kind, subject_cell_id, target_cell_id,
             'observed', 'unspecified', MIN(MAX(confidence, 0.0), 1.0), NULL, 'unreviewed',
             CASE WHEN TRIM(source_uri) = '' THEN 'codegraphen://evidence' ELSE source_uri END,
             recorded_at, '[]', '[]', witness_json
         FROM evidence_records;
         DROP INDEX IF EXISTS idx_evidence_subject;
         DROP TABLE IF EXISTS evidence_records;",
    )?;
    Ok(())
}

fn ensure_column(conn: &rusqlite::Connection, table: &str, col: &str, decl: &str) -> Result<()> {
    let sql = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&sql)?;
    let exists = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .any(|name| name.is_ok_and(|n| n == col));
    if !exists {
        conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {decl}"), [])?;
    }
    Ok(())
}

pub(crate) fn row_to_payload(row: &rusqlite::Row<'_>) -> rusqlite::Result<SymbolPayload> {
    Ok(SymbolPayload {
        id: row.get(0)?,
        rel_path: row.get(1)?,
        language: row.get(2)?,
        kind: row.get(3)?,
        name: row.get(4)?,
        qualified_name: row.get(5)?,
        start_line: row.get::<_, i64>(6)?.max(0) as usize,
        end_line: row.get::<_, i64>(7)?.max(0) as usize,
        signature: row.get(8)?,
        snippet: row.get(9)?,
        is_test: row.get::<_, i64>(10)? != 0,
    })
}

impl CodeGraphDb {
    /// Loads precomputed Z-set-equivalent degree/2-hop metrics sorted by fan-in descending.
    pub fn load_top_symbol_metrics(&self, limit: usize) -> Result<Vec<(String, i64, i64, i64)>> {
        let mut stmt = self.store.connection().prepare(
            "SELECT cell_id, in_deg, out_deg, two_hop_in
             FROM symbol_metrics
             ORDER BY in_deg DESC, two_hop_in DESC, out_deg DESC, cell_id ASC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit.max(1) as i64], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }
    /// Loads all cell IDs assigned to `context:spec`.
    pub fn load_spec_cell_ids(&self) -> Result<BTreeSet<String>> {
        let mut stmt = self.store.connection().prepare(
            "SELECT DISTINCT c.cell_id
             FROM hg_cells c
             JOIN hg_cell_contexts cc ON cc.cell_pk = c.cell_pk
             WHERE cc.context_id = 'context:spec'",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = BTreeSet::new();
        for row in rows {
            out.insert(row?);
        }
        Ok(out)
    }
    /// Loads materialized DBSP reverse test reachability for `target_ids` (depth <= 6).
    /// Returns `None` when the cache is empty or `max_depth > 6`.
    #[allow(clippy::type_complexity)]
    pub fn load_cached_test_reach(
        &self,
        target_ids: &[String],
        max_depth: usize,
    ) -> Result<Option<BTreeMap<String, BTreeMap<String, (usize, bool)>>>> {
        if target_ids.is_empty() || max_depth > DBSP_TEST_REACH_MAX_DEPTH {
            return Ok(None);
        }
        let has_rows: Option<i64> = self
            .store
            .connection()
            .query_row(
                "SELECT 1 FROM hg_mat_reach r
                 JOIN hg_spaces s ON s.space_pk = r.space_pk
                 WHERE s.space_id = ?1 AND r.view_id = ?2
                 LIMIT 1",
                params![crate::sync::CODE_SPACE_ID, TEST_REACH_VIEW_ID],
                |r| r.get(0),
            )
            .optional()?;
        if has_rows.is_none() {
            return Ok(None);
        }
        let space_id = Id::new(crate::sync::CODE_SPACE_ID)?;
        let mut out: BTreeMap<String, BTreeMap<String, (usize, bool)>> = BTreeMap::new();
        for target_id in target_ids {
            let Ok(tid) = Id::new(target_id.clone()) else {
                continue;
            };
            let rows = self.store.query_materialized_reach_to_with_priority(
                &space_id,
                TEST_REACH_VIEW_ID,
                &tid,
            )?;
            for (test_id, hops, has_prio) in rows {
                if hops <= max_depth {
                    out.entry(test_id.as_str().to_owned())
                        .or_default()
                        .insert(target_id.clone(), (hops.max(1), has_prio));
                }
            }
        }
        Ok(Some(out))
    }
}

/// Materialized reachability view ID maintained by `higher-graphen-store-sqlite`
/// for test-to-production call reachability (`hg_mat_views` / `hg_mat_reach`).
pub const TEST_REACH_VIEW_ID: &str = "codegraphen:test_reach";

pub(crate) const DBSP_TEST_REACH_MAX_DEPTH: usize = 6;

pub(crate) const DBSP_TEST_REACH_MAX_VISITED: usize = 256;

pub use crate::storage_evidence::{
    accepted_incidence_id, accepted_resolution_key, build_accepted_incidence,
};
pub use crate::storage_sync::SyncCommit;
pub(crate) use crate::storage_sync::{ensure_self_gitignore, is_test_rel_path};

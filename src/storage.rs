//! Transactional SQLite persistence powered by `higher-graphen-store-sqlite`
//! with co-located `codegraphen` domain tables (`indexed_files`, `symbol_payloads`)
//! and single-JOIN queries avoiding N+1 overhead.

use crate::error::{CodeGraphenError, Result};
use crate::model::{
    HopNode, RelationEdge, ResolutionMutationResult, ResolutionRecord, SearchHit, SymbolPayload,
};
use higher_graphen_core::{Confidence, Id, Provenance, ReviewStatus, SourceKind, SourceRef};
use higher_graphen_store_sqlite::{AcceptedResolution, SqliteSpaceStore};
use higher_graphen_structure::space::{
    Incidence, IncidenceOrientation, Space, SpacePatch, SpacePatchReceipt,
};
use rusqlite::{params, OptionalExtension};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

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

/// Atomic commit bundle written inside a single SQLite ACID transaction.
pub struct SyncCommit<'a> {
    /// Owning HigherGraphen space identifier.
    pub space_id: &'a Id,
    /// Files to insert or update in `indexed_files`.
    pub upserted_files: &'a [IndexedFileRecord],
    /// File paths to delete from `indexed_files`.
    pub deleted_files: &'a [String],
    /// File paths whose existing `symbol_payloads` rows must be deleted before inserting replacements.
    pub replace_payload_files: &'a [String],
    /// Symbol payload rows to insert into `symbol_payloads`.
    pub new_payloads: &'a [SymbolPayload],
    /// Atomic HigherGraphen patch applied inside the same SQLite transaction.
    pub patch: SpacePatch,
    /// Synthetic URI identifying unresolved placeholder cells.
    pub unresolved_uri: &'a str,
    /// Counts of files with unrecognized extensions seen during scan.
    pub unindexed_extensions: &'a BTreeMap<String, usize>,
    /// Files skipped due to parse/UTF-8 errors in lenient mode.
    pub skipped_files: &'a [String],
    /// When true, clears all graph, payload, and file-watermark tables (and drops
    /// legacy v0.2 tables) inside the commit transaction before applying the rebuild.
    pub reset_all: bool,
    /// Extractor format version persisted in `hg_meta.extractor_version`.
    pub extractor_version: &'a str,
    /// Accepted resolution keys whose source or target cell no longer exists and must be pruned.
    pub stale_resolution_keys: &'a [String],
    /// Rust `#[path = "..."] mod x;` aliases extracted from `replace_payload_files`.
    pub new_mod_path_aliases: &'a [(String, String, String)],
    /// Canonical repository root path persisted in `hg_meta.repo_root` for lazy snippet reads.
    pub repo_root: Option<&'a str>,
    /// Optional Z-set patch delta used for true incremental `symbol_metrics` maintenance.
    pub zset_delta: Option<&'a higher_graphen_structure::space::SpacePatchZSetDelta>,
}

/// SQL expression computing a cell's primary HigherGraphen context ID.
const CONTEXT_ID_EXPR: &str = "COALESCE((SELECT cc.context_id FROM hg_cell_contexts cc WHERE cc.cell_pk = c.cell_pk ORDER BY cc.context_id LIMIT 1), 'context:code')";
/// SQL expression computing whether a cell is an unresolved placeholder (requires `LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk`).
const IS_UNRESOLVED_EXPR: &str =
    "(COALESCE(u.uri, '') = 'codegraphen://unresolved' OR c.cell_type = 'code.unresolved')";
/// SQL expression computing whether a cell belongs to test code.
const IS_TEST_EXPR: &str = "COALESCE(p.is_test, CASE WHEN EXISTS (SELECT 1 FROM hg_cell_contexts cc WHERE cc.cell_pk = c.cell_pk AND cc.context_id = 'context:test') THEN 1 ELSE 0 END)";

/// Local SQLite database backing `codegraphen`, wrapping HigherGraphen's [`SqliteSpaceStore`].
pub struct CodeGraphDb {
    store: SqliteSpaceStore,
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
CREATE TABLE IF NOT EXISTS evidence_records (
    evidence_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    subject_cell_id TEXT NOT NULL,
    target_cell_id TEXT,
    confidence REAL NOT NULL,
    source_uri TEXT NOT NULL,
    witness_json TEXT NOT NULL,
    recorded_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS dbsp_test_reach (
    target_pk INTEGER NOT NULL,
    test_pk INTEGER NOT NULL,
    min_hops INTEGER NOT NULL,
    has_definite INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (target_pk, test_pk)
);
CREATE INDEX IF NOT EXISTS idx_symbol_payloads_rel_path ON symbol_payloads(rel_path);
CREATE INDEX IF NOT EXISTS idx_evidence_subject ON evidence_records(subject_cell_id);
CREATE INDEX IF NOT EXISTS idx_dbsp_test_reach_test ON dbsp_test_reach(test_pk);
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
    fn code_space_pk(&self) -> Result<Option<i64>> {
        self.space_pk_by_str("space:codegraphen")
    }

    fn space_pk_by_str(&self, space_id: &str) -> Result<Option<i64>> {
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

    fn cell_pk_by_str(&self, cell_id: &str) -> Result<Option<i64>> {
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

    /// Finds a shortest directed path using integer-keyed bidirectional BFS over `hg_incidences`.
    ///
    /// Returns `Some((cell_ids, incidence_ids))` when reachable within `max_depth`.
    pub fn find_shortest_path(
        &self,
        from_id: &str,
        to_id: &str,
        relation_type: &str,
        max_depth: usize,
    ) -> Result<Option<(Vec<String>, Vec<String>)>> {
        if from_id == to_id {
            return Ok(Some((vec![from_id.to_owned()], Vec::new())));
        }
        if max_depth == 0 {
            return Ok(None);
        }
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok(None);
        };
        let (Some(from_pk), Some(to_pk)) =
            (self.cell_pk_by_str(from_id)?, self.cell_pk_by_str(to_id)?)
        else {
            return Ok(None);
        };

        let mut fwd_stmt = self.store.connection().prepare(
            "SELECT to_pk, inc_id FROM hg_incidences
             WHERE space_pk = ?1 AND from_pk = ?2 AND relation_type = ?3
             ORDER BY to_pk, inc_id",
        )?;
        let mut bwd_stmt = self.store.connection().prepare(
            "SELECT from_pk, inc_id FROM hg_incidences
             WHERE space_pk = ?1 AND to_pk = ?2 AND relation_type = ?3
             ORDER BY from_pk, inc_id",
        )?;

        let mut fwd_parent: BTreeMap<i64, Option<(i64, String)>> = BTreeMap::new();
        let mut bwd_parent: BTreeMap<i64, Option<(i64, String)>> = BTreeMap::new();
        fwd_parent.insert(from_pk, None);
        bwd_parent.insert(to_pk, None);

        let mut fwd_frontier = vec![from_pk];
        let mut bwd_frontier = vec![to_pk];
        let mut fwd_depth = 0usize;
        let mut bwd_depth = 0usize;

        while !fwd_frontier.is_empty()
            && !bwd_frontier.is_empty()
            && fwd_depth + bwd_depth < max_depth
        {
            let expand_fwd = fwd_frontier.len() <= bwd_frontier.len();
            let (next_frontier, maybe_bridge) = if expand_fwd {
                fwd_depth += 1;
                expand_bfs_layer_pk(
                    &mut fwd_stmt,
                    sp_pk,
                    relation_type,
                    &fwd_frontier,
                    &mut fwd_parent,
                    &bwd_parent,
                )?
            } else {
                bwd_depth += 1;
                expand_bfs_layer_pk(
                    &mut bwd_stmt,
                    sp_pk,
                    relation_type,
                    &bwd_frontier,
                    &mut bwd_parent,
                    &fwd_parent,
                )?
            };
            if let Some(bridge) = maybe_bridge {
                let (pks, incs) = stitch_path_pk(bridge, &fwd_parent, &bwd_parent);
                let mut cell_stmt = self
                    .store
                    .connection()
                    .prepare_cached("SELECT cell_id FROM hg_cells WHERE cell_pk = ?1")?;
                let mut cells = Vec::with_capacity(pks.len());
                for pk in pks {
                    let cid: String = cell_stmt.query_row(params![pk], |r| r.get(0))?;
                    cells.push(cid);
                }
                return Ok(Some((cells, incs)));
            }
            if expand_fwd {
                fwd_frontier = next_frontier;
            } else {
                bwd_frontier = next_frontier;
            }
        }
        Ok(None)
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

    /// Resolves an invariant selector (`context:*`, `crate:<name>`, path prefix, cell ID, or symbol).
    pub fn resolve_selector_cells(&self, selector: &str) -> Result<Vec<String>> {
        let trimmed = selector.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(ctx) = trimmed.strip_prefix("context:") {
            let Some(sp_pk) = self.code_space_pk()? else {
                return Ok(Vec::new());
            };
            let full_ctx = format!("context:{ctx}");
            let mut stmt = self.store.connection().prepare(
                "SELECT DISTINCT c.cell_id FROM hg_cells c
                 JOIN hg_cell_contexts cc ON cc.cell_pk = c.cell_pk
                 WHERE c.space_pk = ?1
                   AND cc.context_id = ?2
                   AND c.cell_type IN ('code.function', 'code.method')
                 ORDER BY c.cell_id",
            )?;
            let rows = stmt.query_map(params![sp_pk, full_ctx], |r| r.get::<_, String>(0))?;
            return rows
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into);
        }
        if self.load_cell_info(trimmed)?.is_some() {
            return Ok(vec![trimmed.to_owned()]);
        }
        if trimmed.contains('/')
            || trimmed.ends_with(".rs")
            || trimmed.ends_with(".ts")
            || trimmed.ends_with(".py")
        {
            let prefix = format!("{trimmed}%");
            let mut stmt = self.store.connection().prepare(
                "SELECT cell_id FROM symbol_payloads
                 WHERE rel_path LIKE ?1 AND kind IN ('function', 'method')
                 ORDER BY cell_id",
            )?;
            let rows = stmt.query_map(params![prefix], |r| r.get::<_, String>(0))?;
            let found = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            if !found.is_empty() {
                return Ok(found);
            }
        }
        if let Some(crate_name) = trimmed.strip_prefix("crate:") {
            let Some(sp_pk) = self.code_space_pk()? else {
                return Ok(Vec::new());
            };
            let crate_id = format!("crate:{crate_name}");
            let mut stmt = self.store.connection().prepare(
                "SELECT DISTINCT p.cell_id
                 FROM hg_incidences i_cf
                 JOIN hg_cells c_crate ON c_crate.cell_pk = i_cf.from_pk
                 JOIN hg_incidences i_fs ON i_fs.from_pk = i_cf.to_pk
                 JOIN hg_cells c_sym ON c_sym.cell_pk = i_fs.to_pk
                 JOIN symbol_payloads p ON p.cell_id = c_sym.cell_id
                 WHERE i_cf.space_pk = ?1
                   AND c_crate.cell_id = ?2
                   AND i_cf.relation_type = 'contains'
                   AND i_fs.relation_type = 'contains'
                   AND p.kind IN ('function', 'method')
                 ORDER BY p.cell_id",
            )?;
            let rows = stmt.query_map(params![sp_pk, crate_id], |r| r.get::<_, String>(0))?;
            return rows
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into);
        }
        if let Ok(resolved) = self.resolve_target_cell(trimmed) {
            return Ok(vec![resolved]);
        }
        let like_prefix = format!("{trimmed}%");
        let mut stmt = self.store.connection().prepare(
            "SELECT cell_id FROM symbol_payloads
             WHERE (qualified_name = ?1 OR name = ?1 OR rel_path LIKE ?2)
               AND kind IN ('function', 'method')
             ORDER BY cell_id",
        )?;
        let rows = stmt.query_map(params![trimmed, like_prefix], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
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

    /// Performs a fast, ranked substring search against normalized `hg_cells` + `symbol_payloads`.
    pub fn search_cells(
        &self,
        pattern: &str,
        kind_filter: Option<&str>,
        path_filter: Option<&str>,
        include_unresolved: bool,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        self.search_cells_in_context(
            pattern,
            kind_filter,
            path_filter,
            None,
            include_unresolved,
            limit,
        )
    }

    /// Performs a ranked substring search optionally filtered by HigherGraphen `context_id`.
    pub fn search_cells_in_context(
        &self,
        pattern: &str,
        kind_filter: Option<&str>,
        path_filter: Option<&str>,
        context_filter: Option<&str>,
        include_unresolved: bool,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let needle = pattern.to_lowercase();
        let like_arg = format!("%{needle}%");
        let ctx_normalized = context_filter.map(|c| {
            let trimmed = c.trim();
            if trimmed.starts_with("context:") {
                trimmed.to_owned()
            } else {
                format!("context:{trimmed}")
            }
        });
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok(Vec::new());
        };
        let sql = format!(
            "SELECT c.cell_id, c.cell_type, COALESCE(c.label, c.cell_id), {IS_UNRESOLVED_EXPR}, {IS_TEST_EXPR}, {CONTEXT_ID_EXPR},
                    p.kind, p.rel_path, p.start_line, p.end_line, p.name
             FROM hg_cells c
             LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE c.space_pk = ?5
               AND (?1 = 1 OR NOT {IS_UNRESOLVED_EXPR})
               AND (?3 IS NULL OR EXISTS (SELECT 1 FROM hg_cell_contexts cc WHERE cc.cell_pk = c.cell_pk AND cc.context_id = ?3))
               AND (c.cell_type NOT IN ('code.crate') OR LOWER(?2) LIKE 'crate:%' OR LOWER(COALESCE(?4, '')) = 'crate')
               AND (LOWER(c.cell_id) LIKE ?2 OR LOWER(COALESCE(c.label, c.cell_id)) LIKE ?2 OR LOWER(COALESCE(p.kind, c.cell_type)) LIKE ?2)"
        );
        let mut stmt = self.store.connection().prepare(&sql)?;
        let rows = stmt.query_map(
            params![
                i64::from(include_unresolved),
                like_arg,
                ctx_normalized,
                kind_filter,
                sp_pk
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)? != 0,
                    row.get::<_, i64>(4)? != 0,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<i64>>(8)?,
                    row.get::<_, Option<i64>>(9)?,
                    row.get::<_, Option<String>>(10)?,
                ))
            },
        )?;

        let kind_lc = kind_filter.map(str::to_lowercase);
        let path_lc = path_filter.map(str::to_lowercase);
        let mut ranked = Vec::new();
        for row in rows {
            let (
                id,
                cell_type,
                label,
                is_unresolved,
                is_test,
                _context_id,
                p_kind,
                rel_path,
                start,
                end,
                p_name,
            ) = row?;
            let kind = p_kind.unwrap_or(cell_type);
            if let Some(ref kf) = kind_lc {
                if kind.to_lowercase() != *kf {
                    continue;
                }
            }
            if let Some(ref pf) = path_lc {
                let path_ok = rel_path
                    .as_deref()
                    .is_some_and(|p| p.to_lowercase().contains(pf));
                if !path_ok {
                    continue;
                }
            }
            let short = p_name
                .as_deref()
                .unwrap_or_else(|| label.rsplit("::").next().unwrap_or(&label))
                .to_lowercase();
            let label_lc = label.to_lowercase();
            let rank = if is_unresolved {
                5
            } else if short == needle || label_lc == needle {
                0
            } else if label_lc.ends_with(&format!("::{needle}")) {
                1
            } else if short.starts_with(&needle) || label_lc.starts_with(&needle) {
                2
            } else if label_lc.contains(&needle) {
                3
            } else {
                4
            };
            ranked.push((
                (rank, is_test, label.clone(), id.clone()),
                SearchHit {
                    id,
                    kind,
                    label,
                    rel_path,
                    start_line: start.map(|v| v.max(0) as usize),
                    end_line: end.map(|v| v.max(0) as usize),
                },
            ));
        }
        ranked.sort_by(|a, b| a.0.cmp(&b.0));
        ranked.truncate(limit);
        Ok(ranked.into_iter().map(|(_, hit)| hit).collect())
    }

    /// Resolves a full `cell_id` or a short symbol name to a unique `cell_id`.
    pub fn resolve_target_cell(&self, query: &str) -> Result<String> {
        let trimmed = query.trim();
        if let Some(info) = self.load_cell_info(trimmed)? {
            return Ok(info.id);
        }

        let Some(sp_pk) = self.code_space_pk()? else {
            return Err(CodeGraphenError::InvalidInput(format!(
                "cell not found: {trimmed}"
            )));
        };
        let sql = format!(
            "SELECT c.cell_id, COALESCE(c.label, c.cell_id), {IS_TEST_EXPR}, p.name, p.rel_path, p.start_line
             FROM hg_cells c
             LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE c.space_pk = ?3
               AND NOT {IS_UNRESOLVED_EXPR}
               AND c.cell_type NOT IN ('code.file', 'code.crate', 'spec.file')
               AND (COALESCE(c.label, c.cell_id) = ?1 OR p.name = ?1 OR COALESCE(c.label, c.cell_id) LIKE ?2)
             ORDER BY COALESCE(c.label, c.cell_id), c.cell_id"
        );
        let mut stmt = self.store.connection().prepare(&sql)?;
        let suffix_pattern = format!("%::{trimmed}");
        let rows = stmt.query_map(params![trimmed, suffix_pattern, sp_pk], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)? != 0,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<i64>>(5)?,
            ))
        })?;

        let mut exact_label = Vec::new();
        let mut suffix_match = Vec::new();
        let mut short_name = Vec::new();
        for row in rows {
            let item = row?;
            let is_test = item.2 || item.4.as_deref().is_some_and(is_test_rel_path);
            if item.1 == trimmed {
                exact_label.push((is_test, item));
            } else if item.1.ends_with(&format!("::{trimmed}")) {
                suffix_match.push((is_test, item));
            } else if item.3.as_deref() == Some(trimmed) {
                short_name.push((is_test, item));
            }
        }

        for bucket in [exact_label, suffix_match, short_name] {
            if bucket.is_empty() {
                continue;
            }
            if bucket.len() == 1 {
                return Ok(bucket[0].1 .0.clone());
            }
            let non_test: Vec<_> = bucket.iter().filter(|(is_test, _)| !*is_test).collect();
            if non_test.len() == 1 {
                return Ok(non_test[0].1 .0.clone());
            }
            let preview: Vec<String> = bucket
                .iter()
                .take(10)
                .map(|(_, (id, _, _, _, path, line))| match (path, line) {
                    (Some(p), Some(l)) => format!("  - {id} ({p}:{l})"),
                    _ => format!("  - {id}"),
                })
                .collect();
            return Err(CodeGraphenError::InvalidInput(format!(
                "ambiguous symbol {trimmed:?} ({} matches):\n{}",
                bucket.len(),
                preview.join("\n")
            )));
        }

        Err(CodeGraphenError::InvalidInput(format!(
            "cell not found: {trimmed}"
        )))
    }

    /// Resolves a target symbol optionally narrowed by a repository-relative `path_filter`.
    pub fn resolve_target_cell_in_path(
        &self,
        query: &str,
        path_filter: Option<&str>,
    ) -> Result<String> {
        let Some(pf) = path_filter.map(str::trim).filter(|s| !s.is_empty()) else {
            return self.resolve_target_cell(query);
        };
        let trimmed = query.trim();
        let hits = self.search_cells(trimmed, None, Some(pf), false, 16)?;
        let exact: Vec<&SearchHit> = hits
            .iter()
            .filter(|h| {
                h.label == trimmed
                    || h.label.ends_with(&format!("::{trimmed}"))
                    || h.label.rsplit("::").next() == Some(trimmed)
            })
            .collect();
        let candidates: Vec<&SearchHit> = if !exact.is_empty() {
            exact
        } else {
            hits.iter().collect()
        };
        let callables: Vec<&SearchHit> = candidates
            .iter()
            .copied()
            .filter(|h| matches!(h.kind.as_str(), "function" | "method"))
            .collect();
        if callables.len() == 1 {
            return Ok(callables[0].id.clone());
        }
        let non_test: Vec<&SearchHit> = callables
            .iter()
            .copied()
            .filter(|h| !h.rel_path.as_deref().is_some_and(is_test_rel_path))
            .collect();
        if non_test.len() == 1 {
            return Ok(non_test[0].id.clone());
        }
        if let Some(first) = non_test.first() {
            return Ok(first.id.clone());
        }
        if let Some(first) = callables.first() {
            return Ok(first.id.clone());
        }
        self.resolve_target_cell(trimmed)
    }

    /// Loads incoming or outgoing edges joined with `symbol_payloads` in a single query.
    ///
    /// Returns `(edges, unresolved_omitted, tests_omitted)`.
    pub fn load_neighbors(
        &self,
        cell_id: &str,
        incoming: bool,
        relation_filter: Option<&str>,
        include_unresolved: bool,
        include_tests: bool,
        skip_file_contains: bool,
    ) -> Result<(Vec<RelationEdge>, usize, usize)> {
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok((Vec::new(), 0, 0));
        };
        let Some(c_pk) = self.cell_pk_by_str(cell_id)? else {
            return Ok((Vec::new(), 0, 0));
        };
        let sql = if incoming {
            format!(
                "SELECT i.inc_id, i.relation_type, c.cell_id, COALESCE(c.label, c.cell_id), c.cell_type, {IS_UNRESOLVED_EXPR}, {IS_TEST_EXPR}, p.rel_path, p.start_line
                 FROM hg_incidences i
                 JOIN hg_cells c ON c.cell_pk = i.from_pk
                 LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
                 LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
                 WHERE i.space_pk = ?3 AND i.to_pk = ?1 AND (?2 IS NULL OR i.relation_type = ?2)
                 ORDER BY i.relation_type, COALESCE(c.label, c.cell_id), c.cell_id"
            )
        } else {
            format!(
                "SELECT i.inc_id, i.relation_type, c.cell_id, COALESCE(c.label, c.cell_id), c.cell_type, {IS_UNRESOLVED_EXPR}, {IS_TEST_EXPR}, p.rel_path, p.start_line
                 FROM hg_incidences i
                 JOIN hg_cells c ON c.cell_pk = i.to_pk
                 LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
                 LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
                 WHERE i.space_pk = ?3 AND i.from_pk = ?1 AND (?2 IS NULL OR i.relation_type = ?2)
                 ORDER BY i.relation_type, COALESCE(c.label, c.cell_id), c.cell_id"
            )
        };
        let mut stmt = self.store.connection().prepare(&sql)?;
        let rows = stmt.query_map(params![c_pk, relation_filter, sp_pk], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)? != 0,
                row.get::<_, i64>(6)? != 0,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<i64>>(8)?,
            ))
        })?;
        let mut edges = Vec::new();
        let mut unresolved_omitted = 0usize;
        let mut tests_omitted = 0usize;
        for row in rows {
            let (inc_id, rel, peer_id, peer_label, peer_type, is_unresolved, is_test, path, line) =
                row?;
            if skip_file_contains && incoming && rel == "contains" && peer_type == "code.file" {
                continue;
            }
            if is_unresolved && !include_unresolved {
                unresolved_omitted += 1;
                continue;
            }
            if is_test && !include_tests {
                tests_omitted += 1;
                continue;
            }
            edges.push(RelationEdge {
                incidence_id: inc_id,
                relation_type: rel,
                peer_id,
                peer_label,
                peer_path: path,
                peer_line: line.map(|v| v.max(0) as usize),
                peer_unresolved: is_unresolved,
                peer_is_test: is_test,
            });
        }
        Ok((edges, unresolved_omitted, tests_omitted))
    }

    /// Loads neighbor nodes joined with `symbol_payloads` for zero-N+1 BFS expansion.
    pub fn load_neighbors_for_hops(
        &self,
        cell_id: &str,
        incoming: bool,
        relation_type: &str,
        depth: usize,
        include_unresolved: bool,
        include_tests: bool,
    ) -> Result<Vec<HopNode>> {
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok(Vec::new());
        };
        let Some(c_pk) = self.cell_pk_by_str(cell_id)? else {
            return Ok(Vec::new());
        };
        let sql = if incoming {
            format!(
                "SELECT c.cell_id, COALESCE(p.kind, 'unresolved'), COALESCE(c.label, c.cell_id), p.rel_path, p.start_line, p.end_line, {IS_UNRESOLVED_EXPR}, {IS_TEST_EXPR}
                 FROM hg_incidences i
                 JOIN hg_cells c ON c.cell_pk = i.from_pk
                 LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
                 LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
                 WHERE i.space_pk = ?5 AND i.to_pk = ?1 AND i.relation_type = ?2
                   AND (?3 = 1 OR NOT {IS_UNRESOLVED_EXPR})
                   AND (?4 = 1 OR {IS_TEST_EXPR} = 0)
                 ORDER BY COALESCE(c.label, c.cell_id), c.cell_id"
            )
        } else {
            format!(
                "SELECT c.cell_id, COALESCE(p.kind, 'unresolved'), COALESCE(c.label, c.cell_id), p.rel_path, p.start_line, p.end_line, {IS_UNRESOLVED_EXPR}, {IS_TEST_EXPR}
                 FROM hg_incidences i
                 JOIN hg_cells c ON c.cell_pk = i.to_pk
                 LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
                 LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
                 WHERE i.space_pk = ?5 AND i.from_pk = ?1 AND i.relation_type = ?2
                   AND (?3 = 1 OR NOT {IS_UNRESOLVED_EXPR})
                   AND (?4 = 1 OR {IS_TEST_EXPR} = 0)
                 ORDER BY COALESCE(c.label, c.cell_id), c.cell_id"
            )
        };
        let mut stmt = self.store.connection().prepare(&sql)?;
        let rows = stmt.query_map(
            params![
                c_pk,
                relation_type,
                i64::from(include_unresolved),
                i64::from(include_tests),
                sp_pk
            ],
            |row| {
                Ok(HopNode {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    label: row.get(2)?,
                    rel_path: row.get(3)?,
                    start_line: row.get::<_, Option<i64>>(4)?.map(|v| v.max(0) as usize),
                    end_line: row.get::<_, Option<i64>>(5)?.map(|v| v.max(0) as usize),
                    depth,
                    via_relation: relation_type.to_owned(),
                    unresolved: row.get::<_, i64>(6)? != 0,
                })
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Commits a HigherGraphen `SpacePatch` together with `codegraphen` sidecar tables
    /// (`indexed_files`, `symbol_payloads`, `hg_meta`) inside one ACID SQLite transaction.
    pub fn commit_sync(&mut self, commit: SyncCommit<'_>) -> Result<SpacePatchReceipt> {
        let space_id = commit.space_id.clone();
        let unresolved_uri = commit.unresolved_uri.to_owned();
        let unindexed_json = serde_json::to_string(commit.unindexed_extensions)?;
        let skipped_json = serde_json::to_string(commit.skipped_files)?;

        let receipt = self.store.with_transaction(|tx| {
            let exists: Option<i64> = tx
                .connection()
                .query_row(
                    "SELECT 1 FROM hg_spaces WHERE space_id = ?1",
                    params![space_id.as_str()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|err| {
                    higher_graphen_core::CoreError::storage_failure("check_space", err.to_string())
                })?;
            if exists.is_none() {
                tx.create_space(Space::new(space_id.clone(), "CodeGraph"))?;
            }

            if commit.reset_all {
                tx.clear_space(&space_id)?;
                tx.connection()
                    .execute_batch(
                        "DELETE FROM symbol_payloads;
                         DELETE FROM indexed_files;
                         DELETE FROM mod_path_aliases;
                         DELETE FROM symbol_metrics;
                         DROP TABLE IF EXISTS graph_incidences;
                         DROP TABLE IF EXISTS graph_cells;
                         DROP TABLE IF EXISTS meta;",
                    )
                    .map_err(|err| {
                        higher_graphen_core::CoreError::storage_failure(
                            "reset_sidecar",
                            err.to_string(),
                        )
                    })?;
            }

            let mut receipt = tx.apply_space_patch(commit.patch)?;

            // Garbage-collect any unresolved placeholder stubs left with zero incident edges.
            let orphan_stubs = find_orphan_stubs(tx.connection(), &space_id, &unresolved_uri)?;
            if !orphan_stubs.is_empty() {
                let mut gc_patch = SpacePatch::new(space_id.clone());
                for stub_id in orphan_stubs {
                    gc_patch = gc_patch.remove_cell(stub_id);
                }
                let gc_receipt = tx.apply_space_patch(gc_patch)?;
                receipt.removed_cell_ids.extend(gc_receipt.removed_cell_ids);
                receipt.removed_cell_ids.sort();
                receipt.removed_cell_ids.dedup();
            }

            apply_sidecar_updates(
                tx.connection(),
                commit.deleted_files,
                commit.replace_payload_files,
                commit.upserted_files,
                commit.new_payloads,
                commit.new_mod_path_aliases,
            )
            .map_err(|err| {
                higher_graphen_core::CoreError::storage_failure("sidecar_updates", err.to_string())
            })?;

            match commit.zset_delta {
                Some(delta) if !commit.reset_all => {
                    apply_zset_metric_delta_sql(tx.connection(), &space_id, delta).map_err(
                        |err| {
                            higher_graphen_core::CoreError::storage_failure(
                                "symbol_metrics_delta",
                                err.to_string(),
                            )
                        },
                    )?;
                    apply_dbsp_test_reach_delta_sql(tx.connection(), &space_id, delta).map_err(
                        |err| {
                            higher_graphen_core::CoreError::storage_failure(
                                "dbsp_test_reach_delta",
                                err.to_string(),
                            )
                        },
                    )?;
                }
                _ => {
                    refresh_symbol_metrics_sql(tx.connection(), &space_id).map_err(|err| {
                        higher_graphen_core::CoreError::storage_failure(
                            "symbol_metrics",
                            err.to_string(),
                        )
                    })?;
                    refresh_dbsp_test_reach_sql(tx.connection(), &space_id).map_err(|err| {
                        higher_graphen_core::CoreError::storage_failure(
                            "dbsp_test_reach",
                            err.to_string(),
                        )
                    })?;
                }
            }

            for key in commit.stale_resolution_keys {
                tx.remove_accepted_resolution(&space_id, key)?;
            }

            tx.set_meta("unindexed_extensions", &unindexed_json)?;
            tx.set_meta("skipped_files", &skipped_json)?;
            tx.set_meta("extractor_version", commit.extractor_version)?;
            if let Some(root) = commit.repo_root {
                tx.set_meta("repo_root", root)?;
            }
            tx.set_meta("initialized", "1")?;

            Ok(receipt)
        })?;
        // Reclaim freed pages after a full rebuild/upgrade; ignore BUSY under concurrent readers.
        if commit.reset_all {
            let _ = self.store.connection().execute_batch("VACUUM;");
        }
        Ok(receipt)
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

    /// Finds `possible_calls` incidence IDs between a specific caller/callee pair.
    pub fn load_possible_calls_between(
        &self,
        space_id: &Id,
        from_cell_id: &str,
        to_cell_id: &str,
    ) -> Result<Vec<Id>> {
        load_possible_calls_between_conn(
            self.store.connection(),
            space_id,
            from_cell_id,
            to_cell_id,
        )
    }

    /// Persists an accepted resolution in `hg_accepted_resolutions` and immediately upgrades
    /// the edge in `SqliteSpaceStore`, removing any matching `possible_calls` edge between the pair.
    pub fn accept_resolution(
        &mut self,
        space_id: &Id,
        from: &str,
        target: &str,
        relation_type: &str,
        notes: Option<&str>,
    ) -> Result<ResolutionMutationResult> {
        let relation = relation_type.trim();
        if relation.is_empty() {
            return Err(CodeGraphenError::InvalidInput(
                "relation must not be empty".to_owned(),
            ));
        }
        let from_id_str = self.resolve_target_cell(from)?;
        let target_id_str = self.resolve_target_cell(target)?;
        let from_id = Id::new(from_id_str.clone())?;
        let target_id = Id::new(target_id_str.clone())?;
        let key = accepted_resolution_key(&from_id_str, &target_id_str, relation);
        let mut resolution = AcceptedResolution::new(
            space_id.clone(),
            key.clone(),
            from_id,
            target_id,
            relation,
            Confidence::new(1.0)?,
            ReviewStatus::Accepted,
            current_utc_timestamp(),
        );
        if let Some(raw_notes) = notes {
            let trimmed = raw_notes.trim();
            if !trimmed.is_empty() {
                resolution = resolution.with_notes(trimmed);
            }
        }
        let accepted_inc = build_accepted_incidence(space_id, &resolution)?;

        let cleared_possible_edges = self.store.with_transaction(|tx| {
            tx.upsert_accepted_resolution(&resolution)?;
            let mut patch = SpacePatch::new(space_id.clone());
            let mut cleared = 0usize;
            if relation == "calls" {
                let possible_ids = load_possible_calls_between_conn(
                    tx.connection(),
                    space_id,
                    &from_id_str,
                    &target_id_str,
                )
                .map_err(|err| {
                    higher_graphen_core::CoreError::storage_failure(
                        "load_possible_calls",
                        err.to_string(),
                    )
                })?;
                cleared = possible_ids.len();
                for inc_id in possible_ids {
                    patch = patch.remove_incidence(inc_id);
                }
            }
            patch = patch.upsert_incidence(accepted_inc);
            tx.apply_space_patch(patch)?;
            Ok(cleared)
        })?;

        let record = self.enrich_resolution(&resolution)?;
        Ok(ResolutionMutationResult {
            action: "accepted".to_owned(),
            resolution_key: key,
            changed: true,
            cleared_possible_edges,
            record: Some(record),
        })
    }

    /// Removes a persisted accepted resolution and its materialized accepted incidence.
    pub fn remove_resolution(
        &mut self,
        space_id: &Id,
        from: Option<&str>,
        target: Option<&str>,
        relation_type: &str,
        resolution_key: Option<&str>,
    ) -> Result<ResolutionMutationResult> {
        let key = if let Some(raw_key) = resolution_key {
            let trimmed = raw_key.trim();
            if trimmed.is_empty() {
                return Err(CodeGraphenError::InvalidInput(
                    "resolution key must not be empty".to_owned(),
                ));
            }
            trimmed.to_owned()
        } else {
            let from_q = from.ok_or_else(|| {
                CodeGraphenError::InvalidInput(
                    "provide either `--key` or both `--from` and `--target`".to_owned(),
                )
            })?;
            let target_q = target.ok_or_else(|| {
                CodeGraphenError::InvalidInput(
                    "provide either `--key` or both `--from` and `--target`".to_owned(),
                )
            })?;
            let from_id = self
                .resolve_target_cell(from_q)
                .unwrap_or_else(|_| from_q.trim().to_owned());
            let target_id = self
                .resolve_target_cell(target_q)
                .unwrap_or_else(|_| target_q.trim().to_owned());
            accepted_resolution_key(&from_id, &target_id, relation_type.trim())
        };

        let existing = self.store.get_accepted_resolution(space_id, &key)?;
        let record = match &existing {
            Some(res) => Some(self.enrich_resolution(res)?),
            None => None,
        };
        let removed = self.store.with_transaction(|tx| {
            let deleted = tx.remove_accepted_resolution(space_id, &key)?;
            if let Some(ref res) = existing {
                let inc_id = accepted_incidence_id(
                    res.from_cell_id.as_str(),
                    res.target_cell_id.as_str(),
                    &res.relation_type,
                )
                .map_err(|err| {
                    higher_graphen_core::CoreError::storage_failure(
                        "accepted_inc_id",
                        err.to_string(),
                    )
                })?;
                let exists: Option<i64> = tx
                    .connection()
                    .query_row(
                        "SELECT 1 FROM hg_incidences i
                         JOIN hg_spaces s ON s.space_pk = i.space_pk
                         WHERE s.space_id = ?1 AND i.inc_id = ?2",
                        params![space_id.as_str(), inc_id.as_str()],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|err| {
                        higher_graphen_core::CoreError::storage_failure(
                            "check_accepted_inc",
                            err.to_string(),
                        )
                    })?;
                if exists.is_some() {
                    tx.apply_space_patch(
                        SpacePatch::new(space_id.clone()).remove_incidence(inc_id),
                    )?;
                }
            }
            Ok(deleted)
        })?;

        Ok(ResolutionMutationResult {
            action: "removed".to_owned(),
            resolution_key: key,
            changed: removed,
            cleared_possible_edges: 0,
            record,
        })
    }

    /// Lists persistent accepted resolutions enriched with symbol metadata.
    pub fn list_resolutions(
        &self,
        space_id: &Id,
        from: Option<&str>,
        relation_type: Option<&str>,
    ) -> Result<Vec<ResolutionRecord>> {
        let from_id = match from {
            Some(q) => Some(Id::new(self.resolve_target_cell(q)?)?),
            None => None,
        };
        let rel = relation_type.map(str::trim).filter(|s| !s.is_empty());
        let rows = self
            .store
            .list_accepted_resolutions(space_id, from_id.as_ref(), rel)?;
        rows.iter().map(|res| self.enrich_resolution(res)).collect()
    }

    fn enrich_resolution(&self, res: &AcceptedResolution) -> Result<ResolutionRecord> {
        let from_info = self.load_cell_info(res.from_cell_id.as_str())?;
        let from_payload = self.load_payload(res.from_cell_id.as_str())?;
        let target_info = self.load_cell_info(res.target_cell_id.as_str())?;
        let target_payload = self.load_payload(res.target_cell_id.as_str())?;
        Ok(ResolutionRecord {
            resolution_key: res.resolution_key.clone(),
            from_cell_id: res.from_cell_id.as_str().to_owned(),
            from_label: from_info
                .map(|i| i.label)
                .unwrap_or_else(|| res.from_cell_id.as_str().to_owned()),
            from_path: from_payload.as_ref().map(|p| p.rel_path.clone()),
            from_line: from_payload.as_ref().map(|p| p.start_line),
            target_cell_id: res.target_cell_id.as_str().to_owned(),
            target_label: target_info
                .map(|i| i.label)
                .unwrap_or_else(|| res.target_cell_id.as_str().to_owned()),
            target_path: target_payload.as_ref().map(|p| p.rel_path.clone()),
            target_line: target_payload.as_ref().map(|p| p.start_line),
            relation_type: res.relation_type.clone(),
            confidence: res.confidence.value(),
            review_status: res.review_status.as_str().to_owned(),
            notes: res.notes.clone(),
            updated_at: res.updated_at.clone(),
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

    /// Returns the stored canonical repository root path, if present in `hg_meta`.
    pub fn load_repo_root(&self) -> Result<Option<String>> {
        Ok(self.store.get_meta("repo_root")?)
    }

    /// Updates `hg_meta.repo_root` when missing or different from `repo_root`.
    pub fn save_repo_root(&mut self, repo_root: &str) -> Result<()> {
        if self.store.get_meta("repo_root")?.as_deref() == Some(repo_root) {
            return Ok(());
        }
        self.store.with_transaction(|tx| {
            tx.set_meta("repo_root", repo_root)?;
            Ok(())
        })?;
        Ok(())
    }

    /// Returns true when stored sync metadata already matches the given values.
    pub fn sync_metadata_matches(
        &self,
        unindexed_extensions: &BTreeMap<String, usize>,
        skipped_files: &[String],
    ) -> Result<bool> {
        let unindexed_json = serde_json::to_string(unindexed_extensions)?;
        let skipped_json = serde_json::to_string(skipped_files)?;
        Ok(
            self.store.get_meta("unindexed_extensions")?.as_deref()
                == Some(unindexed_json.as_str())
                && self.store.get_meta("skipped_files")?.as_deref() == Some(skipped_json.as_str()),
        )
    }

    /// Saves repository metadata (unindexed extensions + skipped files) outside `commit_sync`,
    /// skipping the write transaction completely when values are unchanged.
    pub fn save_sync_metadata(
        &mut self,
        unindexed_extensions: &BTreeMap<String, usize>,
        skipped_files: &[String],
    ) -> Result<()> {
        let unindexed_json = serde_json::to_string(unindexed_extensions)?;
        let skipped_json = serde_json::to_string(skipped_files)?;
        if self.store.get_meta("unindexed_extensions")?.as_deref() == Some(unindexed_json.as_str())
            && self.store.get_meta("skipped_files")?.as_deref() == Some(skipped_json.as_str())
        {
            return Ok(());
        }
        self.store.with_transaction(|tx| {
            tx.set_meta("unindexed_extensions", &unindexed_json)?;
            tx.set_meta("skipped_files", &skipped_json)?;
            Ok(())
        })?;
        Ok(())
    }
}

fn find_orphan_stubs(
    conn: &rusqlite::Connection,
    space_id: &Id,
    unresolved_uri: &str,
) -> higher_graphen_core::Result<Vec<Id>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT c.cell_id FROM hg_cells c
             JOIN hg_spaces s ON s.space_pk = c.space_pk
             JOIN hg_uris u ON u.uri_pk = c.uri_pk
             WHERE s.space_id = ?1 AND u.uri = ?2
               AND NOT EXISTS (
                   SELECT 1 FROM hg_incidences i
                   WHERE i.space_pk = c.space_pk AND i.from_pk = c.cell_pk
               )
               AND NOT EXISTS (
                   SELECT 1 FROM hg_incidences i
                   WHERE i.space_pk = c.space_pk AND i.to_pk = c.cell_pk
               )",
        )
        .map_err(|err| {
            higher_graphen_core::CoreError::storage_failure("find_orphan_stubs", err.to_string())
        })?;
    let rows = stmt
        .query_map(params![space_id.as_str(), unresolved_uri], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|err| {
            higher_graphen_core::CoreError::storage_failure(
                "find_orphan_stubs.query",
                err.to_string(),
            )
        })?;
    let mut out = Vec::new();
    for row in rows {
        let raw = row.map_err(|err| {
            higher_graphen_core::CoreError::storage_failure(
                "find_orphan_stubs.row",
                err.to_string(),
            )
        })?;
        out.push(Id::new(raw)?);
    }
    Ok(out)
}

fn apply_sidecar_updates(
    conn: &rusqlite::Connection,
    deleted_files: &[String],
    replace_payload_files: &[String],
    upserted_files: &[IndexedFileRecord],
    new_payloads: &[SymbolPayload],
    new_mod_path_aliases: &[(String, String, String)],
) -> rusqlite::Result<()> {
    for rel_path in deleted_files {
        conn.execute(
            "DELETE FROM symbol_payloads WHERE rel_path = ?1",
            params![rel_path],
        )?;
        conn.execute(
            "DELETE FROM indexed_files WHERE rel_path = ?1",
            params![rel_path],
        )?;
        conn.execute(
            "DELETE FROM mod_path_aliases WHERE declaring_file = ?1",
            params![rel_path],
        )?;
    }
    for rel_path in replace_payload_files {
        conn.execute(
            "DELETE FROM symbol_payloads WHERE rel_path = ?1",
            params![rel_path],
        )?;
        conn.execute(
            "DELETE FROM mod_path_aliases WHERE declaring_file = ?1",
            params![rel_path],
        )?;
    }
    {
        let mut insert_file = conn.prepare_cached(
            "INSERT INTO indexed_files (rel_path, sha256, language)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(rel_path) DO UPDATE SET sha256 = excluded.sha256, language = excluded.language",
        )?;
        for file in upserted_files {
            insert_file.execute(params![file.rel_path, file.sha256, file.language])?;
        }
    }
    {
        let mut insert_payload = conn.prepare_cached(
            "INSERT INTO symbol_payloads
                (cell_id, rel_path, language, kind, name, qualified_name, start_line, end_line, signature, snippet, is_test)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?;
        for p in new_payloads {
            insert_payload.execute(params![
                p.id,
                p.rel_path,
                p.language,
                p.kind,
                p.name,
                p.qualified_name,
                p.start_line as i64,
                p.end_line as i64,
                p.signature,
                "",
                i64::from(p.is_test),
            ])?;
        }
    }
    {
        let mut insert_alias = conn.prepare_cached(
            "INSERT OR REPLACE INTO mod_path_aliases (declaring_file, mod_name, target_rel_path)
             VALUES (?1, ?2, ?3)",
        )?;
        for (declaring_file, mod_name, target_rel_path) in new_mod_path_aliases {
            insert_alias.execute(params![declaring_file, mod_name, target_rel_path])?;
        }
    }
    Ok(())
}

fn expand_bfs_layer_pk(
    stmt: &mut rusqlite::Statement<'_>,
    sp_pk: i64,
    relation_type: &str,
    frontier: &[i64],
    visited: &mut BTreeMap<i64, Option<(i64, String)>>,
    other: &BTreeMap<i64, Option<(i64, String)>>,
) -> Result<(Vec<i64>, Option<i64>)> {
    let mut next_frontier = Vec::new();
    for &current in frontier {
        let rows = stmt.query_map(params![sp_pk, current, relation_type], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (neighbor, inc_id) = row?;
            if visited.contains_key(&neighbor) {
                continue;
            }
            visited.insert(neighbor, Some((current, inc_id)));
            if other.contains_key(&neighbor) {
                return Ok((next_frontier, Some(neighbor)));
            }
            next_frontier.push(neighbor);
        }
    }
    Ok((next_frontier, None))
}

fn stitch_path_pk(
    bridge: i64,
    fwd_parent: &BTreeMap<i64, Option<(i64, String)>>,
    bwd_parent: &BTreeMap<i64, Option<(i64, String)>>,
) -> (Vec<i64>, Vec<String>) {
    let mut cells_fwd = Vec::new();
    let mut incs_fwd = Vec::new();
    let mut cur = bridge;
    while let Some(Some((prev, inc_id))) = fwd_parent.get(&cur) {
        cells_fwd.push(cur);
        incs_fwd.push(inc_id.clone());
        cur = *prev;
    }
    cells_fwd.push(cur);
    cells_fwd.reverse();
    incs_fwd.reverse();

    let mut cur_bwd = bridge;
    while let Some(Some((next, inc_id))) = bwd_parent.get(&cur_bwd) {
        incs_fwd.push(inc_id.clone());
        cells_fwd.push(*next);
        cur_bwd = *next;
    }
    (cells_fwd, incs_fwd)
}

pub(crate) fn ensure_self_gitignore(parent: &Path) -> Result<()> {
    if parent.file_name().and_then(|n| n.to_str()) != Some(".codegraphen") {
        return Ok(());
    }
    let ignore_path = parent.join(".gitignore");
    if !ignore_path.exists() {
        std::fs::write(ignore_path, "*\n")?;
    }
    Ok(())
}

fn load_snippet_from_disk(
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

fn to_storage_err(err: CodeGraphenError) -> higher_graphen_core::CoreError {
    higher_graphen_core::CoreError::storage_failure("sidecar_schema", err.to_string())
}

fn sidecar_schema_ready(conn: &rusqlite::Connection) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE (type = 'table' AND name IN ('indexed_files', 'symbol_payloads', 'mod_path_aliases', 'symbol_metrics', 'evidence_records', 'dbsp_test_reach'))
            OR (type = 'index' AND name IN ('idx_symbol_payloads_rel_path', 'idx_evidence_subject', 'idx_dbsp_test_reach_test'))",
        [],
        |row| row.get(0),
    )?;
    if count < 9 {
        return Ok(false);
    }
    let mut stmt = conn.prepare("PRAGMA table_info(symbol_payloads)")?;
    let has_is_test = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .any(|name| name.is_ok_and(|n| n == "is_test"));
    Ok(has_is_test)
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

fn row_to_payload(row: &rusqlite::Row<'_>) -> rusqlite::Result<SymbolPayload> {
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

/// Computes the canonical `hg_accepted_resolutions` key for a `(from, target, relation)` tuple.
#[must_use]
pub fn accepted_resolution_key(
    from_cell_id: &str,
    target_cell_id: &str,
    relation_type: &str,
) -> String {
    format!("{relation_type}:{from_cell_id}->{target_cell_id}")
}

/// Computes the canonical HigherGraphen incidence ID for a materialized accepted resolution.
pub fn accepted_incidence_id(
    from_cell_id: &str,
    target_cell_id: &str,
    relation_type: &str,
) -> Result<Id> {
    Ok(Id::new(format!(
        "inc:accepted:{relation_type}:{from_cell_id}->{target_cell_id}"
    ))?)
}

/// Materializes an [`AcceptedResolution`] into a directed HigherGraphen [`Incidence`].
pub fn build_accepted_incidence(
    space_id: &Id,
    resolution: &AcceptedResolution,
) -> Result<Incidence> {
    let inc_id = accepted_incidence_id(
        resolution.from_cell_id.as_str(),
        resolution.target_cell_id.as_str(),
        &resolution.relation_type,
    )?;
    let mut prov = Provenance::new(
        SourceRef::new(SourceKind::Code)
            .with_uri(ACCEPTED_RESOLUTION_URI)?
            .with_source_local_id(&resolution.resolution_key)?,
        resolution.confidence,
    )
    .with_review_status(resolution.review_status);
    if let Some(ref notes) = resolution.notes {
        if !notes.trim().is_empty() {
            prov = prov.with_notes(notes.clone())?;
        }
    }
    Ok(Incidence::new(
        inc_id,
        space_id.clone(),
        resolution.from_cell_id.clone(),
        resolution.target_cell_id.clone(),
        resolution.relation_type.clone(),
        IncidenceOrientation::Directed,
    )
    .with_provenance(prov))
}

fn load_possible_calls_between_conn(
    conn: &rusqlite::Connection,
    space_id: &Id,
    from_cell_id: &str,
    to_cell_id: &str,
) -> Result<Vec<Id>> {
    let mut stmt = conn.prepare_cached(
        "SELECT i.inc_id
         FROM hg_incidences i
         JOIN hg_spaces s ON s.space_pk = i.space_pk
         JOIN hg_cells cf ON cf.cell_pk = i.from_pk
         JOIN hg_cells ct ON ct.cell_pk = i.to_pk
         WHERE s.space_id = ?1 AND cf.cell_id = ?2 AND ct.cell_id = ?3 AND i.relation_type = 'possible_calls'
         ORDER BY i.inc_id",
    )?;
    let rows = stmt.query_map(
        params![space_id.as_str(), from_cell_id, to_cell_id],
        |row| row.get::<_, String>(0),
    )?;
    let mut out = Vec::new();
    for row in rows {
        out.push(Id::new(row?)?);
    }
    Ok(out)
}

fn current_utc_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    // Civil date from Unix days (Howard Hinnant algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn apply_zset_metric_delta_sql(
    conn: &rusqlite::Connection,
    space_id: &Id,
    delta: &higher_graphen_structure::space::SpacePatchZSetDelta,
) -> Result<()> {
    let mut touched = std::collections::BTreeSet::new();
    for ((from, to, rel), _w) in delta.incidence_delta.iter() {
        if rel == "calls" {
            touched.insert(from.as_str().to_owned());
            touched.insert(to.as_str().to_owned());
        }
    }
    if touched.is_empty() {
        return Ok(());
    }
    let sp_pk: Option<i64> = conn
        .query_row(
            "SELECT space_pk FROM hg_spaces WHERE space_id = ?1",
            params![space_id.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    let Some(sp_pk) = sp_pk else {
        return Ok(());
    };
    // Include 1-hop outgoing targets of touched nodes so their `two_hop_in` stays exact.
    let mut expand_stmt = conn.prepare_cached(
        "SELECT ct.cell_id FROM hg_incidences i
         JOIN hg_cells cf ON cf.cell_pk = i.from_pk
         JOIN hg_cells ct ON ct.cell_pk = i.to_pk
         WHERE i.space_pk = ?1 AND i.relation_type = 'calls' AND cf.cell_id = ?2",
    )?;
    let initial: Vec<String> = touched.iter().cloned().collect();
    for cid in initial {
        let rows = expand_stmt.query_map(params![sp_pk, cid], |r| r.get::<_, String>(0))?;
        for r in rows {
            touched.insert(r?);
        }
    }
    let mut del_stmt = conn.prepare_cached("DELETE FROM symbol_metrics WHERE cell_id = ?1")?;
    let mut ins_stmt = conn.prepare_cached(
        "INSERT INTO symbol_metrics(cell_id, in_deg, out_deg, two_hop_in)
         SELECT c.cell_id,
                (SELECT COUNT(*) FROM hg_incidences i WHERE i.space_pk = ?1 AND i.relation_type = 'calls' AND i.to_pk = c.cell_pk),
                (SELECT COUNT(*) FROM hg_incidences i WHERE i.space_pk = ?1 AND i.relation_type = 'calls' AND i.from_pk = c.cell_pk),
                (SELECT COALESCE(SUM((SELECT COUNT(*) FROM hg_incidences i2 WHERE i2.space_pk = ?1 AND i2.relation_type = 'calls' AND i2.to_pk = i1.from_pk)), 0)
                 FROM hg_incidences i1 WHERE i1.space_pk = ?1 AND i1.relation_type = 'calls' AND i1.to_pk = c.cell_pk)
         FROM hg_cells c
         WHERE c.space_pk = ?1 AND c.cell_id = ?2
           AND c.cell_type IN ('code.function', 'code.method', 'code.struct', 'code.enum', 'code.trait', 'code.class', 'code.interface')",
    )?;
    for cid in &touched {
        del_stmt.execute(params![cid])?;
        ins_stmt.execute(params![sp_pk, cid])?;
    }
    conn.execute(
        "DELETE FROM symbol_metrics WHERE in_deg = 0 AND out_deg = 0",
        [],
    )?;
    Ok(())
}

fn refresh_symbol_metrics_sql(conn: &rusqlite::Connection, space_id: &Id) -> Result<()> {
    let sp_pk: Option<i64> = conn
        .query_row(
            "SELECT space_pk FROM hg_spaces WHERE space_id = ?1",
            params![space_id.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    let Some(sp_pk) = sp_pk else {
        return Ok(());
    };
    conn.execute("DELETE FROM symbol_metrics", [])?;
    conn.execute(
        "WITH call_edges AS (
            SELECT i.from_pk, i.to_pk
            FROM hg_incidences i
            WHERE i.space_pk = ?1 AND i.relation_type = 'calls'
        ),
        in_deg AS (SELECT to_pk AS pk, COUNT(*) AS cnt FROM call_edges GROUP BY to_pk),
        out_deg AS (SELECT from_pk AS pk, COUNT(*) AS cnt FROM call_edges GROUP BY from_pk),
        two_hop AS (
            SELECT e.to_pk AS pk, SUM(COALESCE(id.cnt, 0)) AS cnt
            FROM call_edges e
            LEFT JOIN in_deg id ON id.pk = e.from_pk
            GROUP BY e.to_pk
        )
        INSERT INTO symbol_metrics(cell_id, in_deg, out_deg, two_hop_in)
        SELECT c.cell_id,
               COALESCE(id.cnt, 0),
               COALESCE(od.cnt, 0),
               COALESCE(th.cnt, 0)
        FROM hg_cells c
        LEFT JOIN in_deg id ON id.pk = c.cell_pk
        LEFT JOIN out_deg od ON od.pk = c.cell_pk
        LEFT JOIN two_hop th ON th.pk = c.cell_pk
        WHERE c.space_pk = ?1
          AND c.cell_type IN ('code.function', 'code.method', 'code.struct', 'code.enum', 'code.trait', 'code.class', 'code.interface')
          AND (COALESCE(id.cnt, 0) > 0 OR COALESCE(od.cnt, 0) > 0)",
        params![sp_pk],
    )?;
    Ok(())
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

    /// Upserts one persisted evidence record (never silently promotes review status).
    pub fn upsert_evidence_record(&self, rec: &crate::model::EvidenceRecord) -> Result<()> {
        self.store.connection().execute(
            "INSERT INTO evidence_records(evidence_id, kind, subject_cell_id, target_cell_id, confidence, source_uri, witness_json, recorded_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(evidence_id) DO UPDATE SET
               kind = excluded.kind,
               subject_cell_id = excluded.subject_cell_id,
               target_cell_id = excluded.target_cell_id,
               confidence = excluded.confidence,
               source_uri = excluded.source_uri,
               witness_json = excluded.witness_json,
               recorded_at = excluded.recorded_at",
            params![
                rec.evidence_id,
                rec.kind,
                rec.subject_cell_id,
                rec.target_cell_id,
                rec.confidence,
                rec.source_uri,
                rec.witness_json,
                rec.recorded_at
            ],
        )?;
        Ok(())
    }

    /// Lists stored evidence records ordered deterministically by `evidence_id`.
    pub fn list_evidence_records(&self, limit: usize) -> Result<Vec<crate::model::EvidenceRecord>> {
        let mut stmt = self.store.connection().prepare(
            "SELECT evidence_id, kind, subject_cell_id, target_cell_id, confidence, source_uri, witness_json, recorded_at
             FROM evidence_records
             ORDER BY evidence_id
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit.max(1) as i64], |r| {
            Ok(crate::model::EvidenceRecord {
                evidence_id: r.get(0)?,
                kind: r.get(1)?,
                subject_cell_id: r.get(2)?,
                target_cell_id: r.get(3)?,
                confidence: r.get(4)?,
                source_uri: r.get(5)?,
                witness_json: r.get(6)?,
                recorded_at: r.get(7)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Counts stored evidence records.
    pub fn count_evidence_records(&self) -> Result<usize> {
        let n: i64 = self.store.connection().query_row(
            "SELECT COUNT(*) FROM evidence_records",
            [],
            |r| r.get(0),
        )?;
        Ok(n.max(0) as usize)
    }

    /// Lists all stored evidence records of a given `kind` ordered by `evidence_id`.
    pub fn list_evidence_records_by_kind(
        &self,
        kind: &str,
    ) -> Result<Vec<crate::model::EvidenceRecord>> {
        let mut stmt = self.store.connection().prepare(
            "SELECT evidence_id, kind, subject_cell_id, target_cell_id, confidence, source_uri, witness_json, recorded_at
             FROM evidence_records
             WHERE kind = ?1
             ORDER BY evidence_id",
        )?;
        let rows = stmt.query_map(params![kind], |r| {
            Ok(crate::model::EvidenceRecord {
                evidence_id: r.get(0)?,
                kind: r.get(1)?,
                subject_cell_id: r.get(2)?,
                target_cell_id: r.get(3)?,
                confidence: r.get(4)?,
                source_uri: r.get(5)?,
                witness_json: r.get(6)?,
                recorded_at: r.get(7)?,
            })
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
            .query_row("SELECT 1 FROM dbsp_test_reach LIMIT 1", [], |r| r.get(0))
            .optional()?;
        if has_rows.is_none() {
            return Ok(None);
        }
        let mut out: BTreeMap<String, BTreeMap<String, (usize, bool)>> = BTreeMap::new();
        let mut stmt = self.store.connection().prepare(
            "SELECT ct.cell_id, r.min_hops, r.has_definite
             FROM dbsp_test_reach r
             JOIN hg_cells c ON c.cell_pk = r.target_pk
             JOIN hg_cells ct ON ct.cell_pk = r.test_pk
             WHERE c.cell_id = ?1 AND r.min_hops <= ?2",
        )?;
        for target_id in target_ids {
            let rows = stmt.query_map(params![target_id, max_depth as i64], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (test_id, hops, has_def) = row?;
                out.entry(test_id)
                    .or_default()
                    .insert(target_id.clone(), (hops.max(1) as usize, has_def != 0));
            }
        }
        Ok(Some(out))
    }

    /// Promotes high-confidence SCIP evidence records into `hg_incidences`
    /// (`source_kind: custom:scip`, `ReviewStatus::Unreviewed`).
    pub fn promote_scip_edges(
        &mut self,
        space_id: &Id,
        records: &[crate::model::EvidenceRecord],
    ) -> Result<(usize, usize)> {
        self.promote_verified_edges(space_id, "scip", "codegraphen://scip", records)
    }

    /// Loads distinct `(from_cell_id, to_cell_id, to_label)` pairs for ambiguous `possible_calls` edges.
    pub fn load_possible_call_pairs(
        &self,
        target_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, String, String)>> {
        let mut stmt = self.store.connection().prepare(
            "SELECT cf.cell_id, ct.cell_id, COALESCE(ct.label, ct.cell_id)
             FROM hg_incidences i
             JOIN hg_cells cf ON cf.cell_pk = i.from_pk
             JOIN hg_cells ct ON ct.cell_pk = i.to_pk
             WHERE i.relation_type = 'possible_calls'
               AND (?1 IS NULL OR ct.cell_id = ?1)
             ORDER BY cf.cell_id, ct.cell_id
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![target_filter, limit.max(1) as i64], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Promotes high-confidence evidence records (`confidence >= 0.90`, matching `kind`) into
    /// primary `hg_incidences` via one atomic `SpacePatch`, clearing redundant `possible_calls`
    /// edges while preserving `ReviewStatus::Unreviewed` and `source_kind: custom:<kind>`.
    pub fn promote_verified_edges(
        &mut self,
        space_id: &Id,
        kind: &str,
        source_uri: &str,
        records: &[crate::model::EvidenceRecord],
    ) -> Result<(usize, usize)> {
        let mut candidates: Vec<(String, String, &'static str)> = Vec::new();
        let mut seen = BTreeSet::new();
        for rec in records {
            if rec.kind != kind || rec.confidence < 0.90 {
                continue;
            }
            let Some(ref dst) = rec.target_cell_id else {
                continue;
            };
            if rec.subject_cell_id == *dst {
                continue;
            }
            let rel = if rec.witness_json.contains("implements_method") {
                "implements_method"
            } else {
                "calls"
            };
            if seen.insert((rec.subject_cell_id.clone(), dst.clone(), rel)) {
                candidates.push((rec.subject_cell_id.clone(), dst.clone(), rel));
            }
        }
        if candidates.is_empty() {
            return Ok((0, 0));
        }

        let ev_kind = SourceKind::custom(kind)?;
        let ev_prov = Provenance::new(
            SourceRef::new(ev_kind).with_uri(source_uri)?,
            Confidence::new(if kind == "lsp" { 0.98 } else { 0.99 })?,
        )
        .with_review_status(ReviewStatus::Unreviewed);

        let result = self.store.with_transaction(|tx| {
            let mut exists_stmt = tx
                .connection()
                .prepare("SELECT 1 FROM hg_cells WHERE cell_id = ?1 LIMIT 1")
                .map_err(|e| to_storage_err(e.into()))?;
            let mut patch = SpacePatch::new(space_id.clone());
            let mut promoted = 0usize;
            let mut cleared = 0usize;

            for (src, dst, rel) in &candidates {
                let src_ok = exists_stmt
                    .query_row(params![src], |_| Ok(()))
                    .optional()
                    .map_err(|e| to_storage_err(e.into()))?
                    .is_some();
                let dst_ok = exists_stmt
                    .query_row(params![dst], |_| Ok(()))
                    .optional()
                    .map_err(|e| to_storage_err(e.into()))?
                    .is_some();
                if !(src_ok && dst_ok) {
                    continue;
                }
                let (Ok(src_id), Ok(dst_id)) = (Id::new(src.clone()), Id::new(dst.clone())) else {
                    continue;
                };
                if *rel == "calls" {
                    let possible_ids =
                        load_possible_calls_between_conn(tx.connection(), space_id, src, dst)
                            .map_err(|e| {
                                higher_graphen_core::CoreError::storage_failure(
                                    "load_possible_calls",
                                    e.to_string(),
                                )
                            })?;
                    cleared += possible_ids.len();
                    for pid in possible_ids {
                        patch = patch.remove_incidence(pid);
                    }
                }
                let inc_id = crate::sync::compact_inc_id(&format!("{kind}:{rel}:{src}->{dst}"))
                    .map_err(|e| {
                        higher_graphen_core::CoreError::storage_failure(
                            "verified_inc_id",
                            e.to_string(),
                        )
                    })?;
                patch = patch.upsert_incidence(
                    Incidence::new(
                        inc_id,
                        space_id.clone(),
                        src_id,
                        dst_id,
                        (*rel).to_owned(),
                        IncidenceOrientation::Directed,
                    )
                    .with_provenance(ev_prov.clone()),
                );
                promoted += 1;
            }
            drop(exists_stmt);
            if promoted > 0 || cleared > 0 {
                tx.apply_space_patch(patch)?;
            }
            Ok((promoted, cleared))
        })?;
        Ok(result)
    }

    /// Removes `possible_calls` incidences for `(src, dst)` pairs whose call sites were
    /// deterministically refuted (e.g. LSP resolved every occurrence outside the repository).
    pub fn clear_refuted_possible_calls(
        &mut self,
        space_id: &Id,
        pairs: &[(String, String)],
    ) -> Result<usize> {
        let unique: BTreeSet<(&str, &str)> = pairs
            .iter()
            .map(|(s, d)| (s.as_str(), d.as_str()))
            .collect();
        if unique.is_empty() {
            return Ok(0);
        }
        let cleared = self.store.with_transaction(|tx| {
            let mut patch = SpacePatch::new(space_id.clone());
            let mut count = 0usize;
            for (src, dst) in unique {
                let ids = load_possible_calls_between_conn(tx.connection(), space_id, src, dst)
                    .map_err(|e| {
                        higher_graphen_core::CoreError::storage_failure(
                            "load_refuted_possible_calls",
                            e.to_string(),
                        )
                    })?;
                count += ids.len();
                for pid in ids {
                    patch = patch.remove_incidence(pid);
                }
            }
            if count > 0 {
                tx.apply_space_patch(patch)?;
            }
            Ok(count)
        })?;
        Ok(cleared)
    }
}

const DBSP_TEST_REACH_MAX_DEPTH: usize = 6;
const DBSP_TEST_REACH_MAX_ROWS: usize = 25_000;

type DbspCallAdj = (
    BTreeMap<i64, Vec<(i64, bool)>>,
    BTreeMap<i64, Vec<i64>>,
    BTreeSet<i64>,
);

fn load_call_adj_for_dbsp(conn: &rusqlite::Connection, sp_pk: i64) -> Result<DbspCallAdj> {
    let mut fwd: BTreeMap<i64, Vec<(i64, bool)>> = BTreeMap::new();
    let mut rev: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    let mut stmt = conn.prepare(
        "SELECT i.from_pk, i.to_pk, i.relation_type
         FROM hg_incidences i
         JOIN hg_cells cf ON cf.cell_pk = i.from_pk
         JOIN hg_cells ct ON ct.cell_pk = i.to_pk
         WHERE i.space_pk = ?1 AND i.relation_type IN ('calls', 'possible_calls')
           AND cf.cell_type != 'code.unresolved' AND ct.cell_type != 'code.unresolved'",
    )?;
    let rows = stmt.query_map(params![sp_pk], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (from, to, rel) = row?;
        if from == to {
            continue;
        }
        let is_def = rel == "calls";
        fwd.entry(from).or_default().push((to, is_def));
        rev.entry(to).or_default().push(from);
    }

    let mut test_ids = BTreeSet::new();
    let mut tstmt = conn.prepare(
        "SELECT c.cell_pk FROM hg_cells c
         JOIN hg_cell_contexts cc ON cc.cell_pk = c.cell_pk
         WHERE c.space_pk = ?1 AND cc.context_id = 'context:test'
           AND c.cell_type IN ('code.function', 'code.method')",
    )?;
    for row in tstmt.query_map(params![sp_pk], |r| r.get::<_, i64>(0))? {
        test_ids.insert(row?);
    }
    Ok((fwd, rev, test_ids))
}

fn bfs_test_forward(
    test_pk: i64,
    fwd: &BTreeMap<i64, Vec<(i64, bool)>>,
    test_ids: &BTreeSet<i64>,
) -> BTreeMap<i64, (usize, bool)> {
    let mut reached: BTreeMap<i64, (usize, bool)> = BTreeMap::new();
    let mut visited: BTreeMap<i64, (usize, bool)> = BTreeMap::new();
    let mut queue = std::collections::VecDeque::from([(test_pk, 0usize, true)]);
    visited.insert(test_pk, (0, true));

    while let Some((cur, depth, is_def)) = queue.pop_front() {
        if depth >= DBSP_TEST_REACH_MAX_DEPTH {
            continue;
        }
        let Some(succs) = fwd.get(&cur) else {
            continue;
        };
        for &(next, edge_def) in succs {
            let nh = depth + 1;
            let nd = is_def && edge_def;
            if !test_ids.contains(&next) {
                reached
                    .entry(next)
                    .and_modify(|(ph, pd)| {
                        *ph = (*ph).min(nh);
                        *pd = *pd || nd;
                    })
                    .or_insert((nh, nd));
            }
            let push = match visited.get_mut(&next) {
                Some((ph, pd)) => {
                    if nh < *ph || (nd && !*pd) {
                        *ph = (*ph).min(nh);
                        *pd = *pd || nd;
                        true
                    } else {
                        false
                    }
                }
                None => {
                    visited.insert(next, (nh, nd));
                    true
                }
            };
            if push && visited.len() <= 256 {
                queue.push_back((next, nh, nd));
            }
        }
    }
    reached
}

fn refresh_dbsp_test_reach_sql(conn: &rusqlite::Connection, space_id: &Id) -> Result<()> {
    let sp_pk: Option<i64> = conn
        .query_row(
            "SELECT space_pk FROM hg_spaces WHERE space_id = ?1",
            params![space_id.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    let Some(sp_pk) = sp_pk else {
        return Ok(());
    };
    conn.execute("DELETE FROM dbsp_test_reach", [])?;
    let (fwd, _rev, test_ids) = load_call_adj_for_dbsp(conn, sp_pk)?;
    if test_ids.is_empty() {
        return Ok(());
    }
    let mut ins = conn.prepare(
        "INSERT OR REPLACE INTO dbsp_test_reach(target_pk, test_pk, min_hops, has_definite)
         VALUES (?1, ?2, ?3, ?4)",
    )?;
    let mut rows = 0usize;
    for &tid in &test_ids {
        for (target_pk, (hops, is_def)) in bfs_test_forward(tid, &fwd, &test_ids) {
            ins.execute(params![target_pk, tid, hops as i64, i64::from(is_def)])?;
            rows += 1;
            if rows >= DBSP_TEST_REACH_MAX_ROWS {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn apply_dbsp_test_reach_delta_sql(
    conn: &rusqlite::Connection,
    space_id: &Id,
    delta: &higher_graphen_structure::space::SpacePatchZSetDelta,
) -> Result<()> {
    let mut touched_ids = BTreeSet::new();
    for ((from, to, rel), _w) in delta.incidence_delta.iter() {
        if rel == "calls" || rel == "possible_calls" {
            touched_ids.insert(from.as_str().to_owned());
            touched_ids.insert(to.as_str().to_owned());
        }
    }
    for (cid, _w) in delta.cell_delta.iter() {
        touched_ids.insert(cid.as_str().to_owned());
    }
    if touched_ids.is_empty() {
        return Ok(());
    }
    let sp_pk: Option<i64> = conn
        .query_row(
            "SELECT space_pk FROM hg_spaces WHERE space_id = ?1",
            params![space_id.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    let Some(sp_pk) = sp_pk else {
        return Ok(());
    };
    let mut pk_stmt = conn.prepare("SELECT cell_pk FROM hg_cells WHERE cell_id = ?1 LIMIT 1")?;
    let mut touched = BTreeSet::new();
    for cid in &touched_ids {
        if let Some(pk) = pk_stmt
            .query_row(params![cid], |r| r.get::<_, i64>(0))
            .optional()?
        {
            touched.insert(pk);
        }
    }
    if touched.is_empty() {
        return Ok(());
    }
    let (fwd, rev, test_ids) = load_call_adj_for_dbsp(conn, sp_pk)?;
    let mut seen_rev = touched.clone();
    let mut q: std::collections::VecDeque<(i64, usize)> =
        touched.iter().copied().map(|s| (s, 0)).collect();
    let mut affected_tests = BTreeSet::new();
    while let Some((cur, d)) = q.pop_front() {
        if test_ids.contains(&cur) {
            affected_tests.insert(cur);
        }
        if d >= DBSP_TEST_REACH_MAX_DEPTH {
            continue;
        }
        if let Some(preds) = rev.get(&cur) {
            for &p in preds {
                if seen_rev.insert(p) {
                    q.push_back((p, d + 1));
                }
            }
        }
    }
    for &tid in &touched {
        affected_tests.insert(tid);
    }
    if affected_tests.is_empty() {
        return Ok(());
    }
    let mut del_stmt = conn.prepare("DELETE FROM dbsp_test_reach WHERE test_pk = ?1")?;
    let mut ins_stmt = conn.prepare(
        "INSERT OR REPLACE INTO dbsp_test_reach(target_pk, test_pk, min_hops, has_definite)
         VALUES (?1, ?2, ?3, ?4)",
    )?;
    for tid in affected_tests {
        del_stmt.execute(params![tid])?;
        if test_ids.contains(&tid) {
            for (target_pk, (hops, is_def)) in bfs_test_forward(tid, &fwd, &test_ids) {
                ins_stmt.execute(params![target_pk, tid, hops as i64, i64::from(is_def)])?;
            }
        }
    }
    Ok(())
}

pub(crate) fn is_test_rel_path(rel_path: &str) -> bool {
    let dir_match = rel_path.starts_with("tests/")
        || rel_path.contains("/tests/")
        || rel_path.starts_with("test/")
        || rel_path.contains("/test/")
        || rel_path.starts_with("__tests__/")
        || rel_path.contains("/__tests__/")
        || rel_path.starts_with("Tests/")
        || rel_path.contains("/Tests/")
        || rel_path.starts_with("androidTest/")
        || rel_path.contains("/androidTest/");
    if dir_match {
        return true;
    }

    let basename = rel_path.rsplit('/').next().unwrap_or(rel_path);
    if basename.ends_with("_tests.rs") || basename.ends_with("_test.rs") || basename == "tests.rs" {
        return true;
    }
    if (basename.contains(".test.") || basename.contains(".spec."))
        && matches!(
            basename.rsplit('.').next(),
            Some("ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs")
        )
    {
        return true;
    }
    if basename.ends_with(".py")
        && (basename.starts_with("test_") || basename.ends_with("_test.py"))
    {
        return true;
    }
    let test_suffixes = [
        "_test.go",
        "Test.kt",
        "Tests.kt",
        "Spec.kt",
        "Tests.swift",
        "Test.swift",
        "Test.php",
        "Tests.php",
        "Test.java",
        "Tests.java",
        "_test.c",
        "_test.cpp",
        "_test.cc",
        "Test.cpp",
        "Tests.cs",
        "Test.cs",
    ];
    test_suffixes.iter().any(|s| basename.ends_with(s))
}

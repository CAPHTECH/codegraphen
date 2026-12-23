//! Transactional SQLite persistence with incremental row-level graph updates
//! and fast bidirectional shortest-path search.

use crate::error::{CodeGraphenError, Result};
use crate::model::{HopNode, PathStepNode, RelationEdge, SearchHit, SymbolPayload};
use higher_graphen_core::{Confidence, Id, Provenance, SourceKind, SourceRef};
use higher_graphen_structure::space::{
    Cell, InMemorySpaceStore, Incidence, IncidenceOrientation, Space, SpacePatchReceipt,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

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

/// Cell metadata loaded from normalized SQLite storage.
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

/// Atomic commit bundle written inside a single SQLite transaction.
pub struct SyncCommit<'a> {
    /// Files to insert or update in `indexed_files`.
    pub upserted_files: &'a [IndexedFileRecord],
    /// File paths to delete from `indexed_files`.
    pub deleted_files: &'a [String],
    /// File paths whose existing `symbol_payloads` rows must be deleted before inserting replacements.
    pub replace_payload_files: &'a [String],
    /// Symbol payload rows to insert into `symbol_payloads`.
    pub new_payloads: &'a [SymbolPayload],
    /// Committed HigherGraphen store holding the updated element values.
    pub store: &'a InMemorySpaceStore,
    /// Receipt from `apply_patch` driving incremental row-level SQL updates.
    pub receipt: &'a SpacePatchReceipt,
    /// Synthetic URI identifying unresolved placeholder cells.
    pub unresolved_uri: &'a str,
    /// Counts of files with unrecognized extensions seen during scan.
    pub unindexed_extensions: &'a BTreeMap<String, usize>,
    /// Files skipped due to parse/UTF-8 errors in lenient mode.
    pub skipped_files: &'a [String],
    /// When true, clears all graph, payload, and file-watermark tables inside the commit
    /// transaction before applying the rebuilt snapshot.
    pub reset_all: bool,
    /// Extractor format version persisted in `meta.extractor_version`.
    pub extractor_version: &'a str,
}

/// Local SQLite database backing `codegraphen`.
pub struct CodeGraphDb {
    conn: Connection,
}

impl CodeGraphDb {
    /// Opens or creates the SQLite database at `path` and ensures schema exists.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
                ensure_self_gitignore(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "
            PRAGMA busy_timeout = 5000;
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;
            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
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
            CREATE INDEX IF NOT EXISTS idx_symbol_payloads_rel_path ON symbol_payloads(rel_path);
            CREATE TABLE IF NOT EXISTS graph_cells (
                cell_id TEXT PRIMARY KEY,
                cell_type TEXT NOT NULL,
                label TEXT NOT NULL,
                source_uri TEXT NOT NULL,
                source_local_id TEXT NOT NULL DEFAULT '',
                is_unresolved INTEGER NOT NULL,
                is_test INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_graph_cells_label ON graph_cells(label);
            CREATE INDEX IF NOT EXISTS idx_graph_cells_unresolved ON graph_cells(is_unresolved);
            CREATE TABLE IF NOT EXISTS graph_incidences (
                inc_id TEXT PRIMARY KEY,
                from_cell_id TEXT NOT NULL,
                to_cell_id TEXT NOT NULL,
                relation_type TEXT NOT NULL,
                source_uri TEXT NOT NULL,
                source_local_id TEXT NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS idx_graph_inc_from ON graph_incidences(from_cell_id, relation_type);
            CREATE INDEX IF NOT EXISTS idx_graph_inc_to ON graph_incidences(to_cell_id, relation_type);
            ",
        )?;
        ensure_column(
            &conn,
            "symbol_payloads",
            "is_test",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "graph_cells",
            "is_test",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "graph_cells",
            "source_local_id",
            "TEXT NOT NULL DEFAULT ''",
        )?;
        ensure_column(
            &conn,
            "graph_incidences",
            "source_local_id",
            "TEXT NOT NULL DEFAULT ''",
        )?;
        ensure_column(
            &conn,
            "graph_cells",
            "context_id",
            "TEXT NOT NULL DEFAULT 'context:code'",
        )?;
        ensure_column(
            &conn,
            "graph_incidences",
            "confidence",
            "REAL NOT NULL DEFAULT 1.0",
        )?;
        Ok(Self { conn })
    }

    /// Returns true when the database has completed at least one committed sync.
    pub fn has_snapshot(&self) -> Result<bool> {
        let flag: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'initialized'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if flag.is_some() {
            return Ok(true);
        }
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM graph_cells", [], |row| row.get(0))?;
        Ok(count > 0)
    }

    /// Returns the stored extractor format version, if present in `meta`.
    pub fn load_extractor_version(&self) -> Result<Option<String>> {
        let value = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'extractor_version'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value)
    }

    /// Loads all indexed file watermarks keyed by repository-relative path.
    pub fn load_indexed_files(&self) -> Result<BTreeMap<String, IndexedFileRecord>> {
        let mut stmt = self
            .conn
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

    /// Reconstructs and validates the HigherGraphen store directly from normalized SQLite tables.
    pub fn load_store(&self, space_id: &Id) -> Result<InMemorySpaceStore> {
        let mut store = InMemorySpaceStore::new();
        if !self.has_snapshot()? {
            return Ok(store);
        }
        store.insert_space(Space::new(space_id.clone(), "CodeGraph"))?;

        let mut cell_stmt = self.conn.prepare(
            "SELECT cell_id, cell_type, label, source_uri, source_local_id FROM graph_cells ORDER BY cell_id",
        )?;
        let cell_rows = cell_stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        for row in cell_rows {
            let (cell_id, cell_type, label, source_uri, source_local_id) = row?;
            let mut cell =
                Cell::new(Id::new(cell_id)?, space_id.clone(), 0, cell_type).with_label(label);
            if !source_uri.is_empty() {
                let mut src = SourceRef::new(SourceKind::Code).with_uri(source_uri)?;
                if !source_local_id.is_empty() {
                    src = src.with_source_local_id(source_local_id)?;
                }
                cell = cell.with_provenance(Provenance::new(src, Confidence::new(1.0)?));
            }
            store.insert_cell(cell)?;
        }

        let mut inc_stmt = self.conn.prepare(
            "SELECT inc_id, from_cell_id, to_cell_id, relation_type, source_uri, source_local_id
             FROM graph_incidences ORDER BY inc_id",
        )?;
        let inc_rows = inc_stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?;
        for row in inc_rows {
            let (inc_id, from_id, to_id, rel, source_uri, source_local_id) = row?;
            let mut inc = Incidence::new(
                Id::new(inc_id)?,
                space_id.clone(),
                Id::new(from_id)?,
                Id::new(to_id)?,
                rel,
                IncidenceOrientation::Directed,
            );
            if !source_uri.is_empty() {
                let mut src = SourceRef::new(SourceKind::Code).with_uri(source_uri)?;
                if !source_local_id.is_empty() {
                    src = src.with_source_local_id(source_local_id)?;
                }
                inc = inc.with_provenance(Provenance::new(src, Confidence::new(1.0)?));
            }
            store.insert_incidence(inc)?;
        }
        Ok(store)
    }

    /// Loads a focused [`InMemorySpaceStore`] containing only edges matching `relation_types`
    /// and their endpoint cells, for HigherGraphen cycle detection and model checking.
    pub fn load_relation_store(
        &self,
        space_id: &Id,
        relation_type: &str,
    ) -> Result<InMemorySpaceStore> {
        self.load_relation_store_multi(space_id, &[relation_type])
    }

    /// Loads a focused [`InMemorySpaceStore`] containing edges for all `relation_types`
    /// and their endpoint cells.
    pub fn load_relation_store_multi(
        &self,
        space_id: &Id,
        relation_types: &[&str],
    ) -> Result<InMemorySpaceStore> {
        let mut store = InMemorySpaceStore::new();
        store.insert_space(Space::new(space_id.clone(), "CodeGraph"))?;
        if relation_types.is_empty() {
            return Ok(store);
        }

        let placeholders = relation_types
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT inc_id, from_cell_id, to_cell_id, relation_type, source_uri, confidence
             FROM graph_incidences
             WHERE relation_type IN ({placeholders})
             ORDER BY inc_id"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let params_refs: Vec<&dyn rusqlite::ToSql> = relation_types
            .iter()
            .map(|s| s as &dyn rusqlite::ToSql)
            .collect();
        let rows = stmt.query_map(params_refs.as_slice(), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, f64>(5)?,
            ))
        })?;

        let mut edges = Vec::new();
        let mut needed_cells = BTreeSet::new();
        for row in rows {
            let (inc_id, from_id, to_id, rel, source_uri, conf) = row?;
            needed_cells.insert(from_id.clone());
            needed_cells.insert(to_id.clone());
            edges.push((inc_id, from_id, to_id, rel, source_uri, conf));
        }

        let mut cell_stmt = self
            .conn
            .prepare("SELECT cell_id, cell_type, label, source_uri FROM graph_cells")?;
        let cell_rows = cell_stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        for row in cell_rows {
            let (cell_id, cell_type, label, source_uri) = row?;
            if !needed_cells.contains(&cell_id) {
                continue;
            }
            let mut cell =
                Cell::new(Id::new(cell_id)?, space_id.clone(), 0, cell_type).with_label(label);
            if !source_uri.is_empty() {
                cell = cell.with_provenance(Provenance::new(
                    SourceRef::new(SourceKind::Code).with_uri(source_uri)?,
                    Confidence::new(1.0)?,
                ));
            }
            store.insert_cell(cell)?;
        }

        for (inc_id, from_id, to_id, rel, source_uri, conf) in edges {
            let mut inc = Incidence::new(
                Id::new(inc_id)?,
                space_id.clone(),
                Id::new(from_id)?,
                Id::new(to_id)?,
                rel,
                IncidenceOrientation::Directed,
            );
            if !source_uri.is_empty() {
                let c = conf.clamp(0.0, 1.0);
                inc = inc.with_provenance(Provenance::new(
                    SourceRef::new(SourceKind::Code).with_uri(source_uri)?,
                    Confidence::new(c)?,
                ));
            }
            store.insert_incidence(inc)?;
        }
        Ok(store)
    }

    /// Finds a shortest directed path using indexed bidirectional BFS directly in SQLite.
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

        let mut fwd_stmt = self.conn.prepare(
            "SELECT to_cell_id, inc_id FROM graph_incidences
             WHERE from_cell_id = ?1 AND relation_type = ?2
             ORDER BY to_cell_id, inc_id",
        )?;
        let mut bwd_stmt = self.conn.prepare(
            "SELECT from_cell_id, inc_id FROM graph_incidences
             WHERE to_cell_id = ?1 AND relation_type = ?2
             ORDER BY from_cell_id, inc_id",
        )?;

        let mut fwd_parent: BTreeMap<String, Option<(String, String)>> = BTreeMap::new();
        let mut bwd_parent: BTreeMap<String, Option<(String, String)>> = BTreeMap::new();
        fwd_parent.insert(from_id.to_owned(), None);
        bwd_parent.insert(to_id.to_owned(), None);

        let mut fwd_frontier = vec![from_id.to_owned()];
        let mut bwd_frontier = vec![to_id.to_owned()];
        let mut fwd_depth = 0usize;
        let mut bwd_depth = 0usize;

        while !fwd_frontier.is_empty()
            && !bwd_frontier.is_empty()
            && fwd_depth + bwd_depth < max_depth
        {
            let expand_fwd = fwd_frontier.len() <= bwd_frontier.len();
            let meet = if expand_fwd {
                fwd_depth += 1;
                expand_bfs_layer(
                    &mut fwd_stmt,
                    relation_type,
                    &fwd_frontier,
                    &mut fwd_parent,
                    &bwd_parent,
                )?
            } else {
                bwd_depth += 1;
                expand_bfs_layer(
                    &mut bwd_stmt,
                    relation_type,
                    &bwd_frontier,
                    &mut bwd_parent,
                    &fwd_parent,
                )?
            };
            let (next_frontier, maybe_bridge) = meet;
            if let Some(bridge) = maybe_bridge {
                return Ok(Some(stitch_path(&bridge, &fwd_parent, &bwd_parent)));
            }
            if expand_fwd {
                fwd_frontier = next_frontier;
            } else {
                bwd_frontier = next_frontier;
            }
        }
        Ok(None)
    }

    /// Returns the set of cell identifiers currently marked `is_test = 1`.
    pub fn load_test_cell_ids(&self) -> Result<BTreeSet<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT cell_id FROM graph_cells WHERE is_test = 1")?;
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
        let mut stmt = self.conn.prepare(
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
            .conn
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
        let mut stmt = self.conn.prepare(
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

    /// Loads cell metadata from `graph_cells`.
    pub fn load_cell_info(&self, cell_id: &str) -> Result<Option<CellInfo>> {
        let row = self
            .conn
            .query_row(
                "SELECT cell_id, cell_type, label, is_unresolved, is_test FROM graph_cells WHERE cell_id = ?1",
                params![cell_id],
                |row| {
                    Ok(CellInfo {
                        id: row.get(0)?,
                        cell_type: row.get(1)?,
                        label: row.get(2)?,
                        is_unresolved: row.get::<_, i64>(3)? != 0,
                        is_test: row.get::<_, i64>(4)? != 0,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Loads a single symbol payload row by cell identifier.
    pub fn load_payload(&self, cell_id: &str) -> Result<Option<SymbolPayload>> {
        let row = self
            .conn
            .query_row(
                "SELECT cell_id, rel_path, language, kind, name, qualified_name, start_line, end_line, signature, snippet, is_test
                 FROM symbol_payloads WHERE cell_id = ?1",
                params![cell_id],
                row_to_payload,
            )
            .optional()?;
        Ok(row)
    }

    /// Loads all symbol payloads keyed by `cell_id`.
    pub fn load_all_payloads(&self) -> Result<BTreeMap<String, SymbolPayload>> {
        let mut stmt = self.conn.prepare(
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
    pub fn load_path_nodes(&self, cell_ids: &[String]) -> Result<Vec<PathStepNode>> {
        let mut stmt = self.conn.prepare(
            "SELECT c.label, p.rel_path, p.start_line
             FROM graph_cells c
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
            nodes.push(PathStepNode {
                id: cell_id.clone(),
                label,
                rel_path,
                start_line: start_line.map(|v| v.max(0) as usize),
            });
        }
        Ok(nodes)
    }

    /// Returns `(defined_cells, unresolved_cells)` counts from `graph_cells`.
    pub fn count_cells(&self) -> Result<(usize, usize)> {
        let unresolved: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM graph_cells WHERE is_unresolved = 1",
            [],
            |row| row.get(0),
        )?;
        let defined: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM graph_cells WHERE is_unresolved = 0",
            [],
            |row| row.get(0),
        )?;
        Ok((defined.max(0) as usize, unresolved.max(0) as usize))
    }

    /// Returns the number of rows in `graph_incidences`.
    pub fn count_incidences(&self) -> Result<usize> {
        let count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM graph_incidences", [], |row| {
                    row.get(0)
                })?;
        Ok(count.max(0) as usize)
    }

    /// Returns the number of rows in `symbol_payloads`.
    pub fn count_payloads(&self) -> Result<usize> {
        let count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM symbol_payloads", [], |row| row.get(0))?;
        Ok(count.max(0) as usize)
    }

    /// Performs a fast, ranked substring search against normalized SQLite tables.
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
        let mut stmt = self.conn.prepare(
            "SELECT c.cell_id, c.cell_type, c.label, c.is_unresolved, c.is_test, c.context_id,
                    p.kind, p.rel_path, p.start_line, p.end_line, p.name
             FROM graph_cells c
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE (?1 = 1 OR c.is_unresolved = 0)
               AND (?3 IS NULL OR c.context_id = ?3)
               AND (LOWER(c.cell_id) LIKE ?2 OR LOWER(c.label) LIKE ?2 OR LOWER(COALESCE(p.kind, c.cell_type)) LIKE ?2)",
        )?;
        let rows = stmt.query_map(
            params![i64::from(include_unresolved), like_arg, ctx_normalized],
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

        let mut stmt = self.conn.prepare(
            "SELECT c.cell_id, c.label, c.is_test, p.name, p.rel_path, p.start_line
             FROM graph_cells c
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE c.is_unresolved = 0
               AND (c.label = ?1 OR p.name = ?1 OR c.label LIKE ?2)
             ORDER BY c.label, c.cell_id",
        )?;
        let suffix_pattern = format!("%::{trimmed}");
        let rows = stmt.query_map(params![trimmed, suffix_pattern], |row| {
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
        let sql = if incoming {
            "SELECT i.inc_id, i.relation_type, c.cell_id, c.label, c.cell_type, c.is_unresolved, c.is_test, p.rel_path, p.start_line
             FROM graph_incidences i
             JOIN graph_cells c ON c.cell_id = i.from_cell_id
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE i.to_cell_id = ?1 AND (?2 IS NULL OR i.relation_type = ?2)
             ORDER BY i.relation_type, c.label, c.cell_id"
        } else {
            "SELECT i.inc_id, i.relation_type, c.cell_id, c.label, c.cell_type, c.is_unresolved, c.is_test, p.rel_path, p.start_line
             FROM graph_incidences i
             JOIN graph_cells c ON c.cell_id = i.to_cell_id
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE i.from_cell_id = ?1 AND (?2 IS NULL OR i.relation_type = ?2)
             ORDER BY i.relation_type, c.label, c.cell_id"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![cell_id, relation_filter], |row| {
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
        let sql = if incoming {
            "SELECT c.cell_id, COALESCE(p.kind, 'unresolved'), c.label, p.rel_path, p.start_line, p.end_line, c.is_unresolved, c.is_test
             FROM graph_incidences i
             JOIN graph_cells c ON c.cell_id = i.from_cell_id
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE i.to_cell_id = ?1 AND i.relation_type = ?2
               AND (?3 = 1 OR c.is_unresolved = 0)
               AND (?4 = 1 OR c.is_test = 0)
             ORDER BY c.label, c.cell_id"
        } else {
            "SELECT c.cell_id, COALESCE(p.kind, 'unresolved'), c.label, p.rel_path, p.start_line, p.end_line, c.is_unresolved, c.is_test
             FROM graph_incidences i
             JOIN graph_cells c ON c.cell_id = i.to_cell_id
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE i.from_cell_id = ?1 AND i.relation_type = ?2
               AND (?3 = 1 OR c.is_unresolved = 0)
               AND (?4 = 1 OR c.is_test = 0)
             ORDER BY c.label, c.cell_id"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(
            params![
                cell_id,
                relation_type,
                i64::from(include_unresolved),
                i64::from(include_tests)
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

    /// Applies incremental row-level diffs from `SpacePatchReceipt` inside one SQLite transaction.
    pub fn commit_sync(&mut self, commit: SyncCommit<'_>) -> Result<()> {
        let tx = self.conn.transaction()?;

        if commit.reset_all {
            tx.execute("DELETE FROM graph_incidences", [])?;
            tx.execute("DELETE FROM graph_cells", [])?;
            tx.execute("DELETE FROM symbol_payloads", [])?;
            tx.execute("DELETE FROM indexed_files", [])?;
        }

        for rel_path in commit.deleted_files {
            tx.execute(
                "DELETE FROM symbol_payloads WHERE rel_path = ?1",
                params![rel_path],
            )?;
            tx.execute(
                "DELETE FROM indexed_files WHERE rel_path = ?1",
                params![rel_path],
            )?;
        }

        for rel_path in commit.replace_payload_files {
            tx.execute(
                "DELETE FROM symbol_payloads WHERE rel_path = ?1",
                params![rel_path],
            )?;
        }

        {
            let mut insert_file = tx.prepare(
                "INSERT INTO indexed_files (rel_path, sha256, language)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(rel_path) DO UPDATE SET sha256 = excluded.sha256, language = excluded.language",
            )?;
            for file in commit.upserted_files {
                insert_file.execute(params![file.rel_path, file.sha256, file.language])?;
            }
        }

        {
            let mut insert_payload = tx.prepare(
                "INSERT INTO symbol_payloads
                    (cell_id, rel_path, language, kind, name, qualified_name, start_line, end_line, signature, snippet, is_test)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?;
            for p in commit.new_payloads {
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
                    p.snippet,
                    i64::from(p.is_test),
                ])?;
            }
        }

        {
            let mut del_inc = tx.prepare("DELETE FROM graph_incidences WHERE inc_id = ?1")?;
            for inc_id in &commit.receipt.removed_incidence_ids {
                del_inc.execute(params![inc_id.as_str()])?;
            }
        }
        {
            let mut del_cell = tx.prepare("DELETE FROM graph_cells WHERE cell_id = ?1")?;
            for cell_id in &commit.receipt.removed_cell_ids {
                del_cell.execute(params![cell_id.as_str()])?;
            }
        }
        {
            let mut upsert_cell = tx.prepare(
                "INSERT INTO graph_cells (cell_id, cell_type, label, source_uri, source_local_id, is_unresolved, is_test, context_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6,
                         COALESCE((SELECT is_test FROM symbol_payloads WHERE cell_id = ?1), ?7),
                         ?8)
                 ON CONFLICT(cell_id) DO UPDATE SET
                     cell_type = excluded.cell_type,
                     label = excluded.label,
                     source_uri = excluded.source_uri,
                     source_local_id = excluded.source_local_id,
                     is_unresolved = excluded.is_unresolved,
                     is_test = excluded.is_test,
                     context_id = excluded.context_id",
            )?;
            for cell_id in commit
                .receipt
                .added_cell_ids
                .iter()
                .chain(&commit.receipt.updated_cell_ids)
            {
                let Some(cell) = commit.store.cell(cell_id) else {
                    continue;
                };
                let label = cell.label.as_deref().unwrap_or(cell.id.as_str());
                let (uri, local_id) = prov_pair(cell.provenance.as_ref());
                let is_unresolved = i64::from(uri == commit.unresolved_uri);
                let fallback_test = i64::from(is_test_rel_path(uri));
                let context_id = cell.context_ids.first().map(Id::as_str).unwrap_or_else(|| {
                    if cell.cell_type.starts_with("code.spec_") {
                        "context:spec"
                    } else if fallback_test != 0 {
                        "context:test"
                    } else {
                        "context:code"
                    }
                });
                upsert_cell.execute(params![
                    cell.id.as_str(),
                    cell.cell_type,
                    label,
                    uri,
                    local_id,
                    is_unresolved,
                    fallback_test,
                    context_id
                ])?;
            }
        }
        {
            let mut upsert_inc = tx.prepare(
                "INSERT INTO graph_incidences (inc_id, from_cell_id, to_cell_id, relation_type, source_uri, source_local_id, confidence)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(inc_id) DO UPDATE SET
                     from_cell_id = excluded.from_cell_id,
                     to_cell_id = excluded.to_cell_id,
                     relation_type = excluded.relation_type,
                     source_uri = excluded.source_uri,
                     source_local_id = excluded.source_local_id,
                     confidence = excluded.confidence",
            )?;
            for inc_id in commit
                .receipt
                .added_incidence_ids
                .iter()
                .chain(&commit.receipt.updated_incidence_ids)
            {
                let Some(inc) = commit.store.incidence(inc_id) else {
                    continue;
                };
                let (uri, local_id) = prov_pair(inc.provenance.as_ref());
                let confidence = inc
                    .provenance
                    .as_ref()
                    .map(|p| p.confidence.value())
                    .unwrap_or(1.0);
                upsert_inc.execute(params![
                    inc.id.as_str(),
                    inc.from_cell_id.as_str(),
                    inc.to_cell_id.as_str(),
                    inc.relation_type,
                    uri,
                    local_id,
                    confidence
                ])?;
            }
        }

        {
            let mut sync_test = tx.prepare(
                "UPDATE graph_cells
                 SET is_test = COALESCE(
                     (SELECT is_test FROM symbol_payloads WHERE symbol_payloads.cell_id = graph_cells.cell_id),
                     is_test
                 ),
                 context_id = CASE
                     WHEN cell_type IN ('code.spec_section', 'code.spec_item') OR context_id = 'context:spec' THEN 'context:spec'
                     WHEN COALESCE((SELECT is_test FROM symbol_payloads WHERE symbol_payloads.cell_id = graph_cells.cell_id), is_test) != 0 THEN 'context:test'
                     ELSE 'context:code'
                 END
                 WHERE source_uri = ?1",
            )?;
            for rel_path in commit.replace_payload_files {
                sync_test.execute(params![rel_path])?;
            }
        }

        let unindexed_json = serde_json::to_string(commit.unindexed_extensions)?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('unindexed_extensions', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![unindexed_json],
        )?;
        let skipped_json = serde_json::to_string(commit.skipped_files)?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('skipped_files', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![skipped_json],
        )?;

        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('extractor_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![commit.extractor_version],
        )?;

        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('initialized', '1')
             ON CONFLICT(key) DO UPDATE SET value = '1'",
            [],
        )?;

        tx.commit()?;
        Ok(())
    }

    /// Loads counts of unrecognized file extensions recorded on the last sync.
    pub fn load_unindexed_extensions(&self) -> Result<BTreeMap<String, usize>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'unindexed_extensions'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(json) => Ok(serde_json::from_str(&json).unwrap_or_default()),
            None => Ok(BTreeMap::new()),
        }
    }

    /// Loads the list of files skipped due to parse errors on the last lenient sync.
    pub fn load_skipped_files(&self) -> Result<Vec<String>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'skipped_files'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(json) => Ok(serde_json::from_str(&json).unwrap_or_default()),
            None => Ok(Vec::new()),
        }
    }

    /// Counts direct incoming test callers for `cell_id`.
    pub fn count_direct_test_callers(&self, cell_id: &str, relation_type: &str) -> Result<usize> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*)
             FROM graph_incidences i
             JOIN graph_cells c ON c.cell_id = i.from_cell_id
             WHERE i.to_cell_id = ?1 AND i.relation_type = ?2 AND c.is_test = 1 AND c.is_unresolved = 0",
            params![cell_id, relation_type],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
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
        let placeholders = relation_types
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT c.cell_id, COALESCE(p.kind, c.cell_type), c.label, i.relation_type,
                    p.rel_path, p.start_line, i.confidence, c.is_test, c.context_id
             FROM graph_incidences i
             JOIN graph_cells c ON c.cell_id = i.from_cell_id
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE i.to_cell_id = ?1 AND i.relation_type IN ({placeholders})
               AND c.is_unresolved = 0
             ORDER BY i.relation_type, c.label, c.cell_id"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut args: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(relation_types.len() + 1);
        args.push(&cell_id);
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

    /// Loads outgoing edges of specific `relation_types` (used for trait dispatch).
    pub fn load_typed_outgoing_ids(
        &self,
        cell_id: &str,
        relation_type: &str,
    ) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT to_cell_id FROM graph_incidences
             WHERE from_cell_id = ?1 AND relation_type = ?2
             ORDER BY to_cell_id",
        )?;
        let rows = stmt.query_map(params![cell_id, relation_type], |row| row.get(0))?;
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
        let mut cell_stmt = self.conn.prepare(
            "SELECT cell_id, cell_type, context_id, is_unresolved, is_test
             FROM graph_cells
             WHERE is_unresolved = 0
             ORDER BY cell_id",
        )?;
        let cell_rows = cell_stmt.query_map([], |row| {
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

        let mut inc_stmt = self.conn.prepare(
            "SELECT inc_id, from_cell_id, to_cell_id, relation_type, confidence
             FROM graph_incidences
             WHERE relation_type IN ('calls', 'possible_calls')
             ORDER BY inc_id",
        )?;
        let inc_rows = inc_stmt.query_map([], |row| {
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

    /// Saves repository metadata (unindexed extensions + skipped files) outside commit_sync.
    pub fn save_sync_metadata(
        &mut self,
        unindexed_extensions: &BTreeMap<String, usize>,
        skipped_files: &[String],
    ) -> Result<()> {
        let unindexed_json = serde_json::to_string(unindexed_extensions)?;
        let skipped_json = serde_json::to_string(skipped_files)?;
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES ('unindexed_extensions', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![unindexed_json],
        )?;
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES ('skipped_files', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![skipped_json],
        )?;
        Ok(())
    }
}

fn expand_bfs_layer(
    stmt: &mut rusqlite::Statement<'_>,
    relation_type: &str,
    frontier: &[String],
    visited: &mut BTreeMap<String, Option<(String, String)>>,
    other: &BTreeMap<String, Option<(String, String)>>,
) -> Result<(Vec<String>, Option<String>)> {
    let mut next_frontier = Vec::new();
    for current in frontier {
        let rows = stmt.query_map(params![current, relation_type], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (neighbor, inc_id) = row?;
            if visited.contains_key(&neighbor) {
                continue;
            }
            visited.insert(neighbor.clone(), Some((current.clone(), inc_id)));
            if other.contains_key(&neighbor) {
                return Ok((next_frontier, Some(neighbor)));
            }
            next_frontier.push(neighbor);
        }
    }
    Ok((next_frontier, None))
}

fn stitch_path(
    bridge: &str,
    fwd_parent: &BTreeMap<String, Option<(String, String)>>,
    bwd_parent: &BTreeMap<String, Option<(String, String)>>,
) -> (Vec<String>, Vec<String>) {
    let mut cells_fwd = Vec::new();
    let mut incs_fwd = Vec::new();
    let mut cur = bridge.to_owned();
    while let Some(Some((prev, inc_id))) = fwd_parent.get(&cur) {
        cells_fwd.push(cur);
        incs_fwd.push(inc_id.clone());
        cur = prev.clone();
    }
    cells_fwd.push(cur);
    cells_fwd.reverse();
    incs_fwd.reverse();

    let mut cur_bwd = bridge.to_owned();
    while let Some(Some((next, inc_id))) = bwd_parent.get(&cur_bwd) {
        incs_fwd.push(inc_id.clone());
        cells_fwd.push(next.clone());
        cur_bwd = next.clone();
    }
    (cells_fwd, incs_fwd)
}

fn prov_pair(provenance: Option<&Provenance>) -> (&str, &str) {
    match provenance {
        Some(p) => (
            p.source.uri.as_deref().unwrap_or(""),
            p.source.source_local_id.as_deref().unwrap_or(""),
        ),
        None => ("", ""),
    }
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

fn ensure_column(conn: &Connection, table: &str, col: &str, decl: &str) -> Result<()> {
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
    // Rust
    if basename.ends_with("_tests.rs") || basename.ends_with("_test.rs") || basename == "tests.rs" {
        return true;
    }
    // TypeScript / JavaScript
    if (basename.contains(".test.") || basename.contains(".spec."))
        && matches!(
            basename.rsplit('.').next(),
            Some("ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs")
        )
    {
        return true;
    }
    // Python
    if basename.ends_with(".py")
        && (basename.starts_with("test_") || basename.ends_with("_test.py"))
    {
        return true;
    }
    // Go
    if basename.ends_with("_test.go") {
        return true;
    }
    // Kotlin
    if basename.ends_with("Test.kt")
        || basename.ends_with("Tests.kt")
        || basename.ends_with("Spec.kt")
    {
        return true;
    }
    // Swift
    if basename.ends_with("Tests.swift") || basename.ends_with("Test.swift") {
        return true;
    }
    // PHP
    if basename.ends_with("Test.php") || basename.ends_with("Tests.php") {
        return true;
    }
    false
}

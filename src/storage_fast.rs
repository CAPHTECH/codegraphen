//! Fast indexed and batched SQLite read helpers for [`CodeGraphDb`],
//! keeping `storage_query.rs` and `storage.rs` within LOC ratchets while
//! preserving 100% Schema v6 compatibility.

use crate::error::{CodeGraphenError, Result};
use crate::model::SymbolPayload;
use crate::storage::{
    is_test_rel_path, row_to_payload, CodeGraphDb, DBSP_TEST_REACH_MAX_DEPTH, IS_TEST_EXPR,
    IS_UNRESOLVED_EXPR, TEST_REACH_VIEW_ID,
};
use higher_graphen_reasoning::sheaf::{EFFECT_DB, EFFECT_IO};
use rusqlite::{params, OptionalExtension, ToSql};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

const SQL_IN_CHUNK: usize = 400;

type TargetRow = (
    String,
    String,
    bool,
    Option<String>,
    Option<String>,
    Option<i64>,
);

/// Builds a comma-separated SQLite positional placeholder list (`?start, ...`).
pub(crate) fn in_placeholders(start_idx: usize, count: usize) -> String {
    (0..count)
        .map(|i| format!("?{}", start_idx + i))
        .collect::<Vec<_>>()
        .join(", ")
}

impl CodeGraphDb {
    /// Loads symbol payload metadata from `symbol_payloads` WITHOUT reading the
    /// source file from disk to hydrate an empty `snippet`.
    pub fn load_payload_meta(&self, cell_id: &str) -> Result<Option<SymbolPayload>> {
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
        Ok(row)
    }

    /// Loads `qualified_name -> cell_id` for all non-file symbols in `rel_path`
    /// using `idx_symbol_payloads_rel_path`.
    pub(crate) fn load_file_symbol_ids_by_qname(
        &self,
        rel_path: &str,
    ) -> Result<BTreeMap<String, String>> {
        let mut stmt = self.store.connection().prepare(
            "SELECT qualified_name, cell_id
             FROM symbol_payloads
             WHERE rel_path = ?1 AND kind != 'file'
             ORDER BY start_line, cell_id",
        )?;
        let rows = stmt.query_map(params![rel_path], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (qname, cid) = row?;
            out.entry(qname).or_insert(cid);
        }
        Ok(out)
    }

    /// Resolves a full `cell_id` or short symbol name using an indexed exact
    /// `c.label = ?` fast-path (`idx_hg_cells_space_label`) before falling back
    /// to suffix / short-name scanning.
    pub(crate) fn resolve_target_cell_fast(&self, query: &str) -> Result<String> {
        let trimmed = query.trim();
        if let Some(info) = self.load_cell_info(trimmed)? {
            return Ok(info.id);
        }
        let Some(sp_pk) = self.code_space_pk()? else {
            return Err(CodeGraphenError::InvalidInput(format!(
                "cell not found: {trimmed}"
            )));
        };

        let exact_sql = format!(
            "SELECT c.cell_id, c.label, {IS_TEST_EXPR}, p.name, p.rel_path, p.start_line
             FROM hg_cells c
             LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE c.space_pk = ?1 AND c.label = ?2
               AND NOT {IS_UNRESOLVED_EXPR}
               AND c.cell_type NOT IN ('code.file', 'code.crate', 'spec.file')
             ORDER BY c.label, c.cell_id"
        );
        let mut exact_stmt = self.store.connection().prepare(&exact_sql)?;
        let mut exact_bucket: Vec<(bool, TargetRow)> = Vec::new();
        for row in exact_stmt.query_map(params![sp_pk, trimmed], map_target_row)? {
            let item = row?;
            let is_test = item.2 || item.4.as_deref().is_some_and(is_test_rel_path);
            exact_bucket.push((is_test, item));
        }
        if !exact_bucket.is_empty() {
            return pick_from_bucket(trimmed, &exact_bucket);
        }

        let fallback_sql = format!(
            "SELECT c.cell_id, COALESCE(c.label, c.cell_id), {IS_TEST_EXPR}, p.name, p.rel_path, p.start_line
             FROM hg_cells c
             LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
             LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
             WHERE c.space_pk = ?3
               AND NOT {IS_UNRESOLVED_EXPR}
               AND c.cell_type NOT IN ('code.file', 'code.crate', 'spec.file')
               AND (p.name = ?1 OR COALESCE(c.label, c.cell_id) LIKE ?2)
             ORDER BY COALESCE(c.label, c.cell_id), c.cell_id"
        );
        let mut stmt = self.store.connection().prepare(&fallback_sql)?;
        let suffix_pattern = format!("%::{trimmed}");
        let (mut suffix_match, mut short_name) = (Vec::new(), Vec::new());
        for row in stmt.query_map(params![trimmed, suffix_pattern, sp_pk], map_target_row)? {
            let item = row?;
            let is_test = item.2 || item.4.as_deref().is_some_and(is_test_rel_path);
            if item.1.ends_with(&format!("::{trimmed}")) {
                suffix_match.push((is_test, item));
            } else if item.3.as_deref() == Some(trimmed) {
                short_name.push((is_test, item));
            }
        }
        for bucket in [suffix_match, short_name] {
            if !bucket.is_empty() {
                return pick_from_bucket(trimmed, &bucket);
            }
        }
        Err(CodeGraphenError::InvalidInput(format!(
            "cell not found: {trimmed}"
        )))
    }

    fn resolve_cell_pks_batch(&self, cell_ids: &[&str]) -> Result<Vec<(i64, String)>> {
        let conn = self.store.connection();
        let mut out = Vec::new();
        for chunk in cell_ids.chunks(SQL_IN_CHUNK) {
            let ph = in_placeholders(1, chunk.len());
            let sql = format!("SELECT cell_pk, cell_id FROM hg_cells WHERE cell_id IN ({ph})");
            let mut stmt = conn.prepare(&sql)?;
            let args: Vec<&dyn ToSql> = chunk.iter().map(|s| s as &dyn ToSql).collect();
            for row in stmt.query_map(args.as_slice(), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })? {
                out.push(row?);
            }
        }
        Ok(out)
    }

    /// Batched version of [`CodeGraphDb::load_cached_test_reach`] querying
    /// `hg_mat_reach` via `target_pk IN (...)` using `idx_hg_mat_reach_target`.
    #[allow(clippy::type_complexity)]
    pub(crate) fn load_cached_test_reach_batched(
        &self,
        target_ids: &[String],
        max_depth: usize,
    ) -> Result<Option<BTreeMap<String, BTreeMap<String, (usize, bool)>>>> {
        if target_ids.is_empty() || max_depth > DBSP_TEST_REACH_MAX_DEPTH {
            return Ok(None);
        }
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok(None);
        };
        let conn = self.store.connection();
        let has_rows: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM hg_mat_reach WHERE space_pk = ?1 AND view_id = ?2 LIMIT 1",
                params![sp_pk, TEST_REACH_VIEW_ID],
                |r| r.get(0),
            )
            .optional()?;
        if has_rows.is_none() {
            return Ok(None);
        }
        let id_refs: Vec<&str> = target_ids.iter().map(String::as_str).collect();
        let mut pk_to_target = HashMap::new();
        let mut target_pks = Vec::new();
        for (pk, cid) in self.resolve_cell_pks_batch(&id_refs)? {
            if pk_to_target.insert(pk, cid).is_none() {
                target_pks.push(pk);
            }
        }

        let mut out: BTreeMap<String, BTreeMap<String, (usize, bool)>> = BTreeMap::new();
        let max_d = max_depth as i64;
        for chunk in target_pks.chunks(SQL_IN_CHUNK) {
            let ph = in_placeholders(3, chunk.len());
            let sql = format!(
                "SELECT cs.cell_id, r.target_pk, r.min_hops, r.has_priority
                 FROM hg_mat_reach r JOIN hg_cells cs ON cs.cell_pk = r.source_pk
                 WHERE r.space_pk = ?1 AND r.view_id = ?2 AND r.target_pk IN ({ph})
                   AND r.min_hops <= ?{}",
                chunk.len() + 3
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut args: Vec<&dyn ToSql> = Vec::with_capacity(chunk.len() + 3);
            args.push(&sp_pk);
            args.push(&TEST_REACH_VIEW_ID);
            args.extend(chunk.iter().map(|p| p as &dyn ToSql));
            args.push(&max_d);
            for row in stmt.query_map(args.as_slice(), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)? != 0,
                ))
            })? {
                let (test_id, t_pk, hops, has_prio) = row?;
                if let Some(target_id) = pk_to_target.get(&t_pk) {
                    out.entry(test_id)
                        .or_default()
                        .insert(target_id.clone(), ((hops.max(1)) as usize, has_prio));
                }
            }
        }
        Ok(Some(out))
    }

    /// Identifies which cells in `candidate_test_ids` are test helpers (called
    /// by another `context:test` cell via `calls`, `possible_calls`, or `references`).
    pub(crate) fn load_test_helper_ids_for(
        &self,
        candidate_test_ids: &BTreeSet<String>,
    ) -> Result<BTreeSet<String>> {
        if candidate_test_ids.is_empty() {
            return Ok(BTreeSet::new());
        }
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok(BTreeSet::new());
        };
        let id_refs: Vec<&str> = candidate_test_ids.iter().map(String::as_str).collect();
        let pks: Vec<i64> = self
            .resolve_cell_pks_batch(&id_refs)?
            .into_iter()
            .map(|(pk, _)| pk)
            .collect();
        let conn = self.store.connection();
        let mut helpers = BTreeSet::new();
        for chunk in pks.chunks(SQL_IN_CHUNK) {
            let ph = in_placeholders(2, chunk.len());
            let sql = format!(
                "SELECT DISTINCT ct.cell_id
                 FROM hg_incidences i
                 JOIN hg_cells ct ON ct.cell_pk = i.to_pk
                 JOIN hg_cells cf ON cf.cell_pk = i.from_pk
                 JOIN hg_cell_contexts cc ON cc.cell_pk = i.from_pk AND cc.context_id = 'context:test'
                 WHERE i.space_pk = ?1 AND i.to_pk IN ({ph}) AND i.from_pk != i.to_pk
                   AND i.relation_type IN ('calls', 'possible_calls', 'references')
                   AND cf.cell_type != 'code.unresolved'"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut args: Vec<&dyn ToSql> = Vec::with_capacity(1 + chunk.len());
            args.push(&sp_pk);
            args.extend(chunk.iter().map(|p| p as &dyn ToSql));
            for row in stmt.query_map(args.as_slice(), |r| r.get::<_, String>(0))? {
                helpers.insert(row?);
            }
        }
        Ok(helpers)
    }

    /// Loads outgoing `calls` `(from_cell_id, to_cell_id)` edges strictly for `cell_ids`.
    pub(crate) fn load_outgoing_calls_for_cells(
        &self,
        cell_ids: &BTreeSet<String>,
    ) -> Result<Vec<(String, String)>> {
        if cell_ids.is_empty() {
            return Ok(Vec::new());
        }
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok(Vec::new());
        };
        let id_refs: Vec<&str> = cell_ids.iter().map(String::as_str).collect();
        let pks: Vec<i64> = self
            .resolve_cell_pks_batch(&id_refs)?
            .into_iter()
            .map(|(pk, _)| pk)
            .collect();
        let conn = self.store.connection();
        let mut out = Vec::new();
        for chunk in pks.chunks(SQL_IN_CHUNK) {
            let ph = in_placeholders(2, chunk.len());
            let sql = format!(
                "SELECT cf.cell_id, ct.cell_id
                 FROM hg_incidences i
                 JOIN hg_cells cf ON cf.cell_pk = i.from_pk
                 JOIN hg_cells ct ON ct.cell_pk = i.to_pk
                 WHERE i.space_pk = ?1 AND i.from_pk IN ({ph}) AND i.relation_type = 'calls'
                 ORDER BY cf.cell_id, ct.cell_id"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut args: Vec<&dyn ToSql> = Vec::with_capacity(1 + chunk.len());
            args.push(&sp_pk);
            args.extend(chunk.iter().map(|p| p as &dyn ToSql));
            for row in stmt.query_map(args.as_slice(), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })? {
                out.push(row?);
            }
        }
        Ok(out)
    }
}

/// Computes `EFFECT_DB | EFFECT_IO` bits for `cell_id` while caching disk file
/// reads in `file_cache` so repeated checks read each source file at most once.
pub(crate) fn infer_io_db_effect_bits_cached(
    db: &CodeGraphDb,
    cell_id: &str,
    repo_root: Option<&str>,
    file_cache: &mut HashMap<String, Option<String>>,
) -> u32 {
    let Ok(Some(payload)) = db.load_payload_meta(cell_id) else {
        return 0;
    };
    let snippet_owned;
    let snippet: &str = if !payload.snippet.is_empty() || payload.start_line == 0 {
        payload.snippet.as_str()
    } else if let Some(root) = repo_root {
        let content = file_cache
            .entry(payload.rel_path.clone())
            .or_insert_with(|| {
                std::fs::read_to_string(Path::new(root).join(&payload.rel_path)).ok()
            });
        if let Some(ref text) = content {
            let lines: Vec<&str> = text.lines().collect();
            let start_idx = payload.start_line.saturating_sub(1);
            if start_idx < lines.len() {
                let end_idx = payload.end_line.max(payload.start_line).min(lines.len());
                let raw = lines[start_idx..end_idx].join("\n");
                let max_chars = if payload.kind == "file" { 8000 } else { 4000 };
                snippet_owned = crate::analyzer::common::truncate_snippet(&raw, max_chars);
                snippet_owned.as_str()
            } else {
                payload.signature.as_str()
            }
        } else {
            payload.signature.as_str()
        }
    } else {
        payload.signature.as_str()
    };

    let mut effects = 0u32;
    for text in [payload.signature.as_str(), snippet] {
        if text.contains("std::fs") || text.contains("File::") || text.contains("read_to_string") {
            effects |= EFFECT_IO;
        }
        if text.contains("rusqlite") || text.contains(".execute(") || text.contains(".query_row(") {
            effects |= EFFECT_DB;
        }
    }
    effects
}

fn map_target_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TargetRow> {
    Ok((
        row.get::<_, String>(0)?,
        row.get::<_, String>(1)?,
        row.get::<_, i64>(2)? != 0,
        row.get::<_, Option<String>>(3)?,
        row.get::<_, Option<String>>(4)?,
        row.get::<_, Option<i64>>(5)?,
    ))
}

fn pick_from_bucket(trimmed: &str, bucket: &[(bool, TargetRow)]) -> Result<String> {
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
    Err(CodeGraphenError::InvalidInput(format!(
        "ambiguous symbol {trimmed:?} ({} matches):\n{}",
        bucket.len(),
        preview.join("\n")
    )))
}

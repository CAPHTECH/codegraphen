//! Scoped query snapshot loaders for [`CodeGraphDb`]: typed edge IDs,
//! crate-to-file memberships, and path-annotated audit snapshots.

use crate::error::Result;
use crate::scope_spec::{AuditCellRecord, AuditEdgeRecord, CrateDepEvidence, CycleScopeMode};
use crate::storage::{CodeGraphDb, CONTEXT_ID_EXPR, IS_TEST_EXPR, IS_UNRESOLVED_EXPR};
use rusqlite::params;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

const SQL_IN_CHUNK: usize = 400;

impl CodeGraphDb {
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

    /// Loads `(crate_id, rel_path)` pairs from `crate:* --[contains]--> file:*` incidences,
    /// driving from `hg_cells cf` (`code.crate`) via `idx_hg_cells_space_type` to avoid
    /// scanning all `file -> symbol` `contains` incidences.
    pub fn load_crate_file_memberships(&self) -> Result<Vec<(String, String)>> {
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok(Vec::new());
        };
        let mut stmt = self.store.connection().prepare(
            "SELECT cf.cell_id, ct.cell_id
             FROM hg_cells cf
             CROSS JOIN hg_incidences i ON i.space_pk = cf.space_pk
               AND i.from_pk = cf.cell_pk
               AND i.relation_type = 'contains'
             JOIN hg_cells ct ON ct.cell_pk = i.to_pk
             WHERE cf.space_pk = ?1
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
            let rel_path = file_id.strip_prefix("file:").unwrap_or(&file_id).to_owned();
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

    /// Loads strictly the in-scope cells, incident `calls` / `possible_calls` edges,
    /// and (for `Intersecting` mode) peer endpoint cells needed by `DefaultScopedAuditFilter`
    /// without scanning out-of-scope files.
    pub(crate) fn load_audit_snapshot_for_files(
        &self,
        raw_rel_paths: &[String],
        mode: CycleScopeMode,
    ) -> Result<(Vec<AuditCellRecord>, Vec<AuditEdgeRecord>)> {
        if raw_rel_paths.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok((Vec::new(), Vec::new()));
        };
        let conn = self.store.connection();

        let mut cells_by_pk: HashMap<i64, AuditCellRecord> = HashMap::new();
        let mut in_scope_pks: Vec<i64> = Vec::new();
        for chunk in raw_rel_paths.chunks(SQL_IN_CHUNK) {
            let ph = (0..chunk.len())
                .map(|i| format!("?{}", i + 2))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT c.cell_pk, c.cell_id, c.cell_type, {CONTEXT_ID_EXPR}, {IS_UNRESOLVED_EXPR}, {IS_TEST_EXPR}, p.rel_path
                 FROM symbol_payloads p
                 CROSS JOIN hg_cells c ON c.cell_id = p.cell_id
                 LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
                 WHERE c.space_pk = ?1
                   AND p.rel_path IN ({ph})
                   AND NOT {IS_UNRESOLVED_EXPR}
                   AND c.cell_type NOT IN ('code.file', 'code.crate', 'spec.file')"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut args: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(1 + chunk.len());
            args.push(&sp_pk);
            for path in chunk {
                args.push(path);
            }
            let rows = stmt.query_map(args.as_slice(), |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    AuditCellRecord {
                        cell_id: row.get(1)?,
                        cell_type: row.get(2)?,
                        context_id: row.get(3)?,
                        is_unresolved: row.get::<_, i64>(4)? != 0,
                        is_test: row.get::<_, i64>(5)? != 0,
                        rel_path: row.get(6)?,
                    },
                ))
            })?;
            for row in rows {
                let (pk, rec) = row?;
                if cells_by_pk.insert(pk, rec).is_none() {
                    in_scope_pks.push(pk);
                }
            }
        }
        if in_scope_pks.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }

        let in_scope_pk_set: HashSet<i64> = in_scope_pks.iter().copied().collect();
        let mut edges_by_id: BTreeMap<String, AuditEdgeRecord> = BTreeMap::new();
        let mut peer_pks: BTreeSet<i64> = BTreeSet::new();

        // Outgoing edges from in-scope cells (`idx_hg_inc_from`).
        for chunk in in_scope_pks.chunks(SQL_IN_CHUNK) {
            let ph = (0..chunk.len())
                .map(|i| format!("?{}", i + 2))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT i.inc_id, i.from_pk, i.to_pk, cf.cell_id, ct.cell_id, i.relation_type, COALESCE(i.confidence, 1.0)
                 FROM hg_incidences i
                 JOIN hg_cells cf ON cf.cell_pk = i.from_pk
                 JOIN hg_cells ct ON ct.cell_pk = i.to_pk
                 WHERE i.space_pk = ?1 AND i.from_pk IN ({ph})
                   AND i.relation_type IN ('calls', 'possible_calls')"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut args: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(1 + chunk.len());
            args.push(&sp_pk);
            for pk in chunk {
                args.push(pk);
            }
            let rows = stmt.query_map(args.as_slice(), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, f64>(6)?,
                ))
            })?;
            for row in rows {
                let (inc_id, _from_pk, to_pk, from_id, to_id, relation_type, confidence) = row?;
                if mode == CycleScopeMode::ClosedSubgraph && !in_scope_pk_set.contains(&to_pk) {
                    continue;
                }
                if !in_scope_pk_set.contains(&to_pk) {
                    peer_pks.insert(to_pk);
                }
                edges_by_id
                    .entry(inc_id.clone())
                    .or_insert(AuditEdgeRecord {
                        inc_id,
                        from_id,
                        to_id,
                        relation_type,
                        confidence,
                    });
            }
        }

        // Incoming edges to in-scope cells (`idx_hg_inc_to`), needed only for Intersecting mode.
        if mode == CycleScopeMode::Intersecting {
            for chunk in in_scope_pks.chunks(SQL_IN_CHUNK) {
                let ph = (0..chunk.len())
                    .map(|i| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "SELECT i.inc_id, i.from_pk, cf.cell_id, ct.cell_id, i.relation_type, COALESCE(i.confidence, 1.0)
                     FROM hg_incidences i
                     JOIN hg_cells cf ON cf.cell_pk = i.from_pk
                     JOIN hg_cells ct ON ct.cell_pk = i.to_pk
                     WHERE i.space_pk = ?1 AND i.to_pk IN ({ph})
                       AND i.relation_type IN ('calls', 'possible_calls')"
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut args: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(1 + chunk.len());
                args.push(&sp_pk);
                for pk in chunk {
                    args.push(pk);
                }
                let rows = stmt.query_map(args.as_slice(), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, f64>(5)?,
                    ))
                })?;
                for row in rows {
                    let (inc_id, from_pk, from_id, to_id, relation_type, confidence) = row?;
                    if !in_scope_pk_set.contains(&from_pk) {
                        peer_pks.insert(from_pk);
                    }
                    edges_by_id
                        .entry(inc_id.clone())
                        .or_insert(AuditEdgeRecord {
                            inc_id,
                            from_id,
                            to_id,
                            relation_type,
                            confidence,
                        });
                }
            }

            let peer_vec: Vec<i64> = peer_pks.into_iter().collect();
            for chunk in peer_vec.chunks(SQL_IN_CHUNK) {
                let ph = (0..chunk.len())
                    .map(|i| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "SELECT c.cell_pk, c.cell_id, c.cell_type, {CONTEXT_ID_EXPR}, {IS_UNRESOLVED_EXPR}, {IS_TEST_EXPR}, p.rel_path
                     FROM hg_cells c
                     LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
                     LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
                     WHERE c.space_pk = ?1
                       AND c.cell_pk IN ({ph})
                       AND NOT {IS_UNRESOLVED_EXPR}
                       AND c.cell_type NOT IN ('code.file', 'code.crate', 'spec.file')"
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut args: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(1 + chunk.len());
                args.push(&sp_pk);
                for pk in chunk {
                    args.push(pk);
                }
                let rows = stmt.query_map(args.as_slice(), |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        AuditCellRecord {
                            cell_id: row.get(1)?,
                            cell_type: row.get(2)?,
                            context_id: row.get(3)?,
                            is_unresolved: row.get::<_, i64>(4)? != 0,
                            is_test: row.get::<_, i64>(5)? != 0,
                            rel_path: row.get(6)?,
                        },
                    ))
                })?;
                for row in rows {
                    let (pk, rec) = row?;
                    cells_by_pk.entry(pk).or_insert(rec);
                }
            }
        }

        let mut cells: Vec<AuditCellRecord> = cells_by_pk.into_values().collect();
        cells.sort_by(|a, b| a.cell_id.cmp(&b.cell_id));
        let edges: Vec<AuditEdgeRecord> = edges_by_id.into_values().collect();
        Ok((cells, edges))
    }

    /// Loads cross-crate file `depends_on` evidences strictly for edges incident to
    /// `in_scope_files` (querying crate memberships only for files participating in
    /// those scoped edges), producing identical input to `DefaultScopedLayerOrderEngine`.
    pub(crate) fn load_scoped_crate_dep_evidences(
        &self,
        in_scope_files: &BTreeSet<String>,
        mode: CycleScopeMode,
    ) -> Result<Vec<CrateDepEvidence>> {
        if in_scope_files.is_empty() {
            return Ok(Vec::new());
        }
        let Some(sp_pk) = self.code_space_pk()? else {
            return Ok(Vec::new());
        };
        let conn = self.store.connection();

        let file_cell_ids: Vec<String> =
            in_scope_files.iter().map(|p| format!("file:{p}")).collect();
        let mut in_scope_file_pks: Vec<i64> = Vec::new();
        for chunk in file_cell_ids.chunks(SQL_IN_CHUNK) {
            let ph = (0..chunk.len())
                .map(|i| format!("?{}", i + 2))
                .collect::<Vec<_>>()
                .join(", ");
            let sql =
                format!("SELECT cell_pk FROM hg_cells WHERE space_pk = ?1 AND cell_id IN ({ph})");
            let mut stmt = conn.prepare(&sql)?;
            let mut args: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(1 + chunk.len());
            args.push(&sp_pk);
            for fid in chunk {
                args.push(fid);
            }
            let rows = stmt.query_map(args.as_slice(), |r| r.get::<_, i64>(0))?;
            for row in rows {
                in_scope_file_pks.push(row?);
            }
        }
        if in_scope_file_pks.is_empty() {
            return Ok(Vec::new());
        }

        let in_scope_pk_set: HashSet<i64> = in_scope_file_pks.iter().copied().collect();
        let mut raw_dep_edges: BTreeSet<(i64, i64, String, String)> = BTreeSet::new();
        let mut touched_file_pks: BTreeSet<i64> = BTreeSet::new();

        let mut collect_dir = |from_dir: bool| -> Result<()> {
            let col = if from_dir { "from_pk" } else { "to_pk" };
            for chunk in in_scope_file_pks.chunks(SQL_IN_CHUNK) {
                let ph = (0..chunk.len())
                    .map(|i| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "SELECT i.from_pk, i.to_pk, cf.cell_id, ct.cell_id
                     FROM hg_incidences i
                     JOIN hg_cells cf ON cf.cell_pk = i.from_pk
                     JOIN hg_cells ct ON ct.cell_pk = i.to_pk
                     WHERE i.space_pk = ?1 AND i.{col} IN ({ph}) AND i.relation_type = 'depends_on'"
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut args: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(1 + chunk.len());
                args.push(&sp_pk);
                for pk in chunk {
                    args.push(pk);
                }
                let rows = stmt.query_map(args.as_slice(), |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?;
                for row in rows {
                    let (fpk, tpk, fid, tid) = row?;
                    if !fid.starts_with("file:") || !tid.starts_with("file:") {
                        continue;
                    }
                    if mode == CycleScopeMode::ClosedSubgraph
                        && (!in_scope_pk_set.contains(&fpk) || !in_scope_pk_set.contains(&tpk))
                    {
                        continue;
                    }
                    touched_file_pks.insert(fpk);
                    touched_file_pks.insert(tpk);
                    raw_dep_edges.insert((fpk, tpk, fid, tid));
                }
            }
            Ok(())
        };

        collect_dir(true)?;
        if mode == CycleScopeMode::Intersecting {
            collect_dir(false)?;
        }
        if raw_dep_edges.is_empty() {
            return Ok(Vec::new());
        }

        // Look up crate membership ONLY for the files appearing in scoped `depends_on` edges.
        let touched_vec: Vec<i64> = touched_file_pks.into_iter().collect();
        let mut pk_to_crate: HashMap<i64, String> = HashMap::new();
        for chunk in touched_vec.chunks(SQL_IN_CHUNK) {
            let ph = (0..chunk.len())
                .map(|i| format!("?{}", i + 2))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT i.to_pk, cf.cell_id
                 FROM hg_incidences i
                 JOIN hg_cells cf ON cf.cell_pk = i.from_pk
                 WHERE i.space_pk = ?1 AND i.to_pk IN ({ph})
                   AND i.relation_type = 'contains'
                   AND cf.cell_type = 'code.crate'
                 ORDER BY cf.cell_id"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut args: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(1 + chunk.len());
            args.push(&sp_pk);
            for pk in chunk {
                args.push(pk);
            }
            let rows = stmt.query_map(args.as_slice(), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (file_pk, crate_id) = row?;
                pk_to_crate.insert(file_pk, crate_id);
            }
        }

        let mut evidences = Vec::new();
        for (fpk, tpk, fid, tid) in raw_dep_edges {
            let (Some(from_file), Some(to_file)) =
                (fid.strip_prefix("file:"), tid.strip_prefix("file:"))
            else {
                continue;
            };
            if let (Some(from_crate), Some(to_crate)) =
                (pk_to_crate.get(&fpk), pk_to_crate.get(&tpk))
            {
                if from_crate != to_crate {
                    evidences.push(CrateDepEvidence {
                        from_file: from_file.to_owned(),
                        to_file: to_file.to_owned(),
                        from_crate: from_crate.clone(),
                        to_crate: to_crate.clone(),
                    });
                }
            }
        }
        Ok(evidences)
    }
}

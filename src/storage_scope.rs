//! Scoped query snapshot loaders for [`CodeGraphDb`]: typed edge IDs,
//! crate-to-file memberships, and path-annotated audit snapshots.

use crate::error::Result;
use crate::storage::{CodeGraphDb, CONTEXT_ID_EXPR, IS_TEST_EXPR, IS_UNRESOLVED_EXPR};
use rusqlite::params;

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
}

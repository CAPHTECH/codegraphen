//! Transactional sync commit, materialized view registration, WAL compaction,
//! and sidecar metadata helpers for [`CodeGraphDb`].

use crate::error::Result;
use crate::model::SymbolPayload;
use crate::storage::{
    CodeGraphDb, IndexedFileRecord, DBSP_TEST_REACH_MAX_DEPTH, DBSP_TEST_REACH_MAX_VISITED,
    TEST_REACH_VIEW_ID,
};
use higher_graphen_core::Id;
use higher_graphen_structure::space::{Space, SpacePatch, SpacePatchReceipt};
use rusqlite::{params, OptionalExtension};
use std::collections::BTreeMap;
use std::path::Path;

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

impl CodeGraphDb {
    /// Returns true when `codegraphen:test_reach` is registered in `hg_mat_views`
    /// with `code.unresolved` excluded from target traversal.
    #[must_use]
    pub fn has_test_reach_view(&self, space_id: &Id) -> bool {
        self.store
            .connection()
            .query_row(
                "SELECT 1 FROM hg_mat_views v
                 JOIN hg_spaces s ON s.space_pk = v.space_pk
                 WHERE s.space_id = ?1 AND v.view_id = ?2
                   AND v.exclude_target_cell_types_json LIKE '%\"code.unresolved\"%'
                 LIMIT 1",
                params![space_id.as_str(), TEST_REACH_VIEW_ID],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    /// Registers `codegraphen:test_reach` (with `code.unresolved` excluded) on upgraded
    /// databases where `hg_mat_views` lacks it or predates Schema v6, dropping legacy `dbsp_test_reach`.
    pub fn ensure_test_reach_view(&mut self, space_id: &Id) -> Result<bool> {
        if self.has_test_reach_view(space_id) {
            return Ok(false);
        }
        let sp = space_id.clone();
        let inserted = self.store.with_transaction(|tx| {
            let exists: Option<i64> = tx
                .connection()
                .query_row(
                    "SELECT 1 FROM hg_mat_views v
                     JOIN hg_spaces s ON s.space_pk = v.space_pk
                     WHERE s.space_id = ?1 AND v.view_id = ?2
                       AND v.exclude_target_cell_types_json LIKE '%\"code.unresolved\"%'
                     LIMIT 1",
                    params![sp.as_str(), TEST_REACH_VIEW_ID],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|err| {
                    higher_graphen_core::CoreError::storage_failure(
                        "check_mat_view",
                        err.to_string(),
                    )
                })?;
            if exists.is_some() {
                return Ok(false);
            }
            let spec = test_reach_view_spec(&sp).map_err(|err| {
                higher_graphen_core::CoreError::storage_failure("test_reach_spec", err.to_string())
            })?;
            tx.register_materialized_reach_view(&spec)?;
            tx.connection()
                .execute_batch("DROP TABLE IF EXISTS dbsp_test_reach;")
                .map_err(|err| {
                    higher_graphen_core::CoreError::storage_failure(
                        "drop_legacy_dbsp_test_reach",
                        err.to_string(),
                    )
                })?;
            Ok(true)
        })?;
        Ok(inserted)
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
                tx.remove_materialized_reach_view(&space_id, TEST_REACH_VIEW_ID)?;
                tx.clear_space(&space_id)?;
                tx.connection()
                    .execute_batch(
                        "DELETE FROM symbol_payloads;
                         DELETE FROM indexed_files;
                         DELETE FROM mod_path_aliases;
                         DELETE FROM symbol_metrics;
                         DROP TABLE IF EXISTS dbsp_test_reach;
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
                }
                _ => {
                    refresh_symbol_metrics_sql(tx.connection(), &space_id).map_err(|err| {
                        higher_graphen_core::CoreError::storage_failure(
                            "symbol_metrics",
                            err.to_string(),
                        )
                    })?;
                }
            }

            let has_reach_view: Option<i64> = tx
                .connection()
                .query_row(
                    "SELECT 1 FROM hg_mat_views v
                     JOIN hg_spaces s ON s.space_pk = v.space_pk
                     WHERE s.space_id = ?1 AND v.view_id = ?2
                       AND v.exclude_target_cell_types_json LIKE '%\"code.unresolved\"%'
                     LIMIT 1",
                    params![space_id.as_str(), TEST_REACH_VIEW_ID],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|err| {
                    higher_graphen_core::CoreError::storage_failure(
                        "check_mat_view",
                        err.to_string(),
                    )
                })?;
            if has_reach_view.is_none() {
                let spec = test_reach_view_spec(&space_id).map_err(|err| {
                    higher_graphen_core::CoreError::storage_failure(
                        "test_reach_spec",
                        err.to_string(),
                    )
                })?;
                tx.register_materialized_reach_view(&spec)?;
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
        // Reclaim freed pages and truncate WAL non-blockingly so concurrent readers never stall (H6).
        let conn = self.store.connection();
        if commit.reset_all {
            try_nonblocking_vacuum(conn);
        } else {
            let freelist: i64 = conn
                .query_row("PRAGMA freelist_count;", [], |r| r.get(0))
                .unwrap_or(0);
            let pages: i64 = conn
                .query_row("PRAGMA page_count;", [], |r| r.get(0))
                .unwrap_or(0);
            if freelist >= 256 && freelist * 4 >= pages {
                try_nonblocking_vacuum(conn);
            }
        }
        try_nonblocking_wal_checkpoint(conn);
        Ok(receipt)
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

pub(crate) fn find_orphan_stubs(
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

pub(crate) fn apply_sidecar_updates(
    conn: &rusqlite::Connection,
    deleted_files: &[String],
    replace_payload_files: &[String],
    upserted_files: &[IndexedFileRecord],
    new_payloads: &[SymbolPayload],
    new_mod_path_aliases: &[(String, String, String)],
) -> rusqlite::Result<()> {
    if !deleted_files.is_empty() {
        let mut del_payload =
            conn.prepare_cached("DELETE FROM symbol_payloads WHERE rel_path = ?1")?;
        let mut del_file = conn.prepare_cached("DELETE FROM indexed_files WHERE rel_path = ?1")?;
        let mut del_alias =
            conn.prepare_cached("DELETE FROM mod_path_aliases WHERE declaring_file = ?1")?;
        for rel_path in deleted_files {
            del_payload.execute(params![rel_path])?;
            del_file.execute(params![rel_path])?;
            del_alias.execute(params![rel_path])?;
        }
    }
    if !replace_payload_files.is_empty() {
        let has_payloads: bool = conn
            .query_row("SELECT 1 FROM symbol_payloads LIMIT 1", [], |_| Ok(()))
            .optional()?
            .is_some();
        if has_payloads {
            let mut del_payload =
                conn.prepare_cached("DELETE FROM symbol_payloads WHERE rel_path = ?1")?;
            for rel_path in replace_payload_files {
                del_payload.execute(params![rel_path])?;
            }
        }
        let has_aliases: bool = conn
            .query_row("SELECT 1 FROM mod_path_aliases LIMIT 1", [], |_| Ok(()))
            .optional()?
            .is_some();
        if has_aliases {
            let mut del_alias =
                conn.prepare_cached("DELETE FROM mod_path_aliases WHERE declaring_file = ?1")?;
            for rel_path in replace_payload_files {
                del_alias.execute(params![rel_path])?;
            }
        }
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

/// Runs `PRAGMA wal_checkpoint(TRUNCATE)` with `busy_timeout = 0` so active readers
/// never stall `sync` for 15+ seconds (H6). Restores the previous `busy_timeout`.
pub(crate) fn try_nonblocking_wal_checkpoint(conn: &rusqlite::Connection) {
    let prev: i64 = conn
        .query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
        .unwrap_or(15_000);
    let _ = conn.execute_batch("PRAGMA busy_timeout = 0; PRAGMA wal_checkpoint(TRUNCATE);");
    let _ = conn.execute_batch(&format!("PRAGMA busy_timeout = {prev};"));
}

/// Runs `VACUUM` with `busy_timeout = 0` so concurrent readers never block `sync` (H6).
pub(crate) fn try_nonblocking_vacuum(conn: &rusqlite::Connection) {
    let prev: i64 = conn
        .query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
        .unwrap_or(15_000);
    let _ = conn.execute_batch("PRAGMA busy_timeout = 0; VACUUM;");
    let _ = conn.execute_batch(&format!("PRAGMA busy_timeout = {prev};"));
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

pub(crate) fn test_reach_view_spec(
    space_id: &Id,
) -> Result<higher_graphen_store_sqlite::MaterializedReachSpec> {
    Ok(higher_graphen_store_sqlite::MaterializedReachSpec::new(
        TEST_REACH_VIEW_ID,
        space_id.clone(),
        DBSP_TEST_REACH_MAX_DEPTH,
    )
    .with_relation_types(vec!["calls".to_owned(), "possible_calls".to_owned()])
    .with_priority_relation_types(vec!["calls".to_owned()])
    .with_source_context(Id::new("context:test")?)
    .with_source_cell_types(vec!["code.function".to_owned(), "code.method".to_owned()])
    .with_excluded_target_contexts(vec![Id::new("context:test")?])
    .with_excluded_target_cell_types(vec!["code.unresolved".to_owned()])
    .with_max_visited_per_source(DBSP_TEST_REACH_MAX_VISITED))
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
        "_test.exs",
    ];
    test_suffixes.iter().any(|s| basename.ends_with(s))
}

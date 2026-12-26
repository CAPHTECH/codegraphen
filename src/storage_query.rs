//! Cell search, target/selector resolution, neighborhood loading,
//! and integer-keyed bidirectional BFS path queries for [`CodeGraphDb`].

use crate::error::{CodeGraphenError, Result};
use crate::model::{HopNode, RelationEdge, SearchHit};
use crate::storage::{
    is_test_rel_path, CodeGraphDb, CONTEXT_ID_EXPR, IS_TEST_EXPR, IS_UNRESOLVED_EXPR,
};
use rusqlite::params;
use std::collections::BTreeMap;

impl CodeGraphDb {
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
        if let Some(crate_name) = trimmed.strip_prefix("crate:") {
            let Some(sp_pk) = self.code_space_pk()? else {
                return Ok(Vec::new());
            };
            let crate_id = format!("crate:{crate_name}");
            let mut stmt = self.store.connection().prepare(
                "SELECT DISTINCT p.cell_id FROM hg_incidences i_cf
                 JOIN hg_cells c_crate ON c_crate.cell_pk = i_cf.from_pk
                 JOIN hg_cells c_file ON c_file.cell_pk = i_cf.to_pk
                 JOIN symbol_payloads p ON ('file:' || p.rel_path) = c_file.cell_id
                 WHERE i_cf.space_pk = ?1 AND (c_crate.cell_id = ?2 OR c_crate.label = ?3)
                   AND i_cf.relation_type = 'contains' AND p.kind IN ('function', 'method', 'static', 'const')
                   AND p.is_test = 0 AND p.rel_path NOT LIKE 'tests/%' AND p.rel_path NOT LIKE '%/tests/%'
                 ORDER BY p.cell_id",
            )?;
            let mut found = stmt
                .query_map(params![sp_pk, crate_id, crate_name], |r| {
                    r.get::<_, String>(0)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if found.is_empty() {
                if let Ok(Some(root)) = self.store.get_meta("repo_root") {
                    let norm = crate::federation_manifest::norm_crate_ident(crate_name);
                    let map = crate::federation_manifest::discover_upstream_crate_map(
                        std::path::Path::new(&root),
                    );
                    if let Some((pref, _)) = map
                        .iter()
                        .find(|(_, pkg)| crate::federation_manifest::norm_crate_ident(pkg) == norm)
                    {
                        let lp = if pref.is_empty() {
                            "%".to_owned()
                        } else {
                            format!("{pref}/%")
                        };
                        let mut s2 = self.store.connection().prepare(
                            "SELECT DISTINCT cell_id FROM symbol_payloads
                             WHERE rel_path LIKE ?1 AND kind IN ('function', 'method', 'static', 'const')
                               AND is_test = 0 AND rel_path NOT LIKE 'tests/%' AND rel_path NOT LIKE '%/tests/%'
                             ORDER BY cell_id",
                        )?;
                        found = s2
                            .query_map(params![lp], |r| r.get::<_, String>(0))?
                            .collect::<rusqlite::Result<Vec<_>>>()?;
                    }
                }
            }
            return Ok(found);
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

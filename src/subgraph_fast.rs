//! Fast dense-indexed local subgraph analytics and bounded reverse call graph
//! loaders avoiding `SqliteSpaceStore::get_space` full-space scans and
//! quadratic `BTreeMap` cloning in `impact` and `diff-impact`.

use crate::error::Result;
use crate::hg_advanced::ReverseCallGraph;
use crate::model::HopNode;
use crate::storage::{CodeGraphDb, IS_TEST_EXPR, IS_UNRESOLVED_EXPR};
use crate::storage_fast::in_placeholders;
use higher_graphen_core::Id;
use rusqlite::{params, ToSql};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

const SQL_IN_CHUNK: usize = 400;

/// Dominator and boundary summary for `impact --summary`.
#[derive(Clone, Debug, Default)]
pub(crate) struct ImpactSubgraphSummary {
    /// `(dominator_cell_id, dominated_count)` sorted identically to `analyze_subgraph_in`.
    pub dominator_candidates: Vec<(String, usize)>,
    /// Boundary cell IDs sorted identically to `analyze_subgraph_in`.
    pub boundary_cell_ids: Vec<String>,
}

/// Articulation point and bridge summary for `diff-impact` ($O(V + E)$ Tarjan DFS).
#[derive(Clone, Debug, Default)]
pub(crate) struct DiffSubgraphSummary {
    /// Cut-vertex cell IDs in deterministic lexicographical order.
    pub articulation_cell_ids: Vec<String>,
    /// Count of bridge incidences in the induced undirected multigraph.
    pub bridge_count: usize,
}

struct ExpandedSubgraph {
    idx_to_id: Vec<String>,
    is_preferred: Vec<bool>,
    induced_edges: Vec<Vec<(usize, String)>>,
    boundary_indices: Vec<usize>,
}

/// Computes dominator candidates and boundary cells over the bounded incoming
/// `calls` subgraph around `seed_cell_id`.
pub(crate) fn analyze_impact_subgraph(
    db: &CodeGraphDb,
    space_id: &Id,
    seed_cell_id: &str,
    max_depth: usize,
    max_cells: usize,
) -> Result<ImpactSubgraphSummary> {
    let Some(exp) = expand_bounded_calls_subgraph(
        db,
        space_id,
        &[seed_cell_id.to_owned()],
        max_depth,
        max_cells,
    )?
    else {
        return Ok(ImpactSubgraphSummary::default());
    };
    let n = exp.idx_to_id.len();
    if n == 0 {
        return Ok(ImpactSubgraphSummary::default());
    }
    let adj: Vec<Vec<usize>> = exp
        .induced_edges
        .iter()
        .map(|edges| {
            let mut dsts: Vec<usize> = edges.iter().map(|(v, _)| *v).collect();
            dsts.sort_unstable();
            dsts.dedup();
            dsts
        })
        .collect();
    let baseline = reachable_mask(&adj, 0, None);
    let base_count = baseline.iter().filter(|&&b| b).count();
    let mut doms = Vec::new();
    for (cand, &in_base) in baseline.iter().enumerate().skip(1) {
        if !in_base {
            continue;
        }
        let without = reachable_mask(&adj, 0, Some(cand))
            .into_iter()
            .filter(|&b| b)
            .count();
        let dominated = base_count.saturating_sub(without).saturating_sub(1);
        if dominated > 0 {
            doms.push((cand, dominated));
        }
    }
    doms.sort_by(|&(li, ld), &(ri, rd)| {
        exp.is_preferred[ri]
            .cmp(&exp.is_preferred[li])
            .then_with(|| rd.cmp(&ld))
            .then_with(|| exp.idx_to_id[li].cmp(&exp.idx_to_id[ri]))
    });
    let mut bnd = exp.boundary_indices;
    bnd.sort_by(|&li, &ri| {
        exp.is_preferred[ri]
            .cmp(&exp.is_preferred[li])
            .then_with(|| exp.idx_to_id[li].cmp(&exp.idx_to_id[ri]))
    });
    Ok(ImpactSubgraphSummary {
        dominator_candidates: doms
            .into_iter()
            .map(|(i, d)| (exp.idx_to_id[i].clone(), d))
            .collect(),
        boundary_cell_ids: bnd.into_iter().map(|i| exp.idx_to_id[i].clone()).collect(),
    })
}

/// Computes articulation points and bridge count over the bounded incoming
/// `calls` subgraph around `seed_cell_ids` using dense `0..n` bit-exact
/// connected-component checks (100% parity with `analyze_subgraph_in`).
pub(crate) fn analyze_diff_subgraph(
    db: &CodeGraphDb,
    space_id: &Id,
    seed_cell_ids: &[String],
    max_depth: usize,
    max_cells: usize,
) -> Result<DiffSubgraphSummary> {
    let Some(exp) =
        expand_bounded_calls_subgraph(db, space_id, seed_cell_ids, max_depth, max_cells)?
    else {
        return Ok(DiffSubgraphSummary::default());
    };
    let (art_ids, bridge_count) =
        dense_articulation_and_bridges(&exp.idx_to_id, &exp.induced_edges);
    Ok(DiffSubgraphSummary {
        articulation_cell_ids: art_ids,
        bridge_count,
    })
}

fn reachable_mask(adj: &[Vec<usize>], start: usize, skip: Option<usize>) -> Vec<bool> {
    let mut seen = vec![false; adj.len()];
    if skip == Some(start) || start >= adj.len() {
        return seen;
    }
    seen[start] = true;
    let mut stack = vec![start];
    while let Some(u) = stack.pop() {
        for &v in &adj[u] {
            if Some(v) != skip && !seen[v] {
                seen[v] = true;
                stack.push(v);
            }
        }
    }
    seen
}

/// Computes articulation vertices and bridge incidence count matching
/// `higher_graphen_structure::space::analyze_subgraph_in` bit-for-bit over
/// lexicographically ordered dense `0..n` arrays (zero `BTreeMap` cloning).
fn dense_articulation_and_bridges(
    idx_to_id: &[String],
    directed_edges: &[Vec<(usize, String)>],
) -> (Vec<String>, usize) {
    let n = idx_to_id.len();
    if n == 0 {
        return (Vec::new(), 0);
    }

    // Remap vertices into lexicographical `cell_id` order (`0..n`).
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| idx_to_id[a].cmp(&idx_to_id[b]));
    let mut old_to_lex = vec![0usize; n];
    for (lex, &old) in order.iter().enumerate() {
        old_to_lex[old] = lex;
    }

    let mut inc_to_eid: HashMap<&str, usize> = HashMap::new();
    let mut adj: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n];
    let mut pair_counts: HashMap<(usize, usize), usize> = HashMap::new();
    let mut eid_endpoints: Vec<(usize, usize)> = Vec::new();
    for (old_u, edges) in directed_edges.iter().enumerate() {
        let u = old_to_lex[old_u];
        for (old_v, inc_id) in edges {
            let v = old_to_lex[*old_v];
            let eid = *inc_to_eid.entry(inc_id.as_str()).or_insert_with(|| {
                let id = eid_endpoints.len();
                eid_endpoints.push((u, v));
                id
            });
            adj[u].push((v, eid));
            *pair_counts.entry((u, v)).or_insert(0) += 1;
        }
    }
    let (mut remaining, mut stack) = (vec![true; n], Vec::with_capacity(n));
    let mut cc = |sv, se| count_directed_components(&adj, sv, se, &mut remaining, &mut stack);
    let baseline = cc(None, None);
    let art_ids = order
        .iter()
        .enumerate()
        .filter(|&(lex_v, _)| cc(Some(lex_v), None) > baseline)
        .map(|(_, &old_v)| idx_to_id[old_v].clone())
        .collect();
    let bridge_count = eid_endpoints
        .iter()
        .enumerate()
        .filter(|&(eid, &(u, v))| {
            u != v
                && pair_counts.get(&(u, v)).copied().unwrap_or(0) <= 1
                && cc(None, Some(eid)) > baseline
        })
        .count();
    (art_ids, bridge_count)
}

fn count_directed_components(
    adj: &[Vec<(usize, usize)>],
    skip_v: Option<usize>,
    skip_eid: Option<usize>,
    remaining: &mut [bool],
    stack: &mut Vec<usize>,
) -> usize {
    remaining.fill(true);
    if let Some(sv) = skip_v {
        remaining[sv] = false;
    }
    let mut count = 0usize;
    for start in 0..adj.len() {
        if !remaining[start] {
            continue;
        }
        count += 1;
        remaining[start] = false;
        stack.clear();
        stack.push(start);
        while let Some(u) = stack.pop() {
            for &(v, eid) in &adj[u] {
                if Some(eid) != skip_eid && remaining[v] {
                    remaining[v] = false;
                    stack.push(v);
                }
            }
        }
    }
    count
}

fn expand_bounded_calls_subgraph(
    db: &CodeGraphDb,
    space_id: &Id,
    seed_cell_ids: &[String],
    max_depth: usize,
    max_cells: usize,
) -> Result<Option<ExpandedSubgraph>> {
    if seed_cell_ids.is_empty() || max_cells == 0 {
        return Ok(None);
    }
    let Some(sp_pk) = db.space_pk_by_str(space_id.as_str())? else {
        return Ok(None);
    };
    let conn = db.space_store().connection();
    let has_undir: i64 = conn
        .query_row(
            "SELECT has_undirected FROM hg_spaces WHERE space_pk = ?1",
            params![sp_pk],
            |r| r.get(0),
        )
        .unwrap_or(0);

    let mut seed_meta: HashMap<String, (i64, bool)> = HashMap::new();
    for chunk in seed_cell_ids.chunks(SQL_IN_CHUNK) {
        let ph = in_placeholders(2, chunk.len());
        let sql = format!(
            "SELECT c.cell_id, c.cell_pk,
                    EXISTS (SELECT 1 FROM hg_cell_contexts cc WHERE cc.cell_pk = c.cell_pk AND cc.context_id = 'context:code')
             FROM hg_cells c WHERE c.space_pk = ?1 AND c.cell_id IN ({ph})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut args: Vec<&dyn ToSql> = Vec::with_capacity(1 + chunk.len());
        args.push(&sp_pk);
        args.extend(chunk.iter().map(|s| s as &dyn ToSql));
        for row in stmt.query_map(args.as_slice(), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)? != 0,
            ))
        })? {
            let (cid, pk, pref) = row?;
            seed_meta.insert(cid, (pk, pref));
        }
    }

    let mut id_to_idx: HashMap<String, usize> = HashMap::new();
    let mut idx_to_id: Vec<String> = Vec::new();
    let mut idx_to_pk: Vec<i64> = Vec::new();
    let mut is_preferred: Vec<bool> = Vec::new();
    let mut level_nodes: Vec<usize> = Vec::new();
    for sid in seed_cell_ids {
        if idx_to_id.len() >= max_cells || id_to_idx.contains_key(sid) {
            continue;
        }
        if let Some(&(pk, pref)) = seed_meta.get(sid) {
            let idx = idx_to_id.len();
            id_to_idx.insert(sid.clone(), idx);
            idx_to_id.push(sid.clone());
            idx_to_pk.push(pk);
            is_preferred.push(pref);
            level_nodes.push(idx);
        }
    }
    if idx_to_id.is_empty() {
        return Ok(None);
    }

    let mut raw_edges: Vec<Vec<(String, String)>> = Vec::new();
    let mut frontier: BTreeSet<usize> = BTreeSet::new();
    for depth in 0..=max_depth {
        if level_nodes.is_empty() {
            break;
        }
        let pks: Vec<i64> = level_nodes.iter().map(|&i| idx_to_pk[i]).collect();
        let mut by_to: HashMap<i64, Vec<(String, i64, String, bool)>> = HashMap::new();
        for chunk in pks.chunks(SQL_IN_CHUNK) {
            let ph = in_placeholders(2, chunk.len());
            let pref_expr = "EXISTS (SELECT 1 FROM hg_cell_contexts cc WHERE cc.cell_pk = cf.cell_pk AND cc.context_id = 'context:code')";
            let sql = if has_undir == 0 {
                format!(
                    "SELECT i.to_pk, cf.cell_id, cf.cell_pk, i.inc_id, {pref_expr}
                     FROM hg_incidences i JOIN hg_cells cf ON cf.cell_pk = i.from_pk
                     WHERE i.space_pk = ?1 AND i.to_pk IN ({ph}) AND i.relation_type = 'calls'
                       AND cf.cell_type != 'code.unresolved'"
                )
            } else {
                format!(
                    "SELECT i.to_pk, cf.cell_id, cf.cell_pk, i.inc_id, {pref_expr}
                     FROM hg_incidences i JOIN hg_cells cf ON cf.cell_pk = i.from_pk
                     WHERE i.space_pk = ?1 AND i.to_pk IN ({ph}) AND i.relation_type = 'calls'
                       AND cf.cell_type != 'code.unresolved'
                     UNION
                     SELECT i.from_pk, cf.cell_id, cf.cell_pk, i.inc_id, {pref_expr}
                     FROM hg_incidences i JOIN hg_cells cf ON cf.cell_pk = i.to_pk
                     WHERE i.space_pk = ?1 AND i.from_pk IN ({ph}) AND i.relation_type = 'calls'
                       AND i.orientation = 'undirected' AND cf.cell_type != 'code.unresolved'"
                )
            };
            let mut stmt = conn.prepare(&sql)?;
            let mut args: Vec<&dyn ToSql> = Vec::with_capacity(1 + chunk.len());
            args.push(&sp_pk);
            args.extend(chunk.iter().map(|p| p as &dyn ToSql));
            for row in stmt.query_map(args.as_slice(), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)? != 0,
                ))
            })? {
                let (to_pk, cid, cpk, inc_id, pref) = row?;
                by_to
                    .entry(to_pk)
                    .or_default()
                    .push((cid, cpk, inc_id, pref));
            }
        }
        let mut next_level = Vec::new();
        for &u_idx in &level_nodes {
            if raw_edges.len() <= u_idx {
                raw_edges.resize_with(u_idx + 1, Vec::new);
            }
            let mut nbrs = by_to.remove(&idx_to_pk[u_idx]).unwrap_or_default();
            nbrs.sort_by(|a, b| {
                b.3.cmp(&a.3)
                    .then_with(|| a.0.cmp(&b.0))
                    .then_with(|| a.2.cmp(&b.2))
            });
            nbrs.dedup_by(|a, b| a.0 == b.0 && a.2 == b.2);
            let mut hit_cap = false;
            let mut u_raw = Vec::with_capacity(nbrs.len());
            for (cid, cpk, inc_id, pref) in nbrs {
                if !id_to_idx.contains_key(&cid) {
                    if depth >= max_depth || idx_to_id.len() >= max_cells {
                        hit_cap = true;
                    } else {
                        let v_idx = idx_to_id.len();
                        id_to_idx.insert(cid.clone(), v_idx);
                        idx_to_id.push(cid.clone());
                        idx_to_pk.push(cpk);
                        is_preferred.push(pref);
                        next_level.push(v_idx);
                    }
                }
                u_raw.push((cid, inc_id));
            }
            if hit_cap {
                frontier.insert(u_idx);
            }
            raw_edges[u_idx] = u_raw;
        }
        level_nodes = next_level;
    }

    let n = idx_to_id.len();
    raw_edges.resize_with(n, Vec::new);
    let mut induced_edges = vec![Vec::new(); n];
    for (u_idx, edges) in raw_edges.into_iter().enumerate() {
        for (cid, inc_id) in edges {
            if let Some(&v_idx) = id_to_idx.get(&cid) {
                induced_edges[u_idx].push((v_idx, inc_id));
            } else {
                frontier.insert(u_idx);
            }
        }
    }
    Ok(Some(ExpandedSubgraph {
        idx_to_id,
        is_preferred,
        induced_edges,
        boundary_indices: frontier.into_iter().collect(),
    }))
}

/// Expands both production-only and all reverse `calls` callers up to `max_depth`
/// in a single batched level-by-level SQL pass.
pub(crate) fn expand_impact_callers(
    db: &CodeGraphDb,
    root_id: &str,
    max_depth: usize,
) -> Result<(Vec<HopNode>, Vec<HopNode>)> {
    let (Some(sp_pk), Some(root_pk)) = (db.code_space_pk()?, db.cell_pk_by_str(root_id)?) else {
        return Ok((Vec::new(), Vec::new()));
    };
    if max_depth == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    let conn = db.space_store().connection();
    let mut visited_prod = BTreeSet::from([root_id.to_owned()]);
    let mut visited_all = BTreeSet::from([root_id.to_owned()]);
    let (mut prod_frontier, mut all_frontier) = (vec![root_pk], vec![root_pk]);
    let (mut prod_res, mut all_res) = (Vec::new(), Vec::new());

    for depth in 1..=max_depth {
        let mut q_pks: Vec<i64> = prod_frontier.iter().chain(&all_frontier).copied().collect();
        q_pks.sort_unstable();
        q_pks.dedup();
        if q_pks.is_empty() {
            break;
        }
        let mut by_to: HashMap<i64, Vec<(i64, HopNode, bool)>> = HashMap::new();
        for chunk in q_pks.chunks(SQL_IN_CHUNK) {
            let ph = in_placeholders(2, chunk.len());
            let sql = format!(
                "SELECT i.to_pk, c.cell_pk, c.cell_id, COALESCE(p.kind, 'unresolved'),
                        COALESCE(c.label, c.cell_id), p.rel_path, p.start_line, p.end_line, {IS_TEST_EXPR}
                 FROM hg_incidences i
                 JOIN hg_cells c ON c.cell_pk = i.from_pk
                 LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
                 LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
                 WHERE i.space_pk = ?1 AND i.to_pk IN ({ph}) AND i.relation_type = 'calls'
                   AND NOT {IS_UNRESOLVED_EXPR}"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut args: Vec<&dyn ToSql> = Vec::with_capacity(1 + chunk.len());
            args.push(&sp_pk);
            args.extend(chunk.iter().map(|p| p as &dyn ToSql));
            for row in stmt.query_map(args.as_slice(), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    HopNode {
                        id: r.get(2)?,
                        kind: r.get(3)?,
                        label: r.get(4)?,
                        rel_path: r.get(5)?,
                        start_line: r.get::<_, Option<i64>>(6)?.map(|v| v.max(0) as usize),
                        end_line: r.get::<_, Option<i64>>(7)?.map(|v| v.max(0) as usize),
                        depth,
                        via_relation: "calls".to_owned(),
                        unresolved: false,
                    },
                    r.get::<_, i64>(8)? != 0,
                ))
            })? {
                let (to_pk, cpk, node, is_test) = row?;
                by_to.entry(to_pk).or_default().push((cpk, node, is_test));
            }
        }
        for list in by_to.values_mut() {
            list.sort_by(|a, b| a.1.label.cmp(&b.1.label).then_with(|| a.1.id.cmp(&b.1.id)));
        }
        let mut next_prod = Vec::new();
        for &pk in &prod_frontier {
            for (cpk, node, is_test) in by_to.get(&pk).into_iter().flatten() {
                if !*is_test && visited_prod.insert(node.id.clone()) {
                    next_prod.push(*cpk);
                    prod_res.push(node.clone());
                }
            }
        }
        let mut next_all = Vec::new();
        for &pk in &all_frontier {
            for (cpk, node, _) in by_to.get(&pk).into_iter().flatten() {
                if visited_all.insert(node.id.clone()) {
                    next_all.push(*cpk);
                    all_res.push(node.clone());
                }
            }
        }
        prod_frontier = next_prod;
        all_frontier = next_all;
    }
    let sort_fn = |a: &HopNode, b: &HopNode| {
        a.depth
            .cmp(&b.depth)
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.id.cmp(&b.id))
    };
    prod_res.sort_by(sort_fn);
    all_res.sort_by(sort_fn);
    Ok((prod_res, all_res))
}

/// Loads a bounded local [`ReverseCallGraph`] covering only the reverse neighborhood
/// of `target_ids` up to `max_depth.max(2)` hops and `max_nodes` vertices.
pub(crate) fn load_bounded_reverse_call_graph(
    db: &CodeGraphDb,
    target_ids: &[String],
    max_depth: usize,
    max_nodes: usize,
) -> Result<ReverseCallGraph> {
    let empty = || ReverseCallGraph {
        rev_calls: HashMap::new(),
        rev_with_impl: HashMap::new(),
        implements_outgoing: HashMap::new(),
    };
    let Some(sp_pk) = db.code_space_pk()? else {
        return Ok(empty());
    };
    if target_ids.is_empty() || max_nodes == 0 {
        return Ok(empty());
    }
    let conn = db.space_store().connection();
    let mut visited: HashSet<String> = HashSet::new();
    let mut frontier: Vec<(i64, String)> = Vec::new();
    for tid in target_ids {
        if let Some(pk) = db.cell_pk_by_str(tid)? {
            if visited.insert(tid.clone()) {
                frontier.push((pk, tid.clone()));
            }
        }
    }
    let mut calls_raw: HashMap<String, HashMap<String, bool>> = HashMap::new();
    let mut impl_raw: HashMap<String, HashMap<String, bool>> = HashMap::new();
    let mut impl_out: HashMap<String, Vec<String>> = HashMap::new();
    let mut fetched_impl: HashSet<i64> = HashSet::new();

    let load_impl_out = |pks: &[i64],
                         impl_out: &mut HashMap<String, Vec<String>>|
     -> Result<Vec<i64>> {
        let mut tm_pks = Vec::new();
        for chunk in pks.chunks(SQL_IN_CHUNK) {
            let ph = in_placeholders(2, chunk.len());
            let sql = format!(
                "SELECT cf.cell_id, ct.cell_pk, ct.cell_id FROM hg_incidences i
                 JOIN hg_cells cf ON cf.cell_pk = i.from_pk JOIN hg_cells ct ON ct.cell_pk = i.to_pk
                 WHERE i.space_pk = ?1 AND i.from_pk IN ({ph}) AND i.relation_type = 'implements_method'"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut args: Vec<&dyn ToSql> = Vec::with_capacity(1 + chunk.len());
            args.push(&sp_pk);
            args.extend(chunk.iter().map(|p| p as &dyn ToSql));
            for row in stmt.query_map(args.as_slice(), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })? {
                let (fid, tpk, tid) = row?;
                if !fid.starts_with("unresolved:") && !tid.starts_with("unresolved:") && fid != tid
                {
                    impl_out.entry(fid).or_default().push(tid);
                    tm_pks.push(tpk);
                }
            }
        }
        Ok(tm_pks)
    };

    for _ in 0..max_depth.max(2) {
        if frontier.is_empty() {
            break;
        }
        let q_impl: Vec<i64> = frontier
            .iter()
            .map(|(pk, _)| *pk)
            .filter(|pk| fetched_impl.insert(*pk))
            .collect();
        let tm_pks = load_impl_out(&q_impl, &mut impl_out)?;
        let mut to_pks: Vec<i64> = frontier.iter().map(|(pk, _)| *pk).chain(tm_pks).collect();
        to_pks.sort_unstable();
        to_pks.dedup();
        let mut incoming: BTreeMap<String, Vec<(String, i64, bool)>> = BTreeMap::new();
        for chunk in to_pks.chunks(SQL_IN_CHUNK) {
            let ph = in_placeholders(2, chunk.len());
            let sql = format!(
                "SELECT cf.cell_pk, cf.cell_id, ct.cell_id, i.relation_type
                 FROM hg_incidences i JOIN hg_cells cf ON cf.cell_pk = i.from_pk JOIN hg_cells ct ON ct.cell_pk = i.to_pk
                 WHERE i.space_pk = ?1 AND i.to_pk IN ({ph})
                   AND i.relation_type IN ('calls', 'possible_calls', 'references', 'implements_method')"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut args: Vec<&dyn ToSql> = Vec::with_capacity(1 + chunk.len());
            args.push(&sp_pk);
            args.extend(chunk.iter().map(|p| p as &dyn ToSql));
            for row in stmt.query_map(args.as_slice(), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })? {
                let (fpk, fid, tid, rel) = row?;
                if fid.starts_with("unresolved:") || tid.starts_with("unresolved:") || fid == tid {
                    continue;
                }
                if rel == "implements_method" {
                    impl_out.entry(fid.clone()).or_default().push(tid.clone());
                    impl_raw
                        .entry(tid.clone())
                        .or_default()
                        .entry(fid.clone())
                        .or_insert(false);
                    incoming.entry(tid).or_default().push((fid, fpk, false));
                } else {
                    let is_def = rel == "calls";
                    calls_raw
                        .entry(tid.clone())
                        .or_default()
                        .entry(fid.clone())
                        .and_modify(|d| *d = *d || is_def)
                        .or_insert(is_def);
                    impl_raw
                        .entry(tid.clone())
                        .or_default()
                        .entry(fid.clone())
                        .and_modify(|d| *d = *d || is_def)
                        .or_insert(is_def);
                    incoming.entry(tid).or_default().push((fid, fpk, is_def));
                }
            }
        }
        let mut next_frontier = Vec::new();
        for (_, cur_id) in &frontier {
            let mut cands = incoming.get(cur_id).cloned().unwrap_or_default();
            for tm in impl_out.get(cur_id).into_iter().flatten() {
                for (cid, cpk, _) in incoming.get(tm).into_iter().flatten() {
                    if cid != cur_id {
                        cands.push((cid.clone(), *cpk, false));
                    }
                }
            }
            cands.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
            cands.dedup_by(|a, b| a.0 == b.0 && a.2 == b.2);
            for (cid, cpk, _) in cands {
                if visited.len() >= max_nodes {
                    break;
                }
                if visited.insert(cid.clone()) {
                    next_frontier.push((cpk, cid));
                }
            }
        }
        frontier = next_frontier;
    }
    let rem_impl: Vec<i64> = frontier
        .iter()
        .map(|(pk, _)| *pk)
        .filter(|pk| fetched_impl.insert(*pk))
        .collect();
    let _ = load_impl_out(&rem_impl, &mut impl_out)?;

    let finalize = |raw: HashMap<String, HashMap<String, bool>>| {
        raw.into_iter()
            .map(|(k, map)| {
                let mut list: Vec<(String, bool)> = map.into_iter().collect();
                list.sort_by(|a, b| a.0.cmp(&b.0));
                (k, list)
            })
            .collect()
    };
    for list in impl_out.values_mut() {
        list.sort();
        list.dedup();
    }
    Ok(ReverseCallGraph {
        rev_calls: finalize(calls_raw),
        rev_with_impl: finalize(impl_raw),
        implements_outgoing: impl_out,
    })
}

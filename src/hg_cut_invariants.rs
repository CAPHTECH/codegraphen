//! Bounded s-t cuts, architecture invariants, and spec correspondence.

use crate::config::InvariantRuleConfig;
use crate::error::Result;
use crate::hg_advanced::load_call_site_line;
use crate::hg_min_tests::build_soundness_certificate;
use crate::model::{CandidateCaller, CorrespondenceFinding, CutReport, InvariantViolation};
use crate::scope_impl::DefaultScopedCycleEngine;
use crate::scope_spec::{CycleScopeMode, GraphEdge, ScopedCycleEngine, ScopedCycleInput};
use crate::storage::CodeGraphDb;
use higher_graphen_core::{Id, ParticipantRef};
use higher_graphen_reasoning::correspondence::{
    derive_correspondence_candidates, CorrespondenceDetectionInput, CorrespondenceScope,
    CorrespondenceSubject, InvariantSatisfaction, InvariantState, TypedRelation,
};
use higher_graphen_reasoning::model_checking::{
    AlwaysBeforeQuery, ModelChecker, ModelCheckingOptions, ModelCheckingQuery, SafetyStatus,
    TemporalCheckStatus,
};
use higher_graphen_structure::space::{
    analyze_subgraph_in, find_simple_cycles_in, reachable_in, CycleSearchOptions, GraphPath,
    ReachabilityQuery, SubgraphAnalyticsInput, TraversalDirection, TraversalOptions,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const CUT_MAX_CELLS: usize = 64;
const CUT_MAX_DEPTH: usize = 8;

/// Evaluates `.codegraphen.toml` `[[invariants]]` rules using HigherGraphen's
/// `ModelChecker` and scoped graph/cycle search (defaulting to
/// [`CycleScopeMode::Intersecting`] when `focus_ids` is supplied).
pub fn evaluate_repo_invariants(
    db: &CodeGraphDb,
    space_id: &Id,
    rules: &[InvariantRuleConfig],
    focus_ids: Option<&BTreeSet<String>>,
) -> Result<Vec<InvariantViolation>> {
    evaluate_repo_invariants_with_scope_mode(
        db,
        space_id,
        rules,
        focus_ids,
        CycleScopeMode::Intersecting,
    )
}

/// Evaluates `.codegraphen.toml` `[[invariants]]` rules while honoring both
/// optional path/change focus (`focus_ids`) and [`CycleScopeMode`].
///
/// When `focus_ids` is `Some`:
/// - `forbidden` and `always_before` search directly for a qualifying witness
///   instead of filtering a single repo-wide counterexample, and restrict
///   traversal strictly to the induced subgraph in [`CycleScopeMode::ClosedSubgraph`].
/// - `acyclic` applies both rule `scope` and `focus_ids` predicates during
///   enumeration without fixed-budget truncation from unrelated cycles, and
///   restricts cycle traversal to `focus_ids` in [`CycleScopeMode::ClosedSubgraph`].
pub fn evaluate_repo_invariants_with_scope_mode(
    db: &CodeGraphDb,
    space_id: &Id,
    rules: &[InvariantRuleConfig],
    focus_ids: Option<&BTreeSet<String>>,
    scope_mode: CycleScopeMode,
) -> Result<Vec<InvariantViolation>> {
    if rules.is_empty() {
        return Ok(Vec::new());
    }
    let checker = ModelChecker::new(db.space_store());
    let mut cached_call_edges: Option<Vec<GraphEdge>> = None;
    let mut cached_call_adj: Option<BTreeMap<String, Vec<String>>> = None;
    let mut violations = Vec::new();
    for rule in rules {
        match rule.kind.as_str() {
            "forbidden" => {
                let (Some(from_sel), Some(to_sel)) = (&rule.from, &rule.to) else {
                    continue;
                };
                let from_raw = db.resolve_selector_cells(from_sel)?;
                let to_raw = db.resolve_selector_cells(to_sel)?;
                if from_raw.is_empty() || to_raw.is_empty() {
                    continue;
                }
                let witness_ids: Option<Vec<String>> = if let Some(focus) = focus_ids {
                    if cached_call_edges.is_none() {
                        cached_call_edges = Some(db.load_edges_with_ids_by_type("calls")?);
                    }
                    let adj = cached_call_adj.get_or_insert_with(|| {
                        build_call_adjacency(cached_call_edges.as_deref().unwrap_or(&[]))
                    });
                    let to_set: BTreeSet<String> = to_raw.into_iter().collect();
                    let empty_guards = BTreeSet::new();
                    find_scoped_path_witness(
                        adj,
                        &from_raw,
                        &to_set,
                        &empty_guards,
                        rule.max_depth,
                        focus,
                        scope_mode,
                    )
                } else {
                    let from_ids: Vec<Id> =
                        from_raw.into_iter().filter_map(|s| Id::new(s).ok()).collect();
                    let to_ids: Vec<Id> =
                        to_raw.into_iter().filter_map(|s| Id::new(s).ok()).collect();
                    if from_ids.is_empty() || to_ids.is_empty() {
                        continue;
                    }
                    let opts = ModelCheckingOptions::default()
                        .with_max_depth(rule.max_depth)
                        .with_relation_type("calls");
                    let query = ModelCheckingQuery::new(space_id.clone(), from_ids, to_ids)
                        .with_options(opts);
                    let report = checker.check(&query)?;
                    if report.status == SafetyStatus::Unsafe {
                        Some(
                            report
                                .witness
                                .as_ref()
                                .map(|w| graph_path_ids(&w.path))
                                .unwrap_or_default(),
                        )
                    } else {
                        None
                    }
                };

                if let Some(witness_ids) = witness_ids {
                    let witness_nodes = if witness_ids.is_empty() {
                        Vec::new()
                    } else {
                        db.load_path_nodes(&witness_ids)?
                    };
                    violations.push(InvariantViolation {
                        rule_id: rule.id.clone(),
                        kind: rule.kind.clone(),
                        severity: rule.severity.clone(),
                        message: format!(
                            "Forbidden call path from `{from_sel}` reaches `{to_sel}`"
                        ),
                        witness_nodes,
                    });
                }
            }
            "always_before" => {
                let (Some(from_sel), Some(guard_sel), Some(to_sel)) =
                    (&rule.from, &rule.guard, &rule.to)
                else {
                    continue;
                };
                let from_raw = db.resolve_selector_cells(from_sel)?;
                let guard_raw = db.resolve_selector_cells(guard_sel)?;
                let to_raw = db.resolve_selector_cells(to_sel)?;
                if from_raw.is_empty() || guard_raw.is_empty() || to_raw.is_empty() {
                    continue;
                }
                let witness_ids: Option<Vec<String>> = if let Some(focus) = focus_ids {
                    if cached_call_edges.is_none() {
                        cached_call_edges = Some(db.load_edges_with_ids_by_type("calls")?);
                    }
                    let adj = cached_call_adj.get_or_insert_with(|| {
                        build_call_adjacency(cached_call_edges.as_deref().unwrap_or(&[]))
                    });
                    let guard_set: BTreeSet<String> = guard_raw.into_iter().collect();
                    let to_set: BTreeSet<String> = to_raw.into_iter().collect();
                    find_scoped_path_witness(
                        adj,
                        &from_raw,
                        &to_set,
                        &guard_set,
                        rule.max_depth,
                        focus,
                        scope_mode,
                    )
                } else {
                    let from_ids: Vec<Id> =
                        from_raw.into_iter().filter_map(|s| Id::new(s).ok()).collect();
                    let guard_ids: Vec<Id> = guard_raw
                        .into_iter()
                        .filter_map(|s| Id::new(s).ok())
                        .collect();
                    let to_ids: Vec<Id> =
                        to_raw.into_iter().filter_map(|s| Id::new(s).ok()).collect();
                    if from_ids.is_empty() || guard_ids.is_empty() || to_ids.is_empty() {
                        continue;
                    }
                    let opts = ModelCheckingOptions::default()
                        .with_max_depth(rule.max_depth)
                        .with_relation_type("calls");
                    let query =
                        AlwaysBeforeQuery::new(space_id.clone(), from_ids, guard_ids, to_ids)
                            .with_options(opts);
                    let report = checker.check_always_before(&query)?;
                    if report.status == TemporalCheckStatus::Violated {
                        Some(
                            report
                                .witness
                                .as_ref()
                                .map(graph_path_ids)
                                .unwrap_or_default(),
                        )
                    } else {
                        None
                    }
                };

                if let Some(witness_ids) = witness_ids {
                    let witness_nodes = if witness_ids.is_empty() {
                        Vec::new()
                    } else {
                        db.load_path_nodes(&witness_ids)?
                    };
                    violations.push(InvariantViolation {
                        rule_id: rule.id.clone(),
                        kind: rule.kind.clone(),
                        severity: rule.severity.clone(),
                        message: format!(
                            "Path from `{from_sel}` reaches `{to_sel}` without passing through `{guard_sel}`"
                        ),
                        witness_nodes,
                    });
                }
            }
            "acyclic" => {
                let scope_filter = rule.scope.as_deref();
                let allowed_scope: Option<BTreeSet<String>> = match scope_filter {
                    Some(sel) => Some(db.resolve_selector_cells(sel)?.into_iter().collect()),
                    None => None,
                };
                let witness_cycle: Option<Vec<String>> = match (allowed_scope.as_ref(), focus_ids) {
                    (None, None) => {
                        let opts = CycleSearchOptions::new()
                            .with_relation_type("calls")
                            .with_max_cycles(20);
                        find_simple_cycles_in(db.space_store(), space_id, &opts)?
                            .into_iter()
                            .next()
                            .map(|c| {
                                c.vertex_cell_ids
                                    .iter()
                                    .map(|id| id.as_str().to_owned())
                                    .collect()
                            })
                    }
                    (Some(scope_set), None) => {
                        if cached_call_edges.is_none() {
                            cached_call_edges = Some(db.load_edges_with_ids_by_type("calls")?);
                        }
                        let edges = cached_call_edges.as_deref().unwrap_or(&[]);
                        DefaultScopedCycleEngine
                            .find_scoped_cycles(&ScopedCycleInput {
                                edges: edges.to_vec(),
                                in_scope_vertices: scope_set.clone(),
                                mode: CycleScopeMode::Intersecting,
                                max_cycles: 1,
                            })
                            .into_iter()
                            .next()
                            .map(|c| c.vertex_cell_ids)
                    }
                    (None, Some(focus)) => {
                        if cached_call_edges.is_none() {
                            cached_call_edges = Some(db.load_edges_with_ids_by_type("calls")?);
                        }
                        let edges = cached_call_edges.as_deref().unwrap_or(&[]);
                        DefaultScopedCycleEngine
                            .find_scoped_cycles(&ScopedCycleInput {
                                edges: edges.to_vec(),
                                in_scope_vertices: focus.clone(),
                                mode: scope_mode,
                                max_cycles: 1,
                            })
                            .into_iter()
                            .next()
                            .map(|c| c.vertex_cell_ids)
                    }
                    (Some(scope_set), Some(focus)) => {
                        if cached_call_edges.is_none() {
                            cached_call_edges = Some(db.load_edges_with_ids_by_type("calls")?);
                        }
                        let edges = cached_call_edges.as_deref().unwrap_or(&[]);
                        match scope_mode {
                            CycleScopeMode::ClosedSubgraph => {
                                let closed_edges: Vec<GraphEdge> = edges
                                    .iter()
                                    .filter(|e| {
                                        focus.contains(&e.from) && focus.contains(&e.to)
                                    })
                                    .cloned()
                                    .collect();
                                let overlap: BTreeSet<String> =
                                    scope_set.intersection(focus).cloned().collect();
                                DefaultScopedCycleEngine
                                    .find_scoped_cycles(&ScopedCycleInput {
                                        edges: closed_edges,
                                        in_scope_vertices: overlap,
                                        mode: CycleScopeMode::Intersecting,
                                        max_cycles: 1,
                                    })
                                    .into_iter()
                                    .next()
                                    .map(|c| c.vertex_cell_ids)
                            }
                            CycleScopeMode::Intersecting => {
                                let overlap: BTreeSet<String> =
                                    scope_set.intersection(focus).cloned().collect();
                                let direct = if overlap.is_empty() {
                                    None
                                } else {
                                    DefaultScopedCycleEngine
                                        .find_scoped_cycles(&ScopedCycleInput {
                                            edges: edges.to_vec(),
                                            in_scope_vertices: overlap,
                                            mode: CycleScopeMode::Intersecting,
                                            max_cycles: 1,
                                        })
                                        .into_iter()
                                        .next()
                                        .map(|c| c.vertex_cell_ids)
                                };
                                direct.or_else(|| find_dual_scoped_cycle(edges, scope_set, focus))
                            }
                        }
                    }
                };

                if let Some(ids) = witness_cycle {
                    let witness_nodes = db.load_path_nodes(&ids)?;
                    violations.push(InvariantViolation {
                        rule_id: rule.id.clone(),
                        kind: rule.kind.clone(),
                        severity: rule.severity.clone(),
                        message: "Detected disallowed call cycle".to_owned(),
                        witness_nodes,
                    });
                }
            }
            _ => {}
        }
    }
    Ok(violations)
}

/// Builds a deterministic directed adjacency list from `GraphEdge` records.
fn build_call_adjacency(edges: &[GraphEdge]) -> BTreeMap<String, Vec<String>> {
    let mut sets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for e in edges {
        sets.entry(e.from.clone()).or_default().insert(e.to.clone());
    }
    sets.into_iter()
        .map(|(k, vs)| (k, vs.into_iter().collect()))
        .collect()
}

/// Searches directly for a `from -> to` witness path (avoiding `guard_ids` and
/// bounded by `max_depth` edges) that qualifies under `(focus, scope_mode)`.
///
/// - In [`CycleScopeMode::ClosedSubgraph`], only vertices inside `focus` are traversed.
/// - In [`CycleScopeMode::Intersecting`], a 2-state BFS over `(vertex, touched_focus)`
///   locates a qualifying path touching `focus` directly, even if unrelated
///   out-of-scope violations exist.
fn find_scoped_path_witness(
    adj: &BTreeMap<String, Vec<String>>,
    from_ids: &[String],
    to_ids: &BTreeSet<String>,
    guard_ids: &BTreeSet<String>,
    max_depth: usize,
    focus: &BTreeSet<String>,
    scope_mode: CycleScopeMode,
) -> Option<Vec<String>> {
    if focus.is_empty() || from_ids.is_empty() || to_ids.is_empty() {
        return None;
    }

    let mut starts: Vec<&str> = from_ids.iter().map(String::as_str).collect();
    starts.sort_unstable();
    starts.dedup();

    let mut visited: BTreeSet<(String, bool)> = BTreeSet::new();
    let mut parent: BTreeMap<(String, bool), Option<(String, bool)>> = BTreeMap::new();
    let mut queue: VecDeque<(String, bool, usize)> = VecDeque::new();

    for start in starts {
        if guard_ids.contains(start) {
            continue;
        }
        let in_focus = focus.contains(start);
        if scope_mode == CycleScopeMode::ClosedSubgraph && !in_focus {
            continue;
        }
        if in_focus && to_ids.contains(start) {
            return Some(vec![start.to_owned()]);
        }
        let state = (start.to_owned(), in_focus);
        if visited.insert(state.clone()) {
            parent.insert(state.clone(), None);
            queue.push_back((state.0, state.1, 0));
        }
    }

    while let Some((cur, seen_focus, depth)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }
        let Some(nexts) = adj.get(&cur) else {
            continue;
        };
        for nxt in nexts {
            if guard_ids.contains(nxt) {
                continue;
            }
            let nxt_in_focus = focus.contains(nxt);
            if scope_mode == CycleScopeMode::ClosedSubgraph && !nxt_in_focus {
                continue;
            }
            let next_seen = seen_focus || nxt_in_focus;
            if next_seen && to_ids.contains(nxt) {
                let mut path = vec![nxt.clone()];
                let mut trace = Some((cur.clone(), seen_focus));
                while let Some(state) = trace {
                    path.push(state.0.clone());
                    trace = parent.get(&state).cloned().flatten();
                }
                path.reverse();
                return Some(path);
            }
            let next_state = (nxt.clone(), next_seen);
            if visited.insert(next_state.clone()) {
                parent.insert(next_state.clone(), Some((cur.clone(), seen_focus)));
                queue.push_back((next_state.0, next_state.1, depth + 1));
            }
        }
    }

    None
}

/// Finds an elementary directed cycle (`len >= 2`) containing at least one vertex in
/// `scope_a` AND at least one vertex in `scope_b` (which may be distinct vertices),
/// without truncating on unrelated pure-`scope_a` or pure-`scope_b` cycles.
fn find_dual_scoped_cycle(
    edges: &[GraphEdge],
    scope_a: &BTreeSet<String>,
    scope_b: &BTreeSet<String>,
) -> Option<Vec<String>> {
    if edges.is_empty() || scope_a.is_empty() || scope_b.is_empty() {
        return None;
    }

    let mut adj_map: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut vertex_set: BTreeSet<&str> = BTreeSet::new();
    for e in edges {
        if e.from == e.to {
            continue;
        }
        vertex_set.insert(e.from.as_str());
        vertex_set.insert(e.to.as_str());
        adj_map
            .entry(e.from.as_str())
            .or_default()
            .insert(e.to.as_str());
    }
    if vertex_set.len() < 2 {
        return None;
    }

    let vertices: Vec<&str> = vertex_set.into_iter().collect();
    let n = vertices.len();
    let vertex_to_idx: BTreeMap<&str, usize> = vertices
        .iter()
        .enumerate()
        .map(|(i, &name)| (name, i))
        .collect();

    let in_a: Vec<bool> = vertices.iter().map(|&v| scope_a.contains(v)).collect();
    let in_b: Vec<bool> = vertices.iter().map(|&v| scope_b.contains(v)).collect();
    let seeds_a: Vec<usize> = in_a
        .iter()
        .enumerate()
        .filter_map(|(i, &flag)| flag.then_some(i))
        .collect();
    let seeds_b: Vec<usize> = in_b
        .iter()
        .enumerate()
        .filter_map(|(i, &flag)| flag.then_some(i))
        .collect();
    if seeds_a.is_empty() || seeds_b.is_empty() {
        return None;
    }

    let mut fwd_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut rev_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (&from_name, targets) in &adj_map {
        let Some(&u) = vertex_to_idx.get(from_name) else {
            continue;
        };
        for &to_name in targets {
            let Some(&v) = vertex_to_idx.get(to_name) else {
                continue;
            };
            fwd_adj[u].push(v);
            rev_adj[v].push(u);
        }
    }

    let fwd_a = dual_bfs_reachable(n, &seeds_a, &fwd_adj);
    let bwd_a = dual_bfs_reachable(n, &seeds_a, &rev_adj);
    let fwd_b = dual_bfs_reachable(n, &seeds_b, &fwd_adj);
    let bwd_b = dual_bfs_reachable(n, &seeds_b, &rev_adj);

    let active_verts: Vec<usize> = (0..n)
        .filter(|&i| fwd_a[i] && bwd_a[i] && fwd_b[i] && bwd_b[i])
        .collect();
    if active_verts.len() < 2 {
        return None;
    }

    let mut global_to_sub: Vec<Option<usize>> = vec![None; n];
    for (sub_i, &g_i) in active_verts.iter().enumerate() {
        global_to_sub[g_i] = Some(sub_i);
    }
    let sub_n = active_verts.len();
    let mut sub_adj: Vec<Vec<usize>> = vec![Vec::new(); sub_n];
    for (sub_u, &g_u) in active_verts.iter().enumerate() {
        for &g_v in &fwd_adj[g_u] {
            if let Some(sub_v) = global_to_sub[g_v] {
                sub_adj[sub_u].push(sub_v);
            }
        }
    }

    // Decompose into simultaneously strongly connected and undirected-biconnected
    // components touching BOTH `scope_a` and `scope_b` while retaining exact
    // block-local directed edges (`sum(|E_block|) <= |E|`) and returning immediately
    // on the first qualifying cycle witness.
    let initial_sccs: Vec<Vec<usize>> = dual_tarjan_sccs(&sub_adj, 0..sub_n, 0)
        .into_iter()
        .filter(|comp| {
            comp.len() >= 2
                && comp.iter().any(|&u| in_a[active_verts[u]])
                && comp.iter().any(|&u| in_b[active_verts[u]])
        })
        .collect();
    if initial_sccs.is_empty() {
        return None;
    }

    let mut comp_of_sub: Vec<Option<usize>> = vec![None; sub_n];
    let mut worklist: Vec<ComponentWithEdges> = Vec::with_capacity(initial_sccs.len());
    for (cid, mut comp) in initial_sccs.into_iter().enumerate() {
        comp.sort_unstable();
        for &u in &comp {
            comp_of_sub[u] = Some(cid);
        }
        worklist.push((comp, Vec::new()));
    }
    for (u, nbrs) in sub_adj.iter().enumerate() {
        let Some(cu) = comp_of_sub[u] else {
            continue;
        };
        for &v in nbrs {
            if comp_of_sub[v] == Some(cu) {
                worklist[cu].1.push((u, v));
            }
        }
    }
    // Reverse-sort so the lexicographically smallest component is popped first.
    worklist.sort_by(|a, b| {
        b.0.first()
            .copied()
            .unwrap_or(usize::MAX)
            .cmp(&a.0.first().copied().unwrap_or(usize::MAX))
    });

    while let Some((comp_verts, comp_edges)) = worklist.pop() {
        let blocks = undirected_biconnected_blocks_with_edges(&comp_verts, &comp_edges);
        if blocks.len() == 1 && blocks[0].0.len() == comp_verts.len() {
            if let Some(cycle) = find_dual_cycle_in_scc(
                &comp_verts,
                &comp_edges,
                &active_verts,
                &vertices,
                &in_a,
                &in_b,
            ) {
                return Some(cycle);
            }
            continue;
        }
        let mut next_items: Vec<ComponentWithEdges> = Vec::new();
        for (block_verts, block_edges) in blocks {
            if block_verts.len() < 2
                || !block_verts.iter().any(|&u| in_a[active_verts[u]])
                || !block_verts.iter().any(|&u| in_b[active_verts[u]])
            {
                continue;
            }
            for (sub_verts, sub_edges) in directed_sccs_with_edges(&block_verts, &block_edges) {
                if sub_verts.len() >= 2
                    && sub_verts.iter().any(|&u| in_a[active_verts[u]])
                    && sub_verts.iter().any(|&u| in_b[active_verts[u]])
                {
                    next_items.push((sub_verts, sub_edges));
                }
            }
        }
        next_items.sort_by(|a, b| {
            b.0.first()
                .copied()
                .unwrap_or(usize::MAX)
                .cmp(&a.0.first().copied().unwrap_or(usize::MAX))
        });
        worklist.extend(next_items);
    }
    None
}

type ComponentWithEdges = (Vec<usize>, Vec<(usize, usize)>);

/// Computes undirected biconnected components `(block_verts, block_dir_edges)` on a
/// component's exact edge list in `O(|V| + |E|)`. Because biconnected blocks partition
/// the undirected edges, `sum(|block_dir_edges|) <= |dir_edges|` — avoiding quadratic
/// rescanning of high-degree articulation vertices.
fn undirected_biconnected_blocks_with_edges(
    subset: &[usize],
    dir_edges: &[(usize, usize)],
) -> Vec<ComponentWithEdges> {
    let m = subset.len();
    if m < 2 || dir_edges.is_empty() {
        return Vec::new();
    }
    let mut global_to_local: BTreeMap<usize, usize> = BTreeMap::new();
    for (local_i, &g_u) in subset.iter().enumerate() {
        global_to_local.insert(g_u, local_i);
    }
    // Track which directed orientations exist for each undirected local edge `(min, max)`.
    let mut pair_orient: BTreeMap<(usize, usize), u8> = BTreeMap::new();
    let mut uadj: Vec<Vec<usize>> = vec![Vec::new(); m];
    for &(g_u, g_v) in dir_edges {
        let (Some(&lu), Some(&lv)) = (global_to_local.get(&g_u), global_to_local.get(&g_v)) else {
            continue;
        };
        if lu == lv {
            continue;
        }
        let (key, bit) = if lu < lv { ((lu, lv), 1u8) } else { ((lv, lu), 2u8) };
        let entry = pair_orient.entry(key).or_insert(0);
        if *entry == 0 {
            uadj[lu].push(lv);
            uadj[lv].push(lu);
        }
        *entry |= bit;
    }
    for nbrs in &mut uadj {
        nbrs.sort_unstable();
    }

    let mut disc: Vec<Option<usize>> = vec![None; m];
    let mut low: Vec<usize> = vec![0; m];
    let mut parent: Vec<Option<usize>> = vec![None; m];
    let mut edge_stack: Vec<(usize, usize)> = Vec::new();
    let mut call_stack: Vec<(usize, usize)> = Vec::new();
    let mut timer = 0usize;
    let mut blocks: Vec<ComponentWithEdges> = Vec::new();

    for start in 0..m {
        if disc[start].is_some() {
            continue;
        }
        disc[start] = Some(timer);
        low[start] = timer;
        timer += 1;
        call_stack.push((start, 0));

        while let Some((u_ref, ei_ref)) = call_stack.last_mut() {
            let u = *u_ref;
            if *ei_ref < uadj[u].len() {
                let v = uadj[u][*ei_ref];
                *ei_ref += 1;
                if disc[v].is_none() {
                    parent[v] = Some(u);
                    edge_stack.push((u, v));
                    disc[v] = Some(timer);
                    low[v] = timer;
                    timer += 1;
                    call_stack.push((v, 0));
                } else if parent[u] != Some(v) {
                    if let (Some(dv), Some(du)) = (disc[v], disc[u]) {
                        if dv < du {
                            edge_stack.push((u, v));
                            if dv < low[u] {
                                low[u] = dv;
                            }
                        }
                    }
                }
            } else {
                call_stack.pop();
                if let Some(p) = parent[u] {
                    if low[u] < low[p] {
                        low[p] = low[u];
                    }
                    if let Some(dp) = disc[p] {
                        if low[u] >= dp {
                            let mut verts: BTreeSet<usize> = BTreeSet::new();
                            let mut blk_edges: Vec<(usize, usize)> = Vec::new();
                            while let Some((eu, ev)) = edge_stack.pop() {
                                verts.insert(subset[eu]);
                                verts.insert(subset[ev]);
                                let key = if eu < ev { (eu, ev) } else { (ev, eu) };
                                if let Some(&mask) = pair_orient.get(&key) {
                                    let (a, b) = (subset[key.0], subset[key.1]);
                                    if (mask & 1) != 0 {
                                        blk_edges.push((a, b));
                                    }
                                    if (mask & 2) != 0 {
                                        blk_edges.push((b, a));
                                    }
                                }
                                if eu == p && ev == u {
                                    break;
                                }
                            }
                            if verts.len() >= 2 && !blk_edges.is_empty() {
                                blocks.push((verts.into_iter().collect(), blk_edges));
                            }
                        }
                    }
                }
            }
        }
    }

    blocks
}

/// Computes directed strongly connected components `(scc_verts, scc_dir_edges)` strictly
/// over the provided block-local `dir_edges` in `O(|subset| + |dir_edges|)`.
fn directed_sccs_with_edges(
    subset: &[usize],
    dir_edges: &[(usize, usize)],
) -> Vec<ComponentWithEdges> {
    let m = subset.len();
    if m < 2 || dir_edges.is_empty() {
        return Vec::new();
    }
    let mut global_to_local: BTreeMap<usize, usize> = BTreeMap::new();
    for (local_i, &g_u) in subset.iter().enumerate() {
        global_to_local.insert(g_u, local_i);
    }
    let mut local_adj: Vec<Vec<usize>> = vec![Vec::new(); m];
    for &(g_u, g_v) in dir_edges {
        if let (Some(&lu), Some(&lv)) = (global_to_local.get(&g_u), global_to_local.get(&g_v)) {
            if lu != lv {
                local_adj[lu].push(lv);
            }
        }
    }
    let raw_sccs: Vec<Vec<usize>> = dual_tarjan_sccs(&local_adj, 0..m, 0)
        .into_iter()
        .filter(|c| c.len() >= 2)
        .collect();
    if raw_sccs.is_empty() {
        return Vec::new();
    }

    let mut comp_of: Vec<Option<usize>> = vec![None; m];
    let mut out: Vec<ComponentWithEdges> = Vec::with_capacity(raw_sccs.len());
    for (cid, comp) in raw_sccs.into_iter().enumerate() {
        let mut g_verts: Vec<usize> = comp.iter().map(|&lu| subset[lu]).collect();
        g_verts.sort_unstable();
        for lu in comp {
            comp_of[lu] = Some(cid);
        }
        out.push((g_verts, Vec::new()));
    }
    for &(g_u, g_v) in dir_edges {
        if let (Some(&lu), Some(&lv)) = (global_to_local.get(&g_u), global_to_local.get(&g_v)) {
            if let (Some(cu), Some(cv)) = (comp_of[lu], comp_of[lv]) {
                if cu == cv {
                    out[cu].1.push((g_u, g_v));
                }
            }
        }
    }
    out
}

fn dual_bfs_reachable(n: usize, seeds: &[usize], adj: &[Vec<usize>]) -> Vec<bool> {
    let mut visited = vec![false; n];
    let mut queue = VecDeque::new();
    for &seed in seeds {
        if seed < n && !visited[seed] {
            visited[seed] = true;
            queue.push_back(seed);
        }
    }
    while let Some(u) = queue.pop_front() {
        for &v in &adj[u] {
            if v < n && !visited[v] {
                visited[v] = true;
                queue.push_back(v);
            }
        }
    }
    visited
}

fn dual_tarjan_sccs(
    adj: &[Vec<usize>],
    start_vertices: impl IntoIterator<Item = usize>,
    min_vertex: usize,
) -> Vec<Vec<usize>> {
    let n = adj.len();
    let mut index: Vec<Option<usize>> = vec![None; n];
    let mut lowlink: Vec<usize> = vec![0; n];
    let mut on_stack: Vec<bool> = vec![false; n];
    let mut tarjan_stack: Vec<usize> = Vec::new();
    let mut next_index = 0usize;
    let mut sccs = Vec::new();
    let mut call_stack: Vec<(usize, usize)> = Vec::new();

    for start in start_vertices {
        if start < min_vertex || start >= n || index[start].is_some() {
            continue;
        }
        index[start] = Some(next_index);
        lowlink[start] = next_index;
        next_index += 1;
        on_stack[start] = true;
        tarjan_stack.push(start);
        call_stack.push((start, 0));

        while let Some((v_ref, edge_pos)) = call_stack.last_mut() {
            let v = *v_ref;
            if *edge_pos < adj[v].len() {
                let w = adj[v][*edge_pos];
                *edge_pos += 1;
                if w < min_vertex || w >= n {
                    continue;
                }
                if index[w].is_none() {
                    index[w] = Some(next_index);
                    lowlink[w] = next_index;
                    next_index += 1;
                    on_stack[w] = true;
                    tarjan_stack.push(w);
                    call_stack.push((w, 0));
                } else if on_stack[w] {
                    if let Some(w_idx) = index[w] {
                        if w_idx < lowlink[v] {
                            lowlink[v] = w_idx;
                        }
                    }
                }
            } else {
                call_stack.pop();
                if let Some(&(parent, _)) = call_stack.last() {
                    if lowlink[v] < lowlink[parent] {
                        lowlink[parent] = lowlink[v];
                    }
                }
                if index[v] == Some(lowlink[v]) {
                    let mut comp = Vec::new();
                    while let Some(w) = tarjan_stack.pop() {
                        on_stack[w] = false;
                        comp.push(w);
                        if w == v {
                            break;
                        }
                    }
                    sccs.push(comp);
                }
            }
        }
    }
    sccs
}

struct DualCircuitFrame {
    vertex: usize,
    next_edge_idx: usize,
    found_cycle: bool,
}

fn find_dual_cycle_in_scc(
    comp: &[usize],
    comp_dir_edges: &[(usize, usize)],
    active_verts: &[usize],
    vertices: &[&str],
    in_a: &[bool],
    in_b: &[bool],
) -> Option<Vec<String>> {
    let a_count = comp.iter().filter(|&&u| in_a[active_verts[u]]).count();
    let b_count = comp.iter().filter(|&&u| in_b[active_verts[u]]).count();
    let a_is_primary = a_count <= b_count;

    let mut primary_sub = Vec::new();
    let mut secondary_sub = Vec::new();
    let mut other_sub = Vec::new();
    for &sub_u in comp {
        let g_u = active_verts[sub_u];
        let is_p = if a_is_primary { in_a[g_u] } else { in_b[g_u] };
        let is_s = if a_is_primary { in_b[g_u] } else { in_a[g_u] };
        if is_p {
            primary_sub.push(sub_u);
        } else if is_s {
            secondary_sub.push(sub_u);
        } else {
            other_sub.push(sub_u);
        }
    }

    let primary_count = primary_sub.len();
    let secondary_end = primary_count + secondary_sub.len();
    let mut local_to_sub = primary_sub;
    local_to_sub.extend(secondary_sub);
    local_to_sub.extend(other_sub);

    let m = local_to_sub.len();
    let local_to_name: Vec<&str> = local_to_sub
        .iter()
        .map(|&sub_u| vertices[active_verts[sub_u]])
        .collect();

    let mut sub_to_local: BTreeMap<usize, usize> = BTreeMap::new();
    for (local_i, &sub_u) in local_to_sub.iter().enumerate() {
        sub_to_local.insert(sub_u, local_i);
    }

    let mut scc_adj: Vec<Vec<usize>> = vec![Vec::new(); m];
    for &(sub_u, sub_v) in comp_dir_edges {
        if let (Some(&lu), Some(&lv)) = (sub_to_local.get(&sub_u), sub_to_local.get(&sub_v)) {
            if lu != lv {
                scc_adj[lu].push(lv);
            }
        }
    }
    for nbrs in &mut scc_adj {
        nbrs.sort_unstable();
        nbrs.dedup();
    }

    // Fast polynomial probe per `(primary, secondary)` pair using fixed-point directed
    // dominator propagation: either discovers an elementary cycle directly, proves the
    // pair impossible via a directed bottleneck (eliminating exponential blowup on dense
    // cliques with directed choke points), or marks the pair as undecided for exact fallback.
    let mut undecided_pairs: Vec<(usize, BTreeSet<usize>)> = Vec::new();
    for start in 0..primary_count {
        let mut feasible_secs: BTreeSet<usize> = BTreeSet::new();
        for sec in primary_count..secondary_end {
            match directed_bottleneck_probe(&scc_adj, start, sec) {
                DualPairOutcome::FoundCycle(cycle_local) => {
                    return Some(canonicalize_vertex_cycle(&cycle_local, &local_to_name));
                }
                DualPairOutcome::Impossible => {}
                DualPairOutcome::Undecided => {
                    feasible_secs.insert(sec);
                }
            }
        }
        if !feasible_secs.is_empty() {
            undecided_pairs.push((start, feasible_secs));
        }
    }

    // Exact fallback: predicate-filtered iterative Johnson ONLY for primary roots that still
    // have undecided secondary partners after directed-bottleneck pruning, restricting each
    // root's SCC to undirected biconnected blocks containing `root` and a feasible secondary
    // vertex and re-verifying directed bottlenecks inside the reduced subgraph `root..m`.
    for (root, mut feasible_secs) in undecided_pairs {
        let mut root_sccs = dual_tarjan_sccs(&scc_adj, std::iter::once(root), root);
        let Some(mut root_scc) = root_sccs.pop() else {
            continue;
        };
        if root_scc.len() < 2 || !root_scc.iter().any(|u| feasible_secs.contains(u)) {
            continue;
        }
        root_scc.sort_unstable();
        let mut in_root_scc = vec![false; m];
        for &u in &root_scc {
            in_root_scc[u] = true;
        }
        let mut root_scc_edges: Vec<(usize, usize)> = Vec::new();
        for &u in &root_scc {
            for &v in &scc_adj[u] {
                if in_root_scc[v] {
                    root_scc_edges.push((u, v));
                }
            }
        }
        let candidate_blocks: Vec<ComponentWithEdges> =
            undirected_biconnected_blocks_with_edges(&root_scc, &root_scc_edges)
                .into_iter()
                .filter(|(blk, _)| {
                    blk.binary_search(&root).is_ok()
                        && blk.iter().any(|u| feasible_secs.contains(u))
                })
                .collect();

        for (block, block_edges) in candidate_blocks {
            let mut pruned_adj: Vec<Vec<usize>> = vec![Vec::new(); m];
            for (u, v) in block_edges {
                pruned_adj[u].push(v);
            }

            // Re-run directed bottleneck pruning on `pruned_adj` (deleting `< root` or other
            // blocks can expose new directed bottlenecks).
            let mut block_secs: BTreeSet<usize> = BTreeSet::new();
            for &sec in &block {
                if !feasible_secs.contains(&sec) {
                    continue;
                }
                match directed_bottleneck_probe(&pruned_adj, root, sec) {
                    DualPairOutcome::FoundCycle(cycle_local) => {
                        return Some(canonicalize_vertex_cycle(&cycle_local, &local_to_name));
                    }
                    DualPairOutcome::Impossible => {}
                    DualPairOutcome::Undecided => {
                        block_secs.insert(sec);
                    }
                }
            }
            if block_secs.is_empty() {
                continue;
            }
            for &u in &block {
                // Visit feasible secondary vertices first to surface qualifying cycles quickly.
                pruned_adj[u].sort_unstable_by_key(|&v| (!block_secs.contains(&v), v));
            }

            let mut blocked = vec![false; m];
            let mut block_map: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); m];
            let mut stack_v: Vec<usize> = Vec::new();
            let mut frames: Vec<DualCircuitFrame> = Vec::new();
            let mut secondary_on_stack = 0usize;

            blocked[root] = true;
            stack_v.push(root);
            frames.push(DualCircuitFrame {
                vertex: root,
                next_edge_idx: 0,
                found_cycle: false,
            });

            while let Some(frame) = frames.last_mut() {
                let v = frame.vertex;
                if frame.next_edge_idx < pruned_adj[v].len() {
                    let w = pruned_adj[v][frame.next_edge_idx];
                    frame.next_edge_idx += 1;
                    if w == root {
                        if stack_v.len() >= 2 {
                            frame.found_cycle = true;
                            if secondary_on_stack > 0 {
                                return Some(canonicalize_vertex_cycle(&stack_v, &local_to_name));
                            }
                        }
                    } else if !blocked[w] {
                        blocked[w] = true;
                        stack_v.push(w);
                        if block_secs.contains(&w) {
                            secondary_on_stack += 1;
                        }
                        frames.push(DualCircuitFrame {
                            vertex: w,
                            next_edge_idx: 0,
                            found_cycle: false,
                        });
                    }
                } else if let Some(finished) = frames.pop() {
                    stack_v.pop();
                    if block_secs.contains(&finished.vertex) {
                        secondary_on_stack = secondary_on_stack.saturating_sub(1);
                    }
                    if finished.found_cycle {
                        dual_johnson_unblock(finished.vertex, &mut blocked, &mut block_map);
                        if let Some(parent) = frames.last_mut() {
                            parent.found_cycle = true;
                        }
                    } else {
                        for &w in &pruned_adj[finished.vertex] {
                            block_map[w].insert(finished.vertex);
                        }
                    }
                }
            }
            for sec in block_secs {
                feasible_secs.remove(&sec);
            }
        }
    }

    None
}

enum DualPairOutcome {
    FoundCycle(Vec<usize>),
    Impossible,
    Undecided,
}

/// Polynomial fixed-point directed-bottleneck probe for a `(p, q)` pair (`p != q`).
///
/// Tracks `must_fwd` (vertices proved to lie on every `p -> q` leg of any simple cycle
/// through `p` and `q`) and `must_bwd` (vertices proved to lie on every `q -> p` leg).
/// Because the two legs of an elementary cycle are internally vertex-disjoint:
/// - Any `p -> q` path avoiding `must_bwd` paired with a `q -> p` path avoiding its
///   interior yields an elementary cycle immediately (`FoundCycle`).
/// - Any vertex required on both legs, or disconnecting either leg when avoiding the
///   other leg's mandatory vertices, proves no elementary cycle exists (`Impossible`).
fn directed_bottleneck_probe(adj: &[Vec<usize>], p: usize, q: usize) -> DualPairOutcome {
    let n = adj.len();
    let mut must_fwd = vec![false; n];
    let mut must_bwd = vec![false; n];

    for _ in 0..n {
        let Some(p1) = bfs_shortest_avoiding(adj, p, q, &must_bwd) else {
            return DualPairOutcome::Impossible;
        };
        let mut forbid_bwd = must_fwd.clone();
        for &mid in p1.iter().skip(1).take(p1.len().saturating_sub(2)) {
            forbid_bwd[mid] = true;
        }
        if let Some(p2) = bfs_shortest_avoiding(adj, q, p, &forbid_bwd) {
            let mut cycle = Vec::with_capacity(p1.len() + p2.len() - 2);
            cycle.extend_from_slice(&p1[..p1.len() - 1]);
            cycle.extend_from_slice(&p2[..p2.len() - 1]);
            if cycle.len() >= 2 {
                return DualPairOutcome::FoundCycle(cycle);
            }
        }

        let Some(p2) = bfs_shortest_avoiding(adj, q, p, &must_fwd) else {
            return DualPairOutcome::Impossible;
        };
        let mut forbid_fwd = must_bwd.clone();
        for &mid in p2.iter().skip(1).take(p2.len().saturating_sub(2)) {
            forbid_fwd[mid] = true;
        }
        if let Some(p1_alt) = bfs_shortest_avoiding(adj, p, q, &forbid_fwd) {
            let mut cycle = Vec::with_capacity(p1_alt.len() + p2.len() - 2);
            cycle.extend_from_slice(&p1_alt[..p1_alt.len() - 1]);
            cycle.extend_from_slice(&p2[..p2.len() - 1]);
            if cycle.len() >= 2 {
                return DualPairOutcome::FoundCycle(cycle);
            }
        }

        let mut grew = false;
        for &x in p1.iter().skip(1).take(p1.len().saturating_sub(2)) {
            if must_fwd[x] {
                continue;
            }
            must_bwd[x] = true;
            let reachable = bfs_shortest_avoiding(adj, p, q, &must_bwd).is_some();
            must_bwd[x] = false;
            if !reachable {
                must_fwd[x] = true;
                grew = true;
            }
        }
        for &y in p2.iter().skip(1).take(p2.len().saturating_sub(2)) {
            if must_bwd[y] {
                continue;
            }
            must_fwd[y] = true;
            let reachable = bfs_shortest_avoiding(adj, q, p, &must_fwd).is_some();
            must_fwd[y] = false;
            if !reachable {
                must_bwd[y] = true;
                if must_fwd[y] {
                    return DualPairOutcome::Impossible;
                }
                grew = true;
            }
        }
        if !grew {
            return DualPairOutcome::Undecided;
        }
    }

    DualPairOutcome::Undecided
}

fn bfs_shortest_avoiding(
    adj: &[Vec<usize>],
    start: usize,
    target: usize,
    forbidden: &[bool],
) -> Option<Vec<usize>> {
    let n = adj.len();
    let mut visited = vec![false; n];
    let mut parent: Vec<Option<usize>> = vec![None; n];
    let mut queue = VecDeque::new();
    visited[start] = true;
    queue.push_back(start);

    while let Some(u) = queue.pop_front() {
        for &v in &adj[u] {
            if v == target {
                let mut path = vec![target];
                let mut cur = Some(u);
                while let Some(node) = cur {
                    path.push(node);
                    cur = parent[node];
                }
                path.reverse();
                return Some(path);
            }
            if visited[v] || forbidden[v] {
                continue;
            }
            visited[v] = true;
            parent[v] = Some(u);
            queue.push_back(v);
        }
    }
    None
}

fn dual_johnson_unblock(start: usize, blocked: &mut [bool], block_map: &mut [BTreeSet<usize>]) {
    blocked[start] = false;
    let mut work = vec![start];
    while let Some(u) = work.pop() {
        let dependents = std::mem::take(&mut block_map[u]);
        for w in dependents {
            if blocked[w] {
                blocked[w] = false;
                work.push(w);
            }
        }
    }
}

fn canonicalize_vertex_cycle(stack_v: &[usize], local_to_name: &[&str]) -> Vec<String> {
    let mut min_pos = 0usize;
    let mut min_name = stack_v
        .first()
        .and_then(|&v| local_to_name.get(v).copied())
        .unwrap_or("");
    for (pos, &local_v) in stack_v.iter().enumerate().skip(1) {
        if let Some(&name) = local_to_name.get(local_v) {
            if name < min_name {
                min_name = name;
                min_pos = pos;
            }
        }
    }
    let len = stack_v.len();
    let mut out = Vec::with_capacity(len);
    for offset in 0..len {
        let idx = (min_pos + offset) % len;
        if let Some(&local_v) = stack_v.get(idx) {
            if let Some(&name) = local_to_name.get(local_v) {
                out.push(name.to_owned());
            }
        }
    }
    out
}

/// Computes structural code ↔ spec ↔ test correspondence findings using HigherGraphen's
/// [`derive_correspondence_candidates`].
pub fn compute_spec_correspondences(
    db: &CodeGraphDb,
    focus_symbol_ids: &[String],
) -> Result<Vec<CorrespondenceFinding>> {
    if focus_symbol_ids.is_empty() {
        return Ok(Vec::new());
    }
    let ctx_code = Id::new("context:code")?;
    let ctx_spec = Id::new("context:spec")?;
    let inv_tested = Id::new("invariant:test_coverage")?;
    let mut subjects = Vec::new();
    let mut seen_subjects = BTreeSet::new();
    let mut findings = Vec::new();

    for sym_id_str in focus_symbol_ids.iter().take(20) {
        let Some(info) = db.load_cell_info(sym_id_str)? else {
            continue;
        };
        if info.is_test {
            continue;
        }
        let spec_links = db.load_typed_incoming(sym_id_str, &["corresponds_to"])?;
        let spec_items: Vec<_> = spec_links
            .into_iter()
            .filter(|(_, _, _, _, _, _, _, _, ctx)| ctx == "context:spec")
            .collect();
        if spec_items.is_empty() {
            continue;
        }
        let test_callers = db.load_neighbors_for_hops(sym_id_str, true, "calls", 2, false, true)?;
        let has_test = test_callers.iter().any(|n| {
            db.load_cell_info(&n.id)
                .ok()
                .flatten()
                .is_some_and(|i| i.is_test)
        });
        let norm_label = info
            .label
            .rsplit("::")
            .next()
            .unwrap_or(&info.label)
            .to_lowercase();
        let sym_id = Id::new(sym_id_str.clone())?;
        if seen_subjects.insert(sym_id_str.clone()) {
            let mut rels = Vec::new();
            for (sid, _, _, _, _, _, _, _, _) in &spec_items {
                if let Ok(tr) =
                    TypedRelation::new(sym_id_str.as_str(), "corresponds_to", sid.as_str())
                {
                    rels.push(tr);
                }
            }
            let state = if has_test {
                InvariantSatisfaction::Satisfied
            } else {
                InvariantSatisfaction::Failed
            };
            subjects.push(
                CorrespondenceSubject::new(ParticipantRef::Cell(sym_id))
                    .with_role("code")?
                    .with_normalized_label(norm_label.clone())?
                    .with_contexts(vec![ctx_code.clone()])
                    .with_invariant_states(vec![InvariantState::new(inv_tested.clone(), state)])
                    .with_typed_relations(rels),
            );
        }
        for (sid, _, slabel, _, spath, sline, _, _, _) in &spec_items {
            if seen_subjects.insert(sid.clone()) {
                let spec_id = Id::new(sid.clone())?;
                subjects.push(
                    CorrespondenceSubject::new(ParticipantRef::Cell(spec_id))
                        .with_role("spec")?
                        .with_normalized_label(norm_label.clone())?
                        .with_contexts(vec![ctx_spec.clone()])
                        .with_invariant_states(vec![InvariantState::new(
                            inv_tested.clone(),
                            InvariantSatisfaction::Satisfied,
                        )])
                        .with_typed_relations(vec![TypedRelation::new(
                            sym_id_str.as_str(),
                            "corresponds_to",
                            sid.as_str(),
                        )?]),
                );
            }
            if !has_test {
                findings.push(CorrespondenceFinding {
                    id: format!("corr:untested-spec:{sym_id_str}:{sid}"),
                    polarity: "diverging".to_owned(),
                    confidence: 0.9,
                    participants: vec![
                        info.label.clone(),
                        match (spath, sline) {
                            (Some(p), Some(l)) => format!("{slabel} ({p}:{l})"),
                            _ => slabel.clone(),
                        },
                    ],
                    summary: format!(
                        "Spec-linked symbol `{}` has no indexed test coverage",
                        info.label
                    ),
                    differences: vec![
                        "invariant:test_coverage satisfied in spec, failed in code".to_owned()
                    ],
                });
            }
        }
    }

    if subjects.len() >= 2 {
        let input = CorrespondenceDetectionInput::new(
            ctx_code,
            Id::new("prov:codegraphen:correspondence")?,
            subjects,
        )
        .with_scope(CorrespondenceScope::Cells);
        let result = derive_correspondence_candidates(input)?;
        for cand in result.candidates.into_iter().take(12) {
            let participants: Vec<String> = cand
                .participants
                .iter()
                .map(|p| p.participant.id().as_str().to_owned())
                .collect();
            let differences: Vec<String> = cand
                .difference_witnesses
                .iter()
                .map(|d| format!("{:?} ({:?})", d.difference_kind, d.severity))
                .collect();
            if differences.is_empty() && cand.overlap_witnesses.is_empty() {
                continue;
            }
            let polarity = format!("{:?}", cand.polarity).to_lowercase();
            let summary = if differences.is_empty() {
                format!(
                    "{} structural overlap witness(es) across code/spec",
                    cand.overlap_witnesses.len()
                )
            } else {
                format!(
                    "{} overlap, {} difference witness(es)",
                    cand.overlap_witnesses.len(),
                    differences.len()
                )
            };
            findings.push(CorrespondenceFinding {
                id: cand.id.as_str().to_owned(),
                polarity,
                confidence: cand.confidence.value(),
                participants,
                summary,
                differences,
            });
        }
    }
    Ok(findings)
}

/// Computes bounded minimum vertex-cut sets and articulation points separating `from` and `to`.
pub fn compute_cut(
    db: &CodeGraphDb,
    space_id: &Id,
    from: &str,
    to: &str,
    max_depth: usize,
) -> Result<CutReport> {
    compute_cut_with_options(db, space_id, from, to, max_depth, false)
}

/// Computes bounded minimum vertex-cut sets with optional indirect dispatch edges
/// (`possible_calls`, `implements_method`) and a closure/soundness certificate.
pub fn compute_cut_with_options(
    db: &CodeGraphDb,
    space_id: &Id,
    from: &str,
    to: &str,
    max_depth: usize,
    include_indirect: bool,
) -> Result<CutReport> {
    let from_id_str = db.resolve_target_cell(from)?;
    let to_id_str = db.resolve_target_cell(to)?;
    let from_id = Id::new(from_id_str.clone())?;
    let to_id = Id::new(to_id_str.clone())?;

    let mut reach_opts = TraversalOptions::new()
        .with_relation_type("calls")
        .with_max_depth(max_depth.max(CUT_MAX_DEPTH));
    if include_indirect {
        reach_opts = reach_opts
            .with_relation_type("possible_calls")
            .with_relation_type("implements_method");
    }
    let reach_query = ReachabilityQuery::new(space_id.clone(), from_id.clone(), to_id.clone())
        .with_options(reach_opts);
    let reachable = reachable_in(db.space_store(), &reach_query)?
        .shortest_path
        .is_some();

    let mut subgraph_input = SubgraphAnalyticsInput::new(space_id.clone())
        .with_seed_cell_ids([from_id, to_id])
        .with_relation_type("calls")?
        .in_direction(TraversalDirection::Outgoing)
        .with_excluded_cell_type("code.unresolved")?
        .with_max_depth(max_depth.max(CUT_MAX_DEPTH))
        .with_max_cells(CUT_MAX_CELLS)
        .with_between_seeds_only(true);
    if include_indirect {
        subgraph_input = subgraph_input
            .with_relation_type("possible_calls")?
            .with_relation_type("implements_method")?;
    }
    let subgraph = analyze_subgraph_in(db.space_store(), &subgraph_input)?;

    let mut min_cut_sets = Vec::new();
    for cut_set in &subgraph.min_cut_cell_sets {
        if cut_set.is_empty() {
            continue;
        }
        let mut nodes = Vec::with_capacity(cut_set.len());
        for cid in cut_set {
            nodes.push(db.load_hop_node_meta(cid.as_str(), 1, "min_cut".to_owned())?);
        }
        min_cut_sets.push(nodes);
    }

    let mut articulation_points = Vec::new();
    for aid in &subgraph.articulation_cell_ids {
        if aid.as_str() != from_id_str && aid.as_str() != to_id_str {
            articulation_points.push(db.load_hop_node_meta(
                aid.as_str(),
                1,
                "articulation".to_owned(),
            )?);
        }
    }

    let mut indirect_candidates = Vec::new();
    let mut seen_cand = BTreeSet::new();
    let mut cone_ids: BTreeSet<String> = subgraph
        .impact_cone_cell_ids
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    cone_ids.insert(from_id_str.clone());
    cone_ids.insert(to_id_str.clone());

    for node_id in &cone_ids {
        for (cid, _kind, label, rel, rel_path, start_line, conf, is_test, _ctx) in db
            .load_typed_incoming(
                node_id,
                &["possible_calls", "references", "implements_method"],
            )?
        {
            if seen_cand.insert((cid.clone(), rel.clone())) {
                indirect_candidates.push(CandidateCaller {
                    id: cid,
                    label,
                    rel_path,
                    start_line,
                    relation_type: rel,
                    confidence_pct: (conf.clamp(0.0, 1.0) * 100.0).round() as u8,
                    is_test,
                });
            }
        }
    }
    let indirect_cone_summary = if indirect_candidates.is_empty() {
        Some("indirect_in_cone: 0".to_owned())
    } else {
        let preview: Vec<String> = indirect_candidates
            .iter()
            .take(3)
            .map(|c| match (&c.rel_path, c.start_line) {
                (Some(p), Some(l)) => {
                    let b = p.rsplit('/').next().unwrap_or(p);
                    format!("{b}:{l}")
                }
                _ => c.label.clone(),
            })
            .collect();
        Some(format!(
            "indirect_in_cone: {} ({})",
            indirect_candidates.len(),
            preview.join(", ")
        ))
    };
    let soundness_certificate = if indirect_candidates.is_empty() {
        None
    } else {
        Some(build_soundness_certificate(db, &indirect_candidates, false))
    };
    let condensed_dag =
        build_condensed_st_dag(db, &from_id_str, &to_id_str, &cone_ids, include_indirect);

    let mut direct_to_callers_in_cone = Vec::new();
    let mut seen_to = BTreeSet::new();
    for (cid, _kind, label, _rel, rel_path, start_line, _conf, _is_test, _ctx) in
        db.load_typed_incoming(&to_id_str, &["calls"])?
    {
        if cid != to_id_str && cone_ids.contains(&cid) && seen_to.insert(cid) {
            let loc = match (rel_path.as_deref(), start_line) {
                (Some(p), Some(l)) => {
                    let b = p.rsplit('/').next().unwrap_or(p);
                    format!("{b}:{l}")
                }
                _ => "unresolved".to_owned(),
            };
            direct_to_callers_in_cone.push(format!("{label} ({loc})"));
        }
    }
    direct_to_callers_in_cone.sort();
    direct_to_callers_in_cone.truncate(8);

    let repo_root = db.load_repo_root().ok().flatten();
    let mut min_cut_snippets = Vec::new();
    let mut seen_cut_id = BTreeSet::new();
    for set in &min_cut_sets {
        for n in set {
            if min_cut_snippets.len() >= 4 || !seen_cut_id.insert(n.id.clone()) {
                continue;
            }
            let snip =
                load_call_site_line(repo_root.as_deref(), n.rel_path.as_deref(), n.start_line)
                    .or_else(|| db.load_payload(&n.id).ok().flatten().map(|p| p.signature));
            if let Some(s) = snip {
                let loc = match (n.rel_path.as_deref(), n.start_line) {
                    (Some(p), Some(l)) => {
                        let b = p.rsplit('/').next().unwrap_or(p);
                        format!("{b}:{l}")
                    }
                    _ => "unresolved".to_owned(),
                };
                min_cut_snippets.push(format!("{} ({loc}): {s}", n.label));
            }
        }
    }

    Ok(CutReport {
        from: db.load_hop_node_meta(&from_id_str, 0, "source".to_owned())?,
        to: db.load_hop_node_meta(&to_id_str, 0, "target".to_owned())?,
        reachable,
        min_cut_sets,
        articulation_points,
        bridge_count: subgraph.bridge_incidence_ids.len(),
        subgraph_cells: subgraph.impact_cone_cell_ids.len(),
        truncated: subgraph.truncated,
        soundness_certificate,
        condensed_dag,
        indirect_cone_summary,
        min_cut_snippets,
        direct_to_callers_in_cone,
    })
}

fn build_condensed_st_dag(
    db: &CodeGraphDb,
    from_id: &str,
    to_id: &str,
    cone_ids: &BTreeSet<String>,
    include_indirect: bool,
) -> Vec<String> {
    if cone_ids.len() < 2 {
        return Vec::new();
    }
    let rels: &[&str] = if include_indirect {
        &["calls", "possible_calls", "implements_method"]
    } else {
        &["calls"]
    };
    let Ok(all_edges) = db.load_typed_edges_by_types(rels) else {
        return Vec::new();
    };
    let mut adj: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (u, v, _, _) in all_edges {
        if u != v && cone_ids.contains(&u) && cone_ids.contains(&v) {
            adj.entry(u).or_default().push(v);
        }
    }
    for list in adj.values_mut() {
        list.sort();
        list.dedup();
    }
    let label_of = |id: &str| -> String {
        if let Ok(m) = db.load_hop_node_meta(id, 0, "dag".to_owned()) {
            match (m.rel_path.as_deref(), m.start_line) {
                (Some(p), Some(line)) if m.label.len() <= 3 => {
                    let base = p.rsplit('/').next().unwrap_or(p);
                    format!("{} ({base}:{line})", m.label)
                }
                _ => m.label,
            }
        } else {
            id.to_owned()
        }
    };
    let mut paths: Vec<Vec<String>> = Vec::new();
    let mut queue: VecDeque<Vec<String>> = VecDeque::from([vec![from_id.to_owned()]]);
    let mut seen_states: BTreeSet<String> = BTreeSet::new();
    while let Some(path) = queue.pop_front() {
        if paths.len() >= 10 || path.len() > 10 {
            continue;
        }
        let Some(cur) = path.last() else {
            continue;
        };
        if cur == to_id {
            paths.push(path);
            continue;
        }
        let Some(nexts) = adj.get(cur) else {
            continue;
        };
        for nx in nexts.iter().take(4) {
            if path.contains(nx) {
                continue;
            }
            let key = format!("{cur}->{nx}:{}", path.len());
            if seen_states.insert(key) {
                let mut np = path.clone();
                np.push(nx.clone());
                queue.push_back(np);
            }
        }
    }
    paths
        .into_iter()
        .map(|p| {
            p.iter()
                .map(|id| label_of(id))
                .collect::<Vec<_>>()
                .join(" -> ")
        })
        .collect()
}

fn graph_path_ids(path: &GraphPath) -> Vec<String> {
    let mut ids = vec![path.start_cell_id.as_str().to_owned()];
    for step in &path.steps {
        ids.push(step.to_cell_id.as_str().to_owned());
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(id: &str, from: &str, to: &str) -> GraphEdge {
        GraphEdge {
            id: id.to_owned(),
            from: from.to_owned(),
            to: to.to_owned(),
        }
    }

    #[test]
    fn dual_scoped_cycle_rejects_figure_eight_without_shared_simple_cycle() {
        // `a <-> c` and `b <-> c` share one SCC `{a, b, c}`, but NO simple cycle
        // contains both `a` and `b` when `c` is in neither scope.
        let edges = vec![
            edge("e1", "a", "c"),
            edge("e2", "c", "a"),
            edge("e3", "b", "c"),
            edge("e4", "c", "b"),
        ];
        let scope_a = BTreeSet::from(["a".to_owned()]);
        let scope_b = BTreeSet::from(["b".to_owned()]);
        assert_eq!(find_dual_scoped_cycle(&edges, &scope_a, &scope_b), None);
    }

    #[test]
    fn dual_scoped_cycle_exact_johnson_fallback_handles_blocking_shortest_path() {
        // Shortest path `a -> x -> b` blocks the only return path `b -> x -> a`,
        // forcing the exact Johnson fallback to discover `a -> y -> z -> b -> x -> a`.
        let edges = vec![
            edge("e1", "a", "x"),
            edge("e2", "x", "b"),
            edge("e3", "b", "x"),
            edge("e4", "x", "a"),
            edge("e5", "a", "y"),
            edge("e6", "y", "z"),
            edge("e7", "z", "b"),
        ];
        let scope_a = BTreeSet::from(["a".to_owned()]);
        let scope_b = BTreeSet::from(["b".to_owned()]);
        let cycle = find_dual_scoped_cycle(&edges, &scope_a, &scope_b)
            .expect("must find simple cycle a -> y -> z -> b -> x -> a");
        assert!(cycle.contains(&"a".to_owned()));
        assert!(cycle.contains(&"b".to_owned()));
        let unique: BTreeSet<&str> = cycle.iter().map(String::as_str).collect();
        assert_eq!(unique.len(), cycle.len(), "cycle must be elementary: {cycle:?}");
    }

    #[test]
    fn dual_scoped_cycle_finds_shared_scc_cycle_past_60_pure_primary_cycles() {
        // Single SCC containing 60 pure-`scope_a` cycles around hub `a_hub` plus one
        // cycle touching `b_node`. Must never truncate before finding `b_node`.
        let mut edges = Vec::new();
        for i in 0..60 {
            let leaf = format!("a_leaf_{i:02}");
            edges.push(edge(&format!("ea1_{i}"), "a_hub", &leaf));
            edges.push(edge(&format!("ea2_{i}"), &leaf, "a_hub"));
        }
        edges.push(edge("eb1", "a_hub", "b_node"));
        edges.push(edge("eb2", "b_node", "a_hub"));

        let mut scope_a = BTreeSet::from(["a_hub".to_owned()]);
        for i in 0..60 {
            scope_a.insert(format!("a_leaf_{i:02}"));
        }
        let scope_b = BTreeSet::from(["b_node".to_owned()]);
        let cycle = find_dual_scoped_cycle(&edges, &scope_a, &scope_b)
            .expect("must find cycle touching both scope_a and scope_b");
        assert_eq!(cycle, vec!["a_hub".to_owned(), "b_node".to_owned()]);
    }

    #[test]
    fn dual_scoped_cycle_prunes_dense_clique_separated_by_articulation_point() {
        // Dense K_16 clique containing primary `k_00` connected through a single
        // articulation point `cut` to secondary `b_node`. Without biconnected-component
        // pruning, Johnson would enumerate ~16! cycles inside K_16 before returning None.
        let mut edges = Vec::new();
        let mut id = 0usize;
        let nodes: Vec<String> = (0..16)
            .map(|i| format!("k_{i:02}"))
            .chain(std::iter::once("cut".to_owned()))
            .collect();
        for (i, u) in nodes.iter().enumerate() {
            for (j, v) in nodes.iter().enumerate() {
                if i != j {
                    id += 1;
                    edges.push(edge(&format!("ek_{id}"), u, v));
                }
            }
        }
        edges.push(edge("eb_1", "cut", "b_node"));
        edges.push(edge("eb_2", "b_node", "cut"));

        let scope_a = BTreeSet::from(["k_00".to_owned()]);
        let scope_b = BTreeSet::from(["b_node".to_owned()]);
        assert_eq!(find_dual_scoped_cycle(&edges, &scope_a, &scope_b), None);
    }

    #[test]
    fn dual_scoped_cycle_prunes_biconnected_dense_clique_with_directed_bottleneck() {
        // Strongly connected AND undirected-biconnected graph: bidirectional K_16 clique
        // containing primary `p` plus `x` and `y`, with `x -> q`, `q -> x`, `x -> z`,
        // `z -> q`, `z -> y` where `q` is the sole secondary vertex. Every route through
        // `q` must revisit `x`, so no elementary cycle exists. Directed bottleneck pruning
        // must reject `(p, q)` in polynomial time instead of enumerating K_16 cycles.
        let mut edges = Vec::new();
        let mut id = 0usize;
        let mut nodes: Vec<String> = vec!["p".to_owned(), "x".to_owned(), "y".to_owned()];
        for i in 0..13 {
            nodes.push(format!("c_{i:02}"));
        }
        for (i, u) in nodes.iter().enumerate() {
            for (j, v) in nodes.iter().enumerate() {
                if i != j {
                    id += 1;
                    edges.push(edge(&format!("ec_{id}"), u, v));
                }
            }
        }
        edges.push(edge("eb1", "x", "q"));
        edges.push(edge("eb2", "q", "x"));
        edges.push(edge("eb3", "x", "z"));
        edges.push(edge("eb4", "z", "q"));
        edges.push(edge("eb5", "z", "y"));

        let scope_a = BTreeSet::from(["p".to_owned()]);
        let scope_b = BTreeSet::from(["q".to_owned()]);
        assert_eq!(find_dual_scoped_cycle(&edges, &scope_a, &scope_b), None);
    }
}

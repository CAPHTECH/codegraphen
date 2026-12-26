//! Disposable BoDD Phase B implementation for [`crate::scope_spec`].
//!
//! Pure in-memory implementations of path/glob scope matching, Tarjan SCC-pruned
//! Johnson scoped elementary cycle enumeration, scoped crate-layer order analysis,
//! and audit snapshot slice filtering. Performs zero filesystem, environment, time,
//! network, or database I/O.

use crate::model::CycleWitness;
use crate::scope_spec::{
    AuditCellRecord, AuditEdgeRecord, CycleScopeMode, ScopeError, ScopePathMatcher,
    ScopedAuditFilter, ScopedAuditFilterInput, ScopedAuditFilterResult, ScopedCycleEngine,
    ScopedCycleInput, ScopedLayerOrderEngine, ScopedLayerOrderInput, ScopedLayerOrderResult,
};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use higher_graphen_core::Id;
use higher_graphen_structure::space::{FiniteOrderRelationSet, OrderRelation};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Normalizes a repository-relative path or pattern to POSIX separators with
/// leading `./` and `/` segments removed.
fn normalize_rel_path(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let mut s = replaced.as_str();
    loop {
        if let Some(rest) = s.strip_prefix("./") {
            s = rest;
        } else if let Some(rest) = s.strip_prefix('/') {
            s = rest;
        } else {
            break;
        }
    }
    s.to_owned()
}

/// Returns `true` if `pattern` contains glob metacharacters (`*`, `?`, `[`, `{`).
fn has_glob_meta(pattern: &str) -> bool {
    pattern.contains(['*', '?', '[', '{'])
}

/// Default glob/path matcher implementation (Phase B volatile implementation).
#[derive(Clone, Debug)]
pub struct DefaultScopePathMatcher {
    patterns: Vec<String>,
    glob_set: GlobSet,
}

impl ScopePathMatcher for DefaultScopePathMatcher {
    fn compile(patterns: &[String]) -> Result<Self, ScopeError> {
        if patterns.is_empty() {
            return Err(ScopeError::EmptyPattern);
        }

        let mut builder = GlobSetBuilder::new();
        for original in patterns {
            if original.trim().is_empty() {
                return Err(ScopeError::EmptyPattern);
            }
            let normalized = normalize_rel_path(original);
            if normalized.is_empty() {
                return Err(ScopeError::EmptyPattern);
            }

            if normalized.ends_with('/') {
                let dir_prefix = normalized.trim_end_matches('/');
                if dir_prefix.is_empty() {
                    return Err(ScopeError::EmptyPattern);
                }
                let expanded = format!("{dir_prefix}/**");
                let glob = GlobBuilder::new(&expanded)
                    .literal_separator(true)
                    .build()
                    .map_err(|err| ScopeError::InvalidGlob {
                        pattern: original.clone(),
                        reason: err.to_string(),
                    })?;
                builder.add(glob);
            } else if has_glob_meta(&normalized) {
                let glob = GlobBuilder::new(&normalized)
                    .literal_separator(true)
                    .build()
                    .map_err(|err| ScopeError::InvalidGlob {
                        pattern: original.clone(),
                        reason: err.to_string(),
                    })?;
                builder.add(glob);
            } else {
                let exact = GlobBuilder::new(&normalized)
                    .literal_separator(true)
                    .build()
                    .map_err(|err| ScopeError::InvalidGlob {
                        pattern: original.clone(),
                        reason: err.to_string(),
                    })?;
                let descendant = GlobBuilder::new(&format!("{normalized}/**"))
                    .literal_separator(true)
                    .build()
                    .map_err(|err| ScopeError::InvalidGlob {
                        pattern: original.clone(),
                        reason: err.to_string(),
                    })?;
                builder.add(exact);
                builder.add(descendant);
            }
        }

        let glob_set = builder.build().map_err(|err| ScopeError::InvalidGlob {
            pattern: patterns.join(", "),
            reason: err.to_string(),
        })?;

        Ok(Self {
            patterns: patterns.to_vec(),
            glob_set,
        })
    }

    fn is_match(&self, rel_path: &str) -> bool {
        let normalized = normalize_rel_path(rel_path);
        if normalized.is_empty() {
            return false;
        }
        self.glob_set.is_match(&normalized)
    }

    fn filter_paths(&self, indexed_paths: &[String]) -> Result<BTreeSet<String>, ScopeError> {
        let mut matched = BTreeSet::new();
        for path in indexed_paths {
            let normalized = normalize_rel_path(path);
            if !normalized.is_empty() && self.glob_set.is_match(&normalized) {
                matched.insert(normalized);
            }
        }
        if matched.is_empty() {
            Err(ScopeError::NoMatchedFiles {
                patterns: self.patterns.clone(),
            })
        } else {
            Ok(matched)
        }
    }
}

/// Default SCC-pruned scoped cycle enumerator (Phase B volatile implementation).
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultScopedCycleEngine;

impl ScopedCycleEngine for DefaultScopedCycleEngine {
    fn find_scoped_cycles(&self, input: &ScopedCycleInput) -> Vec<CycleWitness> {
        if input.max_cycles == 0 || input.in_scope_vertices.is_empty() || input.edges.is_empty() {
            return Vec::new();
        }

        // Step 1: Filter self-loops (and out-of-scope edges in ClosedSubgraph mode),
        // collapsing parallel edges deterministically to the lexicographically smallest edge ID.
        let mut adj_map: BTreeMap<&str, BTreeMap<&str, &str>> = BTreeMap::new();
        let mut vertex_set: BTreeSet<&str> = BTreeSet::new();
        for edge in &input.edges {
            if edge.from == edge.to {
                continue;
            }
            if input.mode == CycleScopeMode::ClosedSubgraph
                && (!input.in_scope_vertices.contains(&edge.from)
                    || !input.in_scope_vertices.contains(&edge.to))
            {
                continue;
            }
            vertex_set.insert(edge.from.as_str());
            vertex_set.insert(edge.to.as_str());
            adj_map
                .entry(edge.from.as_str())
                .or_default()
                .entry(edge.to.as_str())
                .and_modify(|cur| {
                    if edge.id.as_str() < *cur {
                        *cur = edge.id.as_str();
                    }
                })
                .or_insert(edge.id.as_str());
        }

        if vertex_set.is_empty() {
            return Vec::new();
        }

        let vertices: Vec<&str> = vertex_set.into_iter().collect();
        let n = vertices.len();
        let vertex_to_idx: BTreeMap<&str, usize> = vertices
            .iter()
            .enumerate()
            .map(|(i, &name)| (name, i))
            .collect();

        let is_in_scope: Vec<bool> = vertices
            .iter()
            .map(|&name| input.in_scope_vertices.contains(name))
            .collect();
        let scope_seeds: Vec<usize> = is_in_scope
            .iter()
            .enumerate()
            .filter_map(|(i, &in_s)| in_s.then_some(i))
            .collect();
        if scope_seeds.is_empty() {
            return Vec::new();
        }

        let mut fwd_adj: Vec<Vec<(usize, &str)>> = vec![Vec::new(); n];
        let mut rev_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (&from_name, targets) in &adj_map {
            let Some(&u) = vertex_to_idx.get(from_name) else {
                continue;
            };
            for (&to_name, &edge_id) in targets {
                let Some(&v) = vertex_to_idx.get(to_name) else {
                    continue;
                };
                fwd_adj[u].push((v, edge_id));
                rev_adj[v].push(u);
            }
        }

        // Step 2: Bidirectional reachability pruning from in-scope vertices.
        // Any vertex participating in a cycle touching an in-scope vertex must be
        // both forward-reachable from and backward-reachable to the in-scope set.
        let fwd_reach = bfs_reachable(n, &scope_seeds, |u| fwd_adj[u].iter().map(|&(v, _)| v));
        let bwd_reach = bfs_reachable(n, &scope_seeds, |u| rev_adj[u].iter().copied());
        let active: Vec<bool> = (0..n).map(|i| fwd_reach[i] && bwd_reach[i]).collect();

        let active_verts: Vec<usize> = (0..n).filter(|&i| active[i]).collect();
        if active_verts.len() < 2 {
            return Vec::new();
        }

        // Build compact subgraph on bidirectional-reachable vertices.
        let mut global_to_sub: Vec<Option<usize>> = vec![None; n];
        for (sub_i, &g_i) in active_verts.iter().enumerate() {
            global_to_sub[g_i] = Some(sub_i);
        }
        let sub_n = active_verts.len();
        let mut sub_adj: Vec<Vec<(usize, &str)>> = vec![Vec::new(); sub_n];
        for (sub_u, &g_u) in active_verts.iter().enumerate() {
            for &(g_v, edge_id) in &fwd_adj[g_u] {
                if let Some(sub_v) = global_to_sub[g_v] {
                    sub_adj[sub_u].push((sub_v, edge_id));
                }
            }
        }

        // Step 3: Tarjan SCC decomposition on bidirectional-reachable subgraph.
        // Retain only non-trivial SCCs (`len >= 2`) containing at least one in-scope vertex.
        let mut scoped_sccs: Vec<Vec<usize>> = tarjan_sccs_from(&sub_adj, 0..sub_n, 0)
            .into_iter()
            .filter(|comp| {
                comp.len() >= 2 && comp.iter().any(|&sub_u| is_in_scope[active_verts[sub_u]])
            })
            .collect();

        // Sort SCCs deterministically by their smallest vertex name.
        for comp in &mut scoped_sccs {
            comp.sort_unstable();
        }
        scoped_sccs.sort_unstable_by_key(|comp| comp.first().copied().unwrap_or(usize::MAX));

        // Step 4: For each scoped SCC, order in-scope vertices BEFORE out-of-scope vertices
        // and run Johnson's algorithm rooted strictly on in-scope indices `0..in_scope_count`.
        // Pure-legacy cycles live exclusively in `in_scope_count..m` and are never explored.
        let mut results: Vec<CycleWitness> = Vec::new();
        for comp in scoped_sccs {
            if results.len() >= input.max_cycles {
                break;
            }
            enumerate_scc_scoped_cycles(
                &comp,
                &active_verts,
                &vertices,
                &is_in_scope,
                &sub_adj,
                input.max_cycles,
                &mut results,
            );
        }

        results.sort_by(|a, b| a.vertex_cell_ids.cmp(&b.vertex_cell_ids));
        results
    }
}

/// Computes reachability over `0..n` starting from `seeds` using an explicit BFS queue.
fn bfs_reachable<I, F>(n: usize, seeds: &[usize], neighbors: F) -> Vec<bool>
where
    I: Iterator<Item = usize>,
    F: Fn(usize) -> I,
{
    let mut visited = vec![false; n];
    let mut queue = VecDeque::new();
    for &seed in seeds {
        if seed < n && !visited[seed] {
            visited[seed] = true;
            queue.push_back(seed);
        }
    }
    while let Some(u) = queue.pop_front() {
        for v in neighbors(u) {
            if v < n && !visited[v] {
                visited[v] = true;
                queue.push_back(v);
            }
        }
    }
    visited
}

/// Iterative Tarjan SCC algorithm on the induced subgraph `{v | v >= min_vertex}`
/// reachable from `start_vertices`.
fn tarjan_sccs_from(
    adj: &[Vec<(usize, &str)>],
    start_vertices: impl IntoIterator<Item = usize>,
    min_vertex: usize,
) -> Vec<Vec<usize>> {
    let n = adj.len();
    let mut index: Vec<Option<usize>> = vec![None; n];
    let mut lowlink: Vec<usize> = vec![0; n];
    let mut on_stack: Vec<bool> = vec![false; n];
    let mut tarjan_stack: Vec<usize> = Vec::new();
    let mut next_index: usize = 0;
    let mut sccs: Vec<Vec<usize>> = Vec::new();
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
                let w = adj[v][*edge_pos].0;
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

/// Enumerates scoped elementary cycles inside a single strongly connected component
/// by placing all in-scope vertices at indices `0..in_scope_count` and running
/// Tarjan-pruned iterative Johnson's algorithm rooted exclusively on `0..in_scope_count`.
fn enumerate_scc_scoped_cycles(
    comp: &[usize],
    active_verts: &[usize],
    vertices: &[&str],
    is_in_scope: &[bool],
    sub_adj: &[Vec<(usize, &str)>],
    max_cycles: usize,
    results: &mut Vec<CycleWitness>,
) {
    let mut in_scope_sub: Vec<usize> = Vec::new();
    let mut out_scope_sub: Vec<usize> = Vec::new();
    for &sub_u in comp {
        if is_in_scope[active_verts[sub_u]] {
            in_scope_sub.push(sub_u);
        } else {
            out_scope_sub.push(sub_u);
        }
    }
    // Both partitions are already sorted by `sub_u`, which matches lexicographical vertex order.
    let in_scope_count = in_scope_sub.len();
    let mut local_to_sub = in_scope_sub;
    local_to_sub.extend(out_scope_sub);

    let m = local_to_sub.len();
    let local_to_name: Vec<&str> = local_to_sub
        .iter()
        .map(|&sub_u| vertices[active_verts[sub_u]])
        .collect();

    let mut sub_to_local: BTreeMap<usize, usize> = BTreeMap::new();
    for (local_i, &sub_u) in local_to_sub.iter().enumerate() {
        sub_to_local.insert(sub_u, local_i);
    }

    let mut scc_adj: Vec<Vec<(usize, &str)>> = vec![Vec::new(); m];
    for (local_u, &sub_u) in local_to_sub.iter().enumerate() {
        for &(sub_v, edge_id) in &sub_adj[sub_u] {
            if let Some(&local_v) = sub_to_local.get(&sub_v) {
                scc_adj[local_u].push((local_v, edge_id));
            }
        }
        scc_adj[local_u].sort_unstable_by_key(|&(local_v, _)| local_v);
    }

    for root in 0..in_scope_count {
        if results.len() >= max_cycles {
            break;
        }
        // Compute the SCC containing `root` within the induced subgraph `root..m`.
        let mut root_sccs = tarjan_sccs_from(&scc_adj, std::iter::once(root), root);
        let Some(root_scc) = root_sccs.pop() else {
            continue;
        };
        if root_scc.len() < 2 {
            continue;
        }

        let mut in_root_scc = vec![false; m];
        for &u in &root_scc {
            in_root_scc[u] = true;
        }

        let mut pruned_adj: Vec<Vec<(usize, &str)>> = vec![Vec::new(); m];
        for &u in &root_scc {
            for &(v, edge_id) in &scc_adj[u] {
                if in_root_scc[v] {
                    pruned_adj[u].push((v, edge_id));
                }
            }
        }

        johnson_circuits_from_root(root, &pruned_adj, &local_to_name, max_cycles, results);
    }
}

/// Frame for iterative Johnson elementary-circuit DFS.
struct CircuitFrame {
    vertex: usize,
    next_edge_idx: usize,
    found_cycle: bool,
}

/// Iterative Johnson elementary-circuit search rooted at `root` inside its pruned SCC.
fn johnson_circuits_from_root(
    root: usize,
    adj: &[Vec<(usize, &str)>],
    local_to_name: &[&str],
    max_cycles: usize,
    results: &mut Vec<CycleWitness>,
) {
    let m = adj.len();
    let mut blocked = vec![false; m];
    let mut block_map: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); m];
    let mut stack_v: Vec<usize> = Vec::new();
    let mut stack_e: Vec<&str> = Vec::new();
    let mut frames: Vec<CircuitFrame> = Vec::new();

    blocked[root] = true;
    stack_v.push(root);
    frames.push(CircuitFrame {
        vertex: root,
        next_edge_idx: 0,
        found_cycle: false,
    });

    while let Some(frame) = frames.last_mut() {
        if results.len() >= max_cycles {
            break;
        }
        let v = frame.vertex;
        if frame.next_edge_idx < adj[v].len() {
            let (w, edge_id) = adj[v][frame.next_edge_idx];
            frame.next_edge_idx += 1;

            if w == root {
                if stack_v.len() >= 2 {
                    stack_e.push(edge_id);
                    results.push(canonicalize_cycle(&stack_v, &stack_e, local_to_name));
                    stack_e.pop();
                    frame.found_cycle = true;
                }
            } else if !blocked[w] {
                blocked[w] = true;
                stack_v.push(w);
                stack_e.push(edge_id);
                frames.push(CircuitFrame {
                    vertex: w,
                    next_edge_idx: 0,
                    found_cycle: false,
                });
            }
        } else if let Some(finished) = frames.pop() {
            stack_v.pop();
            stack_e.pop();
            if finished.found_cycle {
                johnson_unblock(finished.vertex, &mut blocked, &mut block_map);
                if let Some(parent) = frames.last_mut() {
                    parent.found_cycle = true;
                }
            } else {
                for &(w, _) in &adj[finished.vertex] {
                    block_map[w].insert(finished.vertex);
                }
            }
        }
    }
}

/// Iterative Johnson `UNBLOCK` procedure.
fn johnson_unblock(start: usize, blocked: &mut [bool], block_map: &mut [BTreeSet<usize>]) {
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

/// Converts a discovered cycle into a canonically rotated [`CycleWitness`] whose
/// first vertex is lexicographically smallest.
fn canonicalize_cycle(
    stack_v: &[usize],
    stack_e: &[&str],
    local_to_name: &[&str],
) -> CycleWitness {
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
    let mut vertex_cell_ids = Vec::with_capacity(len);
    let mut edge_ids = Vec::with_capacity(len);
    for offset in 0..len {
        let idx = (min_pos + offset) % len;
        if let Some(&local_v) = stack_v.get(idx) {
            if let Some(&name) = local_to_name.get(local_v) {
                vertex_cell_ids.push(name.to_owned());
            }
        }
        if let Some(&edge_id) = stack_e.get(idx) {
            edge_ids.push(edge_id.to_owned());
        }
    }

    CycleWitness {
        vertex_cell_ids,
        edge_ids,
    }
}

/// Filters cross-crate file evidences under `(in_scope_files, mode)` into a
/// deduplicated, lexicographically sorted list of `(from_crate, to_crate)` edges
/// without running full `FiniteOrderRelationSet` order analysis.
pub(crate) fn filter_scoped_crate_edges(
    evidences: &[crate::scope_spec::CrateDepEvidence],
    in_scope_files: &BTreeSet<String>,
    mode: CycleScopeMode,
) -> Vec<(String, String)> {
    let normalized_scope: BTreeSet<String> = in_scope_files
        .iter()
        .map(|p| normalize_rel_path(p))
        .collect();

    let mut scoped_edges_set: BTreeSet<(String, String)> = BTreeSet::new();
    for ev in evidences {
        if ev.from_crate == ev.to_crate || ev.from_crate.is_empty() || ev.to_crate.is_empty() {
            continue;
        }
        let from_in = normalized_scope.contains(&normalize_rel_path(&ev.from_file));
        let to_in = normalized_scope.contains(&normalize_rel_path(&ev.to_file));
        let keep = match mode {
            CycleScopeMode::Intersecting => from_in || to_in,
            CycleScopeMode::ClosedSubgraph => from_in && to_in,
        };
        if keep {
            scoped_edges_set.insert((ev.from_crate.clone(), ev.to_crate.clone()));
        }
    }

    scoped_edges_set.into_iter().collect()
}

/// Default scoped crate-layer order violation engine (Phase B volatile implementation).
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultScopedLayerOrderEngine;

impl ScopedLayerOrderEngine for DefaultScopedLayerOrderEngine {
    fn compute_scoped_layer_violations(
        &self,
        input: &ScopedLayerOrderInput,
    ) -> ScopedLayerOrderResult {
        let scoped_crate_edges =
            filter_scoped_crate_edges(&input.evidences, &input.in_scope_files, input.mode);
        let violation_count = evaluate_finite_order_violations(&scoped_crate_edges);

        ScopedLayerOrderResult {
            scoped_crate_edges,
            violation_count,
        }
    }
}

/// Evaluates crate-layer monotonicity obstructions via `FiniteOrderRelationSet::analyze()`.
fn evaluate_finite_order_violations(crate_edges: &[(String, String)]) -> usize {
    if crate_edges.is_empty() {
        return 0;
    }
    let Ok(space_id) = Id::new("space:codegraphen") else {
        return 0;
    };
    let Ok(mut set) = FiniteOrderRelationSet::new(
        space_id.clone(),
        space_id.clone(),
        "depends_on",
        Vec::<Id>::new(),
    ) else {
        return 0;
    };

    let mut elems: BTreeSet<Id> = BTreeSet::new();
    for (idx, (from, to)) in crate_edges.iter().enumerate() {
        let (Ok(fid), Ok(tid), Ok(rel_id)) = (
            Id::new(from.clone()),
            Id::new(to.clone()),
            Id::new(format!("ord:{idx}")),
        ) else {
            continue;
        };
        let Ok(relation) = OrderRelation::new(
            rel_id,
            space_id.clone(),
            "depends_on",
            fid.clone(),
            tid.clone(),
        ) else {
            continue;
        };
        elems.insert(fid);
        elems.insert(tid);
        set = set.with_relation(relation);
    }

    if elems.is_empty() {
        return 0;
    }
    set.element_ids = elems.into_iter().collect();
    set.analyze()
        .map(|analysis| analysis.obstructions.len())
        .unwrap_or(0)
}

/// Default audit snapshot slice filter (Phase B volatile implementation).
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultScopedAuditFilter;

impl ScopedAuditFilter for DefaultScopedAuditFilter {
    fn filter_audit_slice<M: ScopePathMatcher>(
        &self,
        matcher: &M,
        input: &ScopedAuditFilterInput,
    ) -> ScopedAuditFilterResult {
        let normalized_scope: BTreeSet<String> = input
            .in_scope_files
            .iter()
            .map(|p| normalize_rel_path(p))
            .collect();

        let mut cells_by_id: BTreeMap<String, AuditCellRecord> = BTreeMap::new();
        let mut in_scope_cell_ids: BTreeSet<String> = BTreeSet::new();
        for cell in &input.cells {
            if let Some(rel_path) = cell.rel_path.as_deref() {
                if normalized_scope.contains(&normalize_rel_path(rel_path)) {
                    in_scope_cell_ids.insert(cell.cell_id.clone());
                }
            }
            cells_by_id
                .entry(cell.cell_id.clone())
                .or_insert_with(|| cell.clone());
        }

        let mut retained_edges_by_id: BTreeMap<String, AuditEdgeRecord> = BTreeMap::new();
        for edge in &input.edges {
            if !cells_by_id.contains_key(&edge.from_id) || !cells_by_id.contains_key(&edge.to_id) {
                continue;
            }
            let from_in = in_scope_cell_ids.contains(&edge.from_id);
            let to_in = in_scope_cell_ids.contains(&edge.to_id);
            let keep = match input.mode {
                CycleScopeMode::Intersecting => from_in || to_in,
                CycleScopeMode::ClosedSubgraph => from_in && to_in,
            };
            if keep {
                retained_edges_by_id
                    .entry(edge.inc_id.clone())
                    .or_insert_with(|| edge.clone());
            }
        }

        let mut retained_cell_ids = in_scope_cell_ids.clone();
        for edge in retained_edges_by_id.values() {
            retained_cell_ids.insert(edge.from_id.clone());
            retained_cell_ids.insert(edge.to_id.clone());
        }

        let cells: Vec<AuditCellRecord> = retained_cell_ids
            .iter()
            .filter_map(|id| cells_by_id.get(id).cloned())
            .collect();
        let edges: Vec<AuditEdgeRecord> = retained_edges_by_id.into_values().collect();

        let mut skipped_set: BTreeSet<String> = BTreeSet::new();
        for path in &input.skipped_files {
            let normalized = normalize_rel_path(path);
            if !normalized.is_empty() && matcher.is_match(&normalized) {
                skipped_set.insert(normalized);
            }
        }
        let skipped_files: Vec<String> = skipped_set.into_iter().collect();

        ScopedAuditFilterResult {
            in_scope_cell_ids,
            cells,
            edges,
            skipped_files,
        }
    }
}

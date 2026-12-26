//! Dual-scoped elementary cycle search combining biconnected-SCC decomposition,
//! polynomial directed-bottleneck pruning, and exact iterative Johnson fallback.

use crate::hg_dual_graph::{
    directed_bottleneck_probe, directed_sccs_with_edges, dual_bfs_reachable, dual_tarjan_sccs,
    undirected_biconnected_blocks_with_edges, ComponentWithEdges, DualPairOutcome,
};
use crate::scope_spec::GraphEdge;
use std::collections::{BTreeMap, BTreeSet};

/// Finds an elementary directed cycle (`len >= 2`) containing at least one vertex in
/// `scope_a` AND at least one vertex in `scope_b` (which may be distinct vertices),
/// without truncating on unrelated pure-`scope_a` or pure-`scope_b` cycles.
pub(crate) fn find_dual_scoped_cycle(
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
        assert_eq!(
            unique.len(),
            cycle.len(),
            "cycle must be elementary: {cycle:?}"
        );
    }

    #[test]
    fn dual_scoped_cycle_finds_shared_scc_cycle_past_60_pure_primary_cycles() {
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

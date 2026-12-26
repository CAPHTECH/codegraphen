//! Graph decomposition and polynomial directed-bottleneck primitives
//! supporting dual-scoped elementary cycle search.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub(crate) type ComponentWithEdges = (Vec<usize>, Vec<(usize, usize)>);

pub(crate) enum DualPairOutcome {
    FoundCycle(Vec<usize>),
    Impossible,
    Undecided,
}

/// Computes undirected biconnected components `(block_verts, block_dir_edges)` on a
/// component's exact edge list in `O(|V| + |E|)`. Because biconnected blocks partition
/// the undirected edges, `sum(|block_dir_edges|) <= |dir_edges|` — avoiding quadratic
/// rescanning of high-degree articulation vertices.
pub(crate) fn undirected_biconnected_blocks_with_edges(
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
        let (key, bit) = if lu < lv {
            ((lu, lv), 1u8)
        } else {
            ((lv, lu), 2u8)
        };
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
pub(crate) fn directed_sccs_with_edges(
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

pub(crate) fn dual_bfs_reachable(n: usize, seeds: &[usize], adj: &[Vec<usize>]) -> Vec<bool> {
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

pub(crate) fn dual_tarjan_sccs(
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

/// Polynomial fixed-point directed-bottleneck probe for a `(p, q)` pair (`p != q`).
///
/// Tracks `must_fwd` (vertices proved to lie on every `p -> q` leg of any simple cycle
/// through `p` and `q`) and `must_bwd` (vertices proved to lie on every `q -> p` leg).
/// Because the two legs of an elementary cycle are internally vertex-disjoint:
/// - Any `p -> q` path avoiding `must_bwd` paired with a `q -> p` path avoiding its
///   interior yields an elementary cycle immediately (`FoundCycle`).
/// - Any vertex required on both legs, or disconnecting either leg when avoiding the
///   other leg's mandatory vertices, proves no elementary cycle exists (`Impossible`).
pub(crate) fn directed_bottleneck_probe(adj: &[Vec<usize>], p: usize, q: usize) -> DualPairOutcome {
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

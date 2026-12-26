//! Path-scoped cycle detection and audit entrypoints for [`CodeGraphQuery`].

use crate::config::RepoConfig;
use crate::error::Result;
use crate::model::{AuditReport, CycleWitness};
use crate::query::CodeGraphQuery;
use crate::reasoning;
use crate::scope_impl::{
    filter_scoped_crate_edges, DefaultScopePathMatcher, DefaultScopedCycleEngine,
};
use crate::scope_spec::{
    CrateDepEvidence, CycleScopeMode, GraphEdge, ScopePathMatcher, ScopedCycleEngine,
    ScopedCycleInput,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

impl CodeGraphQuery {
    /// Runs HigherGraphen topology/math analysis with extended options
    /// (`curvature`, `tropical`, and all legacy topology modes).
    pub fn topology_with_options(
        &self,
        opts: &crate::topo_v018_host::TopologyOptions,
    ) -> Result<crate::model::TopologyReport> {
        crate::hg_math_cmd::compute_topology_with_options(&self.db, &self.space_id, opts)
    }

    /// Audits repository consistency optionally scoped to `--path` / `paths` globs.
    pub fn audit_scoped(
        &self,
        repo_root: Option<&Path>,
        check_test_coverage: bool,
        scope_paths: &[String],
        scope_mode: CycleScopeMode,
    ) -> Result<AuditReport> {
        let invariants = repo_root
            .map(|root| RepoConfig::load(root, &[]).invariants)
            .unwrap_or_default();
        reasoning::audit_repository_scoped(
            &self.db,
            &self.space_id,
            check_test_coverage,
            &invariants,
            scope_paths,
            scope_mode,
        )
    }

    /// Detects simple directed cycles optionally scoped to `--path` / `paths` globs.
    ///
    /// Delegates to [`Self::cycles`] unchanged when `scope_paths` is empty.
    pub fn cycles_scoped(
        &self,
        relation_type: &str,
        max_cycles: usize,
        scope_paths: &[String],
        scope_mode: CycleScopeMode,
    ) -> Result<Vec<CycleWitness>> {
        if scope_paths.is_empty() {
            return self.cycles(relation_type, max_cycles);
        }

        let matcher = DefaultScopePathMatcher::compile(scope_paths)?;
        let indexed_paths: Vec<String> = self.db.load_indexed_files()?.into_keys().collect();
        let matched_files = matcher.filter_paths(&indexed_paths)?;
        if max_cycles == 0 {
            return Ok(Vec::new());
        }

        let mut in_scope_vertices = BTreeSet::new();
        for (cell_id, rel_path) in self.db.load_all_symbol_paths()? {
            if matched_files.contains(&rel_path) {
                in_scope_vertices.insert(cell_id);
            }
        }
        for rel_path in &matched_files {
            in_scope_vertices.insert(format!("file:{rel_path}"));
            in_scope_vertices.insert(format!("face:mod:{rel_path}"));
        }

        let edges = self.db.load_edges_with_ids_by_type(relation_type)?;
        if relation_type == "depends_on" {
            // Partition `file:*` (and other non-crate) edges from aggregated `crate:* -> crate:*`
            // edges (which form disjoint components). Derive scoped crate edges directly from
            // their supporting `file:* -> file:*` edges without running order-closure analysis.
            let mut file_to_crate: BTreeMap<String, String> = BTreeMap::new();
            for (crate_id, rel_path) in self.db.load_crate_file_memberships()? {
                file_to_crate.insert(rel_path, crate_id);
            }

            let mut evidences = Vec::new();
            let mut non_crate_edges = Vec::new();
            let mut crate_edges = Vec::new();
            for edge in edges {
                if edge.from.starts_with("crate:") && edge.to.starts_with("crate:") {
                    crate_edges.push(edge);
                    continue;
                }
                if let (Some(from_file), Some(to_file)) = (
                    edge.from.strip_prefix("file:"),
                    edge.to.strip_prefix("file:"),
                ) {
                    if let (Some(from_crate), Some(to_crate)) =
                        (file_to_crate.get(from_file), file_to_crate.get(to_file))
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
                non_crate_edges.push(edge);
            }

            let scoped_crate_pairs: BTreeSet<(String, String)> =
                filter_scoped_crate_edges(&evidences, &matched_files, scope_mode)
                    .into_iter()
                    .collect();

            let mut results = DefaultScopedCycleEngine.find_scoped_cycles(&ScopedCycleInput {
                edges: non_crate_edges,
                in_scope_vertices,
                mode: scope_mode,
                max_cycles,
            });

            match scope_mode {
                CycleScopeMode::ClosedSubgraph => {
                    let filtered_crate_edges: Vec<GraphEdge> = crate_edges
                        .into_iter()
                        .filter(|e| scoped_crate_pairs.contains(&(e.from.clone(), e.to.clone())))
                        .collect();
                    let scoped_crates: BTreeSet<String> = scoped_crate_pairs
                        .iter()
                        .flat_map(|(f, t)| [f.clone(), t.clone()])
                        .collect();
                    results.extend(DefaultScopedCycleEngine.find_scoped_cycles(
                        &ScopedCycleInput {
                            edges: filtered_crate_edges,
                            in_scope_vertices: scoped_crates,
                            mode: scope_mode,
                            max_cycles,
                        },
                    ));
                }
                CycleScopeMode::Intersecting => {
                    // A crate cycle qualifies under `Intersecting` iff it passes through at least
                    // one pivot crate `r` via BOTH a scoped incoming edge `(* -> r)` AND a scoped
                    // outgoing edge `(r -> *)`. All intermediate crate edges `(u -> v)` not
                    // incident to `r` are preserved, guaranteeing monotonicity when the selected
                    // file scope expands while still preventing unrelated legacy cycles in a
                    // matched crate from polluting a clean slice.
                    let mut has_in: BTreeSet<&str> = BTreeSet::new();
                    let mut has_out: BTreeSet<&str> = BTreeSet::new();
                    for (from_c, to_c) in &scoped_crate_pairs {
                        has_out.insert(from_c.as_str());
                        has_in.insert(to_c.as_str());
                    }
                    let mut crates_with_unscoped_incident: BTreeSet<&str> = BTreeSet::new();
                    for e in &crate_edges {
                        if !scoped_crate_pairs.contains(&(e.from.clone(), e.to.clone())) {
                            crates_with_unscoped_incident.insert(e.from.as_str());
                            crates_with_unscoped_incident.insert(e.to.as_str());
                        }
                    }

                    // Pivots whose incident crate edges are ALL already scoped share the exact
                    // unfiltered crate graph, so evaluate them together in a single search.
                    let mut full_pivots: BTreeSet<String> = BTreeSet::new();
                    let mut partial_pivots: Vec<String> = Vec::new();
                    for &pivot in has_in.intersection(&has_out) {
                        if crates_with_unscoped_incident.contains(pivot) {
                            partial_pivots.push(pivot.to_owned());
                        } else {
                            full_pivots.insert(pivot.to_owned());
                        }
                    }

                    let mut seen_crate_cycles: BTreeSet<Vec<String>> = BTreeSet::new();
                    if !full_pivots.is_empty() {
                        let found =
                            DefaultScopedCycleEngine.find_scoped_cycles(&ScopedCycleInput {
                                edges: crate_edges.clone(),
                                in_scope_vertices: full_pivots,
                                mode: CycleScopeMode::Intersecting,
                                max_cycles,
                            });
                        for cycle in found {
                            if seen_crate_cycles.insert(cycle.vertex_cell_ids.clone()) {
                                results.push(cycle);
                            }
                        }
                    }

                    if !partial_pivots.is_empty() && seen_crate_cycles.len() < max_cycles {
                        // Compute non-trivial SCCs of `crate_edges` once in O(V + E), skipping
                        // all acyclic partial pivots, restricting each cyclic pivot search
                        // strictly to its own SCC's induced edges, and stopping as soon as
                        // `max_cycles` distinct crate cycles have been collected.
                        let partial_set: BTreeSet<&str> =
                            partial_pivots.iter().map(String::as_str).collect();
                        'scc: for (scc_pivots, scc_edges) in
                            cyclic_scc_slices_for_pivots(&crate_edges, &partial_set)
                        {
                            for pivot in scc_pivots {
                                if seen_crate_cycles.len() >= max_cycles {
                                    break 'scc;
                                }
                                let pivot_edges: Vec<GraphEdge> = scc_edges
                                    .iter()
                                    .filter(|e| {
                                        if e.from == pivot || e.to == pivot {
                                            scoped_crate_pairs
                                                .contains(&(e.from.clone(), e.to.clone()))
                                        } else {
                                            true
                                        }
                                    })
                                    .cloned()
                                    .collect();
                                // Request up to `max_cycles` so up to `seen_crate_cycles.len()`
                                // duplicates from earlier pivots cannot starve remaining slots,
                                // while capping accumulation strictly at `max_cycles`.
                                let found = DefaultScopedCycleEngine.find_scoped_cycles(
                                    &ScopedCycleInput {
                                        edges: pivot_edges,
                                        in_scope_vertices: BTreeSet::from([pivot]),
                                        mode: CycleScopeMode::Intersecting,
                                        max_cycles,
                                    },
                                );
                                for cycle in found {
                                    if seen_crate_cycles.len() >= max_cycles {
                                        break 'scc;
                                    }
                                    if seen_crate_cycles.insert(cycle.vertex_cell_ids.clone()) {
                                        results.push(cycle);
                                    }
                                }
                            }
                        }
                    }
                }
            }

            results.sort_by(|a, b| a.vertex_cell_ids.cmp(&b.vertex_cell_ids));
            results.truncate(max_cycles);
            return Ok(results);
        }

        Ok(
            DefaultScopedCycleEngine.find_scoped_cycles(&ScopedCycleInput {
                edges,
                in_scope_vertices,
                mode: scope_mode,
                max_cycles,
            }),
        )
    }
}

/// Computes non-trivial (`len >= 2`) SCCs of `edges` once in `O(V + E)` and returns
/// `(pivots_in_scc, induced_scc_edges)` strictly for SCCs containing at least one pivot,
/// skipping acyclic pivots and edges crossing between distinct SCCs.
fn cyclic_scc_slices_for_pivots(
    edges: &[GraphEdge],
    pivots: &BTreeSet<&str>,
) -> Vec<(Vec<String>, Vec<GraphEdge>)> {
    if edges.is_empty() || pivots.is_empty() {
        return Vec::new();
    }

    let mut vert_set: BTreeSet<&str> = BTreeSet::new();
    for e in edges {
        if e.from != e.to {
            vert_set.insert(e.from.as_str());
            vert_set.insert(e.to.as_str());
        }
    }
    let verts: Vec<&str> = vert_set.into_iter().collect();
    let n = verts.len();
    if n < 2 {
        return Vec::new();
    }
    let v_to_idx: BTreeMap<&str, usize> = verts
        .iter()
        .enumerate()
        .map(|(i, &name)| (name, i))
        .collect();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for e in edges {
        if e.from == e.to {
            continue;
        }
        if let (Some(&u), Some(&v)) = (v_to_idx.get(e.from.as_str()), v_to_idx.get(e.to.as_str())) {
            adj[u].push(v);
        }
    }
    for nbrs in &mut adj {
        nbrs.sort_unstable();
        nbrs.dedup();
    }

    // Iterative Tarjan SCC decomposition.
    let mut index: Vec<Option<usize>> = vec![None; n];
    let mut lowlink: Vec<usize> = vec![0; n];
    let mut on_stack: Vec<bool> = vec![false; n];
    let mut tarjan_stack: Vec<usize> = Vec::new();
    let mut call_stack: Vec<(usize, usize)> = Vec::new();
    let mut next_index = 0usize;
    let mut comp_id_of: Vec<Option<usize>> = vec![None; n];
    let mut comp_pivots: Vec<Vec<String>> = Vec::new();

    for start in 0..n {
        if index[start].is_some() {
            continue;
        }
        index[start] = Some(next_index);
        lowlink[start] = next_index;
        next_index += 1;
        on_stack[start] = true;
        tarjan_stack.push(start);
        call_stack.push((start, 0));

        while let Some((v_ref, pos_ref)) = call_stack.last_mut() {
            let v = *v_ref;
            if *pos_ref < adj[v].len() {
                let w = adj[v][*pos_ref];
                *pos_ref += 1;
                if index[w].is_none() {
                    index[w] = Some(next_index);
                    lowlink[w] = next_index;
                    next_index += 1;
                    on_stack[w] = true;
                    tarjan_stack.push(w);
                    call_stack.push((w, 0));
                } else if on_stack[w] {
                    if let Some(wi) = index[w] {
                        if wi < lowlink[v] {
                            lowlink[v] = wi;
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
                    let mut members = Vec::new();
                    while let Some(w) = tarjan_stack.pop() {
                        on_stack[w] = false;
                        members.push(w);
                        if w == v {
                            break;
                        }
                    }
                    if members.len() >= 2 {
                        let mut pvs: Vec<String> = members
                            .iter()
                            .filter(|&&u| pivots.contains(verts[u]))
                            .map(|&u| verts[u].to_owned())
                            .collect();
                        if !pvs.is_empty() {
                            pvs.sort_unstable();
                            let cid = comp_pivots.len();
                            for u in members {
                                comp_id_of[u] = Some(cid);
                            }
                            comp_pivots.push(pvs);
                        }
                    }
                }
            }
        }
    }

    if comp_pivots.is_empty() {
        return Vec::new();
    }

    let mut comp_edges: Vec<Vec<GraphEdge>> = vec![Vec::new(); comp_pivots.len()];
    for e in edges {
        if e.from == e.to {
            continue;
        }
        if let (Some(&u), Some(&v)) = (v_to_idx.get(e.from.as_str()), v_to_idx.get(e.to.as_str())) {
            if let (Some(cu), Some(cv)) = (comp_id_of[u], comp_id_of[v]) {
                if cu == cv {
                    comp_edges[cu].push(e.clone());
                }
            }
        }
    }

    comp_pivots
        .into_iter()
        .zip(comp_edges)
        .filter(|(_, es)| !es.is_empty())
        .collect()
}

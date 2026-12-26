//! Disposable BoDD Phase B implementation of [`crate::topo_v018_spec::TropicalAnalyzer`].
//!
//! Computes exact max-plus DAG critical paths, node/edge slacks, and sole-bottleneck
//! sensitivities via `higher-graphen-structure 0.18.0`, with deterministic per-SCC
//! Karp maximum-cycle-mean fallback on cyclic dependency graphs.

use crate::topo_v018_spec::{
    TopoV018Error, TropicalAnalyzer, TropicalCycleMeanEntry, TropicalEdgeSchedule,
    TropicalNodeSlack, TropicalRequest, TropicalTopologyData, TropicalWeightMode,
};
use higher_graphen_core::{CoreError, Id};
use higher_graphen_structure::space::tropical::{
    karp_max_cycle_mean, solve_dag_critical_path, DagCriticalPathReport, DirectedWeightedGraph,
    KarpMaxCycleMeanReport, RationalMean, WeightedDirectedEdge,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Default max-plus tropical DAG critical-path and cyclic Karp max-cycle-mean analyzer.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultTropicalAnalyzer;

struct ScopedDirectedGraph {
    vertices: Vec<String>,
    edges: Vec<(usize, usize, i64)>,
}

struct IndexedGraph {
    graph: DirectedWeightedGraph,
    vertex_ids: Vec<Id>,
    edge_ids: Vec<Id>,
    id_to_vertex: BTreeMap<Id, usize>,
}

impl TropicalAnalyzer for DefaultTropicalAnalyzer {
    fn analyze_tropical(
        &self,
        req: &TropicalRequest,
    ) -> Result<TropicalTopologyData, TopoV018Error> {
        let scoped = build_scoped_graph(req)?;
        let vertex_count = scoped.vertices.len();
        let edge_count = scoped.edges.len();

        if edge_count == 0 {
            return Ok(TropicalTopologyData {
                granularity: req.snapshot.granularity.clone(),
                weight_mode: req.weight_mode,
                vertex_count,
                edge_count: 0,
                acyclic: true,
                makespan: Some(0),
                critical_path_vertices: Vec::new(),
                critical_path_edges: Vec::new(),
                sole_bottleneck_count: 0,
                sole_bottlenecks: Vec::new(),
                node_slacks: Vec::new(),
                cyclic_reason: None,
                lambda_max_numerator: None,
                lambda_max_denominator: None,
                lambda_max_f64: None,
                bottleneck_cycle_nodes: Vec::new(),
                cyclic_scc_count: 0,
                scc_max_cycle_means: Vec::new(),
                truncated: false,
            });
        }

        let indexed = build_indexed_graph(&scoped)?;
        match solve_dag_critical_path(&indexed.graph) {
            Ok(dag) => build_acyclic_report(req, &scoped, &indexed, &dag),
            Err(CoreError::MalformedField { field, .. }) if field == "graph" => {
                let karp = karp_max_cycle_mean(&indexed.graph).map_err(|err| {
                    TopoV018Error::MathEngine {
                        context: "tropical".to_owned(),
                        reason: err.to_string(),
                    }
                })?;
                build_cyclic_report(req, &scoped, &indexed, &karp)
            }
            Err(err) => Err(TopoV018Error::MathEngine {
                context: "tropical".to_owned(),
                reason: err.to_string(),
            }),
        }
    }
}

fn make_id(raw: String) -> Result<Id, TopoV018Error> {
    Id::new(raw).map_err(|err| TopoV018Error::MathEngine {
        context: "tropical".to_owned(),
        reason: err.to_string(),
    })
}

fn build_scoped_graph(req: &TropicalRequest) -> Result<ScopedDirectedGraph, TopoV018Error> {
    let mut all_vertices: BTreeSet<String> = req.snapshot.vertices.iter().cloned().collect();
    let mut merged_counts: BTreeMap<(String, String), u64> = BTreeMap::new();

    for edge in &req.snapshot.edges {
        if edge.from == edge.to {
            continue;
        }
        all_vertices.insert(edge.from.clone());
        all_vertices.insert(edge.to.clone());
        let entry = merged_counts
            .entry((edge.from.clone(), edge.to.clone()))
            .or_insert(0);
        *entry = entry.saturating_add(edge.call_count);
    }

    let vertices: Vec<String> = if let Some(ref target) = req.snapshot.target_vertex {
        if !all_vertices.contains(target) {
            return Err(TopoV018Error::TargetNotFound {
                target: target.clone(),
            });
        }
        reachability_cone(&all_vertices, &merged_counts, target)
    } else {
        all_vertices.into_iter().collect()
    };

    let idx_map: BTreeMap<&str, usize> = vertices
        .iter()
        .enumerate()
        .map(|(i, v)| (v.as_str(), i))
        .collect();

    let mut edges = Vec::new();
    for ((from, to), count) in &merged_counts {
        if let (Some(&u), Some(&v)) = (idx_map.get(from.as_str()), idx_map.get(to.as_str())) {
            let weight = match req.weight_mode {
                TropicalWeightMode::Coupling => (*count).max(1).min(i64::MAX as u64) as i64,
                TropicalWeightMode::Unit => 1,
            };
            edges.push((u, v, weight));
        }
    }

    Ok(ScopedDirectedGraph { vertices, edges })
}

fn reachability_cone(
    all_vertices: &BTreeSet<String>,
    merged_counts: &BTreeMap<(String, String), u64>,
    target: &str,
) -> Vec<String> {
    let verts: Vec<&str> = all_vertices.iter().map(String::as_str).collect();
    let idx_map: BTreeMap<&str, usize> = verts.iter().enumerate().map(|(i, &v)| (v, i)).collect();
    let mut fwd = vec![Vec::new(); verts.len()];
    let mut rev = vec![Vec::new(); verts.len()];

    for (from, to) in merged_counts.keys() {
        if let (Some(&u), Some(&v)) = (idx_map.get(from.as_str()), idx_map.get(to.as_str())) {
            fwd[u].push(v);
            rev[v].push(u);
        }
    }

    let mut in_cone = vec![false; verts.len()];
    if let Some(&start) = idx_map.get(target) {
        mark_reachable(start, &fwd, &mut in_cone);
        mark_reachable(start, &rev, &mut in_cone);
    }

    verts
        .into_iter()
        .enumerate()
        .filter(|&(i, _)| in_cone[i])
        .map(|(_, v)| v.to_owned())
        .collect()
}

fn mark_reachable(start: usize, adj: &[Vec<usize>], out: &mut [bool]) {
    let mut seen = vec![false; adj.len()];
    let mut queue = VecDeque::new();
    seen[start] = true;
    out[start] = true;
    queue.push_back(start);

    while let Some(u) = queue.pop_front() {
        for &v in &adj[u] {
            if !seen[v] {
                seen[v] = true;
                out[v] = true;
                queue.push_back(v);
            }
        }
    }
}

fn build_indexed_graph(scoped: &ScopedDirectedGraph) -> Result<IndexedGraph, TopoV018Error> {
    let mut vertex_ids = Vec::with_capacity(scoped.vertices.len());
    let mut id_to_vertex = BTreeMap::new();
    for idx in 0..scoped.vertices.len() {
        let vid = make_id(format!("v:{idx:08}"))?;
        id_to_vertex.insert(vid.clone(), idx);
        vertex_ids.push(vid);
    }

    let mut edge_ids = Vec::with_capacity(scoped.edges.len());
    let mut weighted_edges = Vec::with_capacity(scoped.edges.len());
    for (idx, &(u, v, weight)) in scoped.edges.iter().enumerate() {
        let eid = make_id(format!("e:{idx:08}"))?;
        weighted_edges.push(WeightedDirectedEdge::new(
            eid.clone(),
            vertex_ids[u].clone(),
            vertex_ids[v].clone(),
            weight,
        ));
        edge_ids.push(eid);
    }

    let graph = DirectedWeightedGraph::new(vertex_ids.clone(), weighted_edges);
    Ok(IndexedGraph {
        graph,
        vertex_ids,
        edge_ids,
        id_to_vertex,
    })
}

fn build_acyclic_report(
    req: &TropicalRequest,
    scoped: &ScopedDirectedGraph,
    indexed: &IndexedGraph,
    dag: &DagCriticalPathReport,
) -> Result<TropicalTopologyData, TopoV018Error> {
    let mut edge_schedules = Vec::with_capacity(scoped.edges.len());
    for (idx, &(u, v, _)) in scoped.edges.iter().enumerate() {
        let eid = &indexed.edge_ids[idx];
        let sched = dag
            .edge_schedules
            .get(eid)
            .ok_or_else(|| TopoV018Error::MathEngine {
                context: "tropical".to_owned(),
                reason: format!("missing edge schedule for {eid}"),
            })?;
        let sens = dag
            .sensitivity
            .get(eid)
            .ok_or_else(|| TopoV018Error::MathEngine {
                context: "tropical".to_owned(),
                reason: format!("missing sensitivity entry for {eid}"),
            })?;
        edge_schedules.push(TropicalEdgeSchedule {
            from: scoped.vertices[u].clone(),
            to: scoped.vertices[v].clone(),
            weight: sched.weight,
            earliest_start: sched.earliest_start,
            earliest_finish: sched.earliest_finish,
            latest_start: sched.latest_start,
            latest_finish: sched.latest_finish,
            total_float: sched.total_float,
            free_float: sched.free_float,
            is_critical: sched.is_critical,
            is_sole_bottleneck: sens.is_sole_bottleneck,
            max_delay_without_makespan_increase: sens.max_delay_without_makespan_increase,
            decrease_by_one_makespan_delta: sens.decrease_by_one_makespan_delta,
        });
    }

    let (critical_path_vertices, critical_path_edges) =
        extract_critical_path(scoped, indexed, dag, &edge_schedules)?;

    let mut sole_bottlenecks: Vec<TropicalEdgeSchedule> = edge_schedules
        .iter()
        .filter(|e| e.is_sole_bottleneck)
        .cloned()
        .collect();
    sole_bottlenecks.sort_by(|a, b| {
        a.earliest_start
            .cmp(&b.earliest_start)
            .then_with(|| a.from.cmp(&b.from))
            .then_with(|| a.to.cmp(&b.to))
    });
    let sole_bottleneck_count = sole_bottlenecks.len();
    let sole_truncated = sole_bottleneck_count > req.limit;
    sole_bottlenecks.truncate(req.limit);

    let mut node_slacks = Vec::with_capacity(scoped.vertices.len());
    for (idx, name) in scoped.vertices.iter().enumerate() {
        let vid = &indexed.vertex_ids[idx];
        let ns = dag
            .node_schedules
            .get(vid)
            .ok_or_else(|| TopoV018Error::MathEngine {
                context: "tropical".to_owned(),
                reason: format!("missing node schedule for {vid}"),
            })?;
        node_slacks.push(TropicalNodeSlack {
            node_id: name.clone(),
            earliest_start: ns.earliest_start,
            latest_finish: ns.latest_finish,
            total_float: ns.total_float,
            is_critical: ns.is_critical,
        });
    }
    node_slacks.sort_by(|a, b| {
        a.total_float
            .cmp(&b.total_float)
            .then_with(|| (!a.is_critical).cmp(&(!b.is_critical)))
            .then_with(|| a.node_id.cmp(&b.node_id))
    });
    let slacks_truncated = node_slacks.len() > req.limit;
    node_slacks.truncate(req.limit);

    Ok(TropicalTopologyData {
        granularity: req.snapshot.granularity.clone(),
        weight_mode: req.weight_mode,
        vertex_count: scoped.vertices.len(),
        edge_count: scoped.edges.len(),
        acyclic: true,
        makespan: Some(dag.makespan),
        critical_path_vertices,
        critical_path_edges,
        sole_bottleneck_count,
        sole_bottlenecks,
        node_slacks,
        cyclic_reason: None,
        lambda_max_numerator: None,
        lambda_max_denominator: None,
        lambda_max_f64: None,
        bottleneck_cycle_nodes: Vec::new(),
        cyclic_scc_count: 0,
        scc_max_cycle_means: Vec::new(),
        truncated: sole_truncated || slacks_truncated,
    })
}

fn extract_critical_path(
    scoped: &ScopedDirectedGraph,
    indexed: &IndexedGraph,
    dag: &DagCriticalPathReport,
    edge_schedules: &[TropicalEdgeSchedule],
) -> Result<(Vec<String>, Vec<TropicalEdgeSchedule>), TopoV018Error> {
    if dag.makespan <= 0 {
        return Ok((Vec::new(), Vec::new()));
    }

    let mut outgoing_crit: Vec<Vec<(usize, usize)>> = vec![Vec::new(); scoped.vertices.len()];
    for (eidx, &(u, v, _)) in scoped.edges.iter().enumerate() {
        if edge_schedules[eidx].is_critical {
            outgoing_crit[u].push((v, eidx));
        }
    }
    for list in &mut outgoing_crit {
        list.sort_by_key(|&(v, _)| v);
    }

    let start = (0..scoped.vertices.len()).find(|&idx| {
        !outgoing_crit[idx].is_empty()
            && dag
                .node_schedules
                .get(&indexed.vertex_ids[idx])
                .is_some_and(|ns| ns.is_critical && ns.earliest_start == 0)
    });
    let Some(mut cur) = start else {
        return Ok((Vec::new(), Vec::new()));
    };

    let mut path_vertices = vec![scoped.vertices[cur].clone()];
    let mut path_edges = Vec::new();
    let max_steps = scoped.vertices.len();

    for _ in 0..max_steps {
        let cur_es = dag
            .node_schedules
            .get(&indexed.vertex_ids[cur])
            .map_or(dag.makespan, |ns| ns.earliest_start);
        if cur_es >= dag.makespan {
            break;
        }
        let Some(&(next, eidx)) = outgoing_crit[cur].first() else {
            break;
        };
        path_edges.push(edge_schedules[eidx].clone());
        path_vertices.push(scoped.vertices[next].clone());
        cur = next;
    }

    Ok((path_vertices, path_edges))
}

fn build_cyclic_report(
    req: &TropicalRequest,
    scoped: &ScopedDirectedGraph,
    indexed: &IndexedGraph,
    karp: &KarpMaxCycleMeanReport,
) -> Result<TropicalTopologyData, TopoV018Error> {
    if !karp.has_cycle {
        return Err(TopoV018Error::MathEngine {
            context: "tropical".to_owned(),
            reason: "DAG solver reported a cycle but Karp max-cycle-mean found none".to_owned(),
        });
    }

    let bottleneck_cycle_nodes = karp
        .bottleneck_cycle
        .as_ref()
        .map(|w| {
            canonicalize_cycle_nodes(
                &w.node_ids,
                w.edge_count,
                &indexed.id_to_vertex,
                &scoped.vertices,
            )
        })
        .transpose()?
        .unwrap_or_default();

    let mut ranked_sccs: Vec<(RationalMean, TropicalCycleMeanEntry)> =
        Vec::with_capacity(karp.component_results.len());
    for comp in &karp.component_results {
        let mut component_nodes = Vec::with_capacity(comp.component_node_ids.len());
        for cid in &comp.component_node_ids {
            let idx = *indexed
                .id_to_vertex
                .get(cid)
                .ok_or_else(|| TopoV018Error::MathEngine {
                    context: "tropical".to_owned(),
                    reason: format!("unknown vertex id in Karp SCC: {cid}"),
                })?;
            component_nodes.push(scoped.vertices[idx].clone());
        }
        component_nodes.sort();

        let witness_cycle_nodes = canonicalize_cycle_nodes(
            &comp.witness_cycle.node_ids,
            comp.witness_cycle.edge_count,
            &indexed.id_to_vertex,
            &scoped.vertices,
        )?;

        ranked_sccs.push((
            comp.lambda_max,
            TropicalCycleMeanEntry {
                component_nodes,
                numerator: comp.lambda_max.numerator(),
                denominator: comp.lambda_max.denominator(),
                mean_f64: comp.lambda_max.as_f64(),
                witness_cycle_nodes,
                total_weight: comp.witness_cycle.total_weight,
                edge_count: comp.witness_cycle.edge_count,
            },
        ));
    }

    ranked_sccs.sort_by(|a, b| {
        b.0.cmp_exact(&a.0)
            .then_with(|| b.1.component_nodes.len().cmp(&a.1.component_nodes.len()))
            .then_with(|| a.1.component_nodes.cmp(&b.1.component_nodes))
    });

    let cyclic_scc_count = ranked_sccs.len();
    let truncated = cyclic_scc_count > req.limit;
    ranked_sccs.truncate(req.limit);
    let scc_max_cycle_means = ranked_sccs.into_iter().map(|(_, e)| e).collect();

    let cyclic_reason = Some(format!(
        "dependency graph contains {cyclic_scc_count} cyclic SCC(s); DAG critical path is undefined"
    ));

    Ok(TropicalTopologyData {
        granularity: req.snapshot.granularity.clone(),
        weight_mode: req.weight_mode,
        vertex_count: scoped.vertices.len(),
        edge_count: scoped.edges.len(),
        acyclic: false,
        makespan: None,
        critical_path_vertices: Vec::new(),
        critical_path_edges: Vec::new(),
        sole_bottleneck_count: 0,
        sole_bottlenecks: Vec::new(),
        node_slacks: Vec::new(),
        cyclic_reason,
        lambda_max_numerator: karp.lambda_max.map(RationalMean::numerator),
        lambda_max_denominator: karp.lambda_max.map(RationalMean::denominator),
        lambda_max_f64: karp.lambda_max_f64,
        bottleneck_cycle_nodes,
        cyclic_scc_count,
        scc_max_cycle_means,
        truncated,
    })
}

fn canonicalize_cycle_nodes(
    raw_ids: &[Id],
    edge_count: u64,
    id_to_vertex: &BTreeMap<Id, usize>,
    vertices: &[String],
) -> Result<Vec<String>, TopoV018Error> {
    let mut names = Vec::with_capacity(raw_ids.len());
    for cid in raw_ids {
        let idx = *id_to_vertex
            .get(cid)
            .ok_or_else(|| TopoV018Error::MathEngine {
                context: "tropical".to_owned(),
                reason: format!("unknown vertex id in Karp cycle witness: {cid}"),
            })?;
        names.push(vertices[idx].clone());
    }

    let closed_len = usize::try_from(edge_count)
        .ok()
        .and_then(|c| c.checked_add(1));
    if closed_len == Some(names.len()) && names.first() == names.last() {
        names.pop();
    }

    if names.len() <= 1 {
        return Ok(names);
    }

    let len = names.len();
    let mut best_shift = 0usize;
    for shift in 1..len {
        let mut better = false;
        for offset in 0..len {
            match names[(shift + offset) % len].cmp(&names[(best_shift + offset) % len]) {
                std::cmp::Ordering::Less => {
                    better = true;
                    break;
                }
                std::cmp::Ordering::Greater => break,
                std::cmp::Ordering::Equal => {}
            }
        }
        if better {
            best_shift = shift;
        }
    }
    names.rotate_left(best_shift);
    Ok(names)
}

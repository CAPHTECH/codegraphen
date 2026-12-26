//! Implementation-independent BoDD Phase A conformance suite for
//! [`crate::topo_v018_spec`].
//!
//! Every assertion traces directly to approved decisions `[Q1]`–`[Q7]`,
//! `higher-graphen-structure 0.18.0` contracts, or graph-theoretic invariants.
//! Contains zero `todo!()` placeholders, zero implementation imports, and zero
//! `.unwrap()` / `.expect()` calls.

use crate::topo_v018_spec::{
    CurvatureAnalyzer, CurvatureMethod, CurvatureRequest, DependencyGraphSnapshot, TopoGranularity,
    TopoV018Error, TropicalAnalyzer, TropicalRequest, TropicalWeightMode, WeightedDepEdge,
    CURVATURE_EPSILON, DEFAULT_OLLIVIER_MAX_NODES, MAX_FORMAN_FACES, MAX_OLLIVIER_MAX_NODES,
    MIN_OLLIVIER_MAX_NODES,
};
use std::collections::BTreeSet;

fn must_ok<T, E: std::fmt::Debug>(res: Result<T, E>, msg: &str) -> T {
    match res {
        Ok(v) => v,
        Err(err) => panic!("{msg}: {err:?}"),
    }
}

fn must_err<T: std::fmt::Debug, E>(res: Result<T, E>, msg: &str) -> E {
    match res {
        Ok(val) => panic!("{msg}: unexpectedly succeeded with {val:?}"),
        Err(err) => err,
    }
}

fn must_some<T>(opt: Option<T>, msg: &str) -> T {
    match opt {
        Some(v) => v,
        None => panic!("{msg}: unexpectedly None"),
    }
}

fn deps(raw: &[(&str, &str, u64)]) -> Vec<WeightedDepEdge> {
    raw.iter()
        .map(|&(f, t, w)| WeightedDepEdge {
            from: f.to_owned(),
            to: t.to_owned(),
            call_count: w,
        })
        .collect()
}

fn rev_snap(s: &DependencyGraphSnapshot) -> DependencyGraphSnapshot {
    let mut out = s.clone();
    out.vertices.reverse();
    out.edges.reverse();
    out
}

fn snap(
    gran: &str,
    verts: &[&str],
    edges: Vec<WeightedDepEdge>,
    target: Option<&str>,
) -> DependencyGraphSnapshot {
    DependencyGraphSnapshot {
        granularity: gran.to_owned(),
        vertices: verts.iter().map(|s| (*s).to_owned()).collect(),
        edges,
        target_vertex: target.map(str::to_owned),
    }
}

fn curv_ok<A: CurvatureAnalyzer>(
    a: &A,
    snapshot: DependencyGraphSnapshot,
    method: CurvatureMethod,
    max_ollivier_nodes: usize,
    limit: usize,
) -> crate::topo_v018_spec::CurvatureTopologyData {
    must_ok(
        a.analyze_curvature(&CurvatureRequest {
            snapshot,
            method,
            max_ollivier_nodes,
            limit,
        }),
        "curvature",
    )
}

fn trop_ok<A: TropicalAnalyzer>(
    a: &A,
    snapshot: DependencyGraphSnapshot,
    weight_mode: TropicalWeightMode,
    limit: usize,
) -> crate::topo_v018_spec::TropicalTopologyData {
    must_ok(
        a.analyze_tropical(&TropicalRequest {
            snapshot,
            weight_mode,
            limit,
        }),
        "tropical",
    )
}

// ---------------------------------------------------------------------------
// 1. Pure Spec Parsing & Serde Contracts ([Q2], [Q4], [Q5], [Q7])
// ---------------------------------------------------------------------------

/// Verifies `FromStr`, `Display`, and `serde` contracts for `TopoGranularity`,
/// `CurvatureMethod`, and `TropicalWeightMode`.
pub fn contract_option_parsing_and_serde() {
    assert_eq!("auto".parse(), Ok(TopoGranularity::Auto));
    assert_eq!("CRATES".parse(), Ok(TopoGranularity::Crates));
    assert_eq!("file".parse(), Ok(TopoGranularity::Files));
    assert!(matches!(
        "symbols".parse::<TopoGranularity>(),
        Err(TopoV018Error::InvalidGranularity { .. })
    ));

    assert_eq!("forman".parse(), Ok(CurvatureMethod::Forman));
    assert_eq!("OLLIVIER".parse(), Ok(CurvatureMethod::Ollivier));
    assert_eq!("both".parse(), Ok(CurvatureMethod::Both));
    assert!(matches!(
        "ricci".parse::<CurvatureMethod>(),
        Err(TopoV018Error::InvalidMethod { .. })
    ));

    assert_eq!("coupling".parse(), Ok(TropicalWeightMode::Coupling));
    assert_eq!("UNIT".parse(), Ok(TropicalWeightMode::Unit));
    assert!(matches!(
        "latency".parse::<TropicalWeightMode>(),
        Err(TopoV018Error::InvalidWeightMode { .. })
    ));

    assert_eq!(
        must_ok(serde_json::to_string(&CurvatureMethod::Forman), "ser"),
        "\"forman\""
    );
    assert_eq!(
        must_ok(serde_json::to_string(&TropicalWeightMode::Coupling), "ser"),
        "\"coupling\""
    );
    assert_eq!(
        must_ok(serde_json::to_string(&TopoGranularity::Files), "ser"),
        "\"files\""
    );
}

// ---------------------------------------------------------------------------
// 2. CurvatureAnalyzer Contracts ([Q2], [Q3])
// ---------------------------------------------------------------------------

/// Verifies empty and self-loop-only snapshots return clean zero-edge curvature reports.
pub fn contract_curvature_empty_and_self_loops<A: CurvatureAnalyzer>(analyzer: &A) {
    let s = snap(
        "crates",
        &["crate:a"],
        deps(&[("crate:a", "crate:a", 5)]),
        None,
    );
    let rep = curv_ok(
        analyzer,
        s,
        CurvatureMethod::Both,
        DEFAULT_OLLIVIER_MAX_NODES,
        10,
    );
    assert_eq!(
        (rep.vertex_count, rep.edge_count, rep.face_count),
        (1, 0, 0)
    );
    assert!(rep.forman_min.is_none() && rep.forman_max.is_none() && rep.forman_mean.is_none());
    assert!(!rep.ollivier_computed && !rep.truncated);
    assert!(rep.negative_bottlenecks.is_empty() && rep.positive_cores.is_empty());
}

/// Verifies that on a transitive DAG triangle (`a1->a2->a3`, `a1->a3`) and a directed
/// 3-cycle (`b1->b2->b3->b1`) joined by a single bridge (`crate:a1 <-> crate:b1`),
/// Forman-Ricci, Ollivier-Ricci, and Both rank the bridge as the #1 negative bottleneck
/// and both outer triangle edges as positive cores (`[Q2]`, `[Q3]`).
pub fn contract_curvature_bridge_vs_transitive_triangles<A: CurvatureAnalyzer>(analyzer: &A) {
    let s = snap(
        "crates",
        &[
            "crate:a1", "crate:a2", "crate:a3", "crate:b1", "crate:b2", "crate:b3",
        ],
        deps(&[
            ("crate:a1", "crate:a2", 2),
            ("crate:a2", "crate:a3", 2),
            ("crate:a1", "crate:a3", 2),
            ("crate:b1", "crate:b2", 2),
            ("crate:b2", "crate:b3", 2),
            ("crate:b3", "crate:b1", 2),
            ("crate:a1", "crate:b1", 1),
            ("crate:b1", "crate:a1", 3),
        ]),
        None,
    );

    for method in [
        CurvatureMethod::Forman,
        CurvatureMethod::Ollivier,
        CurvatureMethod::Both,
    ] {
        let rep = curv_ok(analyzer, s.clone(), method, DEFAULT_OLLIVIER_MAX_NODES, 10);
        assert_eq!(rep.method, method);
        assert_eq!(rep.granularity, "crates");
        assert_eq!(
            (rep.vertex_count, rep.edge_count, rep.face_count),
            (6, 7, 2)
        );
        assert!(!rep.truncated);

        let neg = must_some(rep.negative_bottlenecks.first(), "bridge #1 negative");
        assert_eq!(
            (neg.from.as_str(), neg.to.as_str(), neg.triangles),
            ("crate:a1", "crate:b1", 0)
        );

        let pos: BTreeSet<(&str, &str)> = rep
            .positive_cores
            .iter()
            .map(|e| (e.from.as_str(), e.to.as_str()))
            .collect();
        assert!(pos.contains(&("crate:a2", "crate:a3")) && pos.contains(&("crate:b2", "crate:b3")));

        match method {
            CurvatureMethod::Forman => {
                assert!(!rep.ollivier_computed && neg.ollivier.is_none());
                assert!(must_some(neg.forman, "forman") < -CURVATURE_EPSILON);
            }
            CurvatureMethod::Ollivier => {
                assert!(rep.ollivier_computed && rep.ollivier_nodes == 6);
                assert_eq!(rep.ollivier_all_converged, Some(true));
                assert!(neg.forman.is_none());
                assert!(must_some(neg.ollivier, "ollivier") < -CURVATURE_EPSILON);
            }
            CurvatureMethod::Both => {
                assert!(rep.ollivier_computed && rep.ollivier_nodes == 6);
                assert_eq!(rep.ollivier_all_converged, Some(true));
                assert!(must_some(neg.forman, "forman") < -CURVATURE_EPSILON);
                assert!(must_some(neg.ollivier, "ollivier") < -CURVATURE_EPSILON);
            }
        }
    }
}

/// Verifies bounded Ollivier-Ricci clamps `max_ollivier_nodes` to `4..=64`, never exceeds
/// `MAX_OLLIVIER_MAX_NODES` on `> 64`-node graphs, and marks `truncated = true` (`[Q2]`).
pub fn contract_curvature_ollivier_node_cap_and_truncation<A: CurvatureAnalyzer>(analyzer: &A) {
    let vertices: Vec<String> = (0..72).map(|i| format!("file:src/m_{i:02}.rs")).collect();
    let edges: Vec<WeightedDepEdge> = (0..71)
        .map(|i| WeightedDepEdge {
            from: vertices[i].clone(),
            to: vertices[i + 1].clone(),
            call_count: 1,
        })
        .collect();
    let snapshot = DependencyGraphSnapshot {
        granularity: "files".to_owned(),
        vertices,
        edges,
        target_vertex: None,
    };

    let hi = curv_ok(
        analyzer,
        snapshot.clone(),
        CurvatureMethod::Ollivier,
        250,
        12,
    );
    assert!(hi.ollivier_computed && hi.truncated && hi.ollivier_note.is_some());
    assert_eq!(hi.ollivier_max_nodes, MAX_OLLIVIER_MAX_NODES);
    assert!(hi.ollivier_nodes <= MAX_OLLIVIER_MAX_NODES);

    let lo = curv_ok(analyzer, snapshot, CurvatureMethod::Both, 1, 12);
    assert_eq!(lo.ollivier_max_nodes, MIN_OLLIVIER_MAX_NODES);
    assert!(lo.ollivier_nodes <= MIN_OLLIVIER_MAX_NODES && lo.truncated);

    // Target-centered BFS truncation: degree-1 `t_leaf` linked to `hub` and 5-clique `k0..k4`
    // (7 vertices within 2 hops). With cap = 4, BFS from `t_leaf` MUST retain `t_leaf` rather
    // than evicting it in favor of higher-degree clique vertices.
    let mut t_edges = vec![("t_leaf", "hub", 1)];
    let clique = ["k0", "k1", "k2", "k3", "k4"];
    for (i, &u) in clique.iter().enumerate() {
        t_edges.push(("hub", u, 1));
        for &v in clique.iter().skip(i + 1) {
            t_edges.push((u, v, 1));
        }
    }
    let bfs_snap = snap(
        "files",
        &["t_leaf", "hub", "k0", "k1", "k2", "k3", "k4"],
        deps(&t_edges),
        Some("t_leaf"),
    );
    let bfs_rep = curv_ok(analyzer, bfs_snap, CurvatureMethod::Ollivier, 4, 12);
    assert!(bfs_rep.ollivier_computed && bfs_rep.truncated && bfs_rep.ollivier_note.is_some());
    assert_eq!((bfs_rep.ollivier_nodes, bfs_rep.ollivier_max_nodes), (4, 4));
    assert!(
        bfs_rep
            .negative_bottlenecks
            .iter()
            .chain(bfs_rep.positive_cores.iter())
            .any(|e| e.from == "hub" && e.to == "t_leaf"),
        "BFS-from-target truncation must retain degree-1 target edge (hub, t_leaf)"
    );
}

/// Verifies Forman-Ricci caps undirected triangle 2-faces at [`MAX_FORMAN_FACES`] (`256`)
/// on dense cliques (`K_13` has `C(13, 3) = 286` triangles) and sets `truncated = true` (`[Q3]`).
pub fn contract_curvature_forman_face_cap<A: CurvatureAnalyzer>(analyzer: &A) {
    let vertices: Vec<String> = (0..13).map(|i| format!("crate:k{i:02}")).collect();
    let mut edges = Vec::new();
    for i in 0..13 {
        for j in (i + 1)..13 {
            edges.push(WeightedDepEdge {
                from: vertices[i].clone(),
                to: vertices[j].clone(),
                call_count: 1,
            });
        }
    }
    let s = DependencyGraphSnapshot {
        granularity: "crates".to_owned(),
        vertices,
        edges,
        target_vertex: None,
    };
    let rep = curv_ok(
        analyzer,
        s,
        CurvatureMethod::Forman,
        DEFAULT_OLLIVIER_MAX_NODES,
        10,
    );
    assert_eq!(
        (rep.vertex_count, rep.edge_count, rep.face_count),
        (13, 78, MAX_FORMAN_FACES)
    );
    assert!(rep.truncated && !rep.ollivier_computed && rep.ollivier_nodes == 0);
}

/// Verifies target 2-hop neighborhood isolation, missing-target error, and input-order
/// permutation invariance for [`CurvatureAnalyzer`].
pub fn contract_curvature_target_scoping_and_determinism<A: CurvatureAnalyzer>(analyzer: &A) {
    let verts = ["n0", "n1", "n2", "n3", "n4", "n5"];
    let edges = deps(&[
        ("n0", "n1", 1),
        ("n1", "n2", 1),
        ("n2", "n3", 1),
        ("n3", "n4", 1),
        ("n4", "n5", 1),
    ]);

    let bad = CurvatureRequest {
        snapshot: snap("files", &verts, edges.clone(), Some("missing_node")),
        method: CurvatureMethod::Forman,
        max_ollivier_nodes: DEFAULT_OLLIVIER_MAX_NODES,
        limit: 10,
    };
    assert_eq!(
        must_err(analyzer.analyze_curvature(&bad), "unknown target"),
        TopoV018Error::TargetNotFound {
            target: "missing_node".to_owned()
        }
    );

    let s = snap("files", &verts, edges, Some("n0"));
    let scoped = curv_ok(
        analyzer,
        s.clone(),
        CurvatureMethod::Forman,
        DEFAULT_OLLIVIER_MAX_NODES,
        10,
    );
    assert_eq!((scoped.vertex_count, scoped.edge_count), (3, 2));
    assert_eq!(
        scoped,
        curv_ok(
            analyzer,
            rev_snap(&s),
            CurvatureMethod::Forman,
            DEFAULT_OLLIVIER_MAX_NODES,
            10
        )
    );
}

// ---------------------------------------------------------------------------
// 3. TropicalAnalyzer Contracts ([Q5], [Q6])
// ---------------------------------------------------------------------------

/// Verifies empty and self-loop-only snapshots return clean acyclic makespan 0.
pub fn contract_tropical_empty_and_self_loops<A: TropicalAnalyzer>(analyzer: &A) {
    let s = snap(
        "crates",
        &["crate:a"],
        deps(&[("crate:a", "crate:a", 4)]),
        None,
    );
    let rep = trop_ok(analyzer, s, TropicalWeightMode::Coupling, 10);
    assert!(rep.acyclic && !rep.truncated && rep.cyclic_reason.is_none());
    assert_eq!(
        (rep.vertex_count, rep.edge_count, rep.makespan),
        (1, 0, Some(0))
    );
    assert!(rep.critical_path_vertices.is_empty() && rep.sole_bottlenecks.is_empty());
}

/// Verifies `--weight coupling` vs `--weight unit` select distinct critical paths and
/// makespans on a diamond DAG (`[Q5]`), and merge duplicate directed edges by summing calls.
pub fn contract_tropical_diamond_coupling_vs_unit<A: TropicalAnalyzer>(analyzer: &A) {
    let s = snap(
        "crates",
        &[
            "crate:top",
            "crate:l1",
            "crate:l2",
            "crate:heavy",
            "crate:leaf",
        ],
        deps(&[
            ("crate:top", "crate:l1", 0), // call_count 0 must clamp to weight 1
            ("crate:l1", "crate:l2", 1),
            ("crate:l2", "crate:leaf", 1),
            ("crate:top", "crate:heavy", 2),
            ("crate:top", "crate:heavy", 3),
            ("crate:heavy", "crate:leaf", 5),
        ]),
        None,
    );

    let rep_c = trop_ok(analyzer, s.clone(), TropicalWeightMode::Coupling, 20);
    assert!(rep_c.acyclic && rep_c.edge_count == 5 && rep_c.makespan == Some(10));
    assert_eq!(
        rep_c.critical_path_vertices,
        vec!["crate:top", "crate:heavy", "crate:leaf"]
    );
    assert_eq!(
        rep_c
            .critical_path_edges
            .iter()
            .map(|e| e.weight)
            .sum::<i64>(),
        10
    );

    let sole_c: BTreeSet<(&str, &str)> = rep_c
        .sole_bottlenecks
        .iter()
        .map(|e| (e.from.as_str(), e.to.as_str()))
        .collect();
    assert_eq!(
        sole_c,
        BTreeSet::from([("crate:top", "crate:heavy"), ("crate:heavy", "crate:leaf")])
    );
    for off in ["crate:l1", "crate:l2"] {
        let node = must_some(
            rep_c.node_slacks.iter().find(|n| n.node_id == off),
            "off-crit",
        );
        assert!(node.total_float > 0 && !node.is_critical);
    }

    let rep_u = trop_ok(analyzer, s.clone(), TropicalWeightMode::Unit, 20);
    assert!(rep_u.acyclic && rep_u.makespan == Some(3));
    assert_eq!(
        rep_u.critical_path_vertices,
        vec!["crate:top", "crate:l1", "crate:l2", "crate:leaf"]
    );

    let rep_lim = trop_ok(analyzer, s, TropicalWeightMode::Coupling, 1);
    assert!(
        rep_lim.truncated
            && rep_lim.sole_bottleneck_count == 2
            && rep_lim.node_slacks.len() == 1
            && rep_lim.sole_bottlenecks.len() == 1
    );
}

/// Verifies `is_sole_bottleneck` distinguishes a unique serial tail edge (`true`) from
/// equal-length parallel critical branches (`false`).
pub fn contract_tropical_sole_bottleneck_vs_parallel_branches<A: TropicalAnalyzer>(analyzer: &A) {
    let s = snap(
        "crates",
        &["top", "p1", "p2", "join", "sink"],
        deps(&[
            ("top", "p1", 3),
            ("p1", "join", 3),
            ("top", "p2", 3),
            ("p2", "join", 3),
            ("join", "sink", 4),
        ]),
        None,
    );
    let rep = trop_ok(analyzer, s, TropicalWeightMode::Coupling, 20);
    assert!(rep.acyclic && rep.makespan == Some(10) && rep.sole_bottlenecks.len() == 1);
    let sb = &rep.sole_bottlenecks[0];
    assert_eq!(
        (sb.from.as_str(), sb.to.as_str(), sb.total_float),
        ("join", "sink", 0)
    );
    assert!(sb.is_sole_bottleneck && sb.is_critical);
}

/// Verifies cyclic dependency graphs fall back gracefully to exact per-SCC
/// `karp_max_cycle_mean` sorted descending by exact `RationalMean`, never returning `Err` (`[Q6]`).
pub fn contract_tropical_cyclic_karp_fallback<A: TropicalAnalyzer>(analyzer: &A) {
    let s = snap(
        "files",
        &["c1", "c2", "d1", "d2", "d3"],
        deps(&[
            ("c1", "c2", 5),
            ("c2", "c1", 4),
            ("c2", "d1", 1),
            ("d1", "d2", 1),
            ("d2", "d3", 2),
            ("d3", "d1", 1),
        ]),
        None,
    );
    let rep = trop_ok(analyzer, s.clone(), TropicalWeightMode::Coupling, 10);
    assert!(!rep.acyclic && rep.makespan.is_none() && rep.cyclic_reason.is_some());
    assert_eq!(
        (rep.lambda_max_numerator, rep.lambda_max_denominator),
        (Some(9), Some(2))
    );
    assert_eq!(rep.bottleneck_cycle_nodes, vec!["c1", "c2"]);
    assert_eq!(rep.scc_max_cycle_means.len(), 2);
    let (s0, s1) = (&rep.scc_max_cycle_means[0], &rep.scc_max_cycle_means[1]);
    assert_eq!((s0.numerator, s0.denominator), (9, 2));
    assert_eq!(s0.component_nodes, vec!["c1", "c2"]);
    assert_eq!((s1.numerator, s1.denominator), (4, 3));
    assert_eq!(s1.component_nodes, vec!["d1", "d2", "d3"]);
    assert_eq!(
        rep,
        trop_ok(analyzer, rev_snap(&s), TropicalWeightMode::Coupling, 10)
    );
    let rep_lim = trop_ok(analyzer, s, TropicalWeightMode::Coupling, 1);
    assert!(
        rep_lim.truncated
            && rep_lim.cyclic_scc_count == 2
            && rep_lim.scc_max_cycle_means.len() == 1
    );
    assert_eq!(
        (
            rep_lim.scc_max_cycle_means[0].numerator,
            rep_lim.scc_max_cycle_means[0].denominator
        ),
        (9, 2)
    );
}

/// Verifies target reachability-cone scoping (both ancestors and descendants) and
/// missing-target errors for [`TropicalAnalyzer`].
pub fn contract_tropical_target_cone_and_missing_target<A: TropicalAnalyzer>(analyzer: &A) {
    let verts = ["a", "b", "c", "x", "y"];
    let edges = deps(&[("a", "b", 2), ("b", "c", 3), ("x", "y", 99)]);
    let bad = TropicalRequest {
        snapshot: snap("crates", &verts, edges.clone(), Some("nope")),
        weight_mode: TropicalWeightMode::Coupling,
        limit: 10,
    };
    assert_eq!(
        must_err(analyzer.analyze_tropical(&bad), "unknown"),
        TopoV018Error::TargetNotFound {
            target: "nope".to_owned()
        }
    );
    let scoped = trop_ok(
        analyzer,
        snap("crates", &verts, edges, Some("b")),
        TropicalWeightMode::Coupling,
        10,
    );
    assert!(scoped.acyclic);
    assert_eq!(
        (scoped.vertex_count, scoped.edge_count, scoped.makespan),
        (3, 2, Some(5))
    );
}

// ---------------------------------------------------------------------------
// 4. Property-Based Invariant Checkers (for proptest!)
// ---------------------------------------------------------------------------

/// Verifies structural & determinism invariants for [`CurvatureAnalyzer`] on arbitrary small graphs.
pub fn assert_curvature_invariants<A: CurvatureAnalyzer>(
    analyzer: &A,
    snapshot: &DependencyGraphSnapshot,
    method: CurvatureMethod,
    max_ollivier_nodes: usize,
    limit: usize,
) {
    let rep = curv_ok(
        analyzer,
        snapshot.clone(),
        method,
        max_ollivier_nodes,
        limit,
    );
    assert!(rep.face_count <= MAX_FORMAN_FACES);
    assert!(rep.negative_bottlenecks.len() <= limit && rep.positive_cores.len() <= limit);
    assert!(
        rep.negative_edge_count >= rep.negative_bottlenecks.len()
            && rep.positive_edge_count >= rep.positive_cores.len()
    );
    assert!((MIN_OLLIVIER_MAX_NODES..=MAX_OLLIVIER_MAX_NODES).contains(&rep.ollivier_max_nodes));
    assert!(rep.ollivier_nodes <= rep.ollivier_max_nodes);
    for e in rep
        .negative_bottlenecks
        .iter()
        .chain(rep.positive_cores.iter())
    {
        assert!(
            e.from < e.to,
            "undirected edge must satisfy from < to: {e:?}"
        );
    }
    if let (Some(mn), Some(av), Some(mx)) = (rep.forman_min, rep.forman_mean, rep.forman_max) {
        assert!(mn <= av + 1e-9 && av <= mx + 1e-9);
    }
    if let (Some(mn), Some(av), Some(mx)) = (rep.ollivier_min, rep.ollivier_mean, rep.ollivier_max)
    {
        assert!(mn <= av + 1e-9 && av <= mx + 1e-9);
    }
    assert_eq!(
        rep,
        curv_ok(
            analyzer,
            rev_snap(snapshot),
            method,
            max_ollivier_nodes,
            limit
        )
    );
}

/// Verifies structural, exactness, and determinism invariants for [`TropicalAnalyzer`].
pub fn assert_tropical_invariants<A: TropicalAnalyzer>(
    analyzer: &A,
    snapshot: &DependencyGraphSnapshot,
    weight_mode: TropicalWeightMode,
    limit: usize,
) {
    let rep = trop_ok(analyzer, snapshot.clone(), weight_mode, limit);
    assert!(rep.node_slacks.len() <= limit);
    assert!(rep.sole_bottlenecks.len() <= limit && rep.scc_max_cycle_means.len() <= limit);

    if rep.acyclic {
        assert!(
            rep.cyclic_scc_count == 0 && rep.sole_bottleneck_count >= rep.sole_bottlenecks.len()
        );
        let mk = must_some(rep.makespan, "acyclic report must carry makespan");
        assert!(mk >= 0 && rep.cyclic_reason.is_none() && rep.scc_max_cycle_means.is_empty());
        if mk > 0 {
            let sum: i64 = rep.critical_path_edges.iter().map(|e| e.weight).sum();
            assert_eq!(sum, mk, "critical path edge weights must sum to makespan");
            assert_eq!(
                rep.critical_path_vertices.len(),
                rep.critical_path_edges.len() + 1
            );
            for (idx, edge) in rep.critical_path_edges.iter().enumerate() {
                assert_eq!(edge.from, rep.critical_path_vertices[idx]);
                assert_eq!(edge.to, rep.critical_path_vertices[idx + 1]);
                assert!(edge.is_critical);
            }
        }
        assert!(rep
            .sole_bottlenecks
            .iter()
            .all(|s| s.is_sole_bottleneck && s.is_critical));
    } else {
        assert!(
            rep.sole_bottleneck_count == 0
                && rep.cyclic_scc_count >= rep.scc_max_cycle_means.len()
                && rep.cyclic_scc_count > 0
        );
        assert!(rep.makespan.is_none() && rep.cyclic_reason.is_some());
        let num = must_some(rep.lambda_max_numerator, "cyclic lambda_max numerator");
        let den = must_some(rep.lambda_max_denominator, "cyclic lambda_max denominator");
        assert!(den > 0 && num > 0);
        for pair in rep.scc_max_cycle_means.windows(2) {
            let lhs = pair[0].numerator * i128::from(pair[1].denominator);
            let rhs = pair[1].numerator * i128::from(pair[0].denominator);
            assert!(lhs >= rhs, "scc_max_cycle_means must be sorted descending");
        }
    }
    assert_eq!(
        rep,
        trop_ok(analyzer, rev_snap(snapshot), weight_mode, limit)
    );
}

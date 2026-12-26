//! Persistent BoDD conformance test runner for `higher-graphen 0.18.0`
//! curvature and tropical topology analyzers (`topo_v018_spec` <-> `hg_curvature` / `hg_tropical`).
//!
//! Uses explicit `#[test]` functions (no `macro_rules!`) so every test-to-contract
//! call edge stays visible to static analysis in `codegraphen`.

use codegraphen::hg_curvature::DefaultCurvatureAnalyzer;
use codegraphen::hg_tropical::DefaultTropicalAnalyzer;
use codegraphen::topo_v018_conformance;
use codegraphen::topo_v018_spec::{
    CurvatureMethod, DependencyGraphSnapshot, TropicalWeightMode, WeightedDepEdge,
};
use proptest::prelude::*;

#[test]
fn option_parsing_and_serde() {
    topo_v018_conformance::contract_option_parsing_and_serde();
}

#[test]
fn curvature_empty_and_self_loops() {
    topo_v018_conformance::contract_curvature_empty_and_self_loops(&DefaultCurvatureAnalyzer);
}

#[test]
fn curvature_bridge_vs_transitive_triangles() {
    topo_v018_conformance::contract_curvature_bridge_vs_transitive_triangles(
        &DefaultCurvatureAnalyzer,
    );
}

#[test]
fn curvature_ollivier_node_cap_and_truncation() {
    topo_v018_conformance::contract_curvature_ollivier_node_cap_and_truncation(
        &DefaultCurvatureAnalyzer,
    );
}

#[test]
fn curvature_forman_face_cap() {
    topo_v018_conformance::contract_curvature_forman_face_cap(&DefaultCurvatureAnalyzer);
}

#[test]
fn curvature_target_scoping_and_determinism() {
    topo_v018_conformance::contract_curvature_target_scoping_and_determinism(
        &DefaultCurvatureAnalyzer,
    );
}

#[test]
fn tropical_empty_and_self_loops() {
    topo_v018_conformance::contract_tropical_empty_and_self_loops(&DefaultTropicalAnalyzer);
}

#[test]
fn tropical_diamond_coupling_vs_unit() {
    topo_v018_conformance::contract_tropical_diamond_coupling_vs_unit(&DefaultTropicalAnalyzer);
}

#[test]
fn tropical_sole_bottleneck_vs_parallel_branches() {
    topo_v018_conformance::contract_tropical_sole_bottleneck_vs_parallel_branches(
        &DefaultTropicalAnalyzer,
    );
}

#[test]
fn tropical_cyclic_karp_fallback() {
    topo_v018_conformance::contract_tropical_cyclic_karp_fallback(&DefaultTropicalAnalyzer);
}

#[test]
fn tropical_target_cone_and_missing_target() {
    topo_v018_conformance::contract_tropical_target_cone_and_missing_target(
        &DefaultTropicalAnalyzer,
    );
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 32,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_curvature_invariants(
        raw_edges in prop::collection::vec((0usize..7, 0usize..7, 1u64..8), 0..18),
        method_idx in 0u8..3,
        max_nodes in 1usize..16,
        limit in 0usize..12,
    ) {
        let vertices: Vec<String> = (0..7).map(|i| format!("crate:c{i}")).collect();
        let edges: Vec<WeightedDepEdge> = raw_edges
            .into_iter()
            .map(|(u, v, w)| WeightedDepEdge {
                from: format!("crate:c{u}"),
                to: format!("crate:c{v}"),
                call_count: w,
            })
            .collect();
        let snapshot = DependencyGraphSnapshot {
            granularity: "crates".to_owned(),
            vertices,
            edges,
            target_vertex: None,
        };
        let method = match method_idx {
            0 => CurvatureMethod::Forman,
            1 => CurvatureMethod::Ollivier,
            _ => CurvatureMethod::Both,
        };
        topo_v018_conformance::assert_curvature_invariants(
            &DefaultCurvatureAnalyzer,
            &snapshot,
            method,
            max_nodes,
            limit,
        );
    }

    #[test]
    fn prop_tropical_invariants(
        raw_edges in prop::collection::vec((0usize..7, 0usize..7, 0u64..8), 0..18),
        use_unit in any::<bool>(),
        limit in 0usize..12,
    ) {
        let vertices: Vec<String> = (0..7).map(|i| format!("crate:c{i}")).collect();
        let edges: Vec<WeightedDepEdge> = raw_edges
            .into_iter()
            .map(|(u, v, w)| WeightedDepEdge {
                from: format!("crate:c{u}"),
                to: format!("crate:c{v}"),
                call_count: w,
            })
            .collect();
        let snapshot = DependencyGraphSnapshot {
            granularity: "crates".to_owned(),
            vertices,
            edges,
            target_vertex: None,
        };
        let weight_mode = if use_unit {
            TropicalWeightMode::Unit
        } else {
            TropicalWeightMode::Coupling
        };
        topo_v018_conformance::assert_tropical_invariants(
            &DefaultTropicalAnalyzer,
            &snapshot,
            weight_mode,
            limit,
        );
    }
}

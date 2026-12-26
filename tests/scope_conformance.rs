//! Persistent BoDD conformance test runner for Issue #26 (`scope_spec` <-> `scope_impl`).
//!
//! Uses explicit `#[test]` functions (no `macro_rules!`) so every test-to-contract
//! call edge stays visible to static analysis in `codegraphen`.

use codegraphen::scope_conformance;
use codegraphen::scope_impl::{
    DefaultScopePathMatcher, DefaultScopedAuditFilter, DefaultScopedCycleEngine,
    DefaultScopedLayerOrderEngine,
};
use codegraphen::scope_spec::{CrateDepEvidence, CycleScopeMode, GraphEdge};
use proptest::prelude::*;
use std::collections::BTreeSet;

#[test]
fn matcher_trailing_slash_dir_glob() {
    scope_conformance::contract_matcher_trailing_slash_dir_glob::<DefaultScopePathMatcher>();
}

#[test]
fn matcher_bare_dir_and_exact_file() {
    scope_conformance::contract_matcher_bare_dir_and_exact_file::<DefaultScopePathMatcher>();
}

#[test]
fn matcher_double_star_and_braces() {
    scope_conformance::contract_matcher_double_star_and_braces::<DefaultScopePathMatcher>();
}

#[test]
fn matcher_path_normalization() {
    scope_conformance::contract_matcher_path_normalization::<DefaultScopePathMatcher>();
}

#[test]
fn matcher_rejects_empty_and_invalid_globs() {
    scope_conformance::contract_matcher_rejects_empty_and_invalid_globs::<DefaultScopePathMatcher>(
    );
}

#[test]
fn matcher_filter_paths_union_zero_match_policy() {
    scope_conformance::contract_matcher_filter_paths_union_zero_match_policy::<
        DefaultScopePathMatcher,
    >();
}

#[test]
fn cycle_scope_mode_parsing() {
    scope_conformance::contract_cycle_scope_mode_parsing();
}

#[test]
fn audit_scope_info_json_safety() {
    scope_conformance::contract_audit_scope_info_json_safety();
}

#[test]
fn cycles_no_false_negative_behind_legacy_sccs() {
    scope_conformance::contract_cycles_no_false_negative_behind_legacy_sccs(
        &DefaultScopedCycleEngine,
    );
}

#[test]
fn cycles_intersecting_vs_closed_subgraph() {
    scope_conformance::contract_cycles_intersecting_vs_closed_subgraph(&DefaultScopedCycleEngine);
}

#[test]
fn cycles_excludes_pure_legacy_subcycle_in_shared_scc() {
    scope_conformance::contract_cycles_excludes_pure_legacy_subcycle_in_shared_scc(
        &DefaultScopedCycleEngine,
    );
}

#[test]
fn cycles_one_way_edge_into_legacy_cycle_is_clean() {
    scope_conformance::contract_cycles_one_way_edge_into_legacy_cycle_is_clean(
        &DefaultScopedCycleEngine,
    );
}

#[test]
fn cycles_self_loops_parallel_edges_and_dedup() {
    scope_conformance::contract_cycles_self_loops_parallel_edges_and_dedup(
        &DefaultScopedCycleEngine,
    );
}

#[test]
fn cycles_max_cycles_bound_and_determinism() {
    scope_conformance::contract_cycles_max_cycles_bound_and_determinism(&DefaultScopedCycleEngine);
}

#[test]
fn layer_order_multi_crate_isolation() {
    scope_conformance::contract_layer_order_multi_crate_isolation(&DefaultScopedLayerOrderEngine);
}

#[test]
fn layer_order_fumizuki_single_bucket_isolation() {
    scope_conformance::contract_layer_order_fumizuki_single_bucket_isolation(
        &DefaultScopedLayerOrderEngine,
    );
}

#[test]
fn layer_order_modes_and_full_scope_parity() {
    scope_conformance::contract_layer_order_modes_and_full_scope_parity(
        &DefaultScopedLayerOrderEngine,
    );
}

#[test]
fn audit_filter_slice_and_cross_boundary_peers() {
    scope_conformance::contract_audit_filter_slice_and_cross_boundary_peers(
        &DefaultScopedAuditFilter,
    );
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_scoped_cycles_match_oracle(
        edge_pairs in prop::collection::vec((0usize..7, 0usize..7), 0..24),
        scope_mask in 0u8..128,
        closed in any::<bool>(),
        max_cycles in 0usize..15,
    ) {
        let edges: Vec<GraphEdge> = edge_pairs
            .into_iter()
            .enumerate()
            .map(|(idx, (u, v))| GraphEdge {
                id: format!("e{idx:02}"),
                from: format!("n{u}"),
                to: format!("n{v}"),
            })
            .collect();
        let mut in_scope = BTreeSet::new();
        for i in 0..7usize {
            if (scope_mask & (1u8 << i)) != 0 {
                in_scope.insert(format!("n{i}"));
            }
        }
        let mode = if closed {
            CycleScopeMode::ClosedSubgraph
        } else {
            CycleScopeMode::Intersecting
        };
        scope_conformance::assert_scoped_cycles_against_oracle(
            &DefaultScopedCycleEngine,
            &edges,
            &in_scope,
            mode,
            max_cycles,
        );
    }

    #[test]
    fn prop_scoped_layer_order_matches_oracle(
        raw_evidences in prop::collection::vec((0usize..5, 0usize..5, 0usize..4, 0usize..4), 0..16),
        scope_mask in 0u8..32,
        closed in any::<bool>(),
    ) {
        let evidences: Vec<CrateDepEvidence> = raw_evidences
            .into_iter()
            .map(|(ff, tf, fc, tc)| CrateDepEvidence {
                from_file: format!("src/f{ff}.rs"),
                to_file: format!("src/f{tf}.rs"),
                from_crate: format!("crate:c{fc}"),
                to_crate: format!("crate:c{tc}"),
            })
            .collect();
        let mut in_scope_files = BTreeSet::new();
        for i in 0..5usize {
            if (scope_mask & (1u8 << i)) != 0 {
                in_scope_files.insert(format!("src/f{i}.rs"));
            }
        }
        let mode = if closed {
            CycleScopeMode::ClosedSubgraph
        } else {
            CycleScopeMode::Intersecting
        };
        scope_conformance::assert_layer_order_invariants(
            &DefaultScopedLayerOrderEngine,
            &evidences,
            &in_scope_files,
            mode,
        );
    }
}

//! Implementation-independent BoDD Phase A conformance suite for [`crate::scope_spec`].
//!
//! Every assertion traces directly to Issue #26 requirements, approved decisions
//! `[Q1]`–`[Q8]`, `verify_boundary.sh` caller contracts, or graph-theoretic invariants.
//! Contains zero `todo!()` placeholders and zero implementation-specific imports.

use crate::model::CycleWitness;
pub use crate::scope_conformance_audit::{
    assert_layer_order_invariants, contract_audit_filter_slice_and_cross_boundary_peers,
    contract_layer_order_fumizuki_single_bucket_isolation,
    contract_layer_order_modes_and_full_scope_parity, contract_layer_order_multi_crate_isolation,
};
use crate::scope_conformance_audit::{brute_force_scoped_cycles, edge, must_err, must_ok};
use crate::scope_spec::{
    AuditScopeInfo, CycleScopeMode, GraphEdge, ScopeError, ScopePathMatcher, ScopedCycleEngine,
    ScopedCycleInput,
};
use std::collections::BTreeSet;

// ---------------------------------------------------------------------------
// 1. ScopePathMatcher contracts ([Q2], verify_boundary.sh compatibility)
// ---------------------------------------------------------------------------

/// Verifies trailing-slash directory globs (`crates/*-spec/`, `Sources/Dict/`) match
/// files at any depth beneath the directory and reject sibling prefixes (`[Q2]`).
pub fn contract_matcher_trailing_slash_dir_glob<M: ScopePathMatcher>() {
    let patterns = vec!["crates/*-spec/".to_owned(), "Sources/Dict/".to_owned()];
    let matcher = must_ok(
        M::compile(&patterns),
        "valid trailing-slash patterns must compile",
    );

    assert!(matcher.is_match("crates/coupon-spec/src/lib.rs"));
    assert!(matcher.is_match("crates/coupon-spec/Cargo.toml"));
    assert!(matcher.is_match("crates/a-spec/src/nested/mod.rs"));
    assert!(matcher.is_match("Sources/Dict/Policy.swift"));
    assert!(matcher.is_match("Sources/Dict/Sub/Helper.swift"));

    // Must NOT match sibling directories or unrelated paths.
    assert!(!matcher.is_match("crates/coupon-spec2/src/lib.rs"));
    assert!(!matcher.is_match("crates/coupon-impl/src/lib.rs"));
    assert!(!matcher.is_match("Sources/Dictionary/Other.swift"));
    assert!(!matcher.is_match("Sources/Host/Controller.swift"));
}

/// Verifies metacharacter-free paths without trailing `/` match both exact files and
/// directory subtrees without matching sibling prefixes (`[Q2]`, `verify_boundary.sh`).
pub fn contract_matcher_bare_dir_and_exact_file<M: ScopePathMatcher>() {
    let patterns = vec!["Sources/Dict".to_owned(), "src/scope_spec.rs".to_owned()];
    let matcher = must_ok(M::compile(&patterns), "valid bare patterns must compile");

    assert!(matcher.is_match("Sources/Dict"));
    assert!(matcher.is_match("Sources/Dict/Policy.swift"));
    assert!(matcher.is_match("Sources/Dict/Nested/Util.swift"));
    assert!(matcher.is_match("src/scope_spec.rs"));

    assert!(!matcher.is_match("Sources/Dictionary/Policy.swift"));
    assert!(!matcher.is_match("src/scope_spec.rs.bak"));
    assert!(!matcher.is_match("src/scope_impl.rs"));
}

/// Verifies zero-or-more `**/` matching, single-segment `*`/`?`, and brace globs (`[Q1]`, `[Q2]`).
pub fn contract_matcher_double_star_and_braces<M: ScopePathMatcher>() {
    let patterns = vec![
        "src/**/spec.ts".to_owned(),
        "src/**/*.{spec,test}.ts".to_owned(),
        "pkg/impl/*_test.go".to_owned(),
        "pkg/one/a?c.go".to_owned(),
    ];
    let matcher = must_ok(M::compile(&patterns), "valid glob patterns must compile");

    // Zero directory segments for `**/`
    assert!(matcher.is_match("src/spec.ts"));
    assert!(matcher.is_match("src/a/spec.ts"));
    assert!(matcher.is_match("src/a/b/c/spec.ts"));

    // Brace expansion preserved (requires no comma delimiter on CLI `--path`)
    assert!(matcher.is_match("src/foo.spec.ts"));
    assert!(matcher.is_match("src/nested/bar.test.ts"));
    assert!(!matcher.is_match("src/nested/bar.impl.ts"));

    // Single-segment wildcards `*` and `?` do not cross `/`
    assert!(matcher.is_match("pkg/impl/foo_test.go"));
    assert!(!matcher.is_match("pkg/impl/sub/foo_test.go"));
    assert!(matcher.is_match("pkg/one/abc.go"));
    assert!(!matcher.is_match("pkg/one/a/c.go"));
}

/// Verifies `./`, leading `/`, and `\` normalization on both patterns and candidate paths (`[Q2]`).
pub fn contract_matcher_path_normalization<M: ScopePathMatcher>() {
    let patterns = vec![
        "./crates/slice-spec/".to_owned(),
        "Sources\\Dict\\Policy.swift".to_owned(),
        "/src/lib.rs".to_owned(),
    ];
    let matcher = must_ok(M::compile(&patterns), "normalized patterns must compile");

    assert!(matcher.is_match("crates/slice-spec/src/lib.rs"));
    assert!(matcher.is_match("./crates/slice-spec/src/lib.rs"));
    assert!(matcher.is_match("crates\\slice-spec\\src\\lib.rs"));
    assert!(matcher.is_match("Sources/Dict/Policy.swift"));
    assert!(matcher.is_match("./Sources/Dict/Policy.swift"));
    assert!(matcher.is_match("src/lib.rs"));
    assert!(matcher.is_match("/src/lib.rs"));
}

/// Verifies invalid syntax, empty pattern list, whitespace-only, and empty-after-normalization
/// entries error cleanly (`[Q2]`).
pub fn contract_matcher_rejects_empty_and_invalid_globs<M: ScopePathMatcher>() {
    assert_eq!(M::compile(&[]).err(), Some(ScopeError::EmptyPattern));
    assert_eq!(
        M::compile(&["".to_owned()]).err(),
        Some(ScopeError::EmptyPattern)
    );
    assert_eq!(
        M::compile(&["   ".to_owned()]).err(),
        Some(ScopeError::EmptyPattern)
    );
    assert_eq!(
        M::compile(&["/".to_owned()]).err(),
        Some(ScopeError::EmptyPattern)
    );
    assert_eq!(
        M::compile(&["./".to_owned()]).err(),
        Some(ScopeError::EmptyPattern)
    );
    assert_eq!(
        M::compile(&["././".to_owned()]).err(),
        Some(ScopeError::EmptyPattern)
    );
    assert_eq!(
        M::compile(&["crates/ok/".to_owned(), "".to_owned()]).err(),
        Some(ScopeError::EmptyPattern)
    );

    let invalid_err = M::compile(&["crates/[unclosed/".to_owned()]).err();
    assert!(
        matches!(invalid_err, Some(ScopeError::InvalidGlob { .. })),
        "expected InvalidGlob error, got {invalid_err:?}"
    );
}

/// Verifies `filter_paths` union zero-match fails closed with `NoMatchedFiles` while
/// succeeding when at least one pattern in the union matches (`[Q2]`).
pub fn contract_matcher_filter_paths_union_zero_match_policy<M: ScopePathMatcher>() {
    let indexed = vec![
        "crates/a/src/lib.rs".to_owned(),
        "crates/b/src/lib.rs".to_owned(),
    ];

    // Typo pattern matching 0 files -> fail-closed error.
    let typo = must_ok(M::compile(&["crtaes/a/".to_owned()]), "valid glob");
    let err = must_err(
        typo.filter_paths(&indexed),
        "zero-match union must fail closed",
    );
    assert!(
        matches!(err, ScopeError::NoMatchedFiles { .. }),
        "expected NoMatchedFiles, got {err:?}"
    );

    // Union where one pattern matches 0 files and another matches >= 1 -> succeeds.
    let partial = must_ok(
        M::compile(&["crates/a/".to_owned(), "crates/a/tests/".to_owned()]),
        "valid glob union",
    );
    let matched = must_ok(
        partial.filter_paths(&indexed),
        "union matching >=1 file must succeed",
    );
    assert_eq!(matched, BTreeSet::from(["crates/a/src/lib.rs".to_owned()]));
}

/// Verifies `CycleScopeMode::from_str` accepts documented CLI/MCP mode strings and rejects unknown values (`[Q3]`).
pub fn contract_cycle_scope_mode_parsing() {
    assert_eq!(
        "intersecting".parse::<CycleScopeMode>(),
        Ok(CycleScopeMode::Intersecting)
    );
    assert_eq!(
        "INTERSECTING".parse::<CycleScopeMode>(),
        Ok(CycleScopeMode::Intersecting)
    );
    assert_eq!(
        "closed".parse::<CycleScopeMode>(),
        Ok(CycleScopeMode::ClosedSubgraph)
    );
    assert_eq!(
        "closed_subgraph".parse::<CycleScopeMode>(),
        Ok(CycleScopeMode::ClosedSubgraph)
    );
    assert!(matches!(
        "invalid".parse::<CycleScopeMode>(),
        Err(ScopeError::InvalidScopeMode { .. })
    ));
}

/// Verifies `AuditScopeInfo` and `CycleScopeMode` serialize consistently with CLI/Display
/// without a conflicting `layer_order_violations` key (`[Q3]`, `[Q6]`).
pub fn contract_audit_scope_info_json_safety() {
    assert_eq!(
        must_ok(
            serde_json::to_string(&CycleScopeMode::Intersecting),
            "serialize intersecting"
        ),
        "\"intersecting\""
    );
    assert_eq!(
        must_ok(
            serde_json::to_string(&CycleScopeMode::ClosedSubgraph),
            "serialize closed"
        ),
        "\"closed\""
    );
    assert_eq!(
        must_ok(
            serde_json::from_str::<CycleScopeMode>("\"closed_subgraph\""),
            "deserialize closed_subgraph alias"
        ),
        CycleScopeMode::ClosedSubgraph
    );

    for mode in [CycleScopeMode::Intersecting, CycleScopeMode::ClosedSubgraph] {
        let info = AuditScopeInfo {
            paths: vec!["Sources/Dict/".to_owned()],
            mode,
            matched_files: 2,
            matched_cells: 10,
        };
        let json = must_ok(serde_json::to_string(&info), "serialize AuditScopeInfo");
        assert!(
            !json.contains("layer_order_violations"),
            "AuditScopeInfo must not duplicate layer_order_violations key: {json}"
        );
        let back: AuditScopeInfo =
            must_ok(serde_json::from_str(&json), "round-trip AuditScopeInfo");
        assert_eq!(back, info);
    }
}

// ---------------------------------------------------------------------------
// 2. ScopedCycleEngine contracts ([Q3], zero legacy-truncation false negatives)
// ---------------------------------------------------------------------------

/// Core Issue #26 regression: 50 disjoint legacy cycles outside scope plus 1 cycle inside
/// scope with `max_cycles = 20` MUST find the 1 scoped cycle (zero false negatives).
pub fn contract_cycles_no_false_negative_behind_legacy_sccs<E: ScopedCycleEngine>(engine: &E) {
    let mut edges = Vec::new();
    // 50 disjoint legacy 2-cycles sorting lexicographically BEFORE `"z_slice"`!
    for i in 0..50 {
        let a = format!("aaa_legacy_{i:02}_a");
        let b = format!("aaa_legacy_{i:02}_b");
        edges.push(edge(&format!("e_leg_{i}_1"), &a, &b));
        edges.push(edge(&format!("e_leg_{i}_2"), &b, &a));
    }
    // 1 target slice 2-cycle sorting lexicographically AFTER all legacy nodes.
    edges.push(edge("e_slice_1", "zzz_slice_a", "zzz_slice_b"));
    edges.push(edge("e_slice_2", "zzz_slice_b", "zzz_slice_a"));

    let in_scope = BTreeSet::from(["zzz_slice_a".to_owned(), "zzz_slice_b".to_owned()]);

    for mode in [CycleScopeMode::Intersecting, CycleScopeMode::ClosedSubgraph] {
        let found = engine.find_scoped_cycles(&ScopedCycleInput {
            edges: edges.clone(),
            in_scope_vertices: in_scope.clone(),
            mode,
            max_cycles: 20,
        });
        assert_eq!(
            found,
            vec![CycleWitness {
                vertex_cell_ids: vec!["zzz_slice_a".to_owned(), "zzz_slice_b".to_owned()],
                edge_ids: vec!["e_slice_1".to_owned(), "e_slice_2".to_owned()],
            }],
            "mode={mode:?} must find scoped cycle despite 50 earlier legacy cycles"
        );
    }
}

/// Verifies cross-boundary cycle `slice_a -> legacy_b -> legacy_c -> slice_a` is emitted
/// under `Intersecting` and excluded under `ClosedSubgraph` (`[Q3]`).
pub fn contract_cycles_intersecting_vs_closed_subgraph<E: ScopedCycleEngine>(engine: &E) {
    let edges = vec![
        edge("e1", "slice_a", "legacy_b"),
        edge("e2", "legacy_b", "legacy_c"),
        edge("e3", "legacy_c", "slice_a"),
        // Pure in-scope 2-cycle as well:
        edge("e4", "slice_a", "slice_d"),
        edge("e5", "slice_d", "slice_a"),
    ];
    let in_scope = BTreeSet::from(["slice_a".to_owned(), "slice_d".to_owned()]);

    let intersecting = engine.find_scoped_cycles(&ScopedCycleInput {
        edges: edges.clone(),
        in_scope_vertices: in_scope.clone(),
        mode: CycleScopeMode::Intersecting,
        max_cycles: 20,
    });
    assert_eq!(
        intersecting,
        vec![
            CycleWitness {
                vertex_cell_ids: vec![
                    "legacy_b".to_owned(),
                    "legacy_c".to_owned(),
                    "slice_a".to_owned(),
                ],
                edge_ids: vec!["e2".to_owned(), "e3".to_owned(), "e1".to_owned()],
            },
            CycleWitness {
                vertex_cell_ids: vec!["slice_a".to_owned(), "slice_d".to_owned()],
                edge_ids: vec!["e4".to_owned(), "e5".to_owned()],
            },
        ]
    );

    let closed = engine.find_scoped_cycles(&ScopedCycleInput {
        edges,
        in_scope_vertices: in_scope,
        mode: CycleScopeMode::ClosedSubgraph,
        max_cycles: 20,
    });
    assert_eq!(
        closed,
        vec![CycleWitness {
            vertex_cell_ids: vec!["slice_a".to_owned(), "slice_d".to_owned()],
            edge_ids: vec!["e4".to_owned(), "e5".to_owned()],
        }]
    );
}

/// Verifies pure-legacy sub-cycles inside the SAME SCC as a scoped node are NOT emitted
/// and do NOT consume `max_cycles` budget (`[Q3]`).
pub fn contract_cycles_excludes_pure_legacy_subcycle_in_shared_scc<E: ScopedCycleEngine>(
    engine: &E,
) {
    // One SCC `{a1, a2, a3, s}` where `a1, a2, a3` sort lexicographically BEFORE `s`:
    //   Pure-legacy cycles (MUST NOT be emitted or consume `max_cycles` budget):
    //     - `a1 -> a2 -> a1`
    //     - `a1 -> a3 -> a2 -> a1`
    //   Scoped cycles intersecting `{s}`:
    //     - `a1 -> a2 -> s -> a1`
    //     - `a1 -> a3 -> a2 -> s -> a1`
    let edges = vec![
        edge("e_a1_a2", "a1", "a2"),
        edge("e_a2_a1", "a2", "a1"),
        edge("e_a1_a3", "a1", "a3"),
        edge("e_a3_a2", "a3", "a2"),
        edge("e_a2_s", "a2", "s"),
        edge("e_s_a1", "s", "a1"),
    ];
    let in_scope = BTreeSet::from(["s".to_owned()]);

    let expected_c1 = CycleWitness {
        vertex_cell_ids: vec!["a1".to_owned(), "a2".to_owned(), "s".to_owned()],
        edge_ids: vec![
            "e_a1_a2".to_owned(),
            "e_a2_s".to_owned(),
            "e_s_a1".to_owned(),
        ],
    };
    let expected_c2 = CycleWitness {
        vertex_cell_ids: vec![
            "a1".to_owned(),
            "a3".to_owned(),
            "a2".to_owned(),
            "s".to_owned(),
        ],
        edge_ids: vec![
            "e_a1_a3".to_owned(),
            "e_a3_a2".to_owned(),
            "e_a2_s".to_owned(),
            "e_s_a1".to_owned(),
        ],
    };

    // With `max_cycles: 1`, earlier-sorting pure-legacy cycles inside the shared SCC MUST NOT
    // exhaust the budget before a scoped cycle is returned.
    let one = engine.find_scoped_cycles(&ScopedCycleInput {
        edges: edges.clone(),
        in_scope_vertices: in_scope.clone(),
        mode: CycleScopeMode::Intersecting,
        max_cycles: 1,
    });
    assert_eq!(
        one.len(),
        1,
        "max_cycles=1 must still return 1 scoped cycle despite earlier pure-legacy sub-cycles"
    );
    assert!(
        one[0] == expected_c1 || one[0] == expected_c2,
        "unexpected cycle under max_cycles=1: {:?}",
        one[0]
    );

    // With `max_cycles: 10`, returns ONLY the 2 scoped cycles (never `a1<->a2` or `a1->a3->a2->a1`).
    let all = engine.find_scoped_cycles(&ScopedCycleInput {
        edges,
        in_scope_vertices: in_scope,
        mode: CycleScopeMode::Intersecting,
        max_cycles: 10,
    });
    assert_eq!(all, vec![expected_c1, expected_c2]);
}

/// Verifies a scoped node with a one-way edge into a legacy cycle (no return path)
/// reports zero cycles (`[Q3]`).
pub fn contract_cycles_one_way_edge_into_legacy_cycle_is_clean<E: ScopedCycleEngine>(engine: &E) {
    let edges = vec![
        edge("e_in", "slice_entry", "legacy_a"),
        edge("e_la", "legacy_a", "legacy_b"),
        edge("e_lb", "legacy_b", "legacy_a"),
    ];
    let in_scope = BTreeSet::from(["slice_entry".to_owned()]);

    let found = engine.find_scoped_cycles(&ScopedCycleInput {
        edges,
        in_scope_vertices: in_scope,
        mode: CycleScopeMode::Intersecting,
        max_cycles: 10,
    });
    assert!(found.is_empty(), "expected 0 cycles, got {found:?}");
}

/// Verifies self-loops are ignored, parallel edges are collapsed deterministically to the
/// lexicographically smallest edge ID, and cycles with multiple in-scope vertices are emitted
/// exactly once (`[Q3]`).
pub fn contract_cycles_self_loops_parallel_edges_and_dedup<E: ScopedCycleEngine>(engine: &E) {
    let edges = vec![
        // Self-loop on an in-scope node -> ignored per [Q3].
        edge("e_self", "s1", "s1"),
        // Parallel edges between s1 -> s2 (reversed order in input; "e_a" must win).
        edge("e_z", "s1", "s2"),
        edge("e_a", "s1", "s2"),
        edge("e_back", "s2", "s1"),
    ];
    let in_scope = BTreeSet::from(["s1".to_owned(), "s2".to_owned()]);

    let found = engine.find_scoped_cycles(&ScopedCycleInput {
        edges,
        in_scope_vertices: in_scope,
        mode: CycleScopeMode::Intersecting,
        max_cycles: 10,
    });
    assert_eq!(
        found,
        vec![CycleWitness {
            vertex_cell_ids: vec!["s1".to_owned(), "s2".to_owned()],
            edge_ids: vec!["e_a".to_owned(), "e_back".to_owned()],
        }]
    );
}

/// Verifies `max_cycles` bound (including `0`) and permutation determinism (`[Q3]`).
pub fn contract_cycles_max_cycles_bound_and_determinism<E: ScopedCycleEngine>(engine: &E) {
    // Complete directed graph K4 on 4 in-scope vertices -> 20 elementary cycles of length >= 2.
    let verts = ["v0", "v1", "v2", "v3"];
    let mut edges = Vec::new();
    for u in verts {
        for v in verts {
            if u != v {
                edges.push(edge(&format!("e_{u}_{v}"), u, v));
            }
        }
    }
    let in_scope: BTreeSet<String> = verts.iter().map(|s| (*s).to_owned()).collect();

    // max_cycles == 0 -> empty.
    assert!(engine
        .find_scoped_cycles(&ScopedCycleInput {
            edges: edges.clone(),
            in_scope_vertices: in_scope.clone(),
            mode: CycleScopeMode::Intersecting,
            max_cycles: 0,
        })
        .is_empty());

    // max_cycles == 5 -> exactly 5 distinct valid cycles, invariant to reversed edge order.
    let c1 = engine.find_scoped_cycles(&ScopedCycleInput {
        edges: edges.clone(),
        in_scope_vertices: in_scope.clone(),
        mode: CycleScopeMode::Intersecting,
        max_cycles: 5,
    });
    let mut rev_edges = edges;
    rev_edges.reverse();
    let c2 = engine.find_scoped_cycles(&ScopedCycleInput {
        edges: rev_edges,
        in_scope_vertices: in_scope.clone(),
        mode: CycleScopeMode::Intersecting,
        max_cycles: 5,
    });
    assert_eq!(c1.len(), 5);
    assert_eq!(c1, c2, "output must be invariant to input edge order");
    let unique: BTreeSet<&Vec<String>> = c1.iter().map(|c| &c.vertex_cell_ids).collect();
    assert_eq!(unique.len(), 5, "cycles must be deduplicated");
}

/// Oracle-based invariant checker for [`ScopedCycleEngine`] (reusable from `proptest`).
///
/// Exhaustively enumerates all elementary cycles on small graphs (`|V| <= 10`) and checks:
/// 1. Every returned witness is a valid, canonically rotated elementary cycle satisfying `mode`.
/// 2. No duplicates; `returned.len() <= max_cycles`.
/// 3. When `oracle_cycles.len() <= max_cycles`, the returned list equals the exact sorted oracle.
/// 4. When `oracle_cycles.len() > max_cycles`, `returned.len() == max_cycles` and every returned
///    cycle is contained in `oracle_cycles`.
/// 5. Output is deterministic under reversed edge order.
pub fn assert_scoped_cycles_against_oracle<E: ScopedCycleEngine>(
    engine: &E,
    edges: &[GraphEdge],
    in_scope: &BTreeSet<String>,
    mode: CycleScopeMode,
    max_cycles: usize,
) {
    let input = ScopedCycleInput {
        edges: edges.to_vec(),
        in_scope_vertices: in_scope.clone(),
        mode,
        max_cycles,
    };
    let actual = engine.find_scoped_cycles(&input);

    let mut rev_edges = edges.to_vec();
    rev_edges.reverse();
    let actual_rev = engine.find_scoped_cycles(&ScopedCycleInput {
        edges: rev_edges,
        in_scope_vertices: in_scope.clone(),
        mode,
        max_cycles,
    });
    assert_eq!(
        actual, actual_rev,
        "engine output must be deterministic across edge permutations"
    );

    let expected_all = brute_force_scoped_cycles(edges, in_scope, mode);
    assert!(actual.len() <= max_cycles);

    // Every returned witness must be unique and appear in the brute-force oracle.
    let expected_set: BTreeSet<(&[String], &[String])> = expected_all
        .iter()
        .map(|c| (c.vertex_cell_ids.as_slice(), c.edge_ids.as_slice()))
        .collect();
    let mut seen_verts = BTreeSet::new();
    for w in &actual {
        assert!(
            w.vertex_cell_ids.len() >= 2,
            "self-loops/empty cycles forbidden: {w:?}"
        );
        assert_eq!(
            w.vertex_cell_ids.len(),
            w.edge_ids.len(),
            "vertex/edge length mismatch: {w:?}"
        );
        assert!(
            seen_verts.insert(&w.vertex_cell_ids),
            "duplicate cycle returned: {w:?}"
        );
        assert!(
            expected_set.contains(&(w.vertex_cell_ids.as_slice(), w.edge_ids.as_slice())),
            "returned cycle {w:?} not in oracle {expected_all:?}"
        );
    }

    if expected_all.len() <= max_cycles {
        assert_eq!(
            actual, expected_all,
            "when within max_cycles, output must match exact sorted oracle"
        );
    } else {
        assert_eq!(
            actual.len(),
            max_cycles,
            "when oracle has {} cycles and max_cycles={max_cycles}, must return {max_cycles}",
            expected_all.len()
        );
    }
}

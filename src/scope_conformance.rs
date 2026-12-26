//! Implementation-independent BoDD Phase A conformance suite for [`crate::scope_spec`].
//!
//! Every assertion traces directly to Issue #26 requirements, approved decisions
//! `[Q1]`–`[Q8]`, `verify_boundary.sh` caller contracts, or graph-theoretic invariants.
//! Contains zero `todo!()` placeholders and zero implementation-specific imports.

use crate::model::CycleWitness;
use crate::scope_spec::{
    AuditCellRecord, AuditEdgeRecord, AuditScopeInfo, CrateDepEvidence, CycleScopeMode, GraphEdge,
    ScopeError, ScopePathMatcher, ScopedAuditFilter, ScopedAuditFilterInput, ScopedCycleEngine,
    ScopedCycleInput, ScopedLayerOrderEngine, ScopedLayerOrderInput,
};
use higher_graphen_core::Id;
use higher_graphen_structure::space::{FiniteOrderRelationSet, OrderRelation};
use std::collections::{BTreeMap, BTreeSet};

// ---------------------------------------------------------------------------
// 1. ScopePathMatcher contracts ([Q2], verify_boundary.sh compatibility)
// ---------------------------------------------------------------------------

/// Verifies trailing-slash directory globs (`crates/*-spec/`, `Sources/Dict/`) match
/// files at any depth beneath the directory and reject sibling prefixes (`[Q2]`).
pub fn contract_matcher_trailing_slash_dir_glob<M: ScopePathMatcher>() {
    let patterns = vec!["crates/*-spec/".to_owned(), "Sources/Dict/".to_owned()];
    let matcher = M::compile(&patterns).expect("valid trailing-slash patterns must compile");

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
    let matcher = M::compile(&patterns).expect("valid bare patterns must compile");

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
    let matcher = M::compile(&patterns).expect("valid glob patterns must compile");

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
    let matcher = M::compile(&patterns).expect("normalized patterns must compile");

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
    let typo = M::compile(&["crtaes/a/".to_owned()]).expect("valid glob");
    let err = typo
        .filter_paths(&indexed)
        .expect_err("zero-match union must fail closed");
    assert!(
        matches!(err, ScopeError::NoMatchedFiles { .. }),
        "expected NoMatchedFiles, got {err:?}"
    );

    // Union where one pattern matches 0 files and another matches >= 1 -> succeeds.
    let partial = M::compile(&["crates/a/".to_owned(), "crates/a/tests/".to_owned()])
        .expect("valid glob union");
    let matched = partial
        .filter_paths(&indexed)
        .expect("union matching >=1 file must succeed");
    assert_eq!(
        matched,
        BTreeSet::from(["crates/a/src/lib.rs".to_owned()])
    );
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
        serde_json::to_string(&CycleScopeMode::Intersecting).expect("serialize intersecting"),
        "\"intersecting\""
    );
    assert_eq!(
        serde_json::to_string(&CycleScopeMode::ClosedSubgraph).expect("serialize closed"),
        "\"closed\""
    );
    assert_eq!(
        serde_json::from_str::<CycleScopeMode>("\"closed_subgraph\"")
            .expect("deserialize closed_subgraph alias"),
        CycleScopeMode::ClosedSubgraph
    );

    for mode in [CycleScopeMode::Intersecting, CycleScopeMode::ClosedSubgraph] {
        let info = AuditScopeInfo {
            paths: vec!["Sources/Dict/".to_owned()],
            mode,
            matched_files: 2,
            matched_cells: 10,
        };
        let json = serde_json::to_string(&info).expect("serialize AuditScopeInfo");
        assert!(
            !json.contains("layer_order_violations"),
            "AuditScopeInfo must not duplicate layer_order_violations key: {json}"
        );
        let back: AuditScopeInfo = serde_json::from_str(&json).expect("round-trip AuditScopeInfo");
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

// ---------------------------------------------------------------------------
// 3. ScopedLayerOrderEngine contracts ([Q4] Option A1)
// ---------------------------------------------------------------------------

/// Multi-crate workspace: pre-existing legacy cycle `legacy_a <-> legacy_b` is ignored
/// when scoping to a clean slice `slice_impl -> slice_spec`, while a reversed edge
/// `slice_spec -> slice_impl` triggers `violation_count > 0` (`[Q4]`).
pub fn contract_layer_order_multi_crate_isolation<E: ScopedLayerOrderEngine>(engine: &E) {
    let base_evidences = vec![
        crate_ev(
            "crates/legacy_a/src/lib.rs",
            "crates/legacy_b/src/lib.rs",
            "crate:legacy_a",
            "crate:legacy_b",
        ),
        crate_ev(
            "crates/legacy_b/src/lib.rs",
            "crates/legacy_a/src/lib.rs",
            "crate:legacy_b",
            "crate:legacy_a",
        ),
        crate_ev(
            "crates/slice_impl/src/lib.rs",
            "crates/slice_spec/src/lib.rs",
            "crate:slice_impl",
            "crate:slice_spec",
        ),
    ];
    let slice_files = BTreeSet::from([
        "crates/slice_spec/src/lib.rs".to_owned(),
        "crates/slice_impl/src/lib.rs".to_owned(),
    ]);

    let clean = engine.compute_scoped_layer_violations(&ScopedLayerOrderInput {
        evidences: base_evidences.clone(),
        in_scope_files: slice_files.clone(),
        mode: CycleScopeMode::Intersecting,
    });
    assert_eq!(
        clean.scoped_crate_edges,
        vec![("crate:slice_impl".to_owned(), "crate:slice_spec".to_owned())]
    );
    assert_eq!(clean.violation_count, 0);

    // Introduce reverse slice dependency -> violation_count > 0.
    let mut cyclic = base_evidences;
    cyclic.push(crate_ev(
        "crates/slice_spec/src/lib.rs",
        "crates/slice_impl/src/lib.rs",
        "crate:slice_spec",
        "crate:slice_impl",
    ));
    let dirty = engine.compute_scoped_layer_violations(&ScopedLayerOrderInput {
        evidences: cyclic,
        in_scope_files: slice_files,
        mode: CycleScopeMode::Intersecting,
    });
    assert_eq!(
        dirty.scoped_crate_edges,
        vec![
            ("crate:slice_impl".to_owned(), "crate:slice_spec".to_owned()),
            ("crate:slice_spec".to_owned(), "crate:slice_impl".to_owned()),
        ]
    );
    assert!(
        dirty.violation_count > 0,
        "expected layer violation for slice_spec <-> slice_impl, got {dirty:?}"
    );
}

/// Fumizuki single-bucket brownfield regression (`[Q4]` Option A1):
/// `Sources/Dict/` and `Sources/Legacy/` share `crate:Sources`; `Tests/DictTests/` and
/// `Tests/LegacyTests/` share `crate:Tests`. A legacy `Sources/Legacy -> Tests/LegacyTests`
/// call MUST NOT fail a clean `Sources/Dict/` + `Tests/DictTests/` slice.
pub fn contract_layer_order_fumizuki_single_bucket_isolation<E: ScopedLayerOrderEngine>(
    engine: &E,
) {
    let evidences = vec![
        // Clean BoDD slice test calling slice production code:
        crate_ev(
            "Tests/DictTests/PolicyTests.swift",
            "Sources/Dict/Policy.swift",
            "crate:Tests",
            "crate:Sources",
        ),
        // Pre-existing legacy inversion outside the slice sharing crate:Sources & crate:Tests:
        crate_ev(
            "Sources/Legacy/OldController.swift",
            "Tests/LegacyTests/TestHelper.swift",
            "crate:Sources",
            "crate:Tests",
        ),
    ];
    let slice_files = BTreeSet::from([
        "Sources/Dict/Policy.swift".to_owned(),
        "Tests/DictTests/PolicyTests.swift".to_owned(),
    ]);

    let res = engine.compute_scoped_layer_violations(&ScopedLayerOrderInput {
        evidences,
        in_scope_files: slice_files,
        mode: CycleScopeMode::Intersecting,
    });
    assert_eq!(
        res.scoped_crate_edges,
        vec![("crate:Tests".to_owned(), "crate:Sources".to_owned())]
    );
    assert_eq!(
        res.violation_count, 0,
        "legacy Sources/Legacy -> Tests/LegacyTests must not pollute clean Sources/Dict slice"
    );
}

/// Verifies `Intersecting` vs `ClosedSubgraph` edge attribution and full-scope parity
/// with `FiniteOrderRelationSet::analyze()` (`[Q4]`).
pub fn contract_layer_order_modes_and_full_scope_parity<E: ScopedLayerOrderEngine>(engine: &E) {
    let evidences = vec![
        crate_ev(
            "crates/slice/src/lib.rs",
            "crates/legacy/src/lib.rs",
            "crate:slice",
            "crate:legacy",
        ),
        crate_ev(
            "crates/legacy/src/lib.rs",
            "crates/slice/src/lib.rs",
            "crate:legacy",
            "crate:slice",
        ),
        // Same-crate edge (must be ignored).
        crate_ev(
            "crates/slice/src/a.rs",
            "crates/slice/src/b.rs",
            "crate:slice",
            "crate:slice",
        ),
    ];
    let only_slice = BTreeSet::from([
        "crates/slice/src/lib.rs".to_owned(),
        "crates/slice/src/a.rs".to_owned(),
        "crates/slice/src/b.rs".to_owned(),
    ]);

    // Intersecting includes both cross-boundary edges -> violation > 0.
    let inter = engine.compute_scoped_layer_violations(&ScopedLayerOrderInput {
        evidences: evidences.clone(),
        in_scope_files: only_slice.clone(),
        mode: CycleScopeMode::Intersecting,
    });
    assert_eq!(inter.scoped_crate_edges.len(), 2);
    assert!(inter.violation_count > 0);

    // ClosedSubgraph excludes edges touching out-of-scope legacy file -> 0 violations.
    let closed = engine.compute_scoped_layer_violations(&ScopedLayerOrderInput {
        evidences: evidences.clone(),
        in_scope_files: only_slice,
        mode: CycleScopeMode::ClosedSubgraph,
    });
    assert!(closed.scoped_crate_edges.is_empty());
    assert_eq!(closed.violation_count, 0);

    // Full-scope equivalence with FiniteOrderRelationSet oracle (including 3-cycle + disconnected 2-cycle).
    let multi_evidences = vec![
        crate_ev("crates/a/src/lib.rs", "crates/b/src/lib.rs", "crate:a", "crate:b"),
        crate_ev("crates/b/src/lib.rs", "crates/c/src/lib.rs", "crate:b", "crate:c"),
        crate_ev("crates/c/src/lib.rs", "crates/a/src/lib.rs", "crate:c", "crate:a"),
        crate_ev("crates/d/src/lib.rs", "crates/e/src/lib.rs", "crate:d", "crate:e"),
        crate_ev("crates/e/src/lib.rs", "crates/d/src/lib.rs", "crate:e", "crate:d"),
    ];
    let all_multi_files = BTreeSet::from([
        "crates/a/src/lib.rs".to_owned(),
        "crates/b/src/lib.rs".to_owned(),
        "crates/c/src/lib.rs".to_owned(),
        "crates/d/src/lib.rs".to_owned(),
        "crates/e/src/lib.rs".to_owned(),
    ]);
    let full = engine.compute_scoped_layer_violations(&ScopedLayerOrderInput {
        evidences: multi_evidences,
        in_scope_files: all_multi_files,
        mode: CycleScopeMode::Intersecting,
    });
    let oracle_count = reference_finite_order_violations(&full.scoped_crate_edges);
    assert!(oracle_count > 0);
    assert_eq!(full.violation_count, oracle_count);
}

/// Property-testable oracle checker for [`ScopedLayerOrderEngine`].
pub fn assert_layer_order_invariants<E: ScopedLayerOrderEngine>(
    engine: &E,
    evidences: &[CrateDepEvidence],
    in_scope_files: &BTreeSet<String>,
    mode: CycleScopeMode,
) {
    let res = engine.compute_scoped_layer_violations(&ScopedLayerOrderInput {
        evidences: evidences.to_vec(),
        in_scope_files: in_scope_files.clone(),
        mode,
    });

    // Compute expected deduplicated sorted crate edges directly from contract [Q4] A1.
    let mut expected_edges = BTreeSet::new();
    for ev in evidences {
        if ev.from_crate == ev.to_crate || ev.from_crate.is_empty() || ev.to_crate.is_empty() {
            continue;
        }
        let from_in = in_scope_files.contains(&ev.from_file);
        let to_in = in_scope_files.contains(&ev.to_file);
        let keep = match mode {
            CycleScopeMode::Intersecting => from_in || to_in,
            CycleScopeMode::ClosedSubgraph => from_in && to_in,
        };
        if keep {
            expected_edges.insert((ev.from_crate.clone(), ev.to_crate.clone()));
        }
    }
    let expected_vec: Vec<(String, String)> = expected_edges.into_iter().collect();
    assert_eq!(res.scoped_crate_edges, expected_vec);
    assert_eq!(
        res.violation_count,
        reference_finite_order_violations(&expected_vec)
    );
}

// ---------------------------------------------------------------------------
// 4. ScopedAuditFilter contracts ([Q5])
// ---------------------------------------------------------------------------

/// Minimal fake [`ScopePathMatcher`] port isolating [`ScopedAuditFilter`] conformance
/// tests from any concrete matcher implementation.
struct FakePrefixMatcher {
    prefix: String,
}

impl ScopePathMatcher for FakePrefixMatcher {
    fn compile(patterns: &[String]) -> Result<Self, ScopeError> {
        let first = patterns.first().ok_or(ScopeError::EmptyPattern)?;
        Ok(Self {
            prefix: first.clone(),
        })
    }

    fn is_match(&self, rel_path: &str) -> bool {
        rel_path.starts_with(&self.prefix)
    }

    fn filter_paths(&self, indexed_paths: &[String]) -> Result<BTreeSet<String>, ScopeError> {
        let matched: BTreeSet<String> = indexed_paths
            .iter()
            .filter(|p| self.is_match(p))
            .cloned()
            .collect();
        if matched.is_empty() {
            Err(ScopeError::NoMatchedFiles {
                patterns: vec![self.prefix.clone()],
            })
        } else {
            Ok(matched)
        }
    }
}

/// Verifies `ScopedAuditFilter` drops out-of-slice obstructions, dangling edges, and
/// unrelated skipped files while retaining cross-boundary peer cells (for `calls` and
/// `possible_calls`), handling `rel_path: None` cells, and returning deterministic sorted
/// deduplicated `cells` and `skipped_files` (`[Q5]`).
pub fn contract_audit_filter_slice_and_cross_boundary_peers<F: ScopedAuditFilter>(filter: &F) {
    let matcher =
        FakePrefixMatcher::compile(&["crates/slice/".to_owned()]).expect("valid fake prefix");
    // Deliberately unsorted cells, including a `rel_path: None` synthetic cell and an
    // unrelated legacy cell.
    let cells = vec![
        audit_cell(
            "sym:crates/slice/src/lib.rs:function:entry",
            "context:code",
            false,
            Some("crates/slice/src/lib.rs"),
        ),
        audit_cell(
            "sym:crates/legacy/tests/t.rs:function:legacy_test_helper",
            "context:test",
            true,
            Some("crates/legacy/tests/t.rs"),
        ),
        audit_cell(
            "sym:crates/legacy/src/lib.rs:function:old_prod",
            "context:code",
            false,
            Some("crates/legacy/src/lib.rs"),
        ),
        audit_cell(
            "sym:crates/legacy/src/unrelated.rs:function:unrelated_fn",
            "context:code",
            false,
            Some("crates/legacy/src/unrelated.rs"),
        ),
        audit_cell("boundary:config:API_KEY", "context:code", false, None),
    ];
    let edges = vec![
        // Cross-boundary code -> test violation originating inside slice: retained in Intersecting.
        AuditEdgeRecord {
            inc_id: "i_slice_to_test".to_owned(),
            from_id: "sym:crates/slice/src/lib.rs:function:entry".to_owned(),
            to_id: "sym:crates/legacy/tests/t.rs:function:legacy_test_helper".to_owned(),
            relation_type: "calls".to_owned(),
            confidence: 1.0,
        },
        // Cross-boundary `possible_calls` edge touching slice: retained in Intersecting.
        AuditEdgeRecord {
            inc_id: "i_slice_possible".to_owned(),
            from_id: "sym:crates/slice/src/lib.rs:function:entry".to_owned(),
            to_id: "sym:crates/legacy/src/lib.rs:function:old_prod".to_owned(),
            relation_type: "possible_calls".to_owned(),
            confidence: 0.5,
        },
        // Dangling edge whose target is absent from `input.cells`: MUST be dropped in both modes.
        AuditEdgeRecord {
            inc_id: "i_dangling".to_owned(),
            from_id: "sym:crates/slice/src/lib.rs:function:entry".to_owned(),
            to_id: "unresolved:calls:external_fn".to_owned(),
            relation_type: "calls".to_owned(),
            confidence: 1.0,
        },
        // Pure-legacy edge outside slice: MUST be dropped.
        AuditEdgeRecord {
            inc_id: "i_legacy_to_test".to_owned(),
            from_id: "sym:crates/legacy/src/lib.rs:function:old_prod".to_owned(),
            to_id: "sym:crates/legacy/tests/t.rs:function:legacy_test_helper".to_owned(),
            relation_type: "calls".to_owned(),
            confidence: 1.0,
        },
    ];
    // Deliberately unsorted with duplicate matching entry.
    let skipped_files = vec![
        "crates/slice/src/z_broken.rs".to_owned(),
        "crates/legacy/src/broken_old.rs".to_owned(),
        "crates/slice/src/a_broken.rs".to_owned(),
        "crates/slice/src/z_broken.rs".to_owned(),
    ];
    let in_scope_files = BTreeSet::from(["crates/slice/src/lib.rs".to_owned()]);

    // Intersecting mode
    let inter = filter.filter_audit_slice(
        &matcher,
        &ScopedAuditFilterInput {
            cells: cells.clone(),
            edges: edges.clone(),
            skipped_files: skipped_files.clone(),
            in_scope_files: in_scope_files.clone(),
            mode: CycleScopeMode::Intersecting,
        },
    );
    assert_eq!(
        inter.in_scope_cell_ids,
        BTreeSet::from(["sym:crates/slice/src/lib.rs:function:entry".to_owned()])
    );
    let edge_ids: Vec<&str> = inter.edges.iter().map(|e| e.inc_id.as_str()).collect();
    assert_eq!(edge_ids, vec!["i_slice_possible", "i_slice_to_test"]);
    // Peer cells referenced by retained edges must be included in deterministic sorted order
    // without duplicates; unrelated legacy and `rel_path: None` cells must be excluded.
    let cell_ids: Vec<&str> = inter.cells.iter().map(|c| c.cell_id.as_str()).collect();
    assert_eq!(
        cell_ids,
        vec![
            "sym:crates/legacy/src/lib.rs:function:old_prod",
            "sym:crates/legacy/tests/t.rs:function:legacy_test_helper",
            "sym:crates/slice/src/lib.rs:function:entry",
        ]
    );
    // Skipped files matched via matcher, sorted and deduplicated.
    assert_eq!(
        inter.skipped_files,
        vec![
            "crates/slice/src/a_broken.rs".to_owned(),
            "crates/slice/src/z_broken.rs".to_owned(),
        ]
    );

    // ClosedSubgraph mode: cross-boundary & dangling edges dropped; only in-scope cells kept.
    let closed = filter.filter_audit_slice(
        &matcher,
        &ScopedAuditFilterInput {
            cells,
            edges,
            skipped_files,
            in_scope_files,
            mode: CycleScopeMode::ClosedSubgraph,
        },
    );
    assert!(closed.edges.is_empty());
    let closed_cell_ids: Vec<&str> = closed.cells.iter().map(|c| c.cell_id.as_str()).collect();
    assert_eq!(
        closed_cell_ids,
        vec!["sym:crates/slice/src/lib.rs:function:entry"]
    );
    assert_eq!(
        closed.skipped_files,
        vec![
            "crates/slice/src/a_broken.rs".to_owned(),
            "crates/slice/src/z_broken.rs".to_owned(),
        ]
    );
}

// ---------------------------------------------------------------------------
// Internal pure reference oracles & test builders
// ---------------------------------------------------------------------------

fn edge(id: &str, from: &str, to: &str) -> GraphEdge {
    GraphEdge {
        id: id.to_owned(),
        from: from.to_owned(),
        to: to.to_owned(),
    }
}

fn crate_ev(from_file: &str, to_file: &str, from_crate: &str, to_crate: &str) -> CrateDepEvidence {
    CrateDepEvidence {
        from_file: from_file.to_owned(),
        to_file: to_file.to_owned(),
        from_crate: from_crate.to_owned(),
        to_crate: to_crate.to_owned(),
    }
}

fn audit_cell(
    cell_id: &str,
    context_id: &str,
    is_test: bool,
    rel_path: Option<&str>,
) -> AuditCellRecord {
    AuditCellRecord {
        cell_id: cell_id.to_owned(),
        cell_type: "code.function".to_owned(),
        context_id: context_id.to_owned(),
        is_unresolved: false,
        is_test,
        rel_path: rel_path.map(str::to_owned),
    }
}

fn reference_finite_order_violations(crate_edges: &[(String, String)]) -> usize {
    if crate_edges.is_empty() {
        return 0;
    }
    let space_id = Id::new("space:codegraphen").expect("valid space id");
    let mut set = FiniteOrderRelationSet::new(space_id.clone(), space_id.clone(), "depends_on", [])
        .expect("valid order set");
    let mut elems = BTreeSet::new();
    for (idx, (from, to)) in crate_edges.iter().enumerate() {
        let (Ok(fid), Ok(tid)) = (Id::new(from.clone()), Id::new(to.clone())) else {
            continue;
        };
        elems.insert(fid.clone());
        elems.insert(tid.clone());
        set = set.with_relation(
            OrderRelation::new(
                Id::new(format!("ord:{idx}")).expect("valid ord id"),
                space_id.clone(),
                "depends_on",
                fid,
                tid,
            )
            .expect("valid order relation"),
        );
    }
    if elems.is_empty() {
        return 0;
    }
    set.element_ids = elems.into_iter().collect();
    set.analyze().expect("analyze order set").obstructions.len()
}

/// Brute-force elementary cycle reference oracle for small graphs (`|V| <= 10`).
fn brute_force_scoped_cycles(
    edges: &[GraphEdge],
    in_scope: &BTreeSet<String>,
    mode: CycleScopeMode,
) -> Vec<CycleWitness> {
    // Collapse parallel edges to lexicographically smallest edge ID, drop self-loops.
    let mut adj: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut vertices = BTreeSet::new();
    for e in edges {
        if e.from == e.to {
            continue;
        }
        vertices.insert(e.from.clone());
        vertices.insert(e.to.clone());
        adj.entry(e.from.clone())
            .or_default()
            .entry(e.to.clone())
            .and_modify(|cur| {
                if e.id < *cur {
                    *cur = e.id.clone();
                }
            })
            .or_insert_with(|| e.id.clone());
    }

    let ordered: Vec<String> = vertices.into_iter().collect();
    let mut results: BTreeMap<Vec<String>, Vec<String>> = BTreeMap::new();

    for (start_idx, start) in ordered.iter().enumerate() {
        let mut path_v = vec![start.clone()];
        let mut path_e = Vec::new();
        let mut visited = BTreeSet::from([start.clone()]);
        dfs_oracle(
            start,
            start_idx,
            &ordered,
            &adj,
            &mut path_v,
            &mut path_e,
            &mut visited,
            &mut results,
        );
    }

    results
        .into_iter()
        .filter(|(verts, _)| match mode {
            CycleScopeMode::Intersecting => verts.iter().any(|v| in_scope.contains(v)),
            CycleScopeMode::ClosedSubgraph => verts.iter().all(|v| in_scope.contains(v)),
        })
        .map(|(vertex_cell_ids, edge_ids)| CycleWitness {
            vertex_cell_ids,
            edge_ids,
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn dfs_oracle(
    start: &str,
    start_idx: usize,
    ordered: &[String],
    adj: &BTreeMap<String, BTreeMap<String, String>>,
    path_v: &mut Vec<String>,
    path_e: &mut Vec<String>,
    visited: &mut BTreeSet<String>,
    results: &mut BTreeMap<Vec<String>, Vec<String>>,
) {
    let cur = path_v.last().expect("non-empty path").clone();
    let Some(nexts) = adj.get(&cur) else {
        return;
    };
    for (nxt, eid) in nexts {
        if nxt == start {
            if path_v.len() >= 2 {
                let mut e_out = path_e.clone();
                e_out.push(eid.clone());
                results.insert(path_v.clone(), e_out);
            }
            continue;
        }
        // Only explore vertices lexicographically greater than `start` so every cycle is
        // emitted once in its canonical rotation (`v_0 == min`).
        if nxt.as_str() <= start || visited.contains(nxt) {
            continue;
        }
        let _ = (start_idx, ordered);
        visited.insert(nxt.clone());
        path_v.push(nxt.clone());
        path_e.push(eid.clone());
        dfs_oracle(
            start, start_idx, ordered, adj, path_v, path_e, visited, results,
        );
        path_e.pop();
        path_v.pop();
        visited.remove(nxt);
    }
}

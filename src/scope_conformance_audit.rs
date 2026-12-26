//! Layer-order, audit-filter, and reference oracle helpers backing
//! [`crate::scope_conformance`].

use crate::model::CycleWitness;
use crate::scope_spec::{
    AuditCellRecord, AuditEdgeRecord, CrateDepEvidence, CycleScopeMode, GraphEdge, ScopeError,
    ScopePathMatcher, ScopedAuditFilter, ScopedAuditFilterInput, ScopedLayerOrderEngine,
    ScopedLayerOrderInput,
};
use higher_graphen_core::Id;
use higher_graphen_structure::space::{FiniteOrderRelationSet, OrderRelation};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn must_ok<T, E: std::fmt::Debug>(res: std::result::Result<T, E>, msg: &str) -> T {
    match res {
        Ok(v) => v,
        Err(err) => panic!("{msg}: {err:?}"),
    }
}

pub(crate) fn must_err<T: std::fmt::Debug, E>(res: std::result::Result<T, E>, msg: &str) -> E {
    match res {
        Ok(val) => panic!("{msg}: unexpectedly succeeded with {val:?}"),
        Err(err) => err,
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
        crate_ev(
            "crates/a/src/lib.rs",
            "crates/b/src/lib.rs",
            "crate:a",
            "crate:b",
        ),
        crate_ev(
            "crates/b/src/lib.rs",
            "crates/c/src/lib.rs",
            "crate:b",
            "crate:c",
        ),
        crate_ev(
            "crates/c/src/lib.rs",
            "crates/a/src/lib.rs",
            "crate:c",
            "crate:a",
        ),
        crate_ev(
            "crates/d/src/lib.rs",
            "crates/e/src/lib.rs",
            "crate:d",
            "crate:e",
        ),
        crate_ev(
            "crates/e/src/lib.rs",
            "crates/d/src/lib.rs",
            "crate:e",
            "crate:d",
        ),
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
    let matcher = must_ok(
        FakePrefixMatcher::compile(&["crates/slice/".to_owned()]),
        "valid fake prefix",
    );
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

pub(crate) fn edge(id: &str, from: &str, to: &str) -> GraphEdge {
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
    let space_id = must_ok(Id::new("space:codegraphen"), "valid space id");
    let mut set = must_ok(
        FiniteOrderRelationSet::new(space_id.clone(), space_id.clone(), "depends_on", []),
        "valid order set",
    );
    let mut elems = BTreeSet::new();
    for (idx, (from, to)) in crate_edges.iter().enumerate() {
        let (Ok(fid), Ok(tid)) = (Id::new(from.clone()), Id::new(to.clone())) else {
            continue;
        };
        elems.insert(fid.clone());
        elems.insert(tid.clone());
        set = set.with_relation(must_ok(
            OrderRelation::new(
                must_ok(Id::new(format!("ord:{idx}")), "valid ord id"),
                space_id.clone(),
                "depends_on",
                fid,
                tid,
            ),
            "valid order relation",
        ));
    }
    if elems.is_empty() {
        return 0;
    }
    set.element_ids = elems.into_iter().collect();
    must_ok(set.analyze(), "analyze order set")
        .obstructions
        .len()
}

/// Brute-force elementary cycle reference oracle for small graphs (`|V| <= 10`).
pub(crate) fn brute_force_scoped_cycles(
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
    let Some(cur) = path_v.last().cloned() else {
        panic!("non-empty path");
    };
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

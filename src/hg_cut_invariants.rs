//! Bounded s-t cuts, architecture invariants, and spec correspondence.

use crate::config::InvariantRuleConfig;
use crate::error::Result;
pub use crate::hg_cut::{compute_cut, compute_cut_with_options};
use crate::hg_dual_cycles::find_dual_scoped_cycle;
use crate::model::{CorrespondenceFinding, InvariantViolation};
use crate::scope_impl::DefaultScopedCycleEngine;
use crate::scope_spec::{CycleScopeMode, GraphEdge, ScopedCycleEngine, ScopedCycleInput};
use crate::storage::CodeGraphDb;
use higher_graphen_core::{Id, ParticipantRef};
use higher_graphen_reasoning::correspondence::{
    derive_correspondence_candidates, CorrespondenceDetectionInput, CorrespondenceScope,
    CorrespondenceSubject, InvariantSatisfaction, InvariantState, TypedRelation,
};
use higher_graphen_reasoning::model_checking::{
    AlwaysBeforeQuery, ModelChecker, ModelCheckingOptions, ModelCheckingQuery, SafetyStatus,
    TemporalCheckStatus,
};
use higher_graphen_structure::space::{find_simple_cycles_in, CycleSearchOptions, GraphPath};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Evaluates `.codegraphen.toml` `[[invariants]]` rules using HigherGraphen's
/// `ModelChecker` and scoped graph/cycle search (defaulting to
/// [`CycleScopeMode::Intersecting`] when `focus_ids` is supplied).
pub fn evaluate_repo_invariants(
    db: &CodeGraphDb,
    space_id: &Id,
    rules: &[InvariantRuleConfig],
    focus_ids: Option<&BTreeSet<String>>,
) -> Result<Vec<InvariantViolation>> {
    evaluate_repo_invariants_with_scope_mode(
        db,
        space_id,
        rules,
        focus_ids,
        CycleScopeMode::Intersecting,
    )
}

/// Evaluates `.codegraphen.toml` `[[invariants]]` rules while honoring both
/// optional path/change focus (`focus_ids`) and [`CycleScopeMode`].
///
/// When `focus_ids` is `Some`:
/// - `forbidden` and `always_before` search directly for a qualifying witness
///   instead of filtering a single repo-wide counterexample, and restrict
///   traversal strictly to the induced subgraph in [`CycleScopeMode::ClosedSubgraph`].
/// - `acyclic` applies both rule `scope` and `focus_ids` predicates during
///   enumeration without fixed-budget truncation from unrelated cycles, and
///   restricts cycle traversal to `focus_ids` in [`CycleScopeMode::ClosedSubgraph`].
pub fn evaluate_repo_invariants_with_scope_mode(
    db: &CodeGraphDb,
    space_id: &Id,
    rules: &[InvariantRuleConfig],
    focus_ids: Option<&BTreeSet<String>>,
    scope_mode: CycleScopeMode,
) -> Result<Vec<InvariantViolation>> {
    if rules.is_empty() {
        return Ok(Vec::new());
    }
    let checker = ModelChecker::new(db.space_store());
    let mut cached_call_edges: Option<Vec<GraphEdge>> = None;
    let mut cached_call_adj: Option<BTreeMap<String, Vec<String>>> = None;
    let mut violations = Vec::new();
    for rule in rules {
        match rule.kind.as_str() {
            "forbidden" => {
                let (Some(from_sel), Some(to_sel)) = (&rule.from, &rule.to) else {
                    continue;
                };
                let from_raw = db.resolve_selector_cells(from_sel)?;
                let to_raw = db.resolve_selector_cells(to_sel)?;
                if from_raw.is_empty() || to_raw.is_empty() {
                    continue;
                }
                let witness_ids: Option<Vec<String>> = if let Some(focus) = focus_ids {
                    if cached_call_edges.is_none() {
                        cached_call_edges = Some(db.load_edges_with_ids_by_type("calls")?);
                    }
                    let adj = cached_call_adj.get_or_insert_with(|| {
                        build_call_adjacency(cached_call_edges.as_deref().unwrap_or(&[]))
                    });
                    let to_set: BTreeSet<String> = to_raw.into_iter().collect();
                    let empty_guards = BTreeSet::new();
                    find_scoped_path_witness(
                        adj,
                        &from_raw,
                        &to_set,
                        &empty_guards,
                        rule.max_depth,
                        focus,
                        scope_mode,
                    )
                } else {
                    let from_ids: Vec<Id> = from_raw
                        .into_iter()
                        .filter_map(|s| Id::new(s).ok())
                        .collect();
                    let to_ids: Vec<Id> =
                        to_raw.into_iter().filter_map(|s| Id::new(s).ok()).collect();
                    if from_ids.is_empty() || to_ids.is_empty() {
                        continue;
                    }
                    let opts = ModelCheckingOptions::default()
                        .with_max_depth(rule.max_depth)
                        .with_relation_type("calls");
                    let query = ModelCheckingQuery::new(space_id.clone(), from_ids, to_ids)
                        .with_options(opts);
                    let report = checker.check(&query)?;
                    if report.status == SafetyStatus::Unsafe {
                        Some(
                            report
                                .witness
                                .as_ref()
                                .map(|w| graph_path_ids(&w.path))
                                .unwrap_or_default(),
                        )
                    } else {
                        None
                    }
                };

                if let Some(witness_ids) = witness_ids {
                    let witness_nodes = if witness_ids.is_empty() {
                        Vec::new()
                    } else {
                        db.load_path_nodes(&witness_ids)?
                    };
                    violations.push(InvariantViolation {
                        rule_id: rule.id.clone(),
                        kind: rule.kind.clone(),
                        severity: rule.severity.clone(),
                        message: format!(
                            "Forbidden call path from `{from_sel}` reaches `{to_sel}`"
                        ),
                        witness_nodes,
                    });
                }
            }
            "always_before" => {
                let (Some(from_sel), Some(guard_sel), Some(to_sel)) =
                    (&rule.from, &rule.guard, &rule.to)
                else {
                    continue;
                };
                let from_raw = db.resolve_selector_cells(from_sel)?;
                let guard_raw = db.resolve_selector_cells(guard_sel)?;
                let to_raw = db.resolve_selector_cells(to_sel)?;
                if from_raw.is_empty() || guard_raw.is_empty() || to_raw.is_empty() {
                    continue;
                }
                let witness_ids: Option<Vec<String>> = if let Some(focus) = focus_ids {
                    if cached_call_edges.is_none() {
                        cached_call_edges = Some(db.load_edges_with_ids_by_type("calls")?);
                    }
                    let adj = cached_call_adj.get_or_insert_with(|| {
                        build_call_adjacency(cached_call_edges.as_deref().unwrap_or(&[]))
                    });
                    let guard_set: BTreeSet<String> = guard_raw.into_iter().collect();
                    let to_set: BTreeSet<String> = to_raw.into_iter().collect();
                    find_scoped_path_witness(
                        adj,
                        &from_raw,
                        &to_set,
                        &guard_set,
                        rule.max_depth,
                        focus,
                        scope_mode,
                    )
                } else {
                    let from_ids: Vec<Id> = from_raw
                        .into_iter()
                        .filter_map(|s| Id::new(s).ok())
                        .collect();
                    let guard_ids: Vec<Id> = guard_raw
                        .into_iter()
                        .filter_map(|s| Id::new(s).ok())
                        .collect();
                    let to_ids: Vec<Id> =
                        to_raw.into_iter().filter_map(|s| Id::new(s).ok()).collect();
                    if from_ids.is_empty() || guard_ids.is_empty() || to_ids.is_empty() {
                        continue;
                    }
                    let opts = ModelCheckingOptions::default()
                        .with_max_depth(rule.max_depth)
                        .with_relation_type("calls");
                    let query =
                        AlwaysBeforeQuery::new(space_id.clone(), from_ids, guard_ids, to_ids)
                            .with_options(opts);
                    let report = checker.check_always_before(&query)?;
                    if report.status == TemporalCheckStatus::Violated {
                        Some(
                            report
                                .witness
                                .as_ref()
                                .map(graph_path_ids)
                                .unwrap_or_default(),
                        )
                    } else {
                        None
                    }
                };

                if let Some(witness_ids) = witness_ids {
                    let witness_nodes = if witness_ids.is_empty() {
                        Vec::new()
                    } else {
                        db.load_path_nodes(&witness_ids)?
                    };
                    violations.push(InvariantViolation {
                        rule_id: rule.id.clone(),
                        kind: rule.kind.clone(),
                        severity: rule.severity.clone(),
                        message: format!(
                            "Path from `{from_sel}` reaches `{to_sel}` without passing through `{guard_sel}`"
                        ),
                        witness_nodes,
                    });
                }
            }
            "acyclic" => {
                let scope_filter = rule.scope.as_deref();
                let allowed_scope: Option<BTreeSet<String>> = match scope_filter {
                    Some(sel) => Some(db.resolve_selector_cells(sel)?.into_iter().collect()),
                    None => None,
                };
                let witness_cycle: Option<Vec<String>> = match (allowed_scope.as_ref(), focus_ids) {
                    (None, None) => {
                        let opts = CycleSearchOptions::new()
                            .with_relation_type("calls")
                            .with_max_cycles(20);
                        find_simple_cycles_in(db.space_store(), space_id, &opts)?
                            .into_iter()
                            .next()
                            .map(|c| {
                                c.vertex_cell_ids
                                    .iter()
                                    .map(|id| id.as_str().to_owned())
                                    .collect()
                            })
                    }
                    (Some(scope_set), None) => {
                        if cached_call_edges.is_none() {
                            cached_call_edges = Some(db.load_edges_with_ids_by_type("calls")?);
                        }
                        let edges = cached_call_edges.as_deref().unwrap_or(&[]);
                        DefaultScopedCycleEngine
                            .find_scoped_cycles(&ScopedCycleInput {
                                edges: edges.to_vec(),
                                in_scope_vertices: scope_set.clone(),
                                mode: CycleScopeMode::Intersecting,
                                max_cycles: 1,
                            })
                            .into_iter()
                            .next()
                            .map(|c| c.vertex_cell_ids)
                    }
                    (None, Some(focus)) => {
                        if cached_call_edges.is_none() {
                            cached_call_edges = Some(db.load_edges_with_ids_by_type("calls")?);
                        }
                        let edges = cached_call_edges.as_deref().unwrap_or(&[]);
                        DefaultScopedCycleEngine
                            .find_scoped_cycles(&ScopedCycleInput {
                                edges: edges.to_vec(),
                                in_scope_vertices: focus.clone(),
                                mode: scope_mode,
                                max_cycles: 1,
                            })
                            .into_iter()
                            .next()
                            .map(|c| c.vertex_cell_ids)
                    }
                    (Some(scope_set), Some(focus)) => {
                        if cached_call_edges.is_none() {
                            cached_call_edges = Some(db.load_edges_with_ids_by_type("calls")?);
                        }
                        let edges = cached_call_edges.as_deref().unwrap_or(&[]);
                        match scope_mode {
                            CycleScopeMode::ClosedSubgraph => {
                                let closed_edges: Vec<GraphEdge> = edges
                                    .iter()
                                    .filter(|e| focus.contains(&e.from) && focus.contains(&e.to))
                                    .cloned()
                                    .collect();
                                let overlap: BTreeSet<String> =
                                    scope_set.intersection(focus).cloned().collect();
                                DefaultScopedCycleEngine
                                    .find_scoped_cycles(&ScopedCycleInput {
                                        edges: closed_edges,
                                        in_scope_vertices: overlap,
                                        mode: CycleScopeMode::Intersecting,
                                        max_cycles: 1,
                                    })
                                    .into_iter()
                                    .next()
                                    .map(|c| c.vertex_cell_ids)
                            }
                            CycleScopeMode::Intersecting => {
                                let overlap: BTreeSet<String> =
                                    scope_set.intersection(focus).cloned().collect();
                                let direct = if overlap.is_empty() {
                                    None
                                } else {
                                    DefaultScopedCycleEngine
                                        .find_scoped_cycles(&ScopedCycleInput {
                                            edges: edges.to_vec(),
                                            in_scope_vertices: overlap,
                                            mode: CycleScopeMode::Intersecting,
                                            max_cycles: 1,
                                        })
                                        .into_iter()
                                        .next()
                                        .map(|c| c.vertex_cell_ids)
                                };
                                direct.or_else(|| find_dual_scoped_cycle(edges, scope_set, focus))
                            }
                        }
                    }
                };

                if let Some(ids) = witness_cycle {
                    let witness_nodes = db.load_path_nodes(&ids)?;
                    violations.push(InvariantViolation {
                        rule_id: rule.id.clone(),
                        kind: rule.kind.clone(),
                        severity: rule.severity.clone(),
                        message: "Detected disallowed call cycle".to_owned(),
                        witness_nodes,
                    });
                }
            }
            _ => {}
        }
    }
    Ok(violations)
}

/// Builds a deterministic directed adjacency list from `GraphEdge` records.
fn build_call_adjacency(edges: &[GraphEdge]) -> BTreeMap<String, Vec<String>> {
    let mut sets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for e in edges {
        sets.entry(e.from.clone()).or_default().insert(e.to.clone());
    }
    sets.into_iter()
        .map(|(k, vs)| (k, vs.into_iter().collect()))
        .collect()
}

/// Searches directly for a `from -> to` witness path (avoiding `guard_ids` and
/// bounded by `max_depth` edges) that qualifies under `(focus, scope_mode)`.
///
/// - In [`CycleScopeMode::ClosedSubgraph`], only vertices inside `focus` are traversed.
/// - In [`CycleScopeMode::Intersecting`], a 2-state BFS over `(vertex, touched_focus)`
///   locates a qualifying path touching `focus` directly, even if unrelated
///   out-of-scope violations exist.
fn find_scoped_path_witness(
    adj: &BTreeMap<String, Vec<String>>,
    from_ids: &[String],
    to_ids: &BTreeSet<String>,
    guard_ids: &BTreeSet<String>,
    max_depth: usize,
    focus: &BTreeSet<String>,
    scope_mode: CycleScopeMode,
) -> Option<Vec<String>> {
    if focus.is_empty() || from_ids.is_empty() || to_ids.is_empty() {
        return None;
    }

    let mut starts: Vec<&str> = from_ids.iter().map(String::as_str).collect();
    starts.sort_unstable();
    starts.dedup();

    let mut visited: BTreeSet<(String, bool)> = BTreeSet::new();
    let mut parent: BTreeMap<(String, bool), Option<(String, bool)>> = BTreeMap::new();
    let mut queue: VecDeque<(String, bool, usize)> = VecDeque::new();

    for start in starts {
        if guard_ids.contains(start) {
            continue;
        }
        let in_focus = focus.contains(start);
        if scope_mode == CycleScopeMode::ClosedSubgraph && !in_focus {
            continue;
        }
        if in_focus && to_ids.contains(start) {
            return Some(vec![start.to_owned()]);
        }
        let state = (start.to_owned(), in_focus);
        if visited.insert(state.clone()) {
            parent.insert(state.clone(), None);
            queue.push_back((state.0, state.1, 0));
        }
    }

    while let Some((cur, seen_focus, depth)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }
        let Some(nexts) = adj.get(&cur) else {
            continue;
        };
        for nxt in nexts {
            if guard_ids.contains(nxt) {
                continue;
            }
            let nxt_in_focus = focus.contains(nxt);
            if scope_mode == CycleScopeMode::ClosedSubgraph && !nxt_in_focus {
                continue;
            }
            let next_seen = seen_focus || nxt_in_focus;
            if next_seen && to_ids.contains(nxt) {
                let mut path = vec![nxt.clone()];
                let mut trace = Some((cur.clone(), seen_focus));
                while let Some(state) = trace {
                    path.push(state.0.clone());
                    trace = parent.get(&state).cloned().flatten();
                }
                path.reverse();
                return Some(path);
            }
            let next_state = (nxt.clone(), next_seen);
            if visited.insert(next_state.clone()) {
                parent.insert(next_state.clone(), Some((cur.clone(), seen_focus)));
                queue.push_back((next_state.0, next_state.1, depth + 1));
            }
        }
    }

    None
}

/// Computes structural code ↔ spec ↔ test correspondence findings using HigherGraphen's
/// [`derive_correspondence_candidates`].
pub fn compute_spec_correspondences(
    db: &CodeGraphDb,
    focus_symbol_ids: &[String],
) -> Result<Vec<CorrespondenceFinding>> {
    if focus_symbol_ids.is_empty() {
        return Ok(Vec::new());
    }
    let ctx_code = Id::new("context:code")?;
    let ctx_spec = Id::new("context:spec")?;
    let inv_tested = Id::new("invariant:test_coverage")?;
    let mut subjects = Vec::new();
    let mut seen_subjects = BTreeSet::new();
    let mut findings = Vec::new();

    for sym_id_str in focus_symbol_ids.iter().take(20) {
        let Some(info) = db.load_cell_info(sym_id_str)? else {
            continue;
        };
        if info.is_test {
            continue;
        }
        let spec_links = db.load_typed_incoming(sym_id_str, &["corresponds_to"])?;
        let spec_items: Vec<_> = spec_links
            .into_iter()
            .filter(|(_, _, _, _, _, _, _, _, ctx)| ctx == "context:spec")
            .collect();
        if spec_items.is_empty() {
            continue;
        }
        let test_callers = db.load_neighbors_for_hops(sym_id_str, true, "calls", 2, false, true)?;
        let has_test = test_callers.iter().any(|n| {
            db.load_cell_info(&n.id)
                .ok()
                .flatten()
                .is_some_and(|i| i.is_test)
        });
        let norm_label = info
            .label
            .rsplit("::")
            .next()
            .unwrap_or(&info.label)
            .to_lowercase();
        let sym_id = Id::new(sym_id_str.clone())?;
        if seen_subjects.insert(sym_id_str.clone()) {
            let mut rels = Vec::new();
            for (sid, _, _, _, _, _, _, _, _) in &spec_items {
                if let Ok(tr) =
                    TypedRelation::new(sym_id_str.as_str(), "corresponds_to", sid.as_str())
                {
                    rels.push(tr);
                }
            }
            let state = if has_test {
                InvariantSatisfaction::Satisfied
            } else {
                InvariantSatisfaction::Failed
            };
            subjects.push(
                CorrespondenceSubject::new(ParticipantRef::Cell(sym_id))
                    .with_role("code")?
                    .with_normalized_label(norm_label.clone())?
                    .with_contexts(vec![ctx_code.clone()])
                    .with_invariant_states(vec![InvariantState::new(inv_tested.clone(), state)])
                    .with_typed_relations(rels),
            );
        }
        for (sid, _, slabel, _, spath, sline, _, _, _) in &spec_items {
            if seen_subjects.insert(sid.clone()) {
                let spec_id = Id::new(sid.clone())?;
                subjects.push(
                    CorrespondenceSubject::new(ParticipantRef::Cell(spec_id))
                        .with_role("spec")?
                        .with_normalized_label(norm_label.clone())?
                        .with_contexts(vec![ctx_spec.clone()])
                        .with_invariant_states(vec![InvariantState::new(
                            inv_tested.clone(),
                            InvariantSatisfaction::Satisfied,
                        )])
                        .with_typed_relations(vec![TypedRelation::new(
                            sym_id_str.as_str(),
                            "corresponds_to",
                            sid.as_str(),
                        )?]),
                );
            }
            if !has_test {
                findings.push(CorrespondenceFinding {
                    id: format!("corr:untested-spec:{sym_id_str}:{sid}"),
                    polarity: "diverging".to_owned(),
                    confidence: 0.9,
                    participants: vec![
                        info.label.clone(),
                        match (spath, sline) {
                            (Some(p), Some(l)) => format!("{slabel} ({p}:{l})"),
                            _ => slabel.clone(),
                        },
                    ],
                    summary: format!(
                        "Spec-linked symbol `{}` has no indexed test coverage",
                        info.label
                    ),
                    differences: vec![
                        "invariant:test_coverage satisfied in spec, failed in code".to_owned()
                    ],
                });
            }
        }
    }

    if subjects.len() >= 2 {
        let input = CorrespondenceDetectionInput::new(
            ctx_code,
            Id::new("prov:codegraphen:correspondence")?,
            subjects,
        )
        .with_scope(CorrespondenceScope::Cells);
        let result = derive_correspondence_candidates(input)?;
        for cand in result.candidates.into_iter().take(12) {
            let participants: Vec<String> = cand
                .participants
                .iter()
                .map(|p| p.participant.id().as_str().to_owned())
                .collect();
            let differences: Vec<String> = cand
                .difference_witnesses
                .iter()
                .map(|d| format!("{:?} ({:?})", d.difference_kind, d.severity))
                .collect();
            if differences.is_empty() && cand.overlap_witnesses.is_empty() {
                continue;
            }
            let polarity = format!("{:?}", cand.polarity).to_lowercase();
            let summary = if differences.is_empty() {
                format!(
                    "{} structural overlap witness(es) across code/spec",
                    cand.overlap_witnesses.len()
                )
            } else {
                format!(
                    "{} overlap, {} difference witness(es)",
                    cand.overlap_witnesses.len(),
                    differences.len()
                )
            };
            findings.push(CorrespondenceFinding {
                id: cand.id.as_str().to_owned(),
                polarity,
                confidence: cand.confidence.value(),
                participants,
                summary,
                differences,
            });
        }
    }
    Ok(findings)
}

fn graph_path_ids(path: &GraphPath) -> Vec<String> {
    let mut ids = vec![path.start_cell_id.as_str().to_owned()];
    for step in &path.steps {
        ids.push(step.to_cell_id.as_str().to_owned());
    }
    ids
}

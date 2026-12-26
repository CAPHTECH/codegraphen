//! Bounded s-t cuts, architecture invariants, and spec correspondence.

use crate::config::InvariantRuleConfig;
use crate::error::Result;
use crate::hg_advanced::load_call_site_line;
use crate::hg_min_tests::build_soundness_certificate;
use crate::model::{CandidateCaller, CorrespondenceFinding, CutReport, InvariantViolation};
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
use higher_graphen_structure::space::{
    analyze_subgraph_in, find_simple_cycles_in, reachable_in, CycleSearchOptions, GraphPath,
    ReachabilityQuery, SubgraphAnalyticsInput, TraversalDirection, TraversalOptions,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const CUT_MAX_CELLS: usize = 64;
const CUT_MAX_DEPTH: usize = 8;

/// Evaluates `.codegraphen.toml` `[[invariants]]` rules using HigherGraphen's
/// `ModelChecker` and `find_simple_cycles_in`.
pub fn evaluate_repo_invariants(
    db: &CodeGraphDb,
    space_id: &Id,
    rules: &[InvariantRuleConfig],
    focus_ids: Option<&BTreeSet<String>>,
) -> Result<Vec<InvariantViolation>> {
    if rules.is_empty() {
        return Ok(Vec::new());
    }
    let checker = ModelChecker::new(db.space_store());
    let mut violations = Vec::new();
    for rule in rules {
        match rule.kind.as_str() {
            "forbidden" => {
                let (Some(from_sel), Some(to_sel)) = (&rule.from, &rule.to) else {
                    continue;
                };
                let from_ids: Vec<Id> = db
                    .resolve_selector_cells(from_sel)?
                    .into_iter()
                    .filter_map(|s| Id::new(s).ok())
                    .collect();
                let to_ids: Vec<Id> = db
                    .resolve_selector_cells(to_sel)?
                    .into_iter()
                    .filter_map(|s| Id::new(s).ok())
                    .collect();
                if from_ids.is_empty() || to_ids.is_empty() {
                    continue;
                }
                let opts = ModelCheckingOptions::default()
                    .with_max_depth(rule.max_depth)
                    .with_relation_type("calls");
                let query =
                    ModelCheckingQuery::new(space_id.clone(), from_ids, to_ids).with_options(opts);
                let report = checker.check(&query)?;
                if report.status == SafetyStatus::Unsafe {
                    let witness_ids: Vec<String> = report
                        .witness
                        .as_ref()
                        .map(|w| graph_path_ids(&w.path))
                        .unwrap_or_default();
                    if let Some(focus) = focus_ids {
                        if !witness_ids.iter().any(|id| focus.contains(id)) {
                            continue;
                        }
                    }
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
                let from_ids: Vec<Id> = db
                    .resolve_selector_cells(from_sel)?
                    .into_iter()
                    .filter_map(|s| Id::new(s).ok())
                    .collect();
                let guard_ids: Vec<Id> = db
                    .resolve_selector_cells(guard_sel)?
                    .into_iter()
                    .filter_map(|s| Id::new(s).ok())
                    .collect();
                let to_ids: Vec<Id> = db
                    .resolve_selector_cells(to_sel)?
                    .into_iter()
                    .filter_map(|s| Id::new(s).ok())
                    .collect();
                if from_ids.is_empty() || guard_ids.is_empty() || to_ids.is_empty() {
                    continue;
                }
                let opts = ModelCheckingOptions::default()
                    .with_max_depth(rule.max_depth)
                    .with_relation_type("calls");
                let query = AlwaysBeforeQuery::new(space_id.clone(), from_ids, guard_ids, to_ids)
                    .with_options(opts);
                let report = checker.check_always_before(&query)?;
                if report.status == TemporalCheckStatus::Violated {
                    let witness_ids: Vec<String> = report
                        .witness
                        .as_ref()
                        .map(graph_path_ids)
                        .unwrap_or_default();
                    if let Some(focus) = focus_ids {
                        if !witness_ids.iter().any(|id| focus.contains(id)) {
                            continue;
                        }
                    }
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
                let cycle_vertex_lists: Vec<Vec<String>> =
                    if let Some(ref scope_set) = allowed_scope {
                        use crate::scope_impl::DefaultScopedCycleEngine;
                        use crate::scope_spec::{
                            CycleScopeMode, ScopedCycleEngine, ScopedCycleInput,
                        };
                        let edges = db.load_edges_with_ids_by_type("calls")?;
                        DefaultScopedCycleEngine
                            .find_scoped_cycles(&ScopedCycleInput {
                                edges,
                                in_scope_vertices: scope_set.clone(),
                                mode: CycleScopeMode::Intersecting,
                                max_cycles: 50,
                            })
                            .into_iter()
                            .map(|c| c.vertex_cell_ids)
                            .collect()
                    } else if let Some(focus) = focus_ids {
                        use crate::scope_impl::DefaultScopedCycleEngine;
                        use crate::scope_spec::{
                            CycleScopeMode, ScopedCycleEngine, ScopedCycleInput,
                        };
                        let edges = db.load_edges_with_ids_by_type("calls")?;
                        DefaultScopedCycleEngine
                            .find_scoped_cycles(&ScopedCycleInput {
                                edges,
                                in_scope_vertices: focus.clone(),
                                mode: CycleScopeMode::Intersecting,
                                max_cycles: 50,
                            })
                            .into_iter()
                            .map(|c| c.vertex_cell_ids)
                            .collect()
                    } else {
                        let opts = CycleSearchOptions::new()
                            .with_relation_type("calls")
                            .with_max_cycles(20);
                        find_simple_cycles_in(db.space_store(), space_id, &opts)?
                            .into_iter()
                            .map(|c| {
                                c.vertex_cell_ids
                                    .iter()
                                    .map(|id| id.as_str().to_owned())
                                    .collect()
                            })
                            .collect()
                    };
                for ids in cycle_vertex_lists {
                    if let Some(ref scope) = allowed_scope {
                        if !ids.iter().any(|id| scope.contains(id)) {
                            continue;
                        }
                    }
                    if let Some(focus) = focus_ids {
                        if !ids.iter().any(|id| focus.contains(id)) {
                            continue;
                        }
                    }
                    let witness_nodes = db.load_path_nodes(&ids)?;
                    violations.push(InvariantViolation {
                        rule_id: rule.id.clone(),
                        kind: rule.kind.clone(),
                        severity: rule.severity.clone(),
                        message: "Detected disallowed call cycle".to_owned(),
                        witness_nodes,
                    });
                    break;
                }
            }
            _ => {}
        }
    }
    Ok(violations)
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

/// Computes bounded minimum vertex-cut sets and articulation points separating `from` and `to`.
pub fn compute_cut(
    db: &CodeGraphDb,
    space_id: &Id,
    from: &str,
    to: &str,
    max_depth: usize,
) -> Result<CutReport> {
    compute_cut_with_options(db, space_id, from, to, max_depth, false)
}

/// Computes bounded minimum vertex-cut sets with optional indirect dispatch edges
/// (`possible_calls`, `implements_method`) and a closure/soundness certificate.
pub fn compute_cut_with_options(
    db: &CodeGraphDb,
    space_id: &Id,
    from: &str,
    to: &str,
    max_depth: usize,
    include_indirect: bool,
) -> Result<CutReport> {
    let from_id_str = db.resolve_target_cell(from)?;
    let to_id_str = db.resolve_target_cell(to)?;
    let from_id = Id::new(from_id_str.clone())?;
    let to_id = Id::new(to_id_str.clone())?;

    let mut reach_opts = TraversalOptions::new()
        .with_relation_type("calls")
        .with_max_depth(max_depth.max(CUT_MAX_DEPTH));
    if include_indirect {
        reach_opts = reach_opts
            .with_relation_type("possible_calls")
            .with_relation_type("implements_method");
    }
    let reach_query = ReachabilityQuery::new(space_id.clone(), from_id.clone(), to_id.clone())
        .with_options(reach_opts);
    let reachable = reachable_in(db.space_store(), &reach_query)?
        .shortest_path
        .is_some();

    let mut subgraph_input = SubgraphAnalyticsInput::new(space_id.clone())
        .with_seed_cell_ids([from_id, to_id])
        .with_relation_type("calls")?
        .in_direction(TraversalDirection::Outgoing)
        .with_excluded_cell_type("code.unresolved")?
        .with_max_depth(max_depth.max(CUT_MAX_DEPTH))
        .with_max_cells(CUT_MAX_CELLS)
        .with_between_seeds_only(true);
    if include_indirect {
        subgraph_input = subgraph_input
            .with_relation_type("possible_calls")?
            .with_relation_type("implements_method")?;
    }
    let subgraph = analyze_subgraph_in(db.space_store(), &subgraph_input)?;

    let mut min_cut_sets = Vec::new();
    for cut_set in &subgraph.min_cut_cell_sets {
        if cut_set.is_empty() {
            continue;
        }
        let mut nodes = Vec::with_capacity(cut_set.len());
        for cid in cut_set {
            nodes.push(db.load_hop_node_meta(cid.as_str(), 1, "min_cut".to_owned())?);
        }
        min_cut_sets.push(nodes);
    }

    let mut articulation_points = Vec::new();
    for aid in &subgraph.articulation_cell_ids {
        if aid.as_str() != from_id_str && aid.as_str() != to_id_str {
            articulation_points.push(db.load_hop_node_meta(
                aid.as_str(),
                1,
                "articulation".to_owned(),
            )?);
        }
    }

    let mut indirect_candidates = Vec::new();
    let mut seen_cand = BTreeSet::new();
    let mut cone_ids: BTreeSet<String> = subgraph
        .impact_cone_cell_ids
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    cone_ids.insert(from_id_str.clone());
    cone_ids.insert(to_id_str.clone());

    for node_id in &cone_ids {
        for (cid, _kind, label, rel, rel_path, start_line, conf, is_test, _ctx) in db
            .load_typed_incoming(
                node_id,
                &["possible_calls", "references", "implements_method"],
            )?
        {
            if seen_cand.insert((cid.clone(), rel.clone())) {
                indirect_candidates.push(CandidateCaller {
                    id: cid,
                    label,
                    rel_path,
                    start_line,
                    relation_type: rel,
                    confidence_pct: (conf.clamp(0.0, 1.0) * 100.0).round() as u8,
                    is_test,
                });
            }
        }
    }
    let indirect_cone_summary = if indirect_candidates.is_empty() {
        Some("indirect_in_cone: 0".to_owned())
    } else {
        let preview: Vec<String> = indirect_candidates
            .iter()
            .take(3)
            .map(|c| match (&c.rel_path, c.start_line) {
                (Some(p), Some(l)) => {
                    let b = p.rsplit('/').next().unwrap_or(p);
                    format!("{b}:{l}")
                }
                _ => c.label.clone(),
            })
            .collect();
        Some(format!(
            "indirect_in_cone: {} ({})",
            indirect_candidates.len(),
            preview.join(", ")
        ))
    };
    let soundness_certificate = if indirect_candidates.is_empty() {
        None
    } else {
        Some(build_soundness_certificate(db, &indirect_candidates, false))
    };
    let condensed_dag =
        build_condensed_st_dag(db, &from_id_str, &to_id_str, &cone_ids, include_indirect);

    let mut direct_to_callers_in_cone = Vec::new();
    let mut seen_to = BTreeSet::new();
    for (cid, _kind, label, _rel, rel_path, start_line, _conf, _is_test, _ctx) in
        db.load_typed_incoming(&to_id_str, &["calls"])?
    {
        if cid != to_id_str && cone_ids.contains(&cid) && seen_to.insert(cid) {
            let loc = match (rel_path.as_deref(), start_line) {
                (Some(p), Some(l)) => {
                    let b = p.rsplit('/').next().unwrap_or(p);
                    format!("{b}:{l}")
                }
                _ => "unresolved".to_owned(),
            };
            direct_to_callers_in_cone.push(format!("{label} ({loc})"));
        }
    }
    direct_to_callers_in_cone.sort();
    direct_to_callers_in_cone.truncate(8);

    let repo_root = db.load_repo_root().ok().flatten();
    let mut min_cut_snippets = Vec::new();
    let mut seen_cut_id = BTreeSet::new();
    for set in &min_cut_sets {
        for n in set {
            if min_cut_snippets.len() >= 4 || !seen_cut_id.insert(n.id.clone()) {
                continue;
            }
            let snip =
                load_call_site_line(repo_root.as_deref(), n.rel_path.as_deref(), n.start_line)
                    .or_else(|| db.load_payload(&n.id).ok().flatten().map(|p| p.signature));
            if let Some(s) = snip {
                let loc = match (n.rel_path.as_deref(), n.start_line) {
                    (Some(p), Some(l)) => {
                        let b = p.rsplit('/').next().unwrap_or(p);
                        format!("{b}:{l}")
                    }
                    _ => "unresolved".to_owned(),
                };
                min_cut_snippets.push(format!("{} ({loc}): {s}", n.label));
            }
        }
    }

    Ok(CutReport {
        from: db.load_hop_node_meta(&from_id_str, 0, "source".to_owned())?,
        to: db.load_hop_node_meta(&to_id_str, 0, "target".to_owned())?,
        reachable,
        min_cut_sets,
        articulation_points,
        bridge_count: subgraph.bridge_incidence_ids.len(),
        subgraph_cells: subgraph.impact_cone_cell_ids.len(),
        truncated: subgraph.truncated,
        soundness_certificate,
        condensed_dag,
        indirect_cone_summary,
        min_cut_snippets,
        direct_to_callers_in_cone,
    })
}

fn build_condensed_st_dag(
    db: &CodeGraphDb,
    from_id: &str,
    to_id: &str,
    cone_ids: &BTreeSet<String>,
    include_indirect: bool,
) -> Vec<String> {
    if cone_ids.len() < 2 {
        return Vec::new();
    }
    let rels: &[&str] = if include_indirect {
        &["calls", "possible_calls", "implements_method"]
    } else {
        &["calls"]
    };
    let Ok(all_edges) = db.load_typed_edges_by_types(rels) else {
        return Vec::new();
    };
    let mut adj: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (u, v, _, _) in all_edges {
        if u != v && cone_ids.contains(&u) && cone_ids.contains(&v) {
            adj.entry(u).or_default().push(v);
        }
    }
    for list in adj.values_mut() {
        list.sort();
        list.dedup();
    }
    let label_of = |id: &str| -> String {
        if let Ok(m) = db.load_hop_node_meta(id, 0, "dag".to_owned()) {
            match (m.rel_path.as_deref(), m.start_line) {
                (Some(p), Some(line)) if m.label.len() <= 3 => {
                    let base = p.rsplit('/').next().unwrap_or(p);
                    format!("{} ({base}:{line})", m.label)
                }
                _ => m.label,
            }
        } else {
            id.to_owned()
        }
    };
    let mut paths: Vec<Vec<String>> = Vec::new();
    let mut queue: VecDeque<Vec<String>> = VecDeque::from([vec![from_id.to_owned()]]);
    let mut seen_states: BTreeSet<String> = BTreeSet::new();
    while let Some(path) = queue.pop_front() {
        if paths.len() >= 10 || path.len() > 10 {
            continue;
        }
        let Some(cur) = path.last() else {
            continue;
        };
        if cur == to_id {
            paths.push(path);
            continue;
        }
        let Some(nexts) = adj.get(cur) else {
            continue;
        };
        for nx in nexts.iter().take(4) {
            if path.contains(nx) {
                continue;
            }
            let key = format!("{cur}->{nx}:{}", path.len());
            if seen_states.insert(key) {
                let mut np = path.clone();
                np.push(nx.clone());
                queue.push_back(np);
            }
        }
    }
    paths
        .into_iter()
        .map(|p| {
            p.iter()
                .map(|id| label_of(id))
                .collect::<Vec<_>>()
                .join(" -> ")
        })
        .collect()
}

fn graph_path_ids(path: &GraphPath) -> Vec<String> {
    let mut ids = vec![path.start_cell_id.as_str().to_owned()];
    for step in &path.steps {
        ids.push(step.to_cell_id.as_str().to_owned());
    }
    ids
}

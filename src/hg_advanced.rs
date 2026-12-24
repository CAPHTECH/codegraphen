//! Advanced HigherGraphen reasoning integrations for `codegraphen`:
//! 1. Multi-hop `abstract_interpretation::run_fixpoint` (`definite` vs `possible` propagation)
//! 2. Value-of-Information (`uncertainty::score_multi_claim_information_gain`)
//! 3. Minimal test set selection (`coverage::WeightedCoverageSelector`)
//! 4. Unified `diff-impact` & bounded 2-seed `cut` (`subgraph::analyze_subgraph_in`)
//! 5. Architecture invariants (`ModelChecker` + cycle detection) & `correspondence` drift

use crate::config::InvariantRuleConfig;
use crate::error::Result;
use crate::model::{
    CandidateCaller, CorrespondenceFinding, CutReport, DiffImpactReport, HopNode,
    InvariantViolation, MinimalTestPlan, RecommendedObservation, SelectedTest,
};
use crate::storage::CodeGraphDb;
use higher_graphen_core::{Confidence, Id, ParticipantRef};
use higher_graphen_reasoning::abstract_interpretation::{
    run_fixpoint, AbstractDomain, AbstractEdge, AbstractGraph, AbstractGraphNode, FixpointOptions,
    NodeSeed, SoundnessStatus,
};
use higher_graphen_reasoning::correspondence::{
    derive_correspondence_candidates, CorrespondenceDetectionInput, CorrespondenceScope,
    CorrespondenceSubject, InvariantSatisfaction, InvariantState, TypedRelation,
};
use higher_graphen_reasoning::model_checking::{
    AlwaysBeforeQuery, ModelChecker, ModelCheckingOptions, ModelCheckingQuery, SafetyStatus,
    TemporalCheckStatus,
};
use higher_graphen_reasoning::uncertainty::{
    score_multi_claim_information_gain, InformationGainOptions, ObservationAction,
    UncertaintyMeasure, UncertaintyState,
};
use higher_graphen_structure::space::{
    analyze_subgraph_in, find_simple_cycles_in, reachable_in, CoverageCandidate,
    CycleSearchOptions, GraphPath, ReachabilityQuery, SubgraphAnalyticsInput, TraversalDirection,
    TraversalOptions, WeightedCoverageSelector, WeightedUniverseElement,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::process::Command;

const ABSTRACT_MAX_NODES: usize = 240;
const CUT_MAX_CELLS: usize = 48;
const CUT_MAX_DEPTH: usize = 8;
const DIFF_SUBGRAPH_MAX_CELLS: usize = 200;

/// Result of multi-hop abstract-interpretation propagation over the reverse call graph.
pub struct AbstractImpactSummary {
    /// Callers reachable only through non-definite edges (`possible \ definite`), prod-first.
    pub propagated_possible_callers: Vec<HopNode>,
    /// `"sound"` when the bounded fixpoint completed without widening/gaps, else `"unknown"`.
    pub soundness_status: String,
    /// Human-readable precision-loss notices.
    pub loss_regions: Vec<String>,
}

/// Propagates `definite` vs `possible` reachability backwards from `target_ids` using
/// HigherGraphen's monotone least-fixpoint solver (`run_fixpoint` + `demote_definite`).
pub fn propagate_abstract_impact(
    db: &CodeGraphDb,
    target_ids: &[String],
    definite_ids: &BTreeSet<String>,
    max_depth: usize,
    has_incomplete_index: bool,
) -> Result<AbstractImpactSummary> {
    if target_ids.is_empty() || max_depth == 0 {
        return Ok(AbstractImpactSummary {
            propagated_possible_callers: Vec::new(),
            soundness_status: if has_incomplete_index {
                "unknown".to_owned()
            } else {
                "sound".to_owned()
            },
            loss_regions: Vec::new(),
        });
    }

    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut depths: BTreeMap<String, usize> = BTreeMap::new();
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    let mut edges_by_node: BTreeMap<String, Vec<(String, bool)>> = BTreeMap::new();
    let mut truncated = false;
    let mut seeds = Vec::new();

    for tid in target_ids {
        if visited.insert(tid.clone()) {
            depths.insert(tid.clone(), 0);
            queue.push_back((tid.clone(), 0));
            if let Ok(id) = Id::new(tid.clone()) {
                seeds.push(NodeSeed::exact(id.clone(), [id]));
            }
        }
    }

    while let Some((cur, depth)) = queue.pop_front() {
        let entry = edges_by_node.entry(cur.clone()).or_default();
        if depth >= max_depth {
            continue;
        }
        let mut incoming: Vec<(String, bool)> = Vec::new();
        for (cid, _kind, _label, rel, _path, _line, _conf, _is_test, _ctx) in db
            .load_typed_incoming(
                &cur,
                &["calls", "possible_calls", "references", "implements_method"],
            )?
        {
            if cid.starts_with("unresolved:") || cid == cur {
                continue;
            }
            let is_definite = rel == "calls";
            incoming.push((cid, is_definite));
        }
        // Also expand concrete trait impl callers as possible-only edges.
        for trait_method_id in db.load_typed_outgoing_ids(&cur, "implements_method")? {
            for (cid, _kind, _label, _rel, _path, _line, _conf, _is_test, _ctx) in db
                .load_typed_incoming(&trait_method_id, &["calls", "possible_calls", "references"])?
            {
                if cid != cur && !cid.starts_with("unresolved:") {
                    incoming.push((cid, false));
                }
            }
        }
        incoming.sort();
        incoming.dedup();

        for (cid, is_definite) in incoming {
            if !visited.contains(&cid) {
                if visited.len() >= ABSTRACT_MAX_NODES {
                    truncated = true;
                    continue;
                }
                visited.insert(cid.clone());
                depths.insert(cid.clone(), depth + 1);
                queue.push_back((cid.clone(), depth + 1));
            }
            if visited.contains(&cid) {
                entry.push((cid, is_definite));
            }
        }
    }

    let mut nodes = Vec::with_capacity(visited.len());
    for node_str in &visited {
        let Ok(node_id) = Id::new(node_str.clone()) else {
            continue;
        };
        let mut edge_map: BTreeMap<Id, bool> = BTreeMap::new();
        if let Some(list) = edges_by_node.get(node_str) {
            for (dst_str, is_definite) in list {
                if let Ok(dst_id) = Id::new(dst_str.clone()) {
                    // Definite wins if both definite and non-definite edges exist between the same pair.
                    let slot = edge_map.entry(dst_id).or_insert(*is_definite);
                    *slot = *slot || *is_definite;
                }
            }
        }
        let succs: Vec<AbstractEdge> = edge_map
            .into_iter()
            .map(|(dst_id, is_definite)| {
                if is_definite {
                    AbstractEdge::new(dst_id)
                } else {
                    AbstractEdge::new(dst_id).with_demote_definite(true)
                }
            })
            .collect();
        nodes.push(AbstractGraphNode::new(node_id, succs));
    }

    let soundness = if has_incomplete_index || truncated {
        SoundnessStatus::Unknown
    } else {
        SoundnessStatus::Sound
    };
    let graph = AbstractGraph::new(AbstractDomain::DependencyReachability, soundness)
        .with_nodes(nodes)
        .with_seeds(seeds);
    let report = run_fixpoint(
        Id::new("analysis:codegraphen:impact")?,
        &graph,
        &FixpointOptions::new().with_max_iterations(20_000),
        &[],
    )?;

    let target_set: BTreeSet<&str> = target_ids.iter().map(String::as_str).collect();
    let mut prod_possible = Vec::new();
    let mut test_possible = Vec::new();
    for ns in &report.node_states {
        let nid = ns.node_id.as_str();
        if target_set.contains(nid) || definite_ids.contains(nid) {
            continue;
        }
        let has_possible = !ns.state.possible_concrete_ids.is_empty();
        let has_definite = !ns.state.definite_concrete_ids.is_empty();
        if has_possible && !has_definite {
            let depth = depths.get(nid).copied().unwrap_or(1);
            let is_test = db.load_cell_info(nid)?.is_some_and(|i| i.is_test);
            let node = db.load_hop_node_meta(nid, depth, "possible_flow".to_owned())?;
            if is_test {
                test_possible.push(node);
            } else {
                prod_possible.push(node);
            }
        }
    }
    prod_possible.sort_by(|a, b| {
        a.depth
            .cmp(&b.depth)
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.id.cmp(&b.id))
    });
    test_possible.sort_by(|a, b| {
        a.depth
            .cmp(&b.depth)
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.id.cmp(&b.id))
    });
    prod_possible.extend(test_possible);

    let conclusive = report.is_conclusive();
    let mut loss_regions: Vec<String> = report.information_loss.into_iter().collect();
    if truncated {
        loss_regions.push(format!(
            "abstract impact graph capped at {ABSTRACT_MAX_NODES} nodes"
        ));
    }
    if has_incomplete_index {
        loss_regions.push("skipped or unindexed files present".to_owned());
    }
    let soundness_status = if soundness == SoundnessStatus::Sound && conclusive {
        "sound".to_owned()
    } else {
        "unknown".to_owned()
    };

    Ok(AbstractImpactSummary {
        propagated_possible_callers: prod_possible,
        soundness_status,
        loss_regions,
    })
}

/// Scores non-definite candidate callers with HigherGraphen's VOI engine
/// (`score_multi_claim_information_gain`) and returns the top 3 observations to inspect next.
pub fn recommend_next_observations(
    db: &CodeGraphDb,
    candidates: &[CandidateCaller],
    limit: usize,
) -> Result<Vec<RecommendedObservation>> {
    if candidates.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }

    let mut states = Vec::new();
    let mut actions = Vec::new();
    let mut meta_by_action: BTreeMap<Id, (&CandidateCaller, usize)> = BTreeMap::new();
    // Confirming/resolving a candidate reduces epistemic uncertainty nearly to zero
    // (H(0.999) ≈ 0.0114), avoiding collision with high-confidence priors (e.g. 0.95).
    let posterior = Confidence::new(0.999)?;

    // Cap to top 25 candidates to keep VOI fast even on very ambiguous hubs.
    for (idx, cand) in candidates.iter().take(25).enumerate() {
        let claim_id = Id::new(format!("claim:obs:{idx}:{}", cand.id))?;
        let action_id = Id::new(format!("action:obs:{idx}:{}", cand.id))?;
        let raw_prior = f64::from(cand.confidence_pct) / 100.0;
        let prior_val = if cand.relation_type == "references" {
            raw_prior.clamp(0.10, 0.75)
        } else {
            raw_prior.clamp(0.10, 0.90)
        };
        let prior = Confidence::new(prior_val)?;
        let span = db.load_symbol_span(&cand.id).unwrap_or(20);
        let downstream = count_bounded_callers(db, &cand.id, 2).unwrap_or(0);
        // Cost normalized around 100 lines = 0.25 so high-fanin ambiguous sites rank clearly positive.
        let read_cost = ((span.max(10) as f64) / 400.0).clamp(0.02, 0.6);
        let fanin_weight = 1.0 + (downstream as f64).min(10.0) * 0.15;

        let mut claim_ids = vec![claim_id.clone()];
        states.push(UncertaintyState::new(
            claim_id,
            prior,
            prior,
            UncertaintyMeasure::BinaryEntropy,
        ));
        // Duplicate virtual downstream claims to reflect how many upstream paths this single read unlocks.
        let extra_claims = downstream.min(4);
        for d in 0..extra_claims {
            let d_id = Id::new(format!("claim:obs:{idx}:d{d}"))?;
            states.push(UncertaintyState::new(
                d_id.clone(),
                prior,
                prior,
                UncertaintyMeasure::BinaryEntropy,
            ));
            claim_ids.push(d_id);
        }

        let action = ObservationAction::new(
            action_id.clone(),
            claim_ids,
            "inspect_call_site",
            read_cost / fanin_weight,
        )?
        .with_expected_posterior_confidence(posterior);
        actions.push(action);
        meta_by_action.insert(action_id, (cand, downstream));
    }

    let options = InformationGainOptions::new().with_max_recommended_actions(limit);
    let report = score_multi_claim_information_gain(&states, &actions, &options)?;

    let mut out = Vec::new();
    for score in &report.aggregate_action_scores {
        if out.len() >= limit {
            break;
        }
        let Some((cand, downstream)) = meta_by_action.get(&score.action_id) else {
            continue;
        };
        let reason = if *downstream > 0 {
            format!(
                "resolves {} ({}% conf) affecting {downstream} upstream caller(s)",
                cand.relation_type, cand.confidence_pct
            )
        } else {
            format!(
                "resolves {} ({}% conf) with lowest inspection cost",
                cand.relation_type, cand.confidence_pct
            )
        };
        out.push(RecommendedObservation {
            cell_id: cand.id.clone(),
            label: cand.label.clone(),
            rel_path: cand.rel_path.clone(),
            start_line: cand.start_line,
            relation_type: cand.relation_type.clone(),
            expected_information_gain: (score.total_expected_information_gain * 1000.0).round()
                / 1000.0,
            net_value: (score.net_value * 1000.0).round() / 1000.0,
            downstream_impact: *downstream,
            reason,
        });
    }
    Ok(out)
}

fn count_bounded_callers(db: &CodeGraphDb, root_id: &str, max_depth: usize) -> Result<usize> {
    let mut visited = BTreeSet::new();
    visited.insert(root_id.to_owned());
    let mut queue = VecDeque::from([(root_id.to_owned(), 0usize)]);
    while let Some((cur, depth)) = queue.pop_front() {
        if depth >= max_depth || visited.len() > 40 {
            continue;
        }
        for node in db.load_neighbors_for_hops(&cur, true, "calls", depth + 1, false, false)? {
            if visited.insert(node.id.clone()) {
                queue.push_back((node.id, depth + 1));
            }
        }
    }
    Ok(visited.len().saturating_sub(1))
}

/// Computes a minimal test set covering `target_ids` (weight 10) and up to 30 of their
/// depth-1 production callers (weight 2) using HigherGraphen's [`WeightedCoverageSelector`].
pub fn select_minimal_tests(
    db: &CodeGraphDb,
    target_ids: &[String],
    max_depth: usize,
    budget: Option<usize>,
) -> Result<MinimalTestPlan> {
    let mut universe_weights: BTreeMap<String, u32> = BTreeMap::new();
    let mut universe_labels: BTreeMap<String, String> = BTreeMap::new();
    let mut direct_target_ids: BTreeSet<String> = BTreeSet::new();
    let mut extra_callers: Vec<(String, String)> = Vec::new();

    for tid in target_ids {
        if let Some(info) = db.load_cell_info(tid)? {
            if !info.is_test {
                universe_weights.insert(tid.clone(), 10);
                universe_labels.insert(tid.clone(), info.label);
                direct_target_ids.insert(tid.clone());
            }
        }
        for caller in db.load_neighbors_for_hops(tid, true, "calls", 1, false, false)? {
            extra_callers.push((caller.id, caller.label));
        }
    }
    extra_callers.sort_by(|a, b| a.0.cmp(&b.0));
    extra_callers.dedup_by(|a, b| a.0 == b.0);
    let mut added_extra = 0usize;
    for (cid, clabel) in extra_callers {
        if added_extra >= 30 {
            break;
        }
        if !universe_weights.contains_key(&cid) {
            universe_weights.insert(cid.clone(), 2);
            universe_labels.insert(cid, clabel);
            added_extra += 1;
        }
    }

    if universe_weights.is_empty() {
        return Ok(MinimalTestPlan {
            selected_tests: Vec::new(),
            total_reachable_tests: 0,
            covered_targets: Vec::new(),
            uncovered_targets: Vec::new(),
            covered_weight: 0,
            total_weight: 0,
            direct_targets_covered: 0,
            direct_targets_total: 0,
        });
    }

    let test_ids = db.load_test_cell_ids()?;
    let eff_depth = max_depth.max(6);
    let max_nodes = 2_000usize;
    // Map each reaching test cell -> (covered universe IDs, weighted path cost, direct hits).
    let mut test_covers: BTreeMap<String, (BTreeSet<String>, usize, u32)> = BTreeMap::new();
    for uid in universe_weights.keys() {
        let mut best_cost: BTreeMap<String, usize> = BTreeMap::new();
        best_cost.insert(uid.clone(), 0);
        let mut queue = VecDeque::from([(uid.clone(), 0usize, 0usize)]);
        while let Some((cur, depth, cost)) = queue.pop_front() {
            if depth >= eff_depth {
                continue;
            }
            let incoming =
                db.load_typed_incoming(&cur, &["calls", "possible_calls", "references"])?;
            for (cid, _kind, _label, rel, _path, _line, _conf, _is_test, _ctx) in incoming {
                if cid.starts_with("unresolved:") || cid == cur {
                    continue;
                }
                let step_cost = if rel == "calls" { 1 } else { 3 };
                let next_cost = cost + step_cost;
                if test_ids.contains(&cid) {
                    let entry = test_covers
                        .entry(cid.clone())
                        .or_insert_with(|| (BTreeSet::new(), usize::MAX, 0));
                    if entry.0.insert(uid.clone()) && direct_target_ids.contains(uid) {
                        entry.2 += 1;
                    }
                    entry.1 = entry.1.min(next_cost);
                }
                let should_push = match best_cost.get(&cid) {
                    Some(&prev) => next_cost < prev,
                    None => best_cost.len() < max_nodes,
                };
                if should_push {
                    best_cost.insert(cid.clone(), next_cost);
                    queue.push_back((cid, depth + 1, next_cost));
                }
            }
        }
    }

    let total_reachable_tests = test_covers.len();
    let universe_elems: Vec<WeightedUniverseElement> = universe_weights
        .iter()
        .filter_map(|(uid, w)| {
            Id::new(uid.clone())
                .ok()
                .map(|id| WeightedUniverseElement::new(id, *w))
        })
        .collect();
    let mut candidates = Vec::with_capacity(test_covers.len());
    for (test_id, (covers, min_cost, direct_hits)) in &test_covers {
        let Ok(cid) = Id::new(test_id.clone()) else {
            continue;
        };
        let cover_ids: Vec<Id> = covers
            .iter()
            .filter_map(|u| Id::new(u.clone()).ok())
            .collect();
        candidates.push(
            CoverageCandidate::new(cid, cover_ids)
                .with_priority(*direct_hits)
                .with_cost((*min_cost).max(1) as u32),
        );
    }

    let mut selector = WeightedCoverageSelector::new(universe_elems).with_candidates(candidates);
    if let Some(cap) = budget {
        selector = selector.with_budget(cap);
    }
    let selection = selector.select();

    let mut selected_tests = Vec::with_capacity(selection.selected_ids.len());
    for sid in &selection.selected_ids {
        let s_str = sid.as_str();
        let meta = db.load_hop_node_meta(s_str, 1, "test".to_owned())?;
        let (covers, min_depth, _) = test_covers
            .get(s_str)
            .cloned()
            .unwrap_or_else(|| (BTreeSet::new(), 1, 0));
        let mut covers_labels: Vec<String> = covers
            .iter()
            .filter_map(|u| universe_labels.get(u).cloned())
            .collect();
        covers_labels.sort();
        selected_tests.push(SelectedTest {
            id: s_str.to_owned(),
            label: meta.label,
            rel_path: meta.rel_path,
            start_line: meta.start_line,
            covers_labels,
            min_depth,
        });
    }

    let direct_targets_total = direct_target_ids.len();
    let direct_targets_covered = selection
        .covered_ids
        .iter()
        .filter(|id| direct_target_ids.contains(id.as_str()))
        .count();
    let mut covered_targets: Vec<String> = selection
        .covered_ids
        .iter()
        .filter_map(|id| universe_labels.get(id.as_str()).cloned())
        .collect();
    covered_targets.sort();
    let mut uncovered_targets: Vec<String> = selection
        .uncovered_ids
        .iter()
        .filter_map(|id| universe_labels.get(id.as_str()).cloned())
        .collect();
    uncovered_targets.sort();
    let total_weight = selection.covered_weight + selection.uncovered_weight;

    Ok(MinimalTestPlan {
        selected_tests,
        total_reachable_tests,
        covered_targets,
        uncovered_targets,
        covered_weight: selection.covered_weight,
        total_weight,
        direct_targets_covered,
        direct_targets_total,
    })
}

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
                let mut opts = CycleSearchOptions::new()
                    .with_relation_type("calls")
                    .with_max_cycles(20);
                if scope_filter.is_some() {
                    opts = opts.with_max_cycles(50);
                }
                let cycles = find_simple_cycles_in(db.space_store(), space_id, &opts)?;
                let allowed_scope: Option<BTreeSet<String>> = match scope_filter {
                    Some(sel) => Some(db.resolve_selector_cells(sel)?.into_iter().collect()),
                    None => None,
                };
                for cycle in cycles {
                    let ids: Vec<String> = cycle
                        .vertex_cell_ids
                        .iter()
                        .map(|id| id.as_str().to_owned())
                        .collect();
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

/// Computes unified change-set impact combining all five HigherGraphen engines:
/// `analyze_subgraph_in` (preferred prod context + articulation/bridges), `WeightedCoverageSelector`,
/// `abstract_interpretation::run_fixpoint`, `score_multi_claim_information_gain`,
/// `ModelChecker` invariants, and `correspondence`.
#[allow(clippy::too_many_arguments)]
pub fn compute_diff_impact(
    db: &CodeGraphDb,
    space_id: &Id,
    repo_root: Option<&Path>,
    explicit_targets: &[String],
    git_ref: Option<&str>,
    max_depth: usize,
    max_tests: Option<usize>,
    invariants: &[InvariantRuleConfig],
) -> Result<DiffImpactReport> {
    let (target_ids, source) = if !explicit_targets.is_empty() {
        let mut ids = Vec::new();
        for t in explicit_targets {
            let resolved = db.resolve_target_cell(t)?;
            if !ids.contains(&resolved) {
                ids.push(resolved);
            }
        }
        (ids, "explicit".to_owned())
    } else if let Some(root) = repo_root {
        (
            resolve_git_diff_symbols(db, root, git_ref)?,
            "git_diff".to_owned(),
        )
    } else {
        (Vec::new(), "git_diff".to_owned())
    };

    if target_ids.is_empty() {
        return Ok(DiffImpactReport {
            targets: Vec::new(),
            source,
            prod_callers: Vec::new(),
            articulation_points: Vec::new(),
            bridge_count: 0,
            minimal_test_plan: MinimalTestPlan {
                selected_tests: Vec::new(),
                total_reachable_tests: 0,
                covered_targets: Vec::new(),
                uncovered_targets: Vec::new(),
                covered_weight: 0,
                total_weight: 0,
                direct_targets_covered: 0,
                direct_targets_total: 0,
            },
            candidate_callers: Vec::new(),
            propagated_possible_callers: Vec::new(),
            soundness_status: "sound".to_owned(),
            loss_regions: Vec::new(),
            recommended_observations: Vec::new(),
            invariant_violations: Vec::new(),
            spec_correspondences: Vec::new(),
        });
    }

    let mut targets = Vec::with_capacity(target_ids.len());
    let mut seed_ids = Vec::with_capacity(target_ids.len());
    for tid in &target_ids {
        targets.push(db.load_hop_node_meta(tid, 0, "changed".to_owned())?);
        seed_ids.push(Id::new(tid.clone())?);
    }

    let subgraph_input = SubgraphAnalyticsInput::new(space_id.clone())
        .with_seed_cell_ids(seed_ids)
        .with_relation_type("calls")?
        .in_direction(TraversalDirection::Incoming)
        .with_excluded_cell_type("code.unresolved")?
        .with_preferred_context_id(Id::new("context:code")?)
        .with_max_depth(max_depth)
        .with_max_cells(DIFF_SUBGRAPH_MAX_CELLS);
    let subgraph = analyze_subgraph_in(db.space_store(), &subgraph_input)?;

    let target_set: BTreeSet<&str> = target_ids.iter().map(String::as_str).collect();
    let mut definite_ids = BTreeSet::new();
    let mut prod_callers = Vec::new();
    for tid in &target_ids {
        let mut visited = BTreeSet::new();
        visited.insert(tid.clone());
        let mut queue = VecDeque::from([(tid.clone(), 0usize)]);
        while let Some((cur, depth)) = queue.pop_front() {
            if depth >= max_depth {
                continue;
            }
            for node in db.load_neighbors_for_hops(&cur, true, "calls", depth + 1, false, false)? {
                if !target_set.contains(node.id.as_str()) && definite_ids.insert(node.id.clone()) {
                    prod_callers.push(node.clone());
                }
                if visited.insert(node.id.clone()) {
                    queue.push_back((node.id, depth + 1));
                }
            }
        }
    }
    prod_callers.sort_by(|a, b| {
        a.depth
            .cmp(&b.depth)
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut articulation_points = Vec::new();
    for aid in &subgraph.articulation_cell_ids {
        if !target_set.contains(aid.as_str()) {
            articulation_points.push(db.load_hop_node_meta(
                aid.as_str(),
                1,
                "articulation".to_owned(),
            )?);
        }
    }

    let mut candidate_callers = Vec::new();
    let mut seen_cand = BTreeSet::new();
    for tid in &target_ids {
        for (cid, _kind, label, rel, rel_path, start_line, conf, is_test, _ctx) in
            db.load_typed_incoming(tid, &["possible_calls", "references", "implements_method"])?
        {
            if !target_set.contains(cid.as_str()) && seen_cand.insert((cid.clone(), rel.clone())) {
                candidate_callers.push(CandidateCaller {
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

    let minimal_test_plan = select_minimal_tests(db, &target_ids, max_depth.max(3), max_tests)?;
    let has_incomplete = !db.load_skipped_files()?.is_empty();
    let abs = propagate_abstract_impact(db, &target_ids, &definite_ids, max_depth, has_incomplete)?;
    let recommended_observations = recommend_next_observations(db, &candidate_callers, 3)?;

    let mut focus_set: BTreeSet<String> = target_ids.iter().cloned().collect();
    focus_set.extend(definite_ids);
    let invariant_violations =
        evaluate_repo_invariants(db, space_id, invariants, Some(&focus_set))?;
    let spec_correspondences = compute_spec_correspondences(db, &target_ids)?;

    Ok(DiffImpactReport {
        targets,
        source,
        prod_callers,
        articulation_points,
        bridge_count: subgraph.bridge_incidence_ids.len(),
        minimal_test_plan,
        candidate_callers,
        propagated_possible_callers: abs.propagated_possible_callers,
        soundness_status: abs.soundness_status,
        loss_regions: abs.loss_regions,
        recommended_observations,
        invariant_violations,
        spec_correspondences,
    })
}

/// Computes bounded minimum vertex-cut sets and articulation points separating `from` and `to`.
pub fn compute_cut(
    db: &CodeGraphDb,
    space_id: &Id,
    from: &str,
    to: &str,
    max_depth: usize,
) -> Result<CutReport> {
    let from_id_str = db.resolve_target_cell(from)?;
    let to_id_str = db.resolve_target_cell(to)?;
    let from_id = Id::new(from_id_str.clone())?;
    let to_id = Id::new(to_id_str.clone())?;

    let reach_query = ReachabilityQuery::new(space_id.clone(), from_id.clone(), to_id.clone())
        .with_options(
            TraversalOptions::new()
                .with_relation_type("calls")
                .with_max_depth(max_depth.max(CUT_MAX_DEPTH)),
        );
    let reachable = reachable_in(db.space_store(), &reach_query)?
        .shortest_path
        .is_some();

    let subgraph_input = SubgraphAnalyticsInput::new(space_id.clone())
        .with_seed_cell_ids([from_id, to_id])
        .with_relation_type("calls")?
        .in_direction(TraversalDirection::Outgoing)
        .with_excluded_cell_type("code.unresolved")?
        .with_max_depth(max_depth)
        .with_max_cells(CUT_MAX_CELLS);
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

    Ok(CutReport {
        from: db.load_hop_node_meta(&from_id_str, 0, "source".to_owned())?,
        to: db.load_hop_node_meta(&to_id_str, 0, "target".to_owned())?,
        reachable,
        min_cut_sets,
        articulation_points,
        bridge_count: subgraph.bridge_incidence_ids.len(),
        subgraph_cells: subgraph.impact_cone_cell_ids.len(),
        truncated: subgraph.truncated,
    })
}

/// Parses `git diff --unified=0` into changed symbol IDs via `load_symbols_in_line_ranges`.
/// When `git_ref` is empty or `None`, merges both unstaged and staged (`--cached`) diffs.
pub fn resolve_git_diff_symbols(
    db: &CodeGraphDb,
    repo_root: &Path,
    git_ref: Option<&str>,
) -> Result<Vec<String>> {
    let trimmed_ref = git_ref.map(str::trim).filter(|s| !s.is_empty());
    let mut hunks: BTreeMap<String, Vec<(usize, usize)>> = BTreeMap::new();
    let invocations: Vec<Vec<&str>> = match trimmed_ref {
        Some(r) => vec![vec!["diff", "--unified=0", r]],
        None => vec![
            vec!["diff", "--unified=0"],
            vec!["diff", "--unified=0", "--cached"],
        ],
    };
    for args in invocations {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(&args)
            .output()?;
        if !output.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        for (rel_path, ranges) in parse_unified_diff_hunks(&text) {
            hunks.entry(rel_path).or_default().extend(ranges);
        }
    }
    let mut ids = Vec::new();
    let mut seen = BTreeSet::new();
    for (rel_path, ranges) in hunks {
        for cid in db.load_symbols_in_line_ranges(&rel_path, &ranges)? {
            if seen.insert(cid.clone()) {
                ids.push(cid);
            }
        }
    }
    Ok(ids)
}

/// Parses `git diff --unified=0` output into `rel_path -> Vec<(start_line, end_line)>`.
fn parse_unified_diff_hunks(diff: &str) -> BTreeMap<String, Vec<(usize, usize)>> {
    let mut map: BTreeMap<String, Vec<(usize, usize)>> = BTreeMap::new();
    let mut current_file: Option<String> = None;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("+++ b/") {
            let trimmed = rest.trim();
            if trimmed != "/dev/null" {
                current_file = Some(trimmed.to_owned());
            } else {
                current_file = None;
            }
        } else if let Some(hunk) = line.strip_prefix("@@ ") {
            let Some(ref rel_path) = current_file else {
                continue;
            };
            // Parse `+<start>[,<count>]`
            if let Some(plus_part) = hunk.split_whitespace().find(|tok| tok.starts_with('+')) {
                let raw = &plus_part[1..];
                let (start_s, count_s) = raw.split_once(',').unwrap_or((raw, "1"));
                if let Ok(start) = start_s.parse::<usize>() {
                    let count = count_s.parse::<usize>().unwrap_or(1).max(1);
                    let s = start.max(1);
                    let e = s + count - 1;
                    map.entry(rel_path.clone()).or_default().push((s, e));
                }
            }
        }
    }
    map
}

fn graph_path_ids(path: &GraphPath) -> Vec<String> {
    let mut ids = vec![path.start_cell_id.as_str().to_owned()];
    for step in &path.steps {
        ids.push(step.to_cell_id.as_str().to_owned());
    }
    ids
}

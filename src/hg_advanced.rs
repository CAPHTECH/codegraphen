//! Advanced HigherGraphen reasoning integrations for `codegraphen`:
//! 1. Multi-hop `abstract_interpretation::run_fixpoint` (`definite` vs `possible` propagation)
//! 2. Value-of-Information (`uncertainty::score_multi_claim_information_gain`)
//! 3. Minimal test set selection (`coverage::WeightedCoverageSelector`)
//! 4. Unified `diff-impact` & bounded 2-seed `cut` (`subgraph::analyze_subgraph_in`)
//! 5. Architecture invariants (`ModelChecker` + cycle detection) & `correspondence` drift

use crate::config::InvariantRuleConfig;
use crate::error::Result;
use crate::model::{
    CandidateCaller, CorrespondenceFinding, CutReport, DiffImpactReport, FederatedCaller, HopNode,
    InvariantViolation, MinimalTestPlan, RecommendedObservation, SelectedTest,
    SoundnessCertificate,
};
use crate::storage::CodeGraphDb;
use higher_graphen_core::{
    Confidence, Id, ParticipantRef, Provenance, ReviewStatus, SourceKind, SourceRef,
};
use higher_graphen_reasoning::abstract_interpretation::{
    run_fixpoint, AbstractDomain, AbstractEdge, AbstractGraph, AbstractGraphNode, FixpointOptions,
    NodeSeed, SoundnessStatus,
};
use higher_graphen_reasoning::completion::{
    detect_obstruction_completion_candidates, ObstructionCompletionInput,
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
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::process::Command;

const ABSTRACT_MAX_NODES: usize = 240;
const CUT_MAX_CELLS: usize = 64;
const CUT_MAX_DEPTH: usize = 8;
const DIFF_SUBGRAPH_MAX_CELLS: usize = 200;

/// Shared in-memory reverse call graph loaded once per `impact` or `diff-impact` request
/// so `prod_callers`, abstract interpretation, and minimal-test selection never repeat SQL queries.
pub struct ReverseCallGraph {
    /// Reverse adjacency for `calls`, `possible_calls`, and `references` (`is_definite = rel == "calls"`).
    pub rev_calls: HashMap<String, Vec<(String, bool)>>,
    /// Reverse adjacency including `implements_method` edges (used by abstract interpretation).
    pub rev_with_impl: HashMap<String, Vec<(String, bool)>>,
    /// Outgoing `implements_method` edges (`concrete_method -> trait_method`).
    pub implements_outgoing: HashMap<String, Vec<String>>,
}

impl ReverseCallGraph {
    /// Loads all relevant edges once from `db` into deterministic in-memory adjacency maps.
    pub fn load(db: &CodeGraphDb) -> Result<Self> {
        let mut calls_raw: HashMap<String, HashMap<String, bool>> = HashMap::new();
        let mut impl_raw: HashMap<String, HashMap<String, bool>> = HashMap::new();
        let mut implements_outgoing: HashMap<String, Vec<String>> = HashMap::new();

        for (from_id, to_id, rel, _conf) in db.load_typed_edges_by_types(&[
            "calls",
            "possible_calls",
            "references",
            "implements_method",
        ])? {
            if from_id.starts_with("unresolved:")
                || to_id.starts_with("unresolved:")
                || from_id == to_id
            {
                continue;
            }
            if rel == "implements_method" {
                implements_outgoing
                    .entry(from_id.clone())
                    .or_default()
                    .push(to_id.clone());
                impl_raw
                    .entry(to_id)
                    .or_default()
                    .entry(from_id)
                    .or_insert(false);
            } else {
                let is_definite = rel == "calls";
                calls_raw
                    .entry(to_id.clone())
                    .or_default()
                    .entry(from_id.clone())
                    .and_modify(|d| *d = *d || is_definite)
                    .or_insert(is_definite);
                impl_raw
                    .entry(to_id)
                    .or_default()
                    .entry(from_id)
                    .and_modify(|d| *d = *d || is_definite)
                    .or_insert(is_definite);
            }
        }

        let finalize = |raw: HashMap<String, HashMap<String, bool>>| {
            raw.into_iter()
                .map(|(k, map)| {
                    let mut list: Vec<(String, bool)> = map.into_iter().collect();
                    list.sort_by(|a, b| a.0.cmp(&b.0));
                    (k, list)
                })
                .collect()
        };
        for list in implements_outgoing.values_mut() {
            list.sort();
            list.dedup();
        }
        Ok(Self {
            rev_calls: finalize(calls_raw),
            rev_with_impl: finalize(impl_raw),
            implements_outgoing,
        })
    }
}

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
    let graph = ReverseCallGraph::load(db)?;
    propagate_abstract_impact_with_graph(
        db,
        &graph,
        target_ids,
        definite_ids,
        max_depth,
        has_incomplete_index,
    )
}

/// Variant of [`propagate_abstract_impact`] reusing a preloaded [`ReverseCallGraph`].
pub fn propagate_abstract_impact_with_graph(
    db: &CodeGraphDb,
    rev_graph: &ReverseCallGraph,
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
        let mut incoming: Vec<(String, bool)> = rev_graph
            .rev_with_impl
            .get(&cur)
            .cloned()
            .unwrap_or_default();
        // Also expand concrete trait impl callers as possible-only edges.
        if let Some(trait_methods) = rev_graph.implements_outgoing.get(&cur) {
            for trait_method_id in trait_methods {
                if let Some(callers) = rev_graph.rev_calls.get(trait_method_id) {
                    for (cid, _) in callers {
                        if cid != &cur {
                            incoming.push((cid.clone(), false));
                        }
                    }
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
    let ordered_ids: Vec<Id> = if states.len() >= 2 && actions.len() >= 2 {
        let batch = higher_graphen_reasoning::optimization::plan_batch_voi(
            &states,
            &actions,
            (limit.max(1) as f64) * 5.0,
            limit,
        )?;
        if !batch.steps.is_empty() {
            let mut ids: Vec<Id> = batch.steps.into_iter().map(|s| s.action_id).collect();
            for s in &report.aggregate_action_scores {
                if !ids.contains(&s.action_id) {
                    ids.push(s.action_id.clone());
                }
            }
            ids
        } else {
            report
                .aggregate_action_scores
                .iter()
                .map(|s| s.action_id.clone())
                .collect()
        }
    } else {
        report
            .aggregate_action_scores
            .iter()
            .map(|s| s.action_id.clone())
            .collect()
    };
    let score_by_id: BTreeMap<
        &Id,
        &higher_graphen_reasoning::uncertainty::MultiClaimObservationScore,
    > = report
        .aggregate_action_scores
        .iter()
        .map(|s| (&s.action_id, s))
        .collect();

    let repo_root = db.load_repo_root().ok().flatten();
    let mut out = Vec::new();
    for action_id in &ordered_ids {
        if out.len() >= limit {
            break;
        }
        let Some(score) = score_by_id.get(action_id) else {
            continue;
        };
        let Some((cand, downstream)) = meta_by_action.get(action_id) else {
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
        let site_snippet = load_call_site_line(
            repo_root.as_deref(),
            cand.rel_path.as_deref(),
            cand.start_line,
        );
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
            site_snippet,
        });
    }
    Ok(out)
}

fn load_call_site_line(
    repo_root: Option<&str>,
    rel_path: Option<&str>,
    start_line: Option<usize>,
) -> Option<String> {
    let root = repo_root?;
    let rel = rel_path?;
    let line = start_line?.max(1);
    let content = std::fs::read_to_string(Path::new(root).join(rel)).ok()?;
    let idx = line.saturating_sub(1);
    let slice: Vec<&str> = content
        .lines()
        .skip(idx)
        .take(3)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if slice.is_empty() {
        return None;
    }
    let joined = slice.join(" ");
    let collapsed: String = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > 140 {
        let mut s: String = collapsed.chars().take(137).collect();
        s.push_str("...");
        Some(s)
    } else {
        Some(collapsed)
    }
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

#[derive(Clone, Copy, Debug)]
struct ReachInfo {
    min_hops: usize,
    min_cost: usize,
    has_definite: bool,
}

fn bfs_reach_tests(
    uid: &str,
    rev_adj: &HashMap<String, Vec<(String, bool)>>,
    test_ids: &BTreeSet<String>,
    max_d: usize,
    max_nodes: usize,
) -> BTreeMap<String, ReachInfo> {
    let mut best: HashMap<String, (usize, usize, bool)> = HashMap::new();
    best.insert(uid.to_owned(), (0, 0, true));
    let mut queue: VecDeque<(String, usize, usize, bool)> =
        VecDeque::from([(uid.to_owned(), 0, 0, true)]);
    let mut reached: BTreeMap<String, ReachInfo> = BTreeMap::new();

    while let Some((cur, hops, cost, is_def)) = queue.pop_front() {
        if hops >= max_d {
            continue;
        }
        let Some(callers) = rev_adj.get(&cur) else {
            continue;
        };
        for (caller, edge_def) in callers {
            let next_hops = hops + 1;
            let next_cost = cost + if *edge_def { 1 } else { 3 };
            let next_def = is_def && *edge_def;
            if test_ids.contains(caller) {
                reached
                    .entry(caller.clone())
                    .and_modify(|info| {
                        info.min_hops = info.min_hops.min(next_hops);
                        info.min_cost = info.min_cost.min(next_cost);
                        info.has_definite = info.has_definite || next_def;
                    })
                    .or_insert(ReachInfo {
                        min_hops: next_hops,
                        min_cost: next_cost,
                        has_definite: next_def,
                    });
            }
            match best.get_mut(caller) {
                Some((ph, pc, pd)) => {
                    let improves = next_hops < *ph || next_cost < *pc || (next_def && !*pd);
                    if improves {
                        *ph = (*ph).min(next_hops);
                        *pc = (*pc).min(next_cost);
                        *pd = *pd || next_def;
                        queue.push_back((caller.clone(), next_hops, next_cost, next_def));
                    }
                }
                None => {
                    if best.len() < max_nodes {
                        best.insert(caller.clone(), (next_hops, next_cost, next_def));
                        queue.push_back((caller.clone(), next_hops, next_cost, next_def));
                    }
                }
            }
        }
    }
    reached
}

/// Computes a minimal test set covering `target_ids` (weight 10) and up to 30 of their
/// depth-1 production callers (weight 2) using HigherGraphen's [`WeightedCoverageSelector`].
pub fn select_minimal_tests(
    db: &CodeGraphDb,
    target_ids: &[String],
    max_depth: usize,
    budget: Option<usize>,
) -> Result<MinimalTestPlan> {
    select_minimal_tests_with_changed(db, target_ids, &BTreeSet::new(), max_depth, budget)
}

/// Computes a minimal test set with adaptive deepening and monotonic distance-tiered
/// selection that prioritizes `co_changed_test_ids` and close focused tests over distant
/// catch-all tests.
pub fn select_minimal_tests_with_changed(
    db: &CodeGraphDb,
    target_ids: &[String],
    co_changed_test_ids: &BTreeSet<String>,
    max_depth: usize,
    budget: Option<usize>,
) -> Result<MinimalTestPlan> {
    let rev_graph = ReverseCallGraph::load(db)?;
    select_minimal_tests_with_graph(
        db,
        &rev_graph,
        target_ids,
        co_changed_test_ids,
        max_depth,
        budget,
    )
}

/// Variant of [`select_minimal_tests_with_changed`] reusing a preloaded [`ReverseCallGraph`].
pub fn select_minimal_tests_with_graph(
    db: &CodeGraphDb,
    rev_graph: &ReverseCallGraph,
    target_ids: &[String],
    co_changed_test_ids: &BTreeSet<String>,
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
            searched_depth: 0,
            auto_deepened: false,
            suggested_test_commands: Vec::new(),
        });
    }

    let test_ids = db.load_test_cell_ids()?;
    let rev_adj = &rev_graph.rev_calls;

    // Test helpers (functions in `context:test` called by another test) are deprioritized
    // behind runnable test entrypoints so `minimal tests` selects `#[test]` functions rather
    // than internal helpers like `call_fix()` or `setup()`.
    let test_helper_ids: BTreeSet<String> = test_ids
        .iter()
        .filter(|tid| {
            rev_adj
                .get(*tid)
                .is_some_and(|callers| callers.iter().any(|(c, _)| test_ids.contains(c)))
        })
        .cloned()
        .collect();

    let initial_depth = max_depth.max(6);
    let adaptive_cap = max_depth.max(12);
    let max_nodes = 4_000usize;
    let mut test_reach: BTreeMap<String, BTreeMap<String, ReachInfo>> = BTreeMap::new();
    let mut covered_at_initial: BTreeSet<String> = BTreeSet::new();

    let universe_keys: Vec<String> = universe_weights.keys().cloned().collect();
    if let Some(cached) = db.load_cached_test_reach(&universe_keys, initial_depth)? {
        for (tid, tmap) in cached {
            for (uid, (hops, is_def)) in tmap {
                covered_at_initial.insert(uid.clone());
                test_reach.entry(tid.clone()).or_default().insert(
                    uid,
                    ReachInfo {
                        min_hops: hops,
                        min_cost: hops,
                        has_definite: is_def,
                    },
                );
            }
        }
    } else {
        for uid in &universe_keys {
            let reached = bfs_reach_tests(uid, rev_adj, &test_ids, initial_depth, max_nodes);
            if !reached.is_empty() {
                covered_at_initial.insert(uid.clone());
            }
            for (tid, info) in reached {
                test_reach
                    .entry(tid)
                    .or_default()
                    .entry(uid.clone())
                    .and_modify(|cur| {
                        cur.min_hops = cur.min_hops.min(info.min_hops);
                        cur.min_cost = cur.min_cost.min(info.min_cost);
                        cur.has_definite = cur.has_definite || info.has_definite;
                    })
                    .or_insert(info);
            }
        }
    }

    let uncovered_after_initial: Vec<String> = direct_target_ids
        .iter()
        .filter(|uid| !covered_at_initial.contains(*uid))
        .cloned()
        .collect();

    let (searched_depth, auto_deepened) =
        if !uncovered_after_initial.is_empty() && initial_depth < adaptive_cap {
            for uid in &uncovered_after_initial {
                let reached = bfs_reach_tests(uid, rev_adj, &test_ids, adaptive_cap, max_nodes);
                for (tid, info) in reached {
                    test_reach
                        .entry(tid)
                        .or_default()
                        .entry(uid.clone())
                        .and_modify(|cur| {
                            cur.min_hops = cur.min_hops.min(info.min_hops);
                            cur.min_cost = cur.min_cost.min(info.min_cost);
                            cur.has_definite = cur.has_definite || info.has_definite;
                        })
                        .or_insert(info);
                }
            }
            (adaptive_cap, true)
        } else {
            (initial_depth, false)
        };

    let mut remaining_universe: BTreeMap<String, u32> = universe_weights.clone();
    let mut selected_order: Vec<String> = Vec::new();
    let mut selected_set: BTreeSet<String> = BTreeSet::new();
    let mut co_changed_selected: BTreeSet<String> = BTreeSet::new();

    let run_tier = |eligible: &dyn Fn(&str, &ReachInfo) -> bool,
                    remaining: &mut BTreeMap<String, u32>,
                    order: &mut Vec<String>,
                    selected: &mut BTreeSet<String>| {
        // Prune any universe element already satisfied by an earlier-selected test at this tier.
        let already_covered: Vec<String> = remaining
            .keys()
            .filter(|uid| {
                selected.iter().any(|tid| {
                    test_reach
                        .get(tid)
                        .and_then(|m| m.get(*uid))
                        .is_some_and(|info| eligible(tid, info))
                })
            })
            .cloned()
            .collect();
        for uid in already_covered {
            remaining.remove(&uid);
        }

        if remaining.is_empty() || budget.is_some_and(|cap| order.len() >= cap) {
            return;
        }

        let mut candidates = Vec::new();
        for (test_id, reach_map) in &test_reach {
            if selected.contains(test_id) {
                continue;
            }
            let mut cover_ids = Vec::new();
            let mut min_hops = usize::MAX;
            let mut min_cost = usize::MAX;
            let mut direct_hits = 0u32;
            for uid in remaining.keys() {
                let Some(info) = reach_map.get(uid) else {
                    continue;
                };
                if !eligible(test_id, info) {
                    continue;
                }
                if let Ok(id) = Id::new(uid.clone()) {
                    cover_ids.push(id);
                    min_hops = min_hops.min(info.min_hops);
                    min_cost = min_cost.min(info.min_cost);
                    if direct_target_ids.contains(uid) {
                        direct_hits += 1;
                    }
                }
            }
            if cover_ids.is_empty() {
                continue;
            }
            let Ok(cid) = Id::new(test_id.clone()) else {
                continue;
            };
            let closeness = 64u32.saturating_sub(min_hops.min(63) as u32);
            let priority = direct_hits.saturating_mul(100).saturating_add(closeness);
            candidates.push(
                CoverageCandidate::new(cid, cover_ids)
                    .with_priority(priority)
                    .with_cost(min_cost.max(1) as u32),
            );
        }
        if candidates.is_empty() {
            return;
        }

        let universe_elems: Vec<WeightedUniverseElement> = remaining
            .iter()
            .filter_map(|(uid, w)| {
                Id::new(uid.clone())
                    .ok()
                    .map(|id| WeightedUniverseElement::new(id, *w))
            })
            .collect();
        let mut selector =
            WeightedCoverageSelector::new(universe_elems).with_candidates(candidates);
        if let Some(cap) = budget {
            selector = selector.with_budget(cap - order.len());
        }
        let selection = selector.select();
        for sid in &selection.selected_ids {
            let s_str = sid.as_str().to_owned();
            if selected.insert(s_str.clone()) {
                order.push(s_str);
            }
        }
        for covered_id in &selection.covered_ids {
            remaining.remove(covered_id.as_str());
        }
    };

    // Tier 0: co-changed runnable test entrypoints in the same git diff (any depth <= searched_depth).
    if !co_changed_test_ids.is_empty() {
        run_tier(
            &|tid, _info| !test_helper_ids.contains(tid) && co_changed_test_ids.contains(tid),
            &mut remaining_universe,
            &mut selected_order,
            &mut selected_set,
        );
        // Fallback: if co-changed tests weren't statically linked (e.g. CLI/fixture tests),
        // retain up to 3 sorted co-changed tests (entrypoints first, then helpers) so regression
        // tests are never dropped.
        if selected_order.is_empty() {
            let max_fallback = budget
                .map(|cap| cap.saturating_sub(selected_order.len()))
                .unwrap_or(3)
                .min(3);
            for tid in co_changed_test_ids
                .iter()
                .filter(|tid| !test_helper_ids.contains(*tid))
            {
                if co_changed_selected.len() >= max_fallback {
                    break;
                }
                if db.load_cell_info(tid)?.is_some() && selected_set.insert(tid.clone()) {
                    selected_order.push(tid.clone());
                    co_changed_selected.insert(tid.clone());
                }
            }
            if co_changed_selected.is_empty() {
                for tid in co_changed_test_ids
                    .iter()
                    .filter(|tid| test_helper_ids.contains(*tid))
                {
                    if co_changed_selected.len() >= max_fallback {
                        break;
                    }
                    if db.load_cell_info(tid)?.is_some() && selected_set.insert(tid.clone()) {
                        selected_order.push(tid.clone());
                        co_changed_selected.insert(tid.clone());
                    }
                }
            }
        }
    }

    // Tier 1: close definite test entrypoints (d <= 2, definite `calls` path).
    run_tier(
        &|tid, info| !test_helper_ids.contains(tid) && info.min_hops <= 2 && info.has_definite,
        &mut remaining_universe,
        &mut selected_order,
        &mut selected_set,
    );
    // Tier 2: near test entrypoints (d <= 4, definite or possible).
    run_tier(
        &|tid, info| !test_helper_ids.contains(tid) && info.min_hops <= 4,
        &mut remaining_universe,
        &mut selected_order,
        &mut selected_set,
    );
    // Tier 3: medium test entrypoints (d <= 6, definite or possible).
    run_tier(
        &|tid, info| !test_helper_ids.contains(tid) && info.min_hops <= 6,
        &mut remaining_universe,
        &mut selected_order,
        &mut selected_set,
    );
    // Deep fallback (d > 6) and helper fallback only chase remaining direct targets,
    // so distant E2E catch-all tests are never pulled in solely for indirect depth-1 callers.
    remaining_universe.retain(|uid, _| direct_target_ids.contains(uid));
    // Tier 4: deep test-entrypoint fallback (d <= searched_depth) only for targets still uncovered.
    run_tier(
        &|tid, info| !test_helper_ids.contains(tid) && info.min_hops <= searched_depth,
        &mut remaining_universe,
        &mut selected_order,
        &mut selected_set,
    );
    // Tier 5: helper fallback (d <= searched_depth) if no runnable test entrypoint covered the item.
    run_tier(
        &|tid, info| test_helper_ids.contains(tid) && info.min_hops <= searched_depth,
        &mut remaining_universe,
        &mut selected_order,
        &mut selected_set,
    );

    let fallback_not_in_reach = co_changed_selected
        .iter()
        .filter(|tid| !test_reach.contains_key(*tid))
        .count();
    let total_reachable_tests = test_reach.len() + fallback_not_in_reach;

    let mut final_covered_ids: BTreeSet<String> = BTreeSet::new();
    let mut selected_tests = Vec::with_capacity(selected_order.len());
    for s_str in &selected_order {
        let meta = db.load_hop_node_meta(s_str, 1, "test".to_owned())?;
        let (covers_labels, min_depth) = if let Some(reach_map) = test_reach.get(s_str) {
            let mut labels = Vec::new();
            let mut md = usize::MAX;
            for (uid, info) in reach_map {
                if let Some(label) = universe_labels.get(uid) {
                    labels.push(label.clone());
                    md = md.min(info.min_hops);
                    final_covered_ids.insert(uid.clone());
                }
            }
            labels.sort();
            if labels.is_empty() && co_changed_selected.contains(s_str) {
                (vec!["(co-changed test)".to_owned()], 0)
            } else {
                (labels, if md == usize::MAX { 1 } else { md })
            }
        } else if co_changed_selected.contains(s_str) {
            (vec!["(co-changed test)".to_owned()], 0)
        } else {
            (Vec::new(), 1)
        };
        selected_tests.push(SelectedTest {
            id: s_str.clone(),
            label: meta.label,
            rel_path: meta.rel_path,
            start_line: meta.start_line,
            covers_labels,
            min_depth,
            co_changed: co_changed_test_ids.contains(s_str),
        });
    }

    let direct_targets_total = direct_target_ids.len();
    let direct_targets_covered = final_covered_ids
        .iter()
        .filter(|id| direct_target_ids.contains(*id))
        .count();
    let mut covered_weight = 0u32;
    let mut total_weight = 0u32;
    let mut covered_targets = Vec::new();
    let mut uncovered_targets = Vec::new();
    for (uid, w) in &universe_weights {
        total_weight = total_weight.saturating_add(*w);
        let label = universe_labels.get(uid).cloned().unwrap_or_default();
        if final_covered_ids.contains(uid) {
            covered_weight = covered_weight.saturating_add(*w);
            covered_targets.push(label);
        } else {
            uncovered_targets.push(label);
        }
    }
    covered_targets.sort();
    uncovered_targets.sort();

    let suggested_test_commands = build_suggested_test_commands(&selected_tests);
    Ok(MinimalTestPlan {
        selected_tests,
        total_reachable_tests,
        covered_targets,
        uncovered_targets,
        covered_weight,
        total_weight,
        direct_targets_covered,
        direct_targets_total,
        searched_depth,
        auto_deepened,
        suggested_test_commands,
    })
}

fn build_suggested_test_commands(selected: &[SelectedTest]) -> Vec<String> {
    let mut by_scope: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for t in selected {
        let short = t.label.rsplit("::").next().unwrap_or(&t.label).to_owned();
        let scope = if let Some(p) = t.rel_path.as_deref() {
            if let Some(rest) = p.strip_prefix("crates/") {
                if let Some((pkg, _)) = rest.split_once('/') {
                    format!("-p {pkg}")
                } else {
                    String::new()
                }
            } else if let Some(rest) = p.strip_prefix("tests/") {
                let stem = rest.strip_suffix(".rs").unwrap_or(rest);
                format!("--test {stem}")
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        let list = by_scope.entry(scope).or_default();
        if !list.contains(&short) {
            list.push(short);
        }
    }
    let mut cmds = Vec::new();
    for (scope, names) in by_scope {
        if cmds.len() >= 4 {
            break;
        }
        let cmd = if names.len() == 1 {
            if scope.is_empty() {
                format!("cargo test {}", names[0])
            } else {
                format!("cargo test {scope} {}", names[0])
            }
        } else if scope.is_empty() {
            format!("cargo test {}", names[..names.len().min(3)].join(" "))
        } else {
            format!("cargo test {scope}")
        };
        cmds.push(cmd);
    }
    cmds
}

/// Uses HigherGraphen's `EGraph` congruence closure to group `target_id` with its
/// trait methods and thin single-callee wrappers, lifting transitive trait callers so
/// private helpers like `apply_patch_conn` do not falsely report `status: closed`.
pub fn compute_behavioral_equiv_class(
    db: &CodeGraphDb,
    rev_graph: &ReverseCallGraph,
    target_id: &str,
    definite_prod_callers: &[HopNode],
) -> Result<(Vec<String>, Vec<CandidateCaller>)> {
    use higher_graphen_structure::space::{EClassId, EGraph};

    let mut eg = EGraph::new();
    let mut id_to_class: BTreeMap<String, EClassId> = BTreeMap::new();
    let mut ensure_node = |eg: &mut EGraph, s: &str| -> EClassId {
        if let Some(&c) = id_to_class.get(s) {
            c
        } else {
            let c = eg.add_enode(s.to_owned(), Vec::new());
            id_to_class.insert(s.to_owned(), c);
            c
        }
    };

    let target_c = ensure_node(&mut eg, target_id);
    let mut trait_methods_in_class: BTreeSet<String> = rev_graph
        .implements_outgoing
        .get(target_id)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .collect();
    for tm in &trait_methods_in_class {
        let tm_c = ensure_node(&mut eg, tm);
        eg.union(target_c, tm_c);
    }

    let test_ids = db.load_test_cell_ids().unwrap_or_default();
    let sole_d1 = definite_prod_callers
        .iter()
        .filter(|n| n.depth == 1)
        .count()
        == 1;

    // Bounded 2-hop reverse BFS over `rev_with_impl` (includes `possible_calls`,
    // `references`, and `implements_method`) so wrappers like
    // `apply_patch_conn -> SqliteSpaceTx::apply_space_patch -> SqliteSpaceStore[SpaceWriter]::apply_space_patch`
    // lift their trait method callers cleanly.
    let mut visited: BTreeSet<String> = BTreeSet::new();
    visited.insert(target_id.to_owned());
    let mut queue: VecDeque<(String, usize)> = VecDeque::from([(target_id.to_owned(), 0)]);
    let mut expanded = 0usize;
    while let Some((cur, depth)) = queue.pop_front() {
        if depth >= 2 || expanded >= 16 {
            continue;
        }
        let Some(preds) = rev_graph.rev_with_impl.get(&cur) else {
            continue;
        };
        for (cid, _is_def) in preds {
            if cid == target_id || test_ids.contains(cid) || !visited.insert(cid.clone()) {
                continue;
            }
            expanded += 1;
            let impls = rev_graph.implements_outgoing.get(cid);
            if impls.is_some() || (depth == 0 && sole_d1) {
                let cc = ensure_node(&mut eg, cid);
                eg.union(target_c, cc);
                if let Some(tms) = impls {
                    for tm in tms {
                        let tm_c = ensure_node(&mut eg, tm);
                        eg.union(target_c, tm_c);
                        trait_methods_in_class.insert(tm.clone());
                    }
                }
            }
            if depth == 0 && expanded < 16 {
                queue.push_back((cid.clone(), depth + 1));
            }
        }
    }
    eg.rebuild();

    let target_root = eg.find(target_c);
    let mut members = Vec::new();
    for (id_str, cid) in &id_to_class {
        if id_str != target_id && eg.find(*cid) == target_root {
            if let Ok(meta) = db.load_hop_node_meta(id_str, 0, "equiv".to_owned()) {
                members.push(meta.label);
            }
        }
    }
    members.sort();
    members.dedup();

    let mut candidates = Vec::new();
    let mut seen = BTreeSet::new();
    for tm in &trait_methods_in_class {
        for (cid, _kind, label, _rel, rel_path, start_line, conf, is_test, _ctx) in
            db.load_typed_incoming(tm, &["calls", "possible_calls", "references"])?
        {
            if cid != target_id && seen.insert(cid.clone()) {
                candidates.push(CandidateCaller {
                    id: cid,
                    label,
                    rel_path,
                    start_line,
                    relation_type: "transitive_trait_dispatch".to_owned(),
                    confidence_pct: (conf.clamp(0.0, 1.0) * 50.0).round() as u8,
                    is_test,
                });
            }
        }
    }
    candidates.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.id.cmp(&b.id)));
    Ok((members, candidates))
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

/// Builds a compact closure/soundness certificate enumerating top indirect dispatch sites.
pub fn build_soundness_certificate(
    db: &CodeGraphDb,
    candidates: &[CandidateCaller],
    direct_closed: bool,
) -> SoundnessCertificate {
    let repo_root = db.load_repo_root().ok().flatten();
    let indirect_sites: Vec<String> = candidates
        .iter()
        .take(6)
        .map(|c| {
            let loc = match (&c.rel_path, c.start_line) {
                (Some(p), Some(l)) => format!("{p}:{l}"),
                (Some(p), None) => p.clone(),
                _ => "-".to_owned(),
            };
            let snippet =
                load_call_site_line(repo_root.as_deref(), c.rel_path.as_deref(), c.start_line);
            match snippet {
                Some(s) => format!("{} ({loc}) [{}] | {s}", c.label, c.relation_type),
                None => format!("{} ({loc}) [{}]", c.label, c.relation_type),
            }
        })
        .collect();
    SoundnessCertificate {
        direct_status: if direct_closed {
            "closed".to_owned()
        } else {
            "open".to_owned()
        },
        indirect_site_count: candidates.len(),
        indirect_sites,
    }
}

fn extract_contract_deltas(repo_root: &Path, git_ref: Option<&str>) -> Vec<String> {
    const MARKERS: &[&str] = &[
        "pub fn ",
        "pub struct ",
        "pub enum ",
        "pub trait ",
        "CREATE TABLE",
        "ALTER TABLE",
        "ADD COLUMN",
        "SCHEMA_VERSION",
        "EXTRACTOR_VERSION",
    ];
    let trimmed_ref = git_ref.map(str::trim).filter(|s| !s.is_empty());
    let invocations: Vec<Vec<&str>> = match trimmed_ref {
        Some(r) => vec![vec!["diff", "--unified=0", r]],
        None => vec![
            vec!["diff", "--unified=0"],
            vec!["diff", "--unified=0", "--cached"],
        ],
    };
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for args in invocations {
        let Ok(output) = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(&args)
            .output()
        else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let mut current_file: Option<String> = None;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("+++ b/") {
                let t = rest.trim();
                current_file = if t == "/dev/null" {
                    None
                } else {
                    Some(t.to_owned())
                };
                continue;
            }
            if line.starts_with("+++") || line.starts_with("---") {
                continue;
            }
            let is_delta = line.starts_with('+') || line.starts_with('-');
            if !is_delta {
                continue;
            }
            let body = line[1..].trim();
            if !MARKERS.iter().any(|m| body.contains(m)) {
                continue;
            }
            let sign = &line[..1];
            let compact: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
            let clipped = if compact.chars().count() > 110 {
                let mut s: String = compact.chars().take(107).collect();
                s.push_str("...");
                s
            } else {
                compact
            };
            let rel = current_file.as_deref().unwrap_or("unknown");
            let formatted = format!("{rel}: {sign}{clipped}");
            if seen.insert(formatted.clone()) {
                out.push(formatted);
                if out.len() >= 12 {
                    return out;
                }
            }
        }
    }
    out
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
    compute_diff_impact_full(
        db,
        space_id,
        repo_root,
        explicit_targets,
        git_ref,
        None,
        max_depth,
        max_tests,
        invariants,
        &[],
    )
}

/// Full `diff-impact` supporting `--commit <SHA>` structural blob diffs,
/// impacted crate expansion, and cross-repo federation.
#[allow(clippy::too_many_arguments)]
pub fn compute_diff_impact_full(
    db: &CodeGraphDb,
    space_id: &Id,
    repo_root: Option<&Path>,
    explicit_targets: &[String],
    git_ref: Option<&str>,
    commit: Option<&str>,
    max_depth: usize,
    max_tests: Option<usize>,
    invariants: &[InvariantRuleConfig],
    linked_repos: &[String],
) -> Result<DiffImpactReport> {
    let normalized_range: Option<String> = commit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|sha| {
            if sha.contains("..") {
                sha.to_owned()
            } else {
                format!("{sha}~1..{sha}")
            }
        })
        .or_else(|| {
            git_ref
                .map(str::trim)
                .filter(|s| s.contains(".."))
                .map(str::to_owned)
        });
    let effective_ref = normalized_range.as_deref().or(git_ref);

    let (file_summaries, structural_ids, changed_crates) =
        if let (Some(root), Some(range)) = (repo_root, normalized_range.as_deref()) {
            compute_structural_commit_diff(db, root, range)
        } else {
            (Vec::new(), Vec::new(), BTreeSet::new())
        };

    let (target_ids, co_changed_test_ids, source) = if !explicit_targets.is_empty() {
        let mut ids = Vec::new();
        for t in explicit_targets {
            let resolved = db.resolve_target_cell(t)?;
            if !ids.contains(&resolved) {
                ids.push(resolved);
            }
        }
        (ids, BTreeSet::new(), "explicit".to_owned())
    } else if let Some(root) = repo_root {
        let (mut ids, changed_tests) = resolve_git_diff_breakdown(db, root, effective_ref)?;
        for sid in structural_ids {
            if !ids.contains(&sid) {
                ids.push(sid);
            }
        }
        let src = if commit.is_some() {
            format!("commit:{}", commit.unwrap_or_default())
        } else {
            "git_diff".to_owned()
        };
        (ids, changed_tests, src)
    } else {
        (Vec::new(), BTreeSet::new(), "git_diff".to_owned())
    };

    if target_ids.is_empty() {
        let (obstructions, completion_candidates) = collect_diff_xiryu_findings(db, space_id, &[])?;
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
                searched_depth: 0,
                auto_deepened: false,
                suggested_test_commands: Vec::new(),
            },
            candidate_callers: Vec::new(),
            propagated_possible_callers: Vec::new(),
            soundness_status: "sound".to_owned(),
            loss_regions: Vec::new(),
            recommended_observations: Vec::new(),
            invariant_violations: Vec::new(),
            spec_correspondences: Vec::new(),
            why_chains: Vec::new(),
            pareto_note: None,
            topology_drift: None,
            contract_deltas: Vec::new(),
            file_summaries,
            impacted_crates: changed_crates.into_iter().collect(),
            federated_callers: Vec::new(),
            commit_summary: repo_root
                .zip(normalized_range.as_deref())
                .and_then(|(r, rng)| extract_commit_summary(r, rng)),
            obstructions,
            completion_candidates,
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

    let rev_graph = ReverseCallGraph::load(db)?;
    let test_ids = db.load_test_cell_ids()?;
    let target_set: BTreeSet<&str> = target_ids.iter().map(String::as_str).collect();
    let mut definite_ids = BTreeSet::new();
    let mut prod_caller_depths: BTreeMap<String, usize> = BTreeMap::new();
    for tid in &target_ids {
        let mut visited = BTreeSet::new();
        visited.insert(tid.clone());
        let mut queue = VecDeque::from([(tid.clone(), 0usize)]);
        while let Some((cur, depth)) = queue.pop_front() {
            if depth >= max_depth {
                continue;
            }
            let Some(callers) = rev_graph.rev_calls.get(&cur) else {
                continue;
            };
            for (cid, is_def) in callers {
                if !*is_def || test_ids.contains(cid) {
                    continue;
                }
                if !target_set.contains(cid.as_str()) {
                    definite_ids.insert(cid.clone());
                    prod_caller_depths
                        .entry(cid.clone())
                        .and_modify(|d| *d = (*d).min(depth + 1))
                        .or_insert(depth + 1);
                }
                if visited.insert(cid.clone()) {
                    queue.push_back((cid.clone(), depth + 1));
                }
            }
        }
    }
    let mut prod_callers = Vec::with_capacity(prod_caller_depths.len());
    for (cid, depth) in prod_caller_depths {
        prod_callers.push(db.load_hop_node_meta(&cid, depth, "calls".to_owned())?);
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

    let minimal_test_plan = select_minimal_tests_with_graph(
        db,
        &rev_graph,
        &target_ids,
        &co_changed_test_ids,
        max_depth.max(3),
        max_tests,
    )?;
    let has_incomplete = !db.load_skipped_files()?.is_empty();
    let abs = propagate_abstract_impact_with_graph(
        db,
        &rev_graph,
        &target_ids,
        &definite_ids,
        max_depth,
        has_incomplete,
    )?;
    let recommended_observations = recommend_next_observations(db, &candidate_callers, 3)?;

    let mut focus_set: BTreeSet<String> = target_ids.iter().cloned().collect();
    focus_set.extend(definite_ids);
    let invariant_violations =
        evaluate_repo_invariants(db, space_id, invariants, Some(&focus_set))?;
    let spec_correspondences = compute_spec_correspondences(db, &target_ids)?;

    let seed_ids_for_ppr: Vec<Id> = target_ids
        .iter()
        .filter_map(|s| Id::new(s.clone()).ok())
        .collect();
    if prod_callers.len() > 1 && !seed_ids_for_ppr.is_empty() {
        if let Ok(ppr_scores) =
            crate::hg_math_cmd::compute_ppr_scores_u64(db, space_id, &seed_ids_for_ppr, 256)
        {
            prod_callers.sort_by(|a, b| {
                let sa = Id::new(a.id.clone())
                    .ok()
                    .and_then(|id| ppr_scores.get(&id).copied())
                    .unwrap_or(0);
                let sb = Id::new(b.id.clone())
                    .ok()
                    .and_then(|id| ppr_scores.get(&id).copied())
                    .unwrap_or(0);
                a.depth
                    .cmp(&b.depth)
                    .then_with(|| sb.cmp(&sa))
                    .then_with(|| a.label.cmp(&b.label))
            });
        }
    }

    let top_caller_ids: Vec<String> = prod_callers.iter().take(5).map(|c| c.id.clone()).collect();
    let why_chains =
        crate::hg_math_cmd::compute_why_chains(db, space_id, &target_ids, &top_caller_ids, 5)
            .unwrap_or_default();
    let test_inputs: Vec<(String, String, BTreeMap<String, f64>, f64)> = minimal_test_plan
        .selected_tests
        .iter()
        .map(|t| {
            let cov = t
                .covers_labels
                .iter()
                .map(|lbl| (lbl.clone(), 1.0))
                .collect();
            let file = t.rel_path.clone().unwrap_or_default();
            (t.id.clone(), file, cov, (t.min_depth.max(1)) as f64)
        })
        .collect();
    let pareto_note = crate::hg_math_cmd::select_tests_with_pareto(
        &test_inputs,
        (test_inputs.len().max(1) as f64) * 3.0,
        test_inputs.len().max(1),
    )
    .ok()
    .map(|(_, note)| note);

    let mut crate_set = changed_crates;
    for t in &targets {
        if let Some(c) = t
            .rel_path
            .as_deref()
            .and_then(|p| p.strip_prefix("crates/"))
            .and_then(|r| r.split('/').next())
        {
            crate_set.insert(c.to_owned());
        }
    }
    let impacted_crates = expand_impacted_crates(db, repo_root, &crate_set, &prod_callers);
    let target_labels: Vec<String> = targets.iter().map(|t| t.label.clone()).collect();
    let federated_callers: Vec<FederatedCaller> = crate::federation::find_federated_callers(
        space_id,
        repo_root,
        linked_repos,
        &target_labels,
        &impacted_crates,
    );

    let (obstructions, completion_candidates) =
        collect_diff_xiryu_findings(db, space_id, &target_ids)?;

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
        why_chains,
        pareto_note,
        topology_drift: None,
        contract_deltas: repo_root
            .map(|r| extract_contract_deltas(r, effective_ref))
            .unwrap_or_default(),
        file_summaries,
        impacted_crates,
        federated_callers,
        commit_summary: repo_root
            .zip(normalized_range.as_deref())
            .and_then(|(r, rng)| extract_commit_summary(r, rng)),
        obstructions,
        completion_candidates,
    })
}

fn collect_diff_xiryu_findings(
    db: &CodeGraphDb,
    space_id: &Id,
    target_ids: &[String],
) -> Result<(
    Vec<higher_graphen_reasoning::obstruction::Obstruction>,
    Vec<higher_graphen_reasoning::completion::CompletionCandidate>,
)> {
    let xiryu_prov = Provenance::new(
        SourceRef::new(SourceKind::Code).with_uri("codegraphen://diff-impact")?,
        Confidence::new(1.0)?,
    )
    .with_review_status(ReviewStatus::Unreviewed);
    let obstructions =
        crate::xiryu::collect_xiryu_diff_obstructions(db, space_id, target_ids, &xiryu_prov)?;
    let mut candidates = if obstructions.is_empty() {
        Vec::new()
    } else {
        detect_obstruction_completion_candidates(
            ObstructionCompletionInput::new(space_id.clone(), obstructions.clone())
                .with_context_ids(vec![Id::new("context:code")?, Id::new("context:spec")?]),
        )?
        .candidates()
        .to_vec()
    };
    candidates.extend(crate::xiryu::build_xiryu_completion_candidates(
        space_id,
        &obstructions,
    )?);
    Ok((obstructions, candidates))
}

fn extract_commit_summary(repo_root: &Path, range: &str) -> Option<String> {
    let head_ref = range
        .split_once("..")
        .map(|(_, h)| h.trim_start_matches('.'))
        .unwrap_or(range)
        .trim();
    if head_ref.is_empty() {
        return None;
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["log", "-n", "1", "--format=%h %s%n%b", head_ref])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(3)
        .map(str::to_owned)
        .collect();
    if lines.is_empty() {
        return None;
    }
    let joined = lines.join(" | ");
    if joined.chars().count() > 280 {
        let mut s: String = joined.chars().take(277).collect();
        s.push_str("...");
        Some(s)
    } else {
        Some(joined)
    }
}

fn expand_impacted_crates(
    db: &CodeGraphDb,
    repo_root: Option<&Path>,
    direct_crates: &BTreeSet<String>,
    prod_callers: &[HopNode],
) -> Vec<String> {
    let mut out = direct_crates.clone();
    for caller in prod_callers {
        if let Some(c) = caller
            .rel_path
            .as_deref()
            .and_then(|p| p.strip_prefix("crates/"))
            .and_then(|r| r.split('/').next())
        {
            out.insert(c.to_owned());
        }
    }
    if let Ok(deps) = db.load_typed_edges_by_types(&["depends_on"]) {
        for (from, to, _, _) in deps {
            if let (Some(fc), Some(tc)) = (from.strip_prefix("crate:"), to.strip_prefix("crate:")) {
                if direct_crates.contains(tc) {
                    out.insert(fc.to_owned());
                }
            }
        }
    }
    if let Some(root) = repo_root {
        if let Ok(entries) = std::fs::read_dir(root.join("crates")) {
            for entry in entries.flatten() {
                let pkg = entry.file_name().to_string_lossy().to_string();
                if out.contains(&pkg) {
                    continue;
                }
                let toml_path = entry.path().join("Cargo.toml");
                if let Ok(content) = std::fs::read_to_string(toml_path) {
                    if direct_crates.iter().any(|dc| {
                        content.contains(&format!("{dc} ="))
                            || content.contains(&format!("{dc}.workspace"))
                    }) {
                        out.insert(pkg);
                    }
                }
            }
        }
    }
    out.into_iter().collect()
}

fn compute_structural_commit_diff(
    db: &CodeGraphDb,
    repo_root: &Path,
    range: &str,
) -> (Vec<String>, Vec<String>, BTreeSet<String>) {
    let Some((base_ref, head_ref)) = range.split_once("..") else {
        return (Vec::new(), Vec::new(), BTreeSet::new());
    };
    let head_ref = head_ref.trim_start_matches('.');
    let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["diff", "--name-status", base_ref, head_ref])
        .output()
    else {
        return (Vec::new(), Vec::new(), BTreeSet::new());
    };
    if !out.status.success() {
        return (Vec::new(), Vec::new(), BTreeSet::new());
    }
    let reg = crate::analyzer::AnalyzerRegistry::with_defaults();
    let mut summaries = Vec::new();
    let mut matched_ids = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut crates = BTreeSet::new();

    for line in String::from_utf8_lossy(&out.stdout).lines().take(40) {
        let mut cols = line.split('\t');
        let Some(status) = cols.next() else {
            continue;
        };
        let Some(rel_raw) = cols.next() else {
            continue;
        };
        let rel = if status.starts_with('R') {
            cols.next().unwrap_or(rel_raw)
        } else {
            rel_raw
        }
        .replace('\\', "/");
        if let Some(c) = rel
            .strip_prefix("crates/")
            .and_then(|r| r.split('/').next())
        {
            crates.insert(c.to_owned());
        }
        let Some(analyzer) = reg.analyzer_for_path(Path::new(&rel)) else {
            continue;
        };
        let before_src = git_show_blob(repo_root, base_ref, &rel);
        let after_src = git_show_blob(repo_root, head_ref, &rel);
        let before_syms = before_src
            .as_deref()
            .and_then(|s| analyzer.extract_file(&rel, s).ok())
            .map(|f| {
                f.symbols
                    .into_iter()
                    .filter(|sy| sy.kind != crate::model::SymbolKind::File)
                    .map(|sy| (sy.qualified_name, (sy.signature, sy.snippet)))
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();
        let after_syms = after_src
            .as_deref()
            .and_then(|s| analyzer.extract_file(&rel, s).ok())
            .map(|f| {
                f.symbols
                    .into_iter()
                    .filter(|sy| sy.kind != crate::model::SymbolKind::File)
                    .map(|sy| (sy.qualified_name, (sy.signature, sy.snippet)))
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();

        let (mut added, mut sig_chg, mut body_chg, mut removed) = (0usize, 0usize, 0usize, 0usize);
        let mut changed_names = Vec::new();
        for (qname, (asig, asnip)) in &after_syms {
            match before_syms.get(qname) {
                None => {
                    added += 1;
                    changed_names.push(qname.clone());
                }
                Some((bsig, bsnip)) if bsig != asig => {
                    sig_chg += 1;
                    changed_names.push(qname.clone());
                }
                Some((_, bsnip)) if bsnip != asnip => {
                    body_chg += 1;
                    changed_names.push(qname.clone());
                }
                _ => {}
            }
        }
        for qname in before_syms.keys() {
            if !after_syms.contains_key(qname) {
                removed += 1;
            }
        }
        if added + sig_chg + body_chg + removed > 0 {
            let short = rel.rsplit('/').next().unwrap_or(&rel);
            let sample: Vec<&str> = changed_names
                .iter()
                .take(4)
                .map(|n| n.rsplit("::").next().unwrap_or(n))
                .collect();
            if sample.is_empty() {
                summaries.push(format!(
                    "{short}: +{added} ~sig:{sig_chg} ~body:{body_chg} -{removed}"
                ));
            } else {
                summaries.push(format!(
                    "{short}: +{added} ~sig:{sig_chg} ~body:{body_chg} -{removed} [{}]",
                    sample.join(", ")
                ));
            }
        }
        for qname in changed_names.into_iter().take(12) {
            if let Ok(cid) = db.resolve_target_cell(&qname) {
                if seen_ids.insert(cid.clone()) {
                    matched_ids.push(cid);
                }
            }
        }
    }
    (summaries, matched_ids, crates)
}

fn git_show_blob(repo_root: &Path, git_ref: &str, rel_path: &str) -> Option<String> {
    let spec = format!("{git_ref}:{rel_path}");
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["show", &spec])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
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

/// Parses `git diff --unified=0` into changed symbol IDs via `load_symbols_in_line_ranges`.
/// When `git_ref` is empty or `None`, merges both unstaged and staged (`--cached`) diffs.
pub fn resolve_git_diff_symbols(
    db: &CodeGraphDb,
    repo_root: &Path,
    git_ref: Option<&str>,
) -> Result<Vec<String>> {
    let hunks = collect_git_diff_hunks(repo_root, git_ref)?;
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

fn collect_git_diff_hunks(
    repo_root: &Path,
    git_ref: Option<&str>,
) -> Result<BTreeMap<String, Vec<(usize, usize)>>> {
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
    Ok(hunks)
}

fn resolve_git_diff_breakdown(
    db: &CodeGraphDb,
    repo_root: &Path,
    git_ref: Option<&str>,
) -> Result<(Vec<String>, BTreeSet<String>)> {
    let hunks = collect_git_diff_hunks(repo_root, git_ref)?;
    let mut all_ids = Vec::new();
    let mut seen_all = BTreeSet::new();
    let mut prod_ids = Vec::new();
    let mut seen_prod = BTreeSet::new();
    let mut co_changed_test_ids = BTreeSet::new();

    for (rel_path, ranges) in hunks {
        let is_test_file = crate::storage::is_test_rel_path(&rel_path);
        for cid in db.load_symbols_in_line_ranges(&rel_path, &ranges)? {
            let is_test = is_test_file || db.load_cell_info(&cid)?.is_some_and(|info| info.is_test);
            if seen_all.insert(cid.clone()) {
                all_ids.push(cid.clone());
            }
            if is_test {
                co_changed_test_ids.insert(cid);
            } else if seen_prod.insert(cid.clone()) {
                prod_ids.push(cid);
            }
        }
        // For dedicated test files (e.g. `tests/issue_12_japanese_word_order.rs`),
        // editing a helper or fixture counts all test callables in that file as co-changed.
        if is_test_file {
            for cid in db.load_symbols_in_line_ranges(&rel_path, &[])? {
                co_changed_test_ids.insert(cid);
            }
        }
    }
    let targets = if !prod_ids.is_empty() {
        prod_ids
    } else {
        all_ids
    };
    Ok((targets, co_changed_test_ids))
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

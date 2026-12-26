//! Advanced HigherGraphen reasoning integrations for `codegraphen`:
//! 1. Multi-hop `abstract_interpretation::run_fixpoint` (`definite` vs `possible` propagation)
//! 2. Value-of-Information (`uncertainty::score_multi_claim_information_gain`)
//! 3. Minimal test set selection (`coverage::WeightedCoverageSelector`)
//! 4. Unified `diff-impact` & bounded 2-seed `cut` (`subgraph::analyze_subgraph_in`)
//! 5. Architecture invariants (`ModelChecker` + cycle detection) & `correspondence` drift

use crate::error::Result;

use crate::model::{CandidateCaller, HopNode, RecommendedObservation};

use crate::storage::CodeGraphDb;

use higher_graphen_core::{Confidence, Id};

use higher_graphen_reasoning::abstract_interpretation::{
    run_fixpoint, AbstractDomain, AbstractEdge, AbstractGraph, AbstractGraphNode, FixpointOptions,
    NodeSeed, SoundnessStatus,
};

use higher_graphen_reasoning::uncertainty::{
    score_multi_claim_information_gain, InformationGainOptions, ObservationAction,
    UncertaintyMeasure, UncertaintyState,
};

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use std::path::Path;

const ABSTRACT_MAX_NODES: usize = 240;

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

pub(crate) fn load_call_site_line(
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

    let is_test_cell = |cid: &str| -> bool {
        db.space_store()
            .connection()
            .query_row(
                "SELECT 1 FROM hg_cell_contexts cc
                 JOIN hg_cells c ON c.cell_pk = cc.cell_pk
                 WHERE c.cell_id = ?1 AND cc.context_id = 'context:test'
                 LIMIT 1",
                rusqlite::params![cid],
                |_| Ok(()),
            )
            .is_ok()
    };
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
            if cid == target_id || is_test_cell(cid) || !visited.insert(cid.clone()) {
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

pub use crate::hg_cut_invariants::{
    compute_cut, compute_cut_with_options, compute_spec_correspondences, evaluate_repo_invariants,
    evaluate_repo_invariants_with_scope_mode,
};
pub use crate::hg_diff_git::resolve_git_diff_symbols;
pub use crate::hg_diff_impact::{compute_diff_impact, compute_diff_impact_full};
pub use crate::hg_min_tests::{
    build_soundness_certificate, select_minimal_tests, select_minimal_tests_with_changed,
    select_minimal_tests_with_graph,
};

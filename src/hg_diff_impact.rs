//! Unified `diff-impact` orchestration combining abstract interpretation,
//! VoI observations, minimal test selection, xiryu drift, and federation.

use crate::config::InvariantRuleConfig;
use crate::error::Result;
use crate::hg_advanced::{
    propagate_abstract_impact_with_graph, recommend_next_observations, ReverseCallGraph,
};
use crate::hg_cut_invariants::{compute_spec_correspondences, evaluate_repo_invariants};
use crate::hg_diff_git::{
    compute_structural_commit_diff, extract_commit_summary, extract_contract_deltas,
    resolve_git_diff_breakdown,
};
use crate::hg_min_tests::select_minimal_tests_with_graph;
use crate::model::{CandidateCaller, DiffImpactReport, FederatedCaller, HopNode, MinimalTestPlan};
use crate::storage::CodeGraphDb;
use higher_graphen_core::{Confidence, Id, Provenance, ReviewStatus, SourceKind, SourceRef};
use higher_graphen_reasoning::completion::{
    detect_obstruction_completion_candidates, ObstructionCompletionInput,
};
use higher_graphen_structure::space::{
    analyze_subgraph_in, SubgraphAnalyticsInput, TraversalDirection,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

const DIFF_SUBGRAPH_MAX_CELLS: usize = 200;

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
            boundary_contracts: Vec::new(),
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
    let effective_linked = if let Some(root) = repo_root {
        let repo_cfg = crate::config::RepoConfig::load(root, &[]);
        crate::federation::resolve_effective_linked_repos(
            root,
            linked_repos,
            repo_cfg.auto_discover_federation,
        )
    } else {
        linked_repos.to_vec()
    };
    let target_labels: Vec<String> = targets.iter().map(|t| t.label.clone()).collect();
    let federated_callers: Vec<FederatedCaller> = crate::federation::find_federated_callers(
        space_id,
        repo_root,
        &effective_linked,
        &target_labels,
        &impacted_crates,
    );

    let (mut obstructions, mut completion_candidates) =
        collect_diff_xiryu_findings(db, space_id, &target_ids)?;
    let (fed_obs, fed_cands) = crate::federation::detect_federated_drift_obstructions(
        db,
        space_id,
        &target_ids,
        &target_labels,
        repo_root,
        &effective_linked,
        &impacted_crates,
    )?;
    obstructions.extend(fed_obs);
    completion_candidates.extend(fed_cands);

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
        boundary_contracts: crate::boundary::collect_boundary_contracts(
            db,
            space_id,
            &target_ids,
            24,
        )?,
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
    let mut obstructions =
        crate::xiryu::collect_xiryu_diff_obstructions(db, space_id, target_ids, &xiryu_prov)?;
    obstructions.extend(crate::dynamic_evidence::collect_dynamic_diff_obstructions(
        db, space_id, target_ids,
    )?);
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

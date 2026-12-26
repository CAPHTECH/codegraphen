//! HigherGraphen reasoning integration: guaranteed impact reports,
//! model-checked reachability/ordering verification, and incidence audits.

use crate::config::InvariantRuleConfig;
use crate::error::Result;
use crate::hg_advanced;
use crate::model::{
    AuditReport, CandidateCaller, HopNode, ImpactReport, OverviewEntry, OverviewLossMetrics,
    OverviewReport,
};
use crate::storage::CodeGraphDb;
use higher_graphen_core::{Confidence, Id, Provenance, Severity, SourceKind, SourceRef};
use higher_graphen_projection::{project_budgeted_in, BudgetedProjectionInput};
use higher_graphen_reasoning::completion::{
    detect_obstruction_completion_candidates, CompletionCandidate, ObstructionCompletionInput,
};
use higher_graphen_reasoning::incidence::{
    IncidenceCell, IncidenceConsistencyEngine, IncidenceConsistencyInput, IncidenceRelation,
    RequiredRegion,
};
use higher_graphen_reasoning::obstruction::{
    Counterexample, Obstruction, ObstructionExplanation, ObstructionType, RelatedMorphism,
    RequiredResolution,
};
use higher_graphen_structure::space::{
    analyze_subgraph_in, SubgraphAnalyticsInput, TraversalDirection,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Default maximum definite callers before `impact` switches to hub dominator summarization.
pub const DEFAULT_IMPACT_MAX_CALLERS: usize = 30;
/// Maximum cells admitted into `analyze_subgraph_in` to keep hub summarization fast.
const SUBGRAPH_MAX_CELLS: usize = 160;
/// Minimum unindexed file count per extension before reporting an obstruction in `impact`/`audit`.
const UNINDEXED_OBSTRUCTION_THRESHOLD: usize = 3;

/// Computes a guaranteed impact report combining definite prod/test callers,
/// ambiguous/reference/trait-dispatch candidates, spec/doc links, HigherGraphen
/// `Obstruction`s, and reviewable `CompletionCandidate`s.
pub fn compute_impact(
    db: &CodeGraphDb,
    space_id: &Id,
    target: &str,
    max_depth: usize,
) -> Result<ImpactReport> {
    compute_impact_with_options(db, space_id, target, max_depth, None, false)
}

/// Computes a guaranteed impact report with optional hub-symbol dominator summarization
/// via `higher_graphen_structure::space::analyze_subgraph_in`.
pub fn compute_impact_with_options(
    db: &CodeGraphDb,
    space_id: &Id,
    target: &str,
    max_depth: usize,
    max_callers: Option<usize>,
    summary_mode: bool,
) -> Result<ImpactReport> {
    compute_impact_full(
        db,
        space_id,
        target,
        max_depth,
        max_callers,
        summary_mode,
        false,
    )
}

/// Computes a guaranteed impact report with full HigherGraphen analytics:
/// prod-first hub dominator/boundary summarization, abstract interpretation,
/// VOI next-observation recommendations, and optional weighted set-cover minimal tests.
#[allow(clippy::too_many_arguments)]
pub fn compute_impact_full(
    db: &CodeGraphDb,
    space_id: &Id,
    target: &str,
    max_depth: usize,
    max_callers: Option<usize>,
    summary_mode: bool,
    tests_minimal: bool,
) -> Result<ImpactReport> {
    let target_id = db.resolve_target_cell(target)?;
    let info = db.load_cell_info(&target_id)?;
    let payload = db.load_payload(&target_id)?;
    let target_label = info
        .as_ref()
        .map(|i| i.label.clone())
        .unwrap_or_else(|| target_id.clone());
    let target_path = payload.as_ref().map(|p| p.rel_path.clone());
    let target_line = payload.as_ref().map(|p| p.start_line);
    let target_is_test = info.as_ref().is_some_and(|i| i.is_test);
    let target_is_callable = info
        .as_ref()
        .is_some_and(|i| matches!(i.cell_type.as_str(), "code.function" | "code.method"));

    let mut definite_prod_callers = expand_calls_filtered(db, &target_id, max_depth, false)?;
    let all_callers = expand_calls_filtered(db, &target_id, max_depth, true)?;
    let mut definite_test_callers: Vec<HopNode> = all_callers
        .iter()
        .filter(|n| !definite_prod_callers.iter().any(|p| p.id == n.id))
        .cloned()
        .collect();
    let caller_depths: BTreeMap<String, usize> = all_callers
        .iter()
        .map(|n| (n.id.clone(), n.depth))
        .collect();

    let mut candidate_callers = Vec::new();
    let mut seen_cand = BTreeSet::new();

    // Direct ambiguous calls (`possible_calls`) and higher-order references (`references`).
    for (cid, _kind, label, rel, rel_path, start_line, conf, is_test, _ctx) in db
        .load_typed_incoming(
            &target_id,
            &["possible_calls", "references", "implements_method"],
        )?
    {
        if seen_cand.insert((cid.clone(), rel.clone())) {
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

    // Also inspect callers of the trait method when `target` is a concrete trait impl method.
    for trait_method_id in db.load_typed_outgoing_ids(&target_id, "implements_method")? {
        for (cid, _kind, label, _rel, rel_path, start_line, conf, is_test, _ctx) in
            db.load_typed_incoming(&trait_method_id, &["calls", "possible_calls", "references"])?
        {
            if cid != target_id && seen_cand.insert((cid.clone(), "trait_dispatch".to_owned())) {
                candidate_callers.push(CandidateCaller {
                    id: cid,
                    label,
                    rel_path,
                    start_line,
                    relation_type: "trait_dispatch".to_owned(),
                    confidence_pct: (conf.clamp(0.0, 1.0) * 50.0).round() as u8,
                    is_test,
                });
            }
        }
    }

    // Surface unresolved calls with the same non-generic short name so callers like
    // `unknown_crate::target_fn()` prevent a false `status: closed`.
    if target_is_callable {
        let target_lang_family = payload
            .as_ref()
            .map(|p| crate::sync::language_family_for_id(&p.language))
            .unwrap_or("");
        let definite_ids: BTreeSet<&str> = all_callers.iter().map(|n| n.id.as_str()).collect();
        for (cid, label, ulabel, rel_path, start_line, is_test) in db
            .load_unresolved_same_name_callers(
                space_id,
                &target_id,
                &target_label,
                target_lang_family,
            )?
        {
            let rel_tag = format!("unresolved_call:{ulabel}");
            if !definite_ids.contains(cid.as_str())
                && seen_cand.insert((cid.clone(), rel_tag.clone()))
            {
                candidate_callers.push(CandidateCaller {
                    id: cid,
                    label,
                    rel_path,
                    start_line,
                    relation_type: rel_tag,
                    confidence_pct: 30,
                    is_test,
                });
            }
        }
    }

    let spec_references = crate::boundary::load_spec_references(db, &target_id)?;
    let boundary_contracts = crate::boundary::collect_boundary_contracts(
        db,
        space_id,
        std::slice::from_ref(&target_id),
        24,
    )?;

    let rev_graph = hg_advanced::ReverseCallGraph::load(db)?;
    let (behavioral_equiv_members, transitive_candidates) =
        hg_advanced::compute_behavioral_equiv_class(
            db,
            &rev_graph,
            &target_id,
            &definite_prod_callers,
        )?;
    for tc in transitive_candidates {
        if tc.id != target_id && seen_cand.insert((tc.id.clone(), tc.relation_type.clone())) {
            candidate_callers.push(tc);
        }
    }

    let skipped_files = db.load_skipped_files()?;
    let unindexed_extensions = db.load_unindexed_extensions()?;

    let mut obstructions = Vec::new();
    let mut blocking_count = 0usize;
    let prov = reasoning_provenance("codegraphen://impact")?;
    let target_cell_id = Id::new(target_id.clone())?;

    if !candidate_callers.is_empty() {
        blocking_count += 1;
        let detail = candidate_callers
            .iter()
            .take(8)
            .map(|c| match (&c.rel_path, c.start_line) {
                (Some(p), Some(l)) => format!("{} ({p}:{l}, {})", c.label, c.relation_type),
                _ => format!("{} ({})", c.label, c.relation_type),
            })
            .collect::<Vec<_>>()
            .join("; ");
        let mut obs = Obstruction::new(
            Id::new(format!("obs:ambiguous:{target_id}"))?,
            space_id.clone(),
            ObstructionType::custom("ambiguous_call_resolution")?,
            ObstructionExplanation::new(format!(
                "{} non-definite caller candidate(s) (ambiguous call, fn reference, or trait dispatch)",
                candidate_callers.len()
            ))?
            .with_details(detail)?,
            Severity::Medium,
            prov.clone(),
        )
        .with_location_cell(target_cell_id.clone())
        .with_location_context(Id::new("context:code")?)
        .with_required_resolution(RequiredResolution::new(
            "Inspect listed non-definite call sites to confirm actual impact before editing.",
        )?);
        let mut ce = Counterexample::new("Non-definite call sites may reach target symbol.")?;
        for c in candidate_callers.iter().take(5) {
            if let Ok(cid) = Id::new(c.id.clone()) {
                ce = ce.with_path_cell(cid);
            }
        }
        obs = obs.with_counterexample(ce);
        obstructions.push(obs);
    }

    if !skipped_files.is_empty() {
        blocking_count += 1;
        obstructions.push(build_skipped_obstruction(
            space_id,
            &skipped_files,
            prov.clone(),
        )?);
    }

    if let Some(obs) = build_unindexed_obstruction(space_id, &unindexed_extensions, prov.clone())? {
        blocking_count += 1;
        obstructions.push(obs);
    }

    if target_is_callable && !target_is_test && definite_test_callers.is_empty() {
        obstructions.push(
            Obstruction::new(
                Id::new(format!("obs:untested:{target_id}"))?,
                space_id.clone(),
                ObstructionType::UncoveredRegion,
                ObstructionExplanation::new(
                    "No indexed test caller reaches this production callable.",
                )?,
                Severity::Low,
                prov,
            )
            .with_location_cell(target_cell_id.clone())
            .with_location_context(Id::new("context:test")?)
            .with_required_resolution(
                RequiredResolution::new("Add or link a test covering this symbol.")?
                    .with_target_cell(target_cell_id.clone()),
            ),
        );
    }

    let completion_candidates =
        derive_completions(space_id, &obstructions, vec![Id::new("context:code")?])?;
    let coverage_status = if blocking_count == 0 {
        "closed".to_owned()
    } else {
        "open_with_obstructions".to_owned()
    };

    let orig_prod_count = definite_prod_callers.len();
    let orig_test_count = definite_test_callers.len();
    let total_definite = orig_prod_count + orig_test_count;
    let should_summarize =
        (summary_mode && total_definite > 0) || max_callers.is_some_and(|cap| total_definite > cap);

    let mut dominator_summary = Vec::new();
    let mut boundary_summary = Vec::new();
    let mut truncated_callers = 0usize;
    let mut total_prod_callers = 0usize;
    let mut total_test_callers = 0usize;

    if should_summarize {
        total_prod_callers = orig_prod_count;
        total_test_callers = orig_test_count;
        let summary_cap = max_callers
            .unwrap_or(DEFAULT_IMPACT_MAX_CALLERS)
            .clamp(5, 15);
        let subgraph_input = SubgraphAnalyticsInput::new(space_id.clone())
            .with_seed_cell_ids([target_cell_id.clone()])
            .with_relation_type("calls")?
            .in_direction(TraversalDirection::Incoming)
            .with_excluded_cell_type("code.unresolved")?
            .with_preferred_context_id(Id::new("context:code")?)
            .with_max_depth(max_depth)
            .with_max_cells(SUBGRAPH_MAX_CELLS)
            .with_summary_limit(summary_cap);
        let subgraph = analyze_subgraph_in(db.space_store(), &subgraph_input)?;
        let test_id_set: BTreeSet<&str> = definite_test_callers
            .iter()
            .map(|n| n.id.as_str())
            .collect();

        let mut seen_summary = BTreeSet::new();
        seen_summary.insert(target_id.clone());
        let mut prod_doms = Vec::new();
        let mut test_doms = Vec::new();
        for cand in subgraph.dominator_candidates.iter().take(summary_cap) {
            let cid = cand.dominator_cell_id.as_str();
            if seen_summary.insert(cid.to_owned()) {
                let depth = caller_depths.get(cid).copied().unwrap_or(1);
                let via = format!("dominates:{}", cand.dominated_cell_ids.len());
                let node = db.load_hop_node_meta(cid, depth, via)?;
                if test_id_set.contains(cid) {
                    test_doms.push(node);
                } else {
                    prod_doms.push(node);
                }
            }
        }
        dominator_summary.extend(prod_doms);
        dominator_summary.extend(test_doms);

        let boundary_cap = if dominator_summary.is_empty() {
            summary_cap
        } else {
            summary_cap.min(10)
        };
        let mut prod_boundaries = Vec::new();
        let mut test_boundaries = Vec::new();
        for bid in &subgraph.boundary_cell_ids {
            let cid = bid.as_str();
            if seen_summary.contains(cid) {
                continue;
            }
            let depth = caller_depths
                .get(cid)
                .copied()
                .unwrap_or_else(|| max_depth.max(1));
            let node = db.load_hop_node_meta(cid, depth, "boundary".to_owned())?;
            if test_id_set.contains(cid) {
                test_boundaries.push(node);
            } else {
                seen_summary.insert(cid.to_owned());
                prod_boundaries.push(node);
            }
        }
        let has_prod_dom = !dominator_summary.is_empty();
        // Always ensure remaining production callers appear ahead of test boundaries
        // when the bounded subgraph produced no production boundary nodes (unless
        // prod dominators already summarize a pure-production hub with zero test boundaries).
        if prod_boundaries.is_empty()
            && !definite_prod_callers.is_empty()
            && (!has_prod_dom || !test_boundaries.is_empty())
        {
            for pnode in &definite_prod_callers {
                if prod_boundaries.len() >= boundary_cap {
                    break;
                }
                if seen_summary.insert(pnode.id.clone()) {
                    prod_boundaries.push(HopNode {
                        via_relation: "boundary".to_owned(),
                        ..pnode.clone()
                    });
                }
            }
        }
        for node in prod_boundaries {
            if boundary_summary.len() >= boundary_cap {
                break;
            }
            boundary_summary.push(node);
        }
        for node in test_boundaries {
            if boundary_summary.len() >= boundary_cap {
                break;
            }
            if seen_summary.insert(node.id.clone()) {
                boundary_summary.push(node);
            }
        }

        if summary_mode {
            if orig_prod_count > 0 && orig_prod_count <= DEFAULT_IMPACT_MAX_CALLERS {
                // Keep all production callers upfront in `--summary` mode when they fit
                // within the default caller cap (e.g. `parse_kernel_source`: 11 prod, 997 test).
                definite_test_callers.clear();
                truncated_callers = orig_test_count;
            } else {
                definite_prod_callers.clear();
                definite_test_callers.clear();
                truncated_callers = total_definite;
            }
        } else if let Some(cap) = max_callers {
            let prod_keep = definite_prod_callers.len().min(cap);
            definite_prod_callers.truncate(prod_keep);
            let test_keep = definite_test_callers
                .len()
                .min(cap.saturating_sub(prod_keep));
            definite_test_callers.truncate(test_keep);
            truncated_callers = total_definite.saturating_sub(prod_keep + test_keep);
        }
    }

    let definite_id_set: BTreeSet<String> = all_callers.iter().map(|n| n.id.clone()).collect();
    let has_incomplete_index = !skipped_files.is_empty() || !unindexed_extensions.is_empty();
    let abs = hg_advanced::propagate_abstract_impact_with_graph(
        db,
        &rev_graph,
        std::slice::from_ref(&target_id),
        &definite_id_set,
        max_depth,
        has_incomplete_index,
    )?;
    let recommended_observations =
        hg_advanced::recommend_next_observations(db, &candidate_callers, 3)?;
    let minimal_test_plan = if tests_minimal || orig_test_count > 5 {
        Some(hg_advanced::select_minimal_tests_with_graph(
            db,
            &rev_graph,
            std::slice::from_ref(&target_id),
            &BTreeSet::new(),
            max_depth.max(3),
            None,
        )?)
    } else {
        None
    };

    let soundness_certificate = Some(hg_advanced::build_soundness_certificate(
        db,
        &candidate_callers,
        blocking_count == 0,
    ));

    let repo_root_buf = db
        .load_repo_root()
        .ok()
        .flatten()
        .map(std::path::PathBuf::from);
    let mut all_linked = Vec::new();
    if let Some(ref root) = repo_root_buf {
        let cfg = crate::config::RepoConfig::load(root, &[]);
        all_linked = crate::federation::resolve_effective_linked_repos(
            root,
            &cfg.linked_repos,
            cfg.auto_discover_federation,
        );
    }
    let crate_hints: Vec<String> = target_path
        .as_deref()
        .and_then(|p| p.strip_prefix("crates/"))
        .and_then(|r| r.split('/').next())
        .map(|c| vec![c.to_owned()])
        .unwrap_or_default();
    let federated_callers = crate::federation::find_federated_callers(
        space_id,
        repo_root_buf.as_deref(),
        &all_linked,
        std::slice::from_ref(&target_label),
        &crate_hints,
    );

    Ok(ImpactReport {
        target_id,
        target_label,
        target_path,
        target_line,
        coverage_status,
        definite_prod_callers,
        definite_test_callers,
        dominator_summary,
        boundary_summary,
        truncated_callers,
        total_prod_callers,
        total_test_callers,
        candidate_callers,
        spec_references,
        boundary_contracts,
        obstructions,
        completion_candidates,
        propagated_possible_callers: abs.propagated_possible_callers,
        soundness_status: abs.soundness_status,
        loss_regions: abs.loss_regions,
        recommended_observations,
        minimal_test_plan,
        soundness_certificate,
        behavioral_equiv_members,
        federated_callers,
    })
}

/// Computes a budgeted hierarchical overview using `higher_graphen_projection::project_budgeted_in`
/// directly over `db.space_store()`, enriched with file/line/signature metadata and explicit loss metrics.
pub fn compute_overview(
    db: &CodeGraphDb,
    space_id: &Id,
    seed: Option<&str>,
    depth: usize,
    budget: usize,
) -> Result<OverviewReport> {
    compute_overview_with_level(db, space_id, seed, depth, budget, None)
}

/// Computes a budgeted hierarchical overview at an explicit zoom `level`
/// (`"symbols"`, `"files"`, `"crates"`, or `"auto"`).
pub fn compute_overview_with_level(
    db: &CodeGraphDb,
    space_id: &Id,
    seed: Option<&str>,
    depth: usize,
    budget: usize,
    level: Option<&str>,
) -> Result<OverviewReport> {
    let (seed_id, seed_label) = match seed {
        Some(raw) => {
            let resolved = db.resolve_target_cell(raw)?;
            let label = db
                .load_cell_info(&resolved)?
                .map(|i| i.label)
                .unwrap_or_else(|| resolved.clone());
            (Some(resolved), Some(label))
        }
        None => (None, None),
    };

    let (defined_total_all, _) = db.count_cells()?;
    let eff_level = match level.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("files") => "files",
        Some("crates") => "crates",
        Some("auto") if seed_id.is_none() && defined_total_all > 200 => "crates",
        _ => "symbols",
    };

    // Fast path for unseeded `symbols` overview backed by precomputed `symbol_metrics`.
    if eff_level == "symbols" && seed_id.is_none() {
        let cached = db.load_top_symbol_metrics(budget)?;
        if !cached.is_empty() {
            let mut entries = Vec::with_capacity(cached.len());
            for (rank, (cid, in_deg, out_deg, _two_hop)) in cached.into_iter().enumerate() {
                let payload = db.load_payload(&cid)?;
                let kind = payload
                    .as_ref()
                    .map(|p| p.kind.clone())
                    .unwrap_or_else(|| "symbol".to_owned());
                let label = payload
                    .as_ref()
                    .map(|p| p.qualified_name.clone())
                    .unwrap_or_else(|| cid.clone());
                entries.push(OverviewEntry {
                    priority_rank: rank,
                    id: cid,
                    kind,
                    label,
                    rel_path: payload.as_ref().map(|p| p.rel_path.clone()),
                    start_line: payload.as_ref().map(|p| p.start_line),
                    end_line: payload.as_ref().map(|p| p.end_line),
                    signature: payload.map(|p| p.signature),
                    is_seed: false,
                    is_boundary: false,
                    connectivity: (in_deg + out_deg).max(0) as usize,
                    depth: None,
                    unresolved: false,
                    dimension: 0,
                });
            }
            let total = defined_total_all;
            let included = entries.len();
            let omitted = total.saturating_sub(included);
            let coverage_ratio = if total == 0 {
                1.0
            } else {
                included as f64 / total as f64
            };
            return Ok(OverviewReport {
                space_id: space_id.as_str().to_owned(),
                seed_id: None,
                seed_label: None,
                depth: None,
                budget,
                level: eff_level.to_owned(),
                entries,
                loss_metrics: OverviewLossMetrics {
                    included,
                    total,
                    coverage_ratio,
                    omitted_count: omitted,
                    truncated: omitted > 0,
                    information_loss: vec![format!(
                        "fast symbol_metrics projection retained top {included} of {total} defined cells"
                    )],
                },
            });
        }
    }

    let mut input = BudgetedProjectionInput::new(space_id.clone(), budget)
        .with_excluded_cell_type("code.unresolved")?
        .in_direction(TraversalDirection::Both);
    match eff_level {
        "files" => {
            input = input
                .with_min_dimension(1)
                .with_max_dimension(1)
                .with_relation_type("depends_on")?;
        }
        "crates" => {
            input = input
                .with_min_dimension(2)
                .with_max_dimension(2)
                .with_relation_type("depends_on")?;
        }
        _ => {
            input = input.with_max_dimension(0).with_relation_type("calls")?;
        }
    }
    if let Some(ref sid) = seed_id {
        let sid_id = Id::new(sid.clone())?;
        input = input
            .with_seed_cell_ids([sid_id.clone()])
            .with_max_depth(depth);
        if eff_level == "symbols" {
            if let Ok(ppr_scores) =
                crate::hg_math_cmd::compute_ppr_scores_u64(db, space_id, &[sid_id], 256)
            {
                if !ppr_scores.is_empty() {
                    input = input.with_custom_scores(ppr_scores);
                }
            }
        }
    }

    let report = project_budgeted_in(db.space_store(), &input)?;
    let defined_total = report.eligible_cell_count;

    let mut entries = Vec::with_capacity(report.entries.len());
    for entry in report.entries {
        let cid = entry.cell_id.as_str();
        let payload = db.load_payload(cid)?;
        let kind = payload.as_ref().map(|p| p.kind.clone()).unwrap_or_else(|| {
            entry
                .cell_type
                .strip_prefix("code.")
                .unwrap_or(&entry.cell_type)
                .to_owned()
        });
        let label = entry
            .label
            .or_else(|| payload.as_ref().map(|p| p.qualified_name.clone()))
            .unwrap_or_else(|| cid.to_owned());
        entries.push(OverviewEntry {
            priority_rank: entry.priority_rank,
            id: cid.to_owned(),
            kind,
            label,
            rel_path: payload.as_ref().map(|p| p.rel_path.clone()),
            start_line: payload.as_ref().map(|p| p.start_line),
            end_line: payload.as_ref().map(|p| p.end_line),
            signature: payload.map(|p| p.signature),
            is_seed: entry.is_seed,
            is_boundary: entry.is_boundary,
            connectivity: entry.connectivity,
            depth: entry.depth,
            unresolved: false,
            dimension: entry.dimension,
        });
    }

    let loss_metrics = OverviewLossMetrics {
        included: entries.len(),
        total: defined_total,
        coverage_ratio: report.coverage_ratio,
        omitted_count: report.omitted_count,
        truncated: report.truncated,
        information_loss: report
            .information_loss
            .into_iter()
            .map(|loss| loss.description)
            .collect(),
    };

    Ok(OverviewReport {
        space_id: space_id.as_str().to_owned(),
        seed_id,
        seed_label,
        depth: seed.map(|_| depth),
        budget,
        level: eff_level.to_owned(),
        entries,
        loss_metrics,
    })
}

pub use crate::verify::verify_property;

/// Audits repository structure using HigherGraphen's [`IncidenceConsistencyEngine`],
/// surfacing context mismatches (`code -> test`), ambiguous calls, skipped files,
/// unindexed extensions, and optional untested production callables.
pub fn audit_repository(
    db: &CodeGraphDb,
    space_id: &Id,
    check_test_coverage: bool,
) -> Result<AuditReport> {
    audit_repository_with_config(db, space_id, check_test_coverage, &[])
}

/// Audits repository structure including `.codegraphen.toml` `[[invariants]]` and
/// structural spec/code/test correspondence drift findings.
pub fn audit_repository_with_config(
    db: &CodeGraphDb,
    space_id: &Id,
    check_test_coverage: bool,
    invariants: &[InvariantRuleConfig],
) -> Result<AuditReport> {
    let (cells, incidences) = db.load_audit_snapshot()?;
    let prov = reasoning_provenance("codegraphen://audit")?;
    let ctx_code = Id::new("context:code")?;
    let ctx_test = Id::new("context:test")?;

    let mut cell_ctx_map: BTreeMap<String, String> = BTreeMap::new();
    let mut engine_cells = Vec::with_capacity(cells.len());
    let mut prod_callables = Vec::new();
    for (cell_id, cell_type, context_id, _is_unresolved, is_test) in &cells {
        cell_ctx_map.insert(cell_id.clone(), context_id.clone());
        let cid = Id::new(cell_id.clone())?;
        let ctx_id = Id::new(context_id.clone())?;
        engine_cells.push(IncidenceCell::new(cid).with_contexts([ctx_id]));
        if !is_test
            && context_id == "context:code"
            && matches!(cell_type.as_str(), "code.function" | "code.method")
        {
            prod_callables.push(cell_id.clone());
        }
    }

    let mut engine_incs = Vec::new();
    let mut ambiguous_call_edges = 0usize;
    let mut tested_callables = BTreeSet::new();
    for (inc_id, from_id, to_id, rel_type, _conf) in &incidences {
        if rel_type == "possible_calls" {
            ambiguous_call_edges += 1;
            continue;
        }
        let (Some(from_ctx), Some(to_ctx)) = (cell_ctx_map.get(from_id), cell_ctx_map.get(to_id))
        else {
            continue;
        };
        if from_ctx == "context:test" && to_ctx == "context:code" {
            tested_callables.insert(to_id.clone());
        }
        let mut rel = IncidenceRelation::new(
            Id::new(inc_id.clone())?,
            Id::new(from_id.clone())?,
            Id::new(to_id.clone())?,
        );
        // Test calling production code is expected; production calling test is flagged!
        if from_ctx == "context:test" && to_ctx == "context:code" {
            rel = rel.with_cross_context_allowed();
        } else if from_ctx == "context:code" && to_ctx == "context:test" {
            rel = rel.with_context_mismatch_severity(Severity::High);
        } else {
            rel = rel.with_cross_context_allowed();
        }
        engine_incs.push(rel);
    }

    let mut required_regions = Vec::new();
    if check_test_coverage {
        for fn_id in &prod_callables {
            if !tested_callables.contains(fn_id) {
                if let Ok(req) = RequiredRegion::new(
                    Id::new(format!("region:test_cov:{fn_id}"))?,
                    [Id::new(fn_id.clone())?],
                    [ctx_test.clone()],
                ) {
                    required_regions.push(req.with_severity(Severity::Low));
                }
            }
        }
    }

    let input = IncidenceConsistencyInput::new(space_id.clone(), prov.clone())
        .with_cells(engine_cells)
        .with_incidences(engine_incs)
        .with_required_regions(required_regions);
    let report = IncidenceConsistencyEngine.check(input)?;
    let mut obstructions = report.obstructions;

    let skipped_files = db.load_skipped_files()?;
    let unindexed_extensions = db.load_unindexed_extensions()?;

    if ambiguous_call_edges > 0 {
        obstructions.push(
            Obstruction::new(
                Id::new("obs:audit:ambiguous_calls")?,
                space_id.clone(),
                ObstructionType::custom("ambiguous_call_resolution")?,
                ObstructionExplanation::new(format!(
                    "{ambiguous_call_edges} ambiguous `possible_calls` edge(s) present in the graph"
                ))?,
                Severity::Medium,
                prov.clone(),
            )
            .with_location_context(ctx_code.clone())
            .with_related_morphism(RelatedMorphism::new(Id::new("morph:possible_calls")?))
            .with_required_resolution(RequiredResolution::new(
                "Review ambiguous call sites via `codegraphen impact <symbol>`.",
            )?),
        );
    }
    if !skipped_files.is_empty() {
        obstructions.push(build_skipped_obstruction(
            space_id,
            &skipped_files,
            prov.clone(),
        )?);
    }
    if let Some(obs) = build_unindexed_obstruction(space_id, &unindexed_extensions, prov.clone())? {
        obstructions.push(obs);
    }
    obstructions.extend(crate::xiryu::collect_xiryu_audit_obstructions(
        db,
        space_id,
        &prod_callables,
        &prov,
    )?);
    let mut completion_candidates = derive_completions(
        space_id,
        &obstructions,
        vec![ctx_code, ctx_test, Id::new("context:spec")?],
    )?;
    completion_candidates.extend(crate::xiryu::build_xiryu_completion_candidates(
        space_id,
        &obstructions,
    )?);
    let invariant_violations =
        hg_advanced::evaluate_repo_invariants(db, space_id, invariants, None)?;
    let spec_targets: Vec<String> = prod_callables.iter().take(20).cloned().collect();
    let spec_correspondences = hg_advanced::compute_spec_correspondences(db, &spec_targets)?;
    let math_summary = crate::hg_math_cmd::compute_audit_math_summary(db, space_id).ok();
    let assurance = crate::assurance::compute_audit_assurance(db)?;
    Ok(AuditReport {
        space_id: space_id.as_str().to_owned(),
        checked_cells: report.input_cell_count,
        checked_incidences: report.input_incidence_count,
        obstructions,
        completion_candidates,
        unindexed_extensions,
        skipped_files,
        ambiguous_call_edges,
        invariant_violations,
        spec_correspondences,
        math_summary,
        assurance,
        scope: None,
    })
}

/// Audits repository structure scoped to caller-supplied `--path` / `paths` globs (`[Q4]`, `[Q5]`).
///
/// Delegates to [`audit_repository_with_config`] unchanged when `scope_paths` is empty.
pub fn audit_repository_scoped(
    db: &CodeGraphDb,
    space_id: &Id,
    check_test_coverage: bool,
    invariants: &[InvariantRuleConfig],
    scope_paths: &[String],
    scope_mode: crate::scope_spec::CycleScopeMode,
) -> Result<AuditReport> {
    if scope_paths.is_empty() {
        return audit_repository_with_config(db, space_id, check_test_coverage, invariants);
    }
    use crate::scope_impl::{DefaultScopePathMatcher, DefaultScopedAuditFilter};
    use crate::scope_spec::{
        AuditScopeInfo, ScopePathMatcher, ScopedAuditFilter, ScopedAuditFilterInput,
    };

    let matcher = DefaultScopePathMatcher::compile(scope_paths)?;
    let indexed_paths: Vec<String> = db.load_indexed_files()?.into_keys().collect();
    let in_scope_files = matcher.filter_paths(&indexed_paths)?;

    let (raw_cells, raw_edges) = db.load_audit_snapshot_with_paths()?;
    let raw_skipped = db.load_skipped_files()?;
    let filtered = DefaultScopedAuditFilter.filter_audit_slice(
        &matcher,
        &ScopedAuditFilterInput {
            cells: raw_cells,
            edges: raw_edges,
            skipped_files: raw_skipped,
            in_scope_files: in_scope_files.clone(),
            mode: scope_mode,
        },
    );

    let prov = reasoning_provenance("codegraphen://audit")?;
    let ctx_code = Id::new("context:code")?;
    let ctx_test = Id::new("context:test")?;

    let mut cell_ctx_map: BTreeMap<String, String> = BTreeMap::new();
    let mut engine_cells = Vec::with_capacity(filtered.cells.len());
    let mut prod_callables = Vec::new();
    for cell in &filtered.cells {
        cell_ctx_map.insert(cell.cell_id.clone(), cell.context_id.clone());
        let cid = Id::new(cell.cell_id.clone())?;
        let ctx_id = Id::new(cell.context_id.clone())?;
        engine_cells.push(IncidenceCell::new(cid).with_contexts([ctx_id]));
        if filtered.in_scope_cell_ids.contains(&cell.cell_id)
            && !cell.is_test
            && cell.context_id == "context:code"
            && matches!(cell.cell_type.as_str(), "code.function" | "code.method")
        {
            prod_callables.push(cell.cell_id.clone());
        }
    }

    let mut engine_incs = Vec::new();
    let mut ambiguous_call_edges = 0usize;
    let mut tested_callables = BTreeSet::new();
    for edge in &filtered.edges {
        if edge.relation_type == "possible_calls" {
            ambiguous_call_edges += 1;
            continue;
        }
        let (Some(from_ctx), Some(to_ctx)) = (
            cell_ctx_map.get(&edge.from_id),
            cell_ctx_map.get(&edge.to_id),
        ) else {
            continue;
        };
        if from_ctx == "context:test" && to_ctx == "context:code" {
            tested_callables.insert(edge.to_id.clone());
        }
        let mut rel = IncidenceRelation::new(
            Id::new(edge.inc_id.clone())?,
            Id::new(edge.from_id.clone())?,
            Id::new(edge.to_id.clone())?,
        );
        if from_ctx == "context:test" && to_ctx == "context:code" {
            rel = rel.with_cross_context_allowed();
        } else if from_ctx == "context:code" && to_ctx == "context:test" {
            rel = rel.with_context_mismatch_severity(Severity::High);
        } else {
            rel = rel.with_cross_context_allowed();
        }
        engine_incs.push(rel);
    }

    let mut required_regions = Vec::new();
    if check_test_coverage {
        for fn_id in &prod_callables {
            if !tested_callables.contains(fn_id) {
                if let Ok(req) = RequiredRegion::new(
                    Id::new(format!("region:test_cov:{fn_id}"))?,
                    [Id::new(fn_id.clone())?],
                    [ctx_test.clone()],
                ) {
                    required_regions.push(req.with_severity(Severity::Low));
                }
            }
        }
    }

    let input = IncidenceConsistencyInput::new(space_id.clone(), prov.clone())
        .with_cells(engine_cells)
        .with_incidences(engine_incs)
        .with_required_regions(required_regions);
    let report = IncidenceConsistencyEngine.check(input)?;
    let mut obstructions = report.obstructions;

    if ambiguous_call_edges > 0 {
        obstructions.push(
            Obstruction::new(
                Id::new("obs:audit:ambiguous_calls")?,
                space_id.clone(),
                ObstructionType::custom("ambiguous_call_resolution")?,
                ObstructionExplanation::new(format!(
                    "{ambiguous_call_edges} ambiguous `possible_calls` edge(s) present in the scoped slice"
                ))?,
                Severity::Medium,
                prov.clone(),
            )
            .with_location_context(ctx_code.clone())
            .with_related_morphism(RelatedMorphism::new(Id::new("morph:possible_calls")?))
            .with_required_resolution(RequiredResolution::new(
                "Review ambiguous call sites via `codegraphen impact <symbol>`.",
            )?),
        );
    }
    if !filtered.skipped_files.is_empty() {
        obstructions.push(build_skipped_obstruction(
            space_id,
            &filtered.skipped_files,
            prov.clone(),
        )?);
    }
    // Repo-wide `obs:unindexed_extensions` is intentionally omitted under `--path` ([Q5]).
    obstructions.extend(crate::xiryu::collect_xiryu_audit_obstructions(
        db,
        space_id,
        &prod_callables,
        &prov,
    )?);
    let mut completion_candidates = derive_completions(
        space_id,
        &obstructions,
        vec![ctx_code, ctx_test, Id::new("context:spec")?],
    )?;
    completion_candidates.extend(crate::xiryu::build_xiryu_completion_candidates(
        space_id,
        &obstructions,
    )?);
    let invariant_violations = hg_advanced::evaluate_repo_invariants_with_scope_mode(
        db,
        space_id,
        invariants,
        Some(&filtered.in_scope_cell_ids),
        scope_mode,
    )?;
    let spec_targets: Vec<String> = prod_callables.iter().take(20).cloned().collect();
    let spec_correspondences = hg_advanced::compute_spec_correspondences(db, &spec_targets)?;
    let math_summary = crate::hg_math_cmd::compute_audit_math_summary_scoped(
        db,
        space_id,
        &in_scope_files,
        &filtered.in_scope_cell_ids,
        scope_mode,
    )
    .ok();
    let assurance =
        crate::assurance::compute_audit_assurance_scoped(db, &filtered.in_scope_cell_ids)?;

    Ok(AuditReport {
        space_id: space_id.as_str().to_owned(),
        checked_cells: report.input_cell_count,
        checked_incidences: report.input_incidence_count,
        obstructions,
        completion_candidates,
        unindexed_extensions: BTreeMap::new(),
        skipped_files: filtered.skipped_files,
        ambiguous_call_edges,
        invariant_violations,
        spec_correspondences,
        math_summary,
        assurance,
        scope: Some(AuditScopeInfo {
            paths: scope_paths.to_vec(),
            mode: scope_mode,
            matched_files: in_scope_files.len(),
            matched_cells: filtered.in_scope_cell_ids.len(),
        }),
    })
}

fn expand_calls_filtered(
    db: &CodeGraphDb,
    root_id: &str,
    max_depth: usize,
    include_tests: bool,
) -> Result<Vec<HopNode>> {
    if max_depth == 0 {
        return Ok(Vec::new());
    }
    let mut visited = BTreeSet::new();
    visited.insert(root_id.to_owned());
    let mut queue = VecDeque::new();
    queue.push_back((root_id.to_owned(), 0usize));
    let mut results = Vec::new();
    while let Some((current, depth)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }
        let neighbors =
            db.load_neighbors_for_hops(&current, true, "calls", depth + 1, false, include_tests)?;
        for node in neighbors {
            if visited.insert(node.id.clone()) {
                queue.push_back((node.id.clone(), depth + 1));
                results.push(node);
            }
        }
    }
    results.sort_by(|a, b| {
        a.depth
            .cmp(&b.depth)
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(results)
}

fn build_skipped_obstruction(
    space_id: &Id,
    skipped_files: &[String],
    prov: Provenance,
) -> Result<Obstruction> {
    let preview = skipped_files
        .iter()
        .take(8)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Obstruction::new(
        Id::new("obs:skipped_parse_files")?,
        space_id.clone(),
        ObstructionType::custom("skipped_parse_files")?,
        ObstructionExplanation::new(format!(
            "{} file(s) skipped due to parse errors in lenient mode",
            skipped_files.len()
        ))?
        .with_details(preview)?,
        Severity::High,
        prov,
    )
    .with_required_resolution(RequiredResolution::new(
        "Fix syntax errors in skipped files and run `codegraphen sync` (strict).",
    )?))
}

fn build_unindexed_obstruction(
    space_id: &Id,
    unindexed_extensions: &BTreeMap<String, usize>,
    prov: Provenance,
) -> Result<Option<Obstruction>> {
    let mut significant: Vec<(&String, &usize)> = unindexed_extensions
        .iter()
        .filter(|(_, count)| **count >= UNINDEXED_OBSTRUCTION_THRESHOLD)
        .collect();
    if significant.is_empty() {
        return Ok(None);
    }
    significant.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    let summary = significant
        .iter()
        .take(5)
        .map(|(ext, count)| format!(".{ext} ({count})"))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Some(
        Obstruction::new(
            Id::new("obs:unindexed_extensions")?,
            space_id.clone(),
            ObstructionType::custom("unindexed_extensions")?,
            ObstructionExplanation::new(format!(
                "Unindexed source/spec extension(s) present: {summary}"
            ))?,
            Severity::Medium,
            prov,
        )
        .with_required_resolution(RequiredResolution::new(
            "Add extensions to `.codegraphen.toml` under `[spec] extensions = [...]` or pass `--spec-ext <ext>`.",
        )?),
    ))
}

fn derive_completions(
    space_id: &Id,
    obstructions: &[Obstruction],
    context_ids: Vec<Id>,
) -> Result<Vec<CompletionCandidate>> {
    if obstructions.is_empty() {
        return Ok(Vec::new());
    }
    let res = detect_obstruction_completion_candidates(
        ObstructionCompletionInput::new(space_id.clone(), obstructions.to_vec())
            .with_context_ids(context_ids),
    )?;
    Ok(res.candidates().to_vec())
}

pub(crate) fn graph_path_cell_ids(
    path: &higher_graphen_structure::space::GraphPath,
) -> Vec<String> {
    let mut ids = vec![path.start_cell_id.as_str().to_owned()];
    for step in &path.steps {
        ids.push(step.to_cell_id.as_str().to_owned());
    }
    ids
}

fn reasoning_provenance(uri: &str) -> Result<Provenance> {
    Ok(Provenance::new(
        SourceRef::new(SourceKind::Code).with_uri(uri)?,
        Confidence::new(1.0)?,
    ))
}

//! Path-scoped repository audit reasoning (`--path` / `paths` globs).

use crate::config::InvariantRuleConfig;
use crate::error::Result;
use crate::hg_advanced;
use crate::model::AuditReport;
use crate::reasoning::{
    audit_repository_with_config, build_skipped_obstruction, derive_completions,
    reasoning_provenance,
};
use crate::scope_impl::{DefaultScopePathMatcher, DefaultScopedAuditFilter};
use crate::scope_spec::{
    AuditScopeInfo, CycleScopeMode, ScopePathMatcher, ScopedAuditFilter, ScopedAuditFilterInput,
};
use crate::storage::CodeGraphDb;
use higher_graphen_core::{Id, Severity};
use higher_graphen_reasoning::incidence::{
    IncidenceCell, IncidenceConsistencyEngine, IncidenceConsistencyInput, IncidenceRelation,
    RequiredRegion,
};
use higher_graphen_reasoning::obstruction::{
    Obstruction, ObstructionExplanation, ObstructionType, RelatedMorphism, RequiredResolution,
};
use std::collections::{BTreeMap, BTreeSet};

/// Audits repository structure scoped to caller-supplied `--path` / `paths` globs (`[Q4]`, `[Q5]`).
///
/// Delegates to [`audit_repository_with_config`] unchanged when `scope_paths` is empty.
pub fn audit_repository_scoped(
    db: &CodeGraphDb,
    space_id: &Id,
    check_test_coverage: bool,
    invariants: &[InvariantRuleConfig],
    scope_paths: &[String],
    scope_mode: CycleScopeMode,
) -> Result<AuditReport> {
    if scope_paths.is_empty() {
        return audit_repository_with_config(db, space_id, check_test_coverage, invariants);
    }

    let matcher = DefaultScopePathMatcher::compile(scope_paths)?;
    let indexed_files = db.load_indexed_files()?;
    let indexed_paths: Vec<String> = indexed_files.keys().cloned().collect();
    let in_scope_files = matcher.filter_paths(&indexed_paths)?;

    let raw_matched_paths: Vec<String> = indexed_paths
        .iter()
        .filter(|p| matcher.is_match(p))
        .cloned()
        .collect();
    let (raw_cells, raw_edges) = if raw_matched_paths.len() * 2 < indexed_paths.len() {
        db.load_audit_snapshot_for_files(&raw_matched_paths, scope_mode)?
    } else {
        db.load_audit_snapshot_with_paths()?
    };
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
    obstructions.extend(crate::xiryu::collect_xiryu_audit_obstructions_with_files(
        db,
        space_id,
        &prod_callables,
        &prov,
        &indexed_files,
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
    let spec_cells = db.load_spec_cell_ids()?;
    let spec_correspondences = if spec_cells.is_empty() {
        Vec::new()
    } else {
        let spec_targets: Vec<String> = prod_callables.iter().take(20).cloned().collect();
        hg_advanced::compute_spec_correspondences(db, &spec_targets)?
    };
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

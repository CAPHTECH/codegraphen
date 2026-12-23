//! HigherGraphen reasoning integration: guaranteed impact reports,
//! model-checked reachability/ordering verification, and incidence audits.

use crate::error::Result;
use crate::model::{AuditReport, CandidateCaller, HopNode, ImpactReport, SpecLink, VerifyReport};
use crate::storage::CodeGraphDb;
use higher_graphen_core::{Confidence, Id, Provenance, Severity, SourceKind, SourceRef};
use higher_graphen_reasoning::completion::{
    detect_obstruction_completion_candidates, CompletionCandidate, ObstructionCompletionInput,
};
use higher_graphen_reasoning::incidence::{
    IncidenceCell, IncidenceConsistencyEngine, IncidenceConsistencyInput, IncidenceRelation,
    RequiredRegion,
};
use higher_graphen_reasoning::model_checking::{
    AlwaysBeforeQuery, ModelChecker, ModelCheckingOptions, ModelCheckingQuery, SafetyStatus,
    TemporalCheckStatus,
};
use higher_graphen_reasoning::obstruction::{
    Counterexample, Obstruction, ObstructionExplanation, ObstructionType, RelatedMorphism,
    RequiredResolution,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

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

    let definite_prod_callers = expand_calls_filtered(db, &target_id, max_depth, false)?;
    let all_callers = expand_calls_filtered(db, &target_id, max_depth, true)?;
    let definite_test_callers: Vec<HopNode> = all_callers
        .into_iter()
        .filter(|n| !definite_prod_callers.iter().any(|p| p.id == n.id))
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

    // Linked specifications & documentation (`context:spec` -> `corresponds_to`).
    let mut spec_references = Vec::new();
    let mut seen_specs = BTreeSet::new();
    for (sid, kind, label, rel, rel_path, start_line, _conf, _is_test, ctx) in
        db.load_typed_incoming(&target_id, &["corresponds_to"])?
    {
        if ctx == "context:spec" && seen_specs.insert(sid.clone()) {
            spec_references.push(SpecLink {
                id: sid,
                kind,
                label,
                rel_path,
                start_line,
                relation_type: rel,
            });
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
                    .with_target_cell(target_cell_id),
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

    Ok(ImpactReport {
        target_id,
        target_label,
        target_path,
        target_line,
        coverage_status,
        definite_prod_callers,
        definite_test_callers,
        candidate_callers,
        spec_references,
        obstructions,
        completion_candidates,
    })
}

/// Verifies a reachability (`forbidden`) or ordering (`always_before`) property over
/// the indexed call graph using HigherGraphen's [`ModelChecker`].
pub fn verify_property(
    db: &CodeGraphDb,
    space_id: &Id,
    from: &str,
    before: Option<&str>,
    target: &str,
    max_depth: usize,
    include_possible: bool,
) -> Result<VerifyReport> {
    let from_id_str = db.resolve_target_cell(from)?;
    let target_id_str = db.resolve_target_cell(target)?;
    let from_id = Id::new(from_id_str.clone())?;
    let target_id = Id::new(target_id_str.clone())?;

    let rel_types: &[&str] = if include_possible {
        &["calls", "possible_calls"]
    } else {
        &["calls"]
    };
    let store = db.load_relation_store_multi(space_id, rel_types)?;
    if store.cell(&from_id).is_none() || store.cell(&target_id).is_none() {
        return Ok(VerifyReport {
            mode: if before.is_some() {
                "always_before".to_owned()
            } else {
                "forbidden".to_owned()
            },
            status: if before.is_some() {
                "satisfied".to_owned()
            } else {
                "safe".to_owned()
            },
            from_id: from_id_str,
            checked_target_ids: vec![target_id_str],
            guard_ids: before
                .map(|g| db.resolve_target_cell(g))
                .transpose()?
                .into_iter()
                .collect(),
            witness_nodes: Vec::new(),
            explored_states: 0,
            explored_edges: 0,
            message: "One or both endpoints have no call edges; target is unreachable.".to_owned(),
        });
    }

    let options = ModelCheckingOptions::default().with_max_depth(max_depth);
    let checker = ModelChecker::new(&store);

    if let Some(guard_query) = before {
        let guard_id_str = db.resolve_target_cell(guard_query)?;
        let guard_id = Id::new(guard_id_str.clone())?;
        let query = AlwaysBeforeQuery::new(space_id.clone(), [from_id], [guard_id], [target_id])
            .with_options(options);
        let report = checker.check_always_before(&query)?;
        let status = match report.status {
            TemporalCheckStatus::Satisfied => "satisfied",
            TemporalCheckStatus::Violated => "violated",
            TemporalCheckStatus::Unknown => "unknown",
        }
        .to_owned();
        let witness_ids: Vec<String> = report
            .witness
            .as_ref()
            .map(graph_path_cell_ids)
            .unwrap_or_default();
        let witness_nodes = if witness_ids.is_empty() {
            Vec::new()
        } else {
            db.load_path_nodes(&witness_ids)?
        };
        let message = report
            .obstructions
            .first()
            .map(|o| o.reason.clone())
            .unwrap_or_else(|| "All explored paths satisfy the ordering invariant.".to_owned());
        Ok(VerifyReport {
            mode: "always_before".to_owned(),
            status,
            from_id: from_id_str,
            checked_target_ids: vec![target_id_str],
            guard_ids: vec![guard_id_str],
            witness_nodes,
            explored_states: report.visited_cell_ids.len(),
            explored_edges: report.witness.as_ref().map_or(0, |w| w.steps.len()),
            message,
        })
    } else {
        let query =
            ModelCheckingQuery::new(space_id.clone(), [from_id], [target_id]).with_options(options);
        let report = checker.check(&query)?;
        let status = match report.status {
            SafetyStatus::Safe => "safe",
            SafetyStatus::Unsafe => "unsafe",
            SafetyStatus::Unknown => "unknown",
        }
        .to_owned();
        let witness_ids: Vec<String> = report
            .witness
            .as_ref()
            .map(|w| graph_path_cell_ids(&w.path))
            .unwrap_or_default();
        let witness_nodes = if witness_ids.is_empty() {
            Vec::new()
        } else {
            db.load_path_nodes(&witness_ids)?
        };
        let message = match report.status {
            SafetyStatus::Safe => "Target is unreachable within the explored graph.".to_owned(),
            SafetyStatus::Unsafe => "Found a call path reaching the forbidden target.".to_owned(),
            SafetyStatus::Unknown => report.unknown_reason.clone().unwrap_or_else(|| {
                "Depth bound exhausted before proving unreachability.".to_owned()
            }),
        };
        Ok(VerifyReport {
            mode: "forbidden".to_owned(),
            status,
            from_id: from_id_str,
            checked_target_ids: vec![target_id_str],
            guard_ids: Vec::new(),
            witness_nodes,
            explored_states: report.visited_cell_ids.len(),
            explored_edges: report.witness.as_ref().map_or(0, |w| w.path.steps.len()),
            message,
        })
    }
}

/// Audits repository structure using HigherGraphen's [`IncidenceConsistencyEngine`],
/// surfacing context mismatches (`code -> test`), ambiguous calls, skipped files,
/// unindexed extensions, and optional untested production callables.
pub fn audit_repository(
    db: &CodeGraphDb,
    space_id: &Id,
    check_test_coverage: bool,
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
    if let Some(obs) = build_unindexed_obstruction(space_id, &unindexed_extensions, prov)? {
        obstructions.push(obs);
    }

    let completion_candidates =
        derive_completions(space_id, &obstructions, vec![ctx_code, ctx_test])?;

    Ok(AuditReport {
        space_id: space_id.as_str().to_owned(),
        checked_cells: report.input_cell_count,
        checked_incidences: report.input_incidence_count,
        obstructions,
        completion_candidates,
        unindexed_extensions,
        skipped_files,
        ambiguous_call_edges,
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

fn graph_path_cell_ids(path: &higher_graphen_structure::space::GraphPath) -> Vec<String> {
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

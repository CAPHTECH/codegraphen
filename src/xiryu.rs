//! Loosely-coupled bridge for `xiryu` verification evidence (`CAPHTECH/codegraphen#1`).
//!
//! Parses `xiryu-evidence/v1`, `xiryu-check/v1`, and `xiryu-domain-check/v1` JSON outputs
//! into [`EvidenceRecord`] rows while preserving `ReviewStatus::Unreviewed` (never promoting
//! to `ReviewStatus::Accepted`). Reports stale evidence (`indexed_files.sha256 != spec_sha256`),
//! `VIOLATION` verdicts, and unmodeled `EFFECT_DB` / `EFFECT_IO` or diff-target boundaries.

use crate::error::{CodeGraphenError, Result};
use crate::hg_math_cmd::{EFFECT_DB, EFFECT_IO};
use crate::model::EvidenceRecord;
use crate::storage::{CodeGraphDb, IndexedFileRecord};
use crate::storage_fast::infer_io_db_effect_bits_cached;
pub use crate::xiryu_contract::build_xiryu_completion_candidates;
pub(crate) use crate::xiryu_contract::{
    compute_target_hashes, has_xiryu_presence, match_indexed_path, normalize_path,
    sanitize_id_part, xiryu_confidence, TargetHashCache,
};
use higher_graphen_core::{Id, Provenance, Severity};
use higher_graphen_reasoning::obstruction::{
    Obstruction, ObstructionExplanation, ObstructionType, RequiredResolution,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Evidence record kind stored in `evidence_records.kind` for `xiryu` outputs.
pub const XIRYU_EVIDENCE_KIND: &str = "xiryu";
const MAX_AUDIT_UNMODELED_BOUNDARIES: usize = 50;

/// One code-reference entry emitted by `xiryu-evidence/v1` (`code_refs[]`).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct XiryuCodeRef {
    /// Repository-relative or absolute source path.
    pub path: String,
    /// Optional symbol name (e.g. `Escrow::release`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Optional 1-based source line number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// Annotation role (e.g. `"action"`, `"invariant"`, `"guard"`).
    #[serde(default)]
    pub role: String,
    /// Optional spec declaration name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decl: Option<String>,
    /// Optional stable obligation or annotation ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// Structured witness payload stored inside `evidence_records.witness_json`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct XiryuWitness {
    /// Evidence schema (`"xiryu-evidence/v1"`).
    pub schema: String,
    /// Optional verification surface (`"core_xry"`, `"declarative_dsfl"`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    /// Optional DSFL domain name from `xiryu-domain-check/v1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// Spec file path from outer check result (when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<String>,
    /// Verification verdict (`"VERIFIED"`, `"VIOLATION"`, `"INCONCLUSIVE"`, etc.).
    pub status: String,
    /// Verification mode (`"induction"`, `"bmc"`, `"ltl"`, `"ltl_complete"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Human-readable scope summary preserved verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Explicit unmodeled boundary statement preserved verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmodeled: Option<String>,
    /// SHA-256 hex digest of the checked spec file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_sha256: Option<String>,
    /// Scope kind (`unbounded_proof`, `bounded_check`, `single_trace`, `no_verdict`).
    pub scope_kind: String,
    /// Step bound when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_steps: Option<usize>,
    /// Whether the underlying solver proof obligations were kernel-certified.
    pub kernel_certified: bool,
    /// Full list of code references reported by `xiryu-evidence/v1`.
    #[serde(default)]
    pub code_refs: Vec<XiryuCodeRef>,
    /// Specific code reference anchored by this row (when `code_refs` is non-empty).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_ref: Option<XiryuCodeRef>,
    /// Optional contract name from `xiryu-contract-evidence/v1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<String>,
    /// Optional diff verdict from `xiryu-contract-evidence/v1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_status: Option<String>,
    /// Optional judgment verdict from `xiryu-contract-evidence/v1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judgment_status: Option<String>,
    /// Optional trace-check verdict from `xiryu-contract-evidence/v1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_check_status: Option<String>,
    /// SHA-256 of the anchored target code file at ingest time (for code-only drift detection).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_code_sha256: Option<String>,
    /// Normalized SHA-256 of the anchored symbol body (comment- and whitespace-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_symbol_sha256: Option<String>,
    /// Normalized SHA-256 of the whole anchored file (comment- and whitespace-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_file_norm_sha256: Option<String>,
    /// Always `"unreviewed"` — ingesting `xiryu` evidence never forges `ReviewStatus::Accepted`.
    pub review_status: String,
}

/// Parses `xiryu-evidence/v1`, `xiryu-check/v1`, or `xiryu-domain-check/v1` JSON into
/// [`EvidenceRecord`] rows anchored to resolved code symbols (or spec file cells).
pub fn parse_xiryu_evidence(
    db: &CodeGraphDb,
    raw: &str,
    uri: &str,
    now: i64,
) -> Result<Vec<EvidenceRecord>> {
    let val: Value = serde_json::from_str(raw)
        .map_err(|e| CodeGraphenError::InvalidInput(format!("invalid xiryu JSON: {e}")))?;
    let schema = val.get("schema").and_then(Value::as_str).unwrap_or("");
    let indexed_files = db.load_indexed_files()?;
    let repo_root = db.load_repo_root()?;

    let entries: Vec<XiryuWitness> = match schema {
        "xiryu-diff/v1" => {
            return crate::xiryu_diff::parse_xiryu_diff_evidence(db, &val, uri, now);
        }
        "xiryu-contract-evidence/v1" => {
            crate::xiryu_contract::parse_contract_evidence_envelope(&val)?
        }
        "xiryu-evidence/v1" => vec![extract_witness(&val, None, None)],
        "xiryu-check/v1" | "xiryu-domain-check/v1" => {
            let domain = val.get("domain").and_then(Value::as_str);
            let results = val
                .get("results")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    CodeGraphenError::InvalidInput(format!(
                        "{schema} payload missing `results` array"
                    ))
                })?;
            results
                .iter()
                .map(|item| {
                    extract_witness(item.get("evidence").unwrap_or(item), Some(item), domain)
                })
                .collect()
        }
        other => {
            return Err(CodeGraphenError::InvalidInput(format!(
                "unsupported xiryu schema {other:?}: expected xiryu-evidence/v1, xiryu-check/v1, xiryu-domain-check/v1, xiryu-diff/v1, or xiryu-contract-evidence/v1"
            )));
        }
    };

    let mut out = Vec::new();
    let mut hash_cache = TargetHashCache::default();
    for (res_idx, mut witness) in entries.into_iter().enumerate() {
        witness.review_status = "unreviewed".to_owned();
        let spec_rel = witness
            .spec
            .as_deref()
            .and_then(|s| match_indexed_path(&indexed_files, repo_root.as_deref(), s));
        let spec_cell = spec_rel
            .as_deref()
            .map(|rel| format!("file:{rel}"))
            .or_else(|| witness.spec.as_deref().map(|s| format!("spec:{s}")));
        let spec_key = sanitize_id_part(
            spec_rel
                .as_deref()
                .or(witness.spec.as_deref())
                .unwrap_or(uri),
        );
        let confidence = xiryu_confidence(
            &witness.status,
            &witness.scope_kind,
            witness.kernel_certified,
        );

        if witness.code_refs.is_empty() {
            let subject_cell_id = spec_cell
                .clone()
                .unwrap_or_else(|| format!("spec:{}", sanitize_id_part(uri)));
            let witness_json = serde_json::to_string(&witness).unwrap_or_else(|_| "{}".to_owned());
            out.push(EvidenceRecord {
                evidence_id: format!("ev:xiryu:{spec_key}:r{res_idx}:{subject_cell_id}"),
                kind: XIRYU_EVIDENCE_KIND.to_owned(),
                subject_cell_id,
                target_cell_id: spec_cell,
                confidence,
                source_uri: uri.to_owned(),
                witness_json,
                recorded_at: now,
            });
            continue;
        }

        let refs = witness.code_refs.clone();
        for (ref_idx, cr) in refs.iter().enumerate() {
            let subject_cell_id =
                resolve_code_ref_cell(db, &indexed_files, repo_root.as_deref(), cr);
            let mut row_witness = witness.clone();
            row_witness.matched_ref = Some(cr.clone());
            let (file_sha, sym_sha, norm_file_sha) = compute_target_hashes(
                db,
                &indexed_files,
                repo_root.as_deref(),
                &subject_cell_id,
                Some(cr),
                &mut hash_cache,
            );
            row_witness.target_code_sha256 = file_sha;
            row_witness.target_symbol_sha256 = sym_sha;
            row_witness.target_file_norm_sha256 = norm_file_sha;
            row_witness.review_status = "unreviewed".to_owned();
            let witness_json =
                serde_json::to_string(&row_witness).unwrap_or_else(|_| "{}".to_owned());
            out.push(EvidenceRecord {
                evidence_id: format!("ev:xiryu:{spec_key}:r{res_idx}:c{ref_idx}:{subject_cell_id}"),
                kind: XIRYU_EVIDENCE_KIND.to_owned(),
                subject_cell_id,
                target_cell_id: spec_cell.clone(),
                confidence,
                source_uri: uri.to_owned(),
                witness_json,
                recorded_at: now,
            });
        }
    }
    Ok(out)
}

/// Collects stale-evidence, violation, and unmodeled `EFFECT_DB` / `EFFECT_IO` boundary
/// obstructions for `audit`.
pub fn collect_xiryu_audit_obstructions(
    db: &CodeGraphDb,
    space_id: &Id,
    prod_callables: &[String],
    prov: &Provenance,
) -> Result<Vec<Obstruction>> {
    let files = db.load_indexed_files()?;
    collect_xiryu_audit_obstructions_with_files(db, space_id, prod_callables, prov, &files)
}

/// Variant of [`collect_xiryu_audit_obstructions`] reusing preloaded `indexed_files`.
pub(crate) fn collect_xiryu_audit_obstructions_with_files(
    db: &CodeGraphDb,
    space_id: &Id,
    prod_callables: &[String],
    prov: &Provenance,
    files: &BTreeMap<String, IndexedFileRecord>,
) -> Result<Vec<Obstruction>> {
    let recs = db.list_evidence_records_by_kind(XIRYU_EVIDENCE_KIND)?;
    if !has_xiryu_presence(files, &recs) {
        return Ok(Vec::new());
    }
    let root = db.load_repo_root()?;
    let (mut obs, mut cov, mut fc) = (Vec::new(), BTreeSet::new(), HashMap::new());
    collect_record_obstructions(
        space_id,
        files,
        root.as_deref(),
        &recs,
        None,
        prov,
        &mut cov,
        &mut obs,
    )?;
    let base_obs = obs.len();
    for cid in prod_callables {
        if obs.len() - base_obs >= MAX_AUDIT_UNMODELED_BOUNDARIES {
            break;
        }
        let eff = infer_io_db_effect_bits_cached(db, cid, root.as_deref(), &mut fc);
        if eff == 0 || is_boundary_covered(db, cid, &cov)? {
            continue;
        }
        let s = format_unmodeled_summary(db, cid, eff, false);
        obs.push(build_unmodeled_obstruction(
            space_id,
            cid,
            s,
            Severity::Medium,
            prov.clone(),
        )?);
    }
    obs.extend(
        crate::xiryu_diff::collect_unmodeled_caller_entry_obstructions(db, space_id, &recs, prov)?,
    );
    Ok(obs)
}

/// Collects stale-evidence, violation, and unmodeled changed-target boundary obstructions
/// for `diff-impact`.
pub fn collect_xiryu_diff_obstructions(
    db: &CodeGraphDb,
    space_id: &Id,
    target_ids: &[String],
    prov: &Provenance,
) -> Result<Vec<Obstruction>> {
    let indexed_files = db.load_indexed_files()?;
    let records = db.list_evidence_records_by_kind(XIRYU_EVIDENCE_KIND)?;
    if !has_xiryu_presence(&indexed_files, &records) {
        return Ok(Vec::new());
    }
    let repo_root = db.load_repo_root()?;

    let mut relevant: BTreeSet<String> = target_ids.iter().cloned().collect();
    for tid in target_ids {
        if let Ok(Some(p)) = db.load_payload_meta(tid) {
            relevant.insert(format!("file:{}", p.rel_path));
        }
    }

    let mut obstructions = Vec::new();
    let mut covered_cells = BTreeSet::new();
    collect_record_obstructions(
        space_id,
        &indexed_files,
        repo_root.as_deref(),
        &records,
        Some(&relevant),
        prov,
        &mut covered_cells,
        &mut obstructions,
    )?;

    let spec_cells = db.load_spec_cell_ids()?;
    let mut file_cache: HashMap<String, Option<String>> = HashMap::new();
    for tid in target_ids {
        if spec_cells.contains(tid)
            || db
                .load_payload_meta(tid)
                .ok()
                .flatten()
                .is_some_and(|p| p.is_test)
            || is_boundary_covered(db, tid, &covered_cells)?
        {
            continue;
        }
        let eff_bits =
            infer_io_db_effect_bits_cached(db, tid, repo_root.as_deref(), &mut file_cache);
        let severity = if eff_bits != 0 {
            Severity::High
        } else {
            Severity::Medium
        };
        let summary = format_unmodeled_summary(db, tid, eff_bits, true);
        obstructions.push(build_unmodeled_obstruction(
            space_id,
            tid,
            summary,
            severity,
            prov.clone(),
        )?);
    }
    obstructions.extend(
        crate::xiryu_diff::collect_xiryu_contract_drift_obstructions(
            db,
            space_id,
            &indexed_files,
            repo_root.as_deref(),
            &records,
            &covered_cells,
            &spec_cells,
            target_ids,
            prov,
        )?,
    );
    Ok(obstructions)
}

#[allow(clippy::too_many_arguments)]
fn collect_record_obstructions(
    space_id: &Id,
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    repo_root: Option<&str>,
    records: &[EvidenceRecord],
    violation_filter: Option<&BTreeSet<String>>,
    prov: &Provenance,
    covered_cells: &mut BTreeSet<String>,
    obstructions: &mut Vec<Obstruction>,
) -> Result<()> {
    let ctx_spec = Id::new("context:spec")?;
    let ctx_code = Id::new("context:code")?;
    let mut seen_stale = BTreeSet::new();
    let mut seen_violations = BTreeSet::new();

    for rec in records {
        let Ok(witness) = serde_json::from_str::<XiryuWitness>(&rec.witness_json) else {
            continue;
        };
        if let Some((rel_path, expected_sha, current_sha)) =
            check_stale(indexed_files, repo_root, rec, &witness)
        {
            if seen_stale.insert(rel_path.clone()) {
                let short_exp = &expected_sha[..expected_sha.len().min(12)];
                let short_cur = &current_sha[..current_sha.len().min(12)];
                obstructions.push(
                    Obstruction::new(
                        Id::new(format!("obs:xiryu:stale:{}", sanitize_id_part(&rel_path)))?,
                        space_id.clone(),
                        ObstructionType::custom("stale_verification_evidence")?,
                        ObstructionExplanation::new(format!(
                            "Stale xiryu evidence for `{rel_path}`: indexed sha256 ({short_cur}) != evidence spec_sha256 ({short_exp})"
                        ))?
                        .with_details(format!(
                            "evidence_id={} expected={expected_sha} current={current_sha}",
                            rec.evidence_id
                        ))?,
                        Severity::High,
                        prov.clone(),
                    )
                    .with_location_context(ctx_spec.clone())
                    .with_required_resolution(RequiredResolution::new(
                        "Re-run `xiryu check --json --evidence` on the updated spec and re-ingest with `codegraphen evidence --action ingest --format xiryu`.",
                    )?),
                );
            }
            continue;
        }
        if witness.status == "VIOLATION" {
            let hit = violation_filter.is_none_or(|s| s.contains(&rec.subject_cell_id));
            if hit && seen_violations.insert(rec.subject_cell_id.clone()) {
                let spec_label = witness.spec.as_deref().unwrap_or(rec.source_uri.as_str());
                obstructions.push(
                    Obstruction::new(
                        Id::new(format!(
                            "obs:xiryu:violation:{}",
                            sanitize_id_part(&rec.subject_cell_id)
                        ))?,
                        space_id.clone(),
                        ObstructionType::custom("verification_violation")?,
                        ObstructionExplanation::new(format!(
                            "xiryu reported VIOLATION for `{}` (spec: {spec_label}, scope_kind={})",
                            rec.subject_cell_id, witness.scope_kind
                        ))?,
                        Severity::High,
                        prov.clone(),
                    )
                    .with_location_context(ctx_code.clone())
                    .with_required_resolution(RequiredResolution::new(
                        "Inspect the counterexample witness from `xiryu` and fix the spec or implementation before re-verifying.",
                    )?),
                );
            }
            continue;
        }
        if witness.status == "VERIFIED"
            && matches!(
                witness.scope_kind.as_str(),
                "unbounded_proof" | "bounded_check"
            )
        {
            covered_cells.insert(rec.subject_cell_id.clone());
        }
    }
    Ok(())
}

fn format_unmodeled_summary(
    db: &CodeGraphDb,
    cell_id: &str,
    eff_bits: u32,
    changed: bool,
) -> String {
    let (label, rel_path) = match db.load_payload_meta(cell_id).ok().flatten() {
        Some(p) => (p.qualified_name, p.rel_path),
        None => (cell_id.to_owned(), String::new()),
    };
    let kind = if changed { "changed " } else { "" };
    let eff = match (eff_bits & EFFECT_DB != 0, eff_bits & EFFECT_IO != 0) {
        (true, true) => "EFFECT_DB|EFFECT_IO ",
        (true, false) => "EFFECT_DB ",
        (false, true) => "EFFECT_IO ",
        (false, false) => "",
    };
    if rel_path.is_empty() {
        format!("Unmodeled {kind}{eff}boundary `{label}` has 0 `corresponds_to` links and 0 valid xiryu evidence records")
    } else {
        format!("Unmodeled {kind}{eff}boundary `{label}` ({rel_path}) has 0 `corresponds_to` links and 0 valid xiryu evidence records")
    }
}

fn build_unmodeled_obstruction(
    space_id: &Id,
    cell_id: &str,
    summary: String,
    severity: Severity,
    prov: Provenance,
) -> Result<Obstruction> {
    Ok(Obstruction::new(
        Id::new(format!("obs:xiryu:unmodeled:{}", sanitize_id_part(cell_id)))?,
        space_id.clone(),
        ObstructionType::custom("unmodeled_code_boundary")?,
        ObstructionExplanation::new(summary)?,
        severity,
        prov,
    )
    .with_location_context(Id::new("context:code")?)
    .with_required_resolution(RequiredResolution::new(
        "Link a spec/DSFL via `corresponds_to` or ingest fresh `xiryu` verification evidence referencing this code boundary.",
    )?))
}

fn is_boundary_covered(
    db: &CodeGraphDb,
    cell_id: &str,
    covered_cells: &BTreeSet<String>,
) -> Result<bool> {
    if covered_cells.contains(cell_id) {
        return Ok(true);
    }
    if let Ok(Some(p)) = db.load_payload_meta(cell_id) {
        if covered_cells.contains(&format!("file:{}", p.rel_path)) {
            return Ok(true);
        }
    }
    Ok(db
        .load_typed_incoming(cell_id, &["corresponds_to"])?
        .into_iter()
        .any(|(_, _, _, _, _, _, _, _, ctx)| ctx == "context:spec"))
}

fn get_opt_str(outer: Option<&Value>, ev: &Value, key: &str) -> Option<String> {
    outer
        .and_then(|o| o.get(key))
        .or_else(|| ev.get(key))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

pub(crate) fn extract_witness(
    ev: &Value,
    outer: Option<&Value>,
    domain: Option<&str>,
) -> XiryuWitness {
    let scope_kind_raw = ev.get("scope_kind").and_then(Value::as_str);
    let mode = get_opt_str(outer, ev, "mode");
    let status = get_opt_str(outer, ev, "status").unwrap_or_else(|| match scope_kind_raw {
        Some("unbounded_proof" | "bounded_check") => "VERIFIED".to_owned(),
        Some("single_trace") => "VIOLATION".to_owned(),
        _ => "UNKNOWN".to_owned(),
    });
    let scope_kind = scope_kind_raw.map(str::to_owned).unwrap_or_else(|| {
        match (status.as_str(), mode.as_deref()) {
            ("VERIFIED", Some("induction" | "ltl_complete")) => "unbounded_proof".to_owned(),
            ("VERIFIED", Some("bmc" | "ltl")) => "bounded_check".to_owned(),
            ("VIOLATION", _) => "single_trace".to_owned(),
            _ => "no_verdict".to_owned(),
        }
    });
    let code_refs = match ev.get("code_refs") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|item| serde_json::from_value::<XiryuCodeRef>(item.clone()).ok())
            .filter(|cr| !cr.path.trim().is_empty())
            .collect(),
        _ => Vec::new(),
    };
    XiryuWitness {
        schema: ev
            .get("schema")
            .and_then(Value::as_str)
            .unwrap_or("xiryu-evidence/v1")
            .to_owned(),
        surface: get_opt_str(None, ev, "surface"),
        domain: domain.map(str::to_owned),
        spec: get_opt_str(outer, ev, "spec"),
        status,
        mode,
        scope: get_opt_str(outer, ev, "scope"),
        unmodeled: get_opt_str(outer, ev, "unmodeled"),
        spec_sha256: get_opt_str(None, ev, "spec_sha256"),
        scope_kind,
        bound_steps: ev
            .get("bound_steps")
            .or_else(|| outer.and_then(|o| o.get("steps")))
            .and_then(Value::as_u64)
            .map(|n| n as usize),
        kernel_certified: ev
            .get("kernel_certified")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        code_refs,
        matched_ref: None,
        contract: None,
        diff_status: None,
        judgment_status: None,
        trace_check_status: None,
        target_code_sha256: None,
        target_symbol_sha256: None,
        target_file_norm_sha256: None,
        review_status: "unreviewed".to_owned(),
    }
}

pub(crate) fn resolve_code_ref_cell(
    db: &CodeGraphDb,
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    repo_root: Option<&str>,
    cr: &XiryuCodeRef,
) -> String {
    let norm = normalize_path(&cr.path, repo_root);
    let matched_rel = match_indexed_path(indexed_files, repo_root, &cr.path);
    if let Some(sym) = cr
        .symbol
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Ok(cid) = db.resolve_target_cell_in_path(sym, Some(&norm)) {
            return cid;
        }
        if let Some(rel) = matched_rel.as_deref().filter(|r| *r != norm.as_str()) {
            if let Ok(cid) = db.resolve_target_cell_in_path(sym, Some(rel)) {
                return cid;
            }
        }
        if let Ok(cid) = db.resolve_target_cell(sym) {
            return cid;
        }
    }
    if let (Some(line1), Some(rel)) = (cr.line, matched_rel.as_deref()) {
        if let Ok(cands) = db.load_symbols_in_line_ranges(rel, &[(line1, line1)]) {
            let best = cands
                .into_iter()
                .filter_map(|cid| {
                    let p = db.load_payload(&cid).ok().flatten()?;
                    (p.start_line <= line1 && line1 <= p.end_line)
                        .then(|| (p.end_line.saturating_sub(p.start_line), cid))
                })
                .min_by_key(|(span, _)| *span);
            if let Some((_, cid)) = best {
                return cid;
            }
        }
    }
    matched_rel
        .map(|rel| format!("file:{rel}"))
        .unwrap_or_else(|| format!("file:{norm}"))
}

pub(crate) fn resolve_spec_rel_path(
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    repo_root: Option<&str>,
    rec: &EvidenceRecord,
    witness: &XiryuWitness,
) -> Option<String> {
    witness
        .spec
        .as_deref()
        .and_then(|s| match_indexed_path(indexed_files, repo_root, s))
        .or_else(|| {
            rec.target_cell_id
                .as_deref()
                .and_then(|t| t.strip_prefix("file:"))
                .and_then(|s| match_indexed_path(indexed_files, repo_root, s))
        })
        .or_else(|| match_indexed_path(indexed_files, repo_root, &rec.source_uri))
}

pub(crate) fn check_stale(
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    repo_root: Option<&str>,
    rec: &EvidenceRecord,
    witness: &XiryuWitness,
) -> Option<(String, String, String)> {
    let expected = witness.spec_sha256.as_deref()?;
    let Some(rel_path) = resolve_spec_rel_path(indexed_files, repo_root, rec, witness) else {
        let label = witness
            .spec
            .as_deref()
            .or_else(|| {
                rec.target_cell_id
                    .as_deref()
                    .and_then(|t| t.strip_prefix("file:"))
            })
            .unwrap_or(rec.source_uri.as_str());
        return Some((label.to_owned(), expected.to_owned(), "missing".to_owned()));
    };
    if let Some(root) = repo_root {
        let rp = std::path::Path::new(root);
        if rp.is_dir() && !rp.join(&rel_path).is_file() {
            return Some((rel_path, expected.to_owned(), "missing".to_owned()));
        }
    }
    let Some(file_rec) = indexed_files.get(&rel_path) else {
        return Some((rel_path, expected.to_owned(), "missing".to_owned()));
    };
    (file_rec.sha256 != expected).then(|| (rel_path, expected.to_owned(), file_rec.sha256.clone()))
}

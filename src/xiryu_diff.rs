//! Contract drift detection for `xiryu-diff/v1` (`CAPHTECH/codegraphen#1` Step 2).
//!
//! Ingests `xiryu-diff/v1` JSON outputs (preserving `old_spec_sha256`, `new_spec_sha256`,
//! `affected_actions`, `affected_vars`, `affected_properties`, `code_refs`, and
//! `review_status = "unreviewed"`), and detects asymmetric contract drift in both directions:
//! - Spec changed (`affected_*` linked via `code_refs` or `corresponds_to`) while code did not.
//! - Contract-linked code changed while neither a matching `new_spec_sha256` `xiryu-diff/v1`
//!   nor non-stale `VERIFIED` `xiryu` evidence exists.

use crate::error::Result;
use crate::model::EvidenceRecord;
use crate::storage::{CodeGraphDb, IndexedFileRecord};
use crate::storage_fast::infer_io_db_effect_bits_cached;
use crate::xiryu::{
    check_stale, resolve_code_ref_cell, sanitize_id_part, XiryuCodeRef, XiryuWitness,
    XIRYU_EVIDENCE_KIND,
};
pub use crate::xiryu_contract::build_xiryu_completion_candidates;
use crate::xiryu_contract::{
    compute_target_hashes, push_context_changed_obstructions,
    push_missing_stale_symbol_obstructions, target_code_freshness, target_code_rel_path,
    CodeFreshness, TargetHashCache,
};
use higher_graphen_core::{Id, Provenance, Severity};
use higher_graphen_reasoning::obstruction::{
    Obstruction, ObstructionExplanation, ObstructionType, RequiredResolution,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Structured witness payload stored in `evidence_records.witness_json` for `xiryu-diff/v1`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct XiryuDiffWitness {
    /// Evidence schema (`"xiryu-diff/v1"`).
    pub schema: String,
    /// Diff verdict (`"MATCH"`, `"ADDED"`, `"REMOVED"`, `"CHANGED"`, `"ALLOWED"`, etc.).
    pub status: String,
    /// Optional human-readable diff detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Optional diff scope statement preserved verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// SHA-256 hex digest of the old spec file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_spec_sha256: Option<String>,
    /// SHA-256 hex digest of the new spec file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_spec_sha256: Option<String>,
    /// Public action names affected by the spec diff.
    #[serde(default)]
    pub affected_actions: Vec<String>,
    /// Public variable names affected by the spec diff.
    #[serde(default)]
    pub affected_vars: Vec<String>,
    /// Affected property names (`#: id:` preferred, otherwise `forbid:0`, etc.).
    #[serde(default)]
    pub affected_properties: Vec<String>,
    /// Merged, sorted, deduplicated code references from both sides of the diff.
    #[serde(default)]
    pub code_refs: Vec<XiryuCodeRef>,
    /// Specific code reference anchored by this row (when `code_refs` is non-empty).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_ref: Option<XiryuCodeRef>,
    /// SHA-256 of the anchored target code file at ingest time (for code-only drift detection).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_code_sha256: Option<String>,
    /// Normalized SHA-256 of the anchored symbol body (comment- and whitespace-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_symbol_sha256: Option<String>,
    /// Normalized SHA-256 of the whole anchored file (comment- and whitespace-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_file_norm_sha256: Option<String>,
    /// Always `"unreviewed"` — ingesting `xiryu-diff/v1` never forges `ReviewStatus::Accepted`.
    pub review_status: String,
}

/// Parses a `xiryu-diff/v1` JSON object into [`EvidenceRecord`] rows (`kind = "xiryu"`).
pub fn parse_xiryu_diff_evidence(
    db: &CodeGraphDb,
    val: &Value,
    uri: &str,
    now: i64,
) -> Result<Vec<EvidenceRecord>> {
    let indexed_files = db.load_indexed_files()?;
    let repo_root = db.load_repo_root()?;
    let status = get_str(val, "status").unwrap_or_else(|| "UNKNOWN".to_owned());
    let old_spec_sha256 = get_str(val, "old_spec_sha256");
    let new_spec_sha256 = get_str(val, "new_spec_sha256");
    let code_refs = match val.get("code_refs") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|item| serde_json::from_value::<XiryuCodeRef>(item.clone()).ok())
            .filter(|cr| !cr.path.trim().is_empty())
            .collect(),
        _ => Vec::new(),
    };
    let witness = XiryuDiffWitness {
        schema: "xiryu-diff/v1".to_owned(),
        status: status.clone(),
        detail: get_str(val, "detail"),
        scope: get_str(val, "scope"),
        old_spec_sha256: old_spec_sha256.clone(),
        new_spec_sha256: new_spec_sha256.clone(),
        affected_actions: get_str_vec(val, "affected_actions"),
        affected_vars: get_str_vec(val, "affected_vars"),
        affected_properties: get_str_vec(val, "affected_properties"),
        code_refs: code_refs.clone(),
        matched_ref: None,
        target_code_sha256: None,
        target_symbol_sha256: None,
        target_file_norm_sha256: None,
        review_status: "unreviewed".to_owned(),
    };

    let spec_rel = new_spec_sha256
        .as_deref()
        .and_then(|sha| find_rel_by_sha(&indexed_files, sha))
        .or_else(|| {
            old_spec_sha256
                .as_deref()
                .and_then(|sha| find_rel_by_sha(&indexed_files, sha))
        });
    let spec_cell = spec_rel.map(|rel| format!("file:{rel}"));
    let raw_key = new_spec_sha256
        .as_deref()
        .or(old_spec_sha256.as_deref())
        .map(|s| &s[..s.len().min(12)])
        .unwrap_or(uri);
    let hash_key = sanitize_id_part(raw_key);
    let confidence = match status.as_str() {
        "MATCH" | "ALLOWED" => 0.85,
        "ADDED" | "REMOVED" | "CHANGED" => 0.80,
        _ => 0.30,
    };

    if code_refs.is_empty() {
        let subject_cell_id = spec_cell
            .clone()
            .unwrap_or_else(|| format!("spec:{hash_key}"));
        let witness_json = serde_json::to_string(&witness).unwrap_or_else(|_| "{}".to_owned());
        return Ok(vec![EvidenceRecord {
            evidence_id: format!("ev:xiryu-diff:{hash_key}:summary"),
            kind: XIRYU_EVIDENCE_KIND.to_owned(),
            subject_cell_id,
            target_cell_id: spec_cell,
            confidence,
            source_uri: uri.to_owned(),
            witness_json,
            recorded_at: now,
        }]);
    }

    let mut out = Vec::with_capacity(code_refs.len());
    let mut hash_cache = TargetHashCache::default();
    for (idx, cr) in code_refs.iter().enumerate() {
        let subject_cell_id = resolve_code_ref_cell(db, &indexed_files, repo_root.as_deref(), cr);
        let mut row_w = witness.clone();
        row_w.matched_ref = Some(cr.clone());
        let (file_sha, sym_sha, norm_sha) = compute_target_hashes(
            db,
            &indexed_files,
            repo_root.as_deref(),
            &subject_cell_id,
            Some(cr),
            &mut hash_cache,
        );
        row_w.target_code_sha256 = file_sha;
        row_w.target_symbol_sha256 = sym_sha;
        row_w.target_file_norm_sha256 = norm_sha;
        row_w.review_status = "unreviewed".to_owned();
        let witness_json = serde_json::to_string(&row_w).unwrap_or_else(|_| "{}".to_owned());
        out.push(EvidenceRecord {
            evidence_id: format!("ev:xiryu-diff:{hash_key}:c{idx}:{subject_cell_id}"),
            kind: XIRYU_EVIDENCE_KIND.to_owned(),
            subject_cell_id,
            target_cell_id: spec_cell.clone(),
            confidence,
            source_uri: uri.to_owned(),
            witness_json,
            recorded_at: now,
        });
    }
    Ok(out)
}

/// Detects asymmetric contract drift in both directions for `diff-impact`.
#[allow(clippy::too_many_arguments)]
pub fn collect_xiryu_contract_drift_obstructions(
    db: &CodeGraphDb,
    space_id: &Id,
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    repo_root: Option<&str>,
    records: &[EvidenceRecord],
    _covered_cells: &BTreeSet<String>,
    spec_cells: &BTreeSet<String>,
    target_ids: &[String],
    prov: &Provenance,
) -> Result<Vec<Obstruction>> {
    let target_set: BTreeSet<&str> = target_ids.iter().map(String::as_str).collect();
    let mut target_files = BTreeSet::new();
    for tid in target_ids {
        if let Ok(Some(p)) = db.load_payload_meta(tid) {
            target_files.insert(format!("file:{}", p.rel_path));
        } else if tid.starts_with("file:") {
            target_files.insert(tid.clone());
        }
    }
    let indexed_shas: BTreeMap<&str, &str> = indexed_files
        .iter()
        .map(|(rel, rec)| (rec.sha256.as_str(), rel.as_str()))
        .collect();

    let mut diff_witnesses: Vec<XiryuDiffWitness> = Vec::new();
    let mut seen_diff_keys = BTreeSet::new();
    let mut fresh_diff_cells = BTreeSet::new();
    let mut fresh_diff_spec_files = BTreeSet::new();
    let mut code_fresh_verified_cells = BTreeSet::new();
    let mut code_stale_cells = BTreeSet::new();
    let mut code_ref_linked_cells = BTreeSet::new();
    let mut missing_stale = BTreeMap::new();
    let mut context_changed = BTreeMap::new();
    let mut hash_cache = TargetHashCache::default();

    let mut eval_ref = |cid: &str,
                        mref: Option<&XiryuCodeRef>,
                        fsha: Option<&str>,
                        ssha: Option<&str>,
                        nsha: Option<&str>|
     -> CodeFreshness {
        let Some(cr) = mref else {
            return CodeFreshness::Fresh;
        };
        code_ref_linked_cells.insert(cid.to_owned());
        let fr = target_code_freshness(
            db,
            indexed_files,
            repo_root,
            cid,
            Some(cr),
            fsha,
            ssha,
            nsha,
            &mut hash_cache,
        );
        if fr != CodeFreshness::Fresh {
            let rel = target_code_rel_path(db, indexed_files, repo_root, cid, Some(cr));
            if fr == CodeFreshness::Stale {
                code_stale_cells.insert(cid.to_owned());
                if let Some(r) = rel {
                    missing_stale.entry(cid.to_owned()).or_insert(r);
                }
            } else if let Some(r) = rel {
                context_changed.entry(cid.to_owned()).or_insert(r);
            }
        }
        fr
    };

    for rec in records {
        if let Ok(dw) = serde_json::from_str::<XiryuDiffWitness>(&rec.witness_json) {
            if dw.schema == "xiryu-diff/v1" {
                let spec_fresh = dw
                    .new_spec_sha256
                    .as_deref()
                    .and_then(|sha| indexed_shas.get(sha).copied());
                let freshness = eval_ref(
                    &rec.subject_cell_id,
                    dw.matched_ref.as_ref(),
                    dw.target_code_sha256.as_deref(),
                    dw.target_symbol_sha256.as_deref(),
                    dw.target_file_norm_sha256.as_deref(),
                );
                if let Some(rel) = spec_fresh {
                    fresh_diff_spec_files.insert(rel.to_owned());
                    if freshness == CodeFreshness::Fresh {
                        fresh_diff_cells.insert(rec.subject_cell_id.clone());
                    }
                }
                let key = (
                    dw.old_spec_sha256.clone(),
                    dw.new_spec_sha256.clone(),
                    dw.status.clone(),
                );
                if seen_diff_keys.insert(key) {
                    diff_witnesses.push(dw);
                }
                continue;
            }
        }
        if let Ok(ew) = serde_json::from_str::<XiryuWitness>(&rec.witness_json) {
            let freshness = eval_ref(
                &rec.subject_cell_id,
                ew.matched_ref.as_ref(),
                ew.target_code_sha256.as_deref(),
                ew.target_symbol_sha256.as_deref(),
                ew.target_file_norm_sha256.as_deref(),
            );
            if ew.status == "VERIFIED"
                && matches!(ew.scope_kind.as_str(), "unbounded_proof" | "bounded_check")
                && check_stale(indexed_files, repo_root, rec, &ew).is_none()
                && freshness == CodeFreshness::Fresh
            {
                code_fresh_verified_cells.insert(rec.subject_cell_id.clone());
            }
        }
    }

    let mut obstructions = Vec::new();
    let mut seen_spec_only = BTreeSet::new();
    let ctx_code = Id::new("context:code")?;

    // Direction A: spec diff affected actions/vars/properties whose linked code was NOT modified.
    let spec_edges = if diff_witnesses.is_empty() {
        Vec::new()
    } else {
        db.load_typed_edges_by_types(&["corresponds_to"])?
    };

    for dw in &diff_witnesses {
        if dw.affected_actions.is_empty()
            && dw.affected_vars.is_empty()
            && dw.affected_properties.is_empty()
        {
            continue;
        }
        let severity = if dw.status == "ALLOWED" {
            Severity::Medium
        } else {
            Severity::High
        };
        let mut matched_any_ref = false;
        for cr in &dw.code_refs {
            if !code_ref_is_affected(cr, dw) {
                continue;
            }
            matched_any_ref = true;
            let cell_id = resolve_code_ref_cell(db, indexed_files, repo_root, cr);
            if is_target_hit(&cell_id, &target_set, &target_files)
                || !seen_spec_only.insert(cell_id.clone())
            {
                continue;
            }
            let decl = cr
                .decl
                .as_deref()
                .or(cr.id.as_deref())
                .or(cr.symbol.as_deref())
                .unwrap_or("contract");
            let label = cell_label(db, &cell_id);
            let summary = format!(
                "Asymmetric contract drift (spec changed, code untouched): xiryu-diff `{}` affected `{}` (`{decl}`) linked to `{label}`, which is not in diff targets",
                dw.status, cr.role
            );
            obstructions.push(build_drift_obstruction(
                space_id,
                "spec_only",
                &cell_id,
                summary,
                severity,
                ctx_code.clone(),
                prov.clone(),
            )?);
        }

        // Fallback via `corresponds_to` links from the diffed spec file.
        if !matched_any_ref || dw.code_refs.is_empty() {
            let spec_rel = dw
                .new_spec_sha256
                .as_deref()
                .and_then(|s| indexed_shas.get(s).copied())
                .or_else(|| {
                    dw.old_spec_sha256
                        .as_deref()
                        .and_then(|s| indexed_shas.get(s).copied())
                });
            if let Some(rel) = spec_rel {
                let all_names: Vec<&str> = dw
                    .affected_actions
                    .iter()
                    .chain(dw.affected_vars.iter())
                    .chain(dw.affected_properties.iter())
                    .map(String::as_str)
                    .collect();
                let prefix = format!("{rel}:");
                for (from_id, to_id, _, _) in &spec_edges {
                    if !spec_cells.contains(from_id) {
                        continue;
                    }
                    let from_in_spec = from_id.starts_with(&prefix)
                        || db
                            .load_payload_meta(from_id)
                            .ok()
                            .flatten()
                            .is_some_and(|p| p.rel_path == rel);
                    if !from_in_spec {
                        continue;
                    }
                    let from_label = cell_label(db, from_id);
                    let name_hit = dw.code_refs.is_empty()
                        || all_names
                            .iter()
                            .any(|n| from_id.contains(n) || from_label.contains(n));
                    if !name_hit
                        || is_target_hit(to_id, &target_set, &target_files)
                        || !seen_spec_only.insert(to_id.clone())
                    {
                        continue;
                    }
                    let target_label = cell_label(db, to_id);
                    let summary = format!(
                        "Asymmetric contract drift (spec changed, code untouched): xiryu-diff `{}` on `{rel}` corresponds_to `{target_label}`, which is not in diff targets",
                        dw.status
                    );
                    obstructions.push(build_drift_obstruction(
                        space_id,
                        "spec_only",
                        to_id,
                        summary,
                        severity,
                        ctx_code.clone(),
                        prov.clone(),
                    )?);
                }
            }
        }
    }

    // Direction B: contract-linked code changed without fresh `new_spec_sha256` diff or VERIFIED evidence.
    let mut eff_cache: HashMap<String, Option<String>> = HashMap::new();
    for tid in target_ids {
        if spec_cells.contains(tid) {
            continue;
        }
        let payload = db.load_payload_meta(tid).ok().flatten();
        if payload.as_ref().is_some_and(|p| p.is_test) {
            continue;
        }
        let file_cell = payload.as_ref().map(|p| format!("file:{}", p.rel_path));
        let spec_links: Vec<String> = db
            .load_typed_incoming(tid, &["corresponds_to"])?
            .into_iter()
            .filter(|(_, _, _, _, _, _, _, _, ctx)| ctx == "context:spec")
            .filter_map(|(_, _, _, _, rel_path, _, _, _, _)| rel_path)
            .collect();
        let is_linked = !spec_links.is_empty()
            || code_ref_linked_cells.contains(tid)
            || file_cell
                .as_deref()
                .is_some_and(|fc| code_ref_linked_cells.contains(fc));
        if !is_linked {
            continue;
        }
        let sym_self_context_only =
            !code_stale_cells.contains(tid) && context_changed.contains_key(tid);
        let target_code_stale = code_stale_cells.contains(tid)
            || (!sym_self_context_only
                && file_cell
                    .as_deref()
                    .is_some_and(|fc| code_stale_cells.contains(fc)));
        if !target_code_stale
            && (context_changed.contains_key(tid)
                || file_cell
                    .as_deref()
                    .is_some_and(|fc| context_changed.contains_key(fc)))
        {
            continue;
        }
        let has_fresh_evidence = code_fresh_verified_cells.contains(tid)
            || file_cell
                .as_deref()
                .is_some_and(|fc| code_fresh_verified_cells.contains(fc));
        let has_fresh_diff = fresh_diff_cells.contains(tid)
            || file_cell
                .as_deref()
                .is_some_and(|fc| fresh_diff_cells.contains(fc))
            || (!target_code_stale
                && spec_links
                    .iter()
                    .any(|rel| fresh_diff_spec_files.contains(rel)));
        if has_fresh_evidence || has_fresh_diff {
            continue;
        }
        let eff_bits = infer_io_db_effect_bits_cached(db, tid, repo_root, &mut eff_cache);
        let severity = if eff_bits != 0 {
            Severity::High
        } else {
            Severity::Medium
        };
        let label = payload
            .as_ref()
            .map_or(tid.as_str(), |p| p.qualified_name.as_str());
        let summary = if target_code_stale {
            format!(
                "Asymmetric contract drift (code changed since last xiryu evidence ingest): `{label}` changed while recorded `target_code_sha256` no longer matches current source"
            )
        } else {
            format!(
                "Asymmetric contract drift (code changed, no fresh contract proof): `{label}` has `code_refs`/`corresponds_to` link but no matching `new_spec_sha256` `xiryu-diff/v1` or non-stale VERIFIED evidence"
            )
        };
        obstructions.push(build_drift_obstruction(
            space_id,
            "code_only",
            tid,
            summary,
            severity,
            ctx_code.clone(),
            prov.clone(),
        )?);
    }

    push_context_changed_obstructions(
        space_id,
        &context_changed,
        &target_set,
        &target_files,
        &code_stale_cells,
        &code_fresh_verified_cells,
        &fresh_diff_cells,
        &ctx_code,
        prov,
        &mut obstructions,
    )?;
    push_missing_stale_symbol_obstructions(
        db,
        indexed_files,
        repo_root,
        space_id,
        &missing_stale,
        &target_set,
        &target_files,
        &ctx_code,
        prov,
        &mut obstructions,
    )?;
    Ok(obstructions)
}

fn code_ref_is_affected(cr: &XiryuCodeRef, dw: &XiryuDiffWitness) -> bool {
    let decl = cr.decl.as_deref();
    let id = cr.id.as_deref();
    match cr.role.as_str() {
        "action" | "trans" => decl.is_some_and(|d| dw.affected_actions.iter().any(|a| a == d)),
        "var" | "state" | "flag" | "int" => {
            decl.is_some_and(|d| dw.affected_vars.iter().any(|v| v == d))
        }
        "invariant" | "property" => {
            id.is_some_and(|i| dw.affected_properties.iter().any(|p| p == i))
                || decl.is_some_and(|d| dw.affected_properties.iter().any(|p| p == d))
        }
        _ => {
            decl.is_some_and(|d| {
                dw.affected_actions.iter().any(|a| a == d)
                    || dw.affected_vars.iter().any(|v| v == d)
                    || dw.affected_properties.iter().any(|p| p == d)
            }) || id.is_some_and(|i| dw.affected_properties.iter().any(|p| p == i))
        }
    }
}

fn is_target_hit(
    cell_id: &str,
    target_set: &BTreeSet<&str>,
    target_files: &BTreeSet<String>,
) -> bool {
    target_set.contains(cell_id) || target_files.contains(cell_id)
}

pub(crate) fn build_drift_obstruction(
    space_id: &Id,
    direction: &str,
    cell_id: &str,
    summary: String,
    severity: Severity,
    ctx_code: Id,
    prov: Provenance,
) -> Result<Obstruction> {
    let obs_id = Id::new(format!(
        "obs:xiryu:drift:{direction}:{}",
        sanitize_id_part(cell_id)
    ))?;
    Ok(Obstruction::new(
        obs_id,
        space_id.clone(),
        ObstructionType::custom("asymmetric_contract_drift")?,
        ObstructionExplanation::new(summary)?,
        severity,
        prov,
    )
    .with_location_context(ctx_code)
    .with_required_resolution(RequiredResolution::new(
        "Update the counterpart code or spec, re-run `xiryu diff --json` / `xiryu check --json --evidence`, and re-ingest with `--format xiryu`.",
    )?))
}

fn find_rel_by_sha(
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    sha: &str,
) -> Option<String> {
    indexed_files
        .iter()
        .find(|(_, rec)| rec.sha256 == sha)
        .map(|(rel, _)| rel.clone())
}

fn cell_label(db: &CodeGraphDb, cell_id: &str) -> String {
    db.load_payload_meta(cell_id)
        .ok()
        .flatten()
        .map(|p| p.qualified_name)
        .unwrap_or_else(|| cell_id.to_owned())
}

fn get_str(val: &Value, key: &str) -> Option<String> {
    val.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// Flags unmodeled production callers of core symbols referenced by `xiryu` `code_refs`.
pub(crate) fn collect_unmodeled_caller_entry_obstructions(
    db: &CodeGraphDb,
    space_id: &Id,
    records: &[EvidenceRecord],
    prov: &Provenance,
) -> Result<Vec<Obstruction>> {
    let mut modeled_cells = BTreeSet::new();
    for rec in records {
        let has_ref = serde_json::from_str::<XiryuWitness>(&rec.witness_json)
            .is_ok_and(|w| w.matched_ref.is_some())
            || serde_json::from_str::<XiryuDiffWitness>(&rec.witness_json)
                .is_ok_and(|dw| dw.matched_ref.is_some());
        if has_ref {
            modeled_cells.insert(rec.subject_cell_id.clone());
        }
    }
    if modeled_cells.is_empty() {
        return Ok(Vec::new());
    }
    let ctx_code = Id::new("context:code")?;
    let mut seen_callers = BTreeSet::new();
    let mut obstructions = Vec::new();
    for target_id in &modeled_cells {
        let prod_callers: BTreeMap<String, String> = db
            .load_typed_incoming(target_id, &["calls"])?
            .into_iter()
            .filter(|(_, _, _, _, _, _, _, is_test, ctx)| !*is_test && ctx != "context:spec")
            .map(|(caller_id, _, label, _, _, _, _, _, _)| (caller_id, label))
            .collect();
        if prod_callers.len() < 2 || !prod_callers.keys().any(|c| modeled_cells.contains(c)) {
            continue;
        }
        let target_label = cell_label(db, target_id);
        for (caller_id, caller_label) in prod_callers {
            if modeled_cells.contains(&caller_id) || !seen_callers.insert(caller_id.clone()) {
                continue;
            }
            let has_spec_link = db
                .load_typed_incoming(&caller_id, &["corresponds_to"])?
                .into_iter()
                .any(|(_, _, _, _, _, _, _, _, ctx)| ctx == "context:spec");
            if has_spec_link {
                continue;
            }
            let summary = format!(
                "Unmodeled caller entry `{caller_label}` calls modeled core symbol `{target_label}`, which already has modeled caller entry point(s)"
            );
            obstructions.push(
                Obstruction::new(
                    Id::new(format!(
                        "obs:xiryu:unmodeled_caller:{}",
                        sanitize_id_part(&caller_id)
                    ))?,
                    space_id.clone(),
                    ObstructionType::custom("unmodeled_caller_entry")?,
                    ObstructionExplanation::new(summary)?,
                    Severity::High,
                    prov.clone(),
                )
                .with_location_context(ctx_code.clone())
                .with_required_resolution(RequiredResolution::new(
                    "Model this caller entry in a xiryu spec (`#: src: ...`), add a `corresponds_to` link, or route it through the canonical modeled path.",
                )?),
            );
        }
    }
    Ok(obstructions)
}

fn get_str_vec(val: &Value, key: &str) -> Vec<String> {
    val.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

//! Per-symbol assurance heatmap computed from persisted `evidence_records`
//! and materialized `hg_mat_reach` (`codegraphen:test_reach`) without forging `ReviewStatus::Accepted`.

use crate::error::Result;
use crate::model::{EvidenceRecord, EvidenceSummaryReport};
use crate::storage::{CodeGraphDb, IndexedFileRecord};
use crate::sync::CODE_SPACE_ID;
use crate::xiryu::{check_stale, resolve_spec_rel_path, XiryuWitness};
use crate::xiryu_contract::{target_code_freshness, CodeFreshness, TargetHashCache};
use higher_graphen_core::{Confidence, Id};
use higher_graphen_evidence::ledger::{
    evaluate_assurance, AssuranceEvalConfig, AssuranceSubject, AssuranceTier as HgAssuranceTier,
    EvidenceVerdict, FreshnessState, LedgerEvidenceRecord, VerificationScope, Watermark,
};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const MAX_HEATMAP_ENTRIES: usize = 10;

/// Strict total order of per-symbol verification assurance.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssuranceTier {
    /// No fresh proof, dynamic hit, or reaching unit test observed.
    Unverified,
    /// Reached by at least one test in materialized `hg_mat_reach` (`codegraphen:test_reach`).
    UnitTested,
    /// Observed by fresh dynamic coverage (`lcov`/`coverage` with `hits > 0`) or execution `trace`.
    Executed,
    /// Backed by fresh non-violated `xiryu` `bounded_check` evidence.
    BoundedCheck,
    /// Backed by fresh non-violated `xiryu` `unbounded_proof` evidence.
    UnboundedProof,
}

impl AssuranceTier {
    /// Stable snake_case label for text and JSON output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unverified => "unverified",
            Self::UnitTested => "unit_tested",
            Self::Executed => "executed",
            Self::BoundedCheck => "bounded_check",
            Self::UnboundedProof => "unbounded_proof",
        }
    }

    fn from_hg(tier: HgAssuranceTier) -> Self {
        match tier {
            HgAssuranceTier::Unverified => Self::Unverified,
            HgAssuranceTier::StaticTested => Self::UnitTested,
            HgAssuranceTier::Executed => Self::Executed,
            HgAssuranceTier::BoundedCheck => Self::BoundedCheck,
            HgAssuranceTier::UnboundedProof => Self::UnboundedProof,
        }
    }
}

/// Compact per-tier counts across production callable symbols (`context:code`).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct AssuranceCounts {
    /// Total non-test, non-unresolved production callable symbols checked.
    pub total_symbols: usize,
    /// Symbols with fresh non-violated `unbounded_proof` evidence.
    pub unbounded_proof: usize,
    /// Symbols with fresh non-violated `bounded_check` evidence.
    pub bounded_check: usize,
    /// Symbols observed by fresh dynamic execution (`lcov`, `coverage`, `trace`).
    pub executed: usize,
    /// Symbols reached by at least one test via `hg_mat_reach` (`codegraphen:test_reach`).
    pub unit_tested: usize,
    /// Symbols with no valid proof, dynamic hit, or reaching unit test.
    pub unverified: usize,
    /// Symbols whose `xiryu` proof record was stale (excluded from proof tiers).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub stale_proofs: usize,
    /// Symbols with a non-stale `xiryu` `VIOLATION` record (blocked from proof tiers).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub violated_proofs: usize,
}

impl AssuranceCounts {
    /// Renders one compact line suitable for CLI and MCP summaries.
    #[must_use]
    pub fn compact_line(&self) -> String {
        let mut line = format!(
            "assurance: unbounded_proof={} bounded_check={} executed={} unit_tested={} unverified={} (total={})",
            self.unbounded_proof,
            self.bounded_check,
            self.executed,
            self.unit_tested,
            self.unverified,
            self.total_symbols
        );
        if self.stale_proofs > 0 || self.violated_proofs > 0 {
            line.push_str(&format!(
                " | stale_proofs={} violated_proofs={}",
                self.stale_proofs, self.violated_proofs
            ));
        }
        line
    }
}

/// Per-symbol assurance entry returned by the heatmap computation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SymbolAssurance {
    /// Symbol cell ID.
    pub cell_id: String,
    /// Display symbol label.
    pub label: String,
    /// Repository-relative source path.
    pub rel_path: String,
    /// Highest valid assurance tier after staleness and violation gates.
    pub tier: AssuranceTier,
    /// Distinct evidence kinds observed for this symbol.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_kinds: Vec<String>,
    /// True when a proof record targeting this symbol was stale and excluded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale_proof: bool,
    /// True when a non-stale `VIOLATION` record targeted this symbol.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub violated_proof: bool,
}

/// Compact assurance summary surfaced inside `evidence --action summary`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct AssuranceSummary {
    /// Tier counts across all production callable symbols.
    pub counts: AssuranceCounts,
    /// Highest-risk symbols needing attention (violated, stale, or lowest tier).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attention: Vec<SymbolAssurance>,
    /// Top symbols with fresh proof or dynamic verification backing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified: Vec<SymbolAssurance>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Computes the full per-symbol assurance heatmap over production callables.
pub fn compute_assurance_heatmap(
    db: &CodeGraphDb,
) -> Result<(AssuranceCounts, Vec<SymbolAssurance>)> {
    let conn = db.space_store().connection();
    let Some(sp_pk): Option<i64> = conn
        .query_row(
            "SELECT space_pk FROM hg_spaces WHERE space_id = ?1",
            params![CODE_SPACE_ID],
            |r| r.get(0),
        )
        .ok()
    else {
        return Ok((AssuranceCounts::default(), Vec::new()));
    };

    let callables = load_prod_callables(conn, sp_pk)?;
    let space_id = Id::new(CODE_SPACE_ID)?;
    let tested_ids = db
        .space_store()
        .list_materialized_reach_targets(&space_id, crate::storage::TEST_REACH_VIEW_ID)?;
    let records = load_all_evidence_records(conn)?;

    let needs_files = records
        .iter()
        .any(|r| matches!(r.kind.as_str(), "xiryu" | "coverage" | "lcov" | "trace"));
    let (indexed_files, repo_root) = if needs_files {
        (db.load_indexed_files()?, db.load_repo_root()?)
    } else {
        (BTreeMap::new(), None)
    };
    let mut hash_cache = TargetHashCache::default();
    let mut subject_specs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut ledger_records = Vec::with_capacity(records.len());
    for rec in &records {
        append_ledger_records(
            db,
            &space_id,
            &indexed_files,
            repo_root.as_deref(),
            rec,
            &mut hash_cache,
            &mut subject_specs,
            &mut ledger_records,
        );
    }

    let subjects: Vec<AssuranceSubject> = callables
        .iter()
        .filter_map(|(_cell_pk, cell_id, label, rel_path)| {
            let cid = Id::new(cell_id).ok()?;
            let mut scope_ids = Vec::new();
            if !rel_path.is_empty() {
                if let Ok(fid) = Id::new(format!("file:{rel_path}")) {
                    scope_ids.push(fid);
                }
            }
            if let Some(specs) = subject_specs.get(cell_id) {
                for sr in specs {
                    if let Ok(sid) = Id::new(format!("spec:{sr}")) {
                        scope_ids.push(sid);
                    }
                }
            }
            Some(AssuranceSubject {
                static_tested: tested_ids.contains(&cid),
                cell_id: cid,
                label: label.clone(),
                scope_ids,
            })
        })
        .collect();
    let rel_paths: BTreeMap<String, String> = callables
        .into_iter()
        .map(|(_, cid, _, rp)| (cid, rp))
        .collect();
    let current_digests = BTreeMap::from([
        ("required".to_owned(), "ok".to_owned()),
        ("file_ctx".to_owned(), "ok".to_owned()),
    ]);
    let report = evaluate_assurance(
        &subjects,
        &ledger_records,
        &current_digests,
        &AssuranceEvalConfig::default(),
    );

    let counts = AssuranceCounts {
        total_symbols: report.counts.total_subjects,
        unbounded_proof: report.counts.unbounded_proof,
        bounded_check: report.counts.bounded_check,
        executed: report.counts.executed,
        unit_tested: report.counts.static_tested,
        unverified: report.counts.unverified,
        stale_proofs: report.counts.stale_proofs,
        violated_proofs: report.counts.violated_proofs,
    };
    let entries = report
        .entries
        .into_iter()
        .map(|e| {
            let cid = e.cell_id.as_str().to_owned();
            let rel_path = rel_paths.get(&cid).cloned().unwrap_or_default();
            SymbolAssurance {
                cell_id: cid,
                label: e.label,
                rel_path,
                tier: AssuranceTier::from_hg(e.tier),
                evidence_kinds: e.evidence_kinds,
                stale_proof: e.stale_proof,
                violated_proof: e.violated_proof,
            }
        })
        .collect();
    Ok((counts, entries))
}

/// Computes a bounded [`AssuranceSummary`] for `evidence --action summary`.
pub fn compute_assurance_summary(db: &CodeGraphDb, limit: usize) -> Result<AssuranceSummary> {
    let has_evidence = db.count_evidence_records()? > 0;
    let (counts, entries) = compute_assurance_heatmap(db)?;
    if !has_evidence {
        return Ok(AssuranceSummary {
            counts,
            attention: Vec::new(),
            verified: Vec::new(),
        });
    }
    let cap = limit.clamp(1, MAX_HEATMAP_ENTRIES);

    let mut attention: Vec<SymbolAssurance> = entries
        .iter()
        .filter(|e| e.violated_proof || e.stale_proof || e.tier < AssuranceTier::BoundedCheck)
        .cloned()
        .collect();
    attention.sort_by(|a, b| {
        b.violated_proof
            .cmp(&a.violated_proof)
            .then_with(|| b.stale_proof.cmp(&a.stale_proof))
            .then_with(|| a.tier.cmp(&b.tier))
            .then_with(|| a.cell_id.cmp(&b.cell_id))
    });
    attention.truncate(cap);

    let mut verified: Vec<SymbolAssurance> = entries
        .into_iter()
        .filter(|e| !e.violated_proof && !e.stale_proof && e.tier >= AssuranceTier::Executed)
        .collect();
    verified.sort_by(|a, b| b.tier.cmp(&a.tier).then_with(|| a.cell_id.cmp(&b.cell_id)));
    verified.truncate(cap);

    Ok(AssuranceSummary {
        counts,
        attention,
        verified,
    })
}

/// Builds an [`EvidenceSummaryReport`], attaching the assurance heatmap on `summary`.
pub(crate) fn build_evidence_summary(
    db: &CodeGraphDb,
    action: &str,
    count: usize,
    limit: usize,
    promoted_edges: usize,
    cleared_possible_edges: usize,
) -> Result<EvidenceSummaryReport> {
    let records = load_all_evidence_records(db.space_store().connection())?;
    let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
    let mut syms = BTreeSet::new();
    let mut hotspots = Vec::new();
    let hotspot_cap = limit.max(5);
    for rec in records {
        *by_kind.entry(rec.kind.clone()).or_insert(0) += 1;
        syms.insert(rec.subject_cell_id.clone());
        if hotspots.len() < hotspot_cap {
            let label = db
                .load_hop_node_meta(&rec.subject_cell_id, 0, "ev".into())
                .map(|n| n.label)
                .unwrap_or(rec.subject_cell_id);
            hotspots.push(format!(
                "[{}] {label} (conf={:.2})",
                rec.kind, rec.confidence
            ));
        }
    }
    let assurance = if action == "summary" {
        Some(compute_assurance_summary(db, limit)?)
    } else {
        None
    };
    Ok(EvidenceSummaryReport {
        action: action.to_owned(),
        record_count: count,
        distinct_symbols: syms.len(),
        by_kind,
        hotspots,
        promoted_edges,
        cleared_possible_edges,
        assurance,
    })
}

/// Returns compact assurance counts for `audit` ONLY when `evidence_records` is non-empty,
/// avoiding overhead and output bloat on non-evidence repositories.
pub fn compute_audit_assurance(db: &CodeGraphDb) -> Result<Option<AssuranceCounts>> {
    if db.count_evidence_records()? == 0 {
        return Ok(None);
    }
    let (counts, _) = compute_assurance_heatmap(db)?;
    Ok(Some(counts))
}

fn load_prod_callables(
    conn: &rusqlite::Connection,
    sp_pk: i64,
) -> Result<Vec<(i64, String, String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT c.cell_pk, c.cell_id, COALESCE(c.label, c.cell_id), COALESCE(p.rel_path, '')
         FROM hg_cells c
         LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
         LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
         WHERE c.space_pk = ?1
           AND c.cell_type IN ('code.function', 'code.method')
           AND COALESCE(u.uri, '') != 'codegraphen://unresolved'
           AND COALESCE(p.is_test, 0) = 0
           AND NOT EXISTS (
               SELECT 1 FROM hg_cell_contexts cc
               WHERE cc.cell_pk = c.cell_pk AND cc.context_id IN ('context:test', 'context:spec')
           )
         ORDER BY c.cell_id",
    )?;
    let rows = stmt.query_map(params![sp_pk], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

fn load_all_evidence_records(conn: &rusqlite::Connection) -> Result<Vec<EvidenceRecord>> {
    let mut stmt = conn.prepare(
        "SELECT evidence_id, kind, subject_cell_id, target_cell_id, confidence, source_uri, witness_json, recorded_at
         FROM evidence_records
         ORDER BY evidence_id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(EvidenceRecord {
            evidence_id: r.get(0)?,
            kind: r.get(1)?,
            subject_cell_id: r.get(2)?,
            target_cell_id: r.get(3)?,
            confidence: r.get(4)?,
            source_uri: r.get(5)?,
            witness_json: r.get(6)?,
            recorded_at: r.get(7)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

#[allow(clippy::too_many_arguments)]
fn push_ledger(
    out: &mut Vec<LedgerEvidenceRecord>,
    space_id: &Id,
    rec: &EvidenceRecord,
    target: (&str, &str),
    outcome: (EvidenceVerdict, VerificationScope),
    conf: Confidence,
    freshness: FreshnessState,
    obs_count: Option<u64>,
    prop_scopes: Vec<Id>,
) {
    let source_uri = if rec.source_uri.trim().is_empty() {
        "codegraphen://evidence"
    } else {
        rec.source_uri.as_str()
    };
    let Ok(subj) = Id::new(target.1) else {
        return;
    };
    let Ok(watermarks) = (match freshness {
        FreshnessState::Stale => Watermark::new("required", "stale").map(|r| vec![r]),
        FreshnessState::Fresh => Watermark::new("required", "ok")
            .and_then(|r| Watermark::context_hint("file_ctx", "ok").map(|c| vec![r, c])),
        FreshnessState::ContextChanged => Watermark::new("required", "ok")
            .and_then(|r| Watermark::context_hint("file_ctx", "changed").map(|c| vec![r, c])),
    }) else {
        return;
    };
    if let Ok(mut lr) = LedgerEvidenceRecord::unreviewed(
        target.0,
        space_id.clone(),
        &rec.kind,
        subj,
        outcome.0,
        outcome.1,
        conf,
        source_uri,
        rec.recorded_at,
    ) {
        lr = lr
            .with_watermarks(watermarks)
            .with_propagation_scopes(prop_scopes);
        if let Some(n) = obs_count {
            lr = lr.with_observation_count(n);
        }
        out.push(lr);
    }
}

#[allow(clippy::too_many_arguments)]
fn append_ledger_records(
    db: &CodeGraphDb,
    space_id: &Id,
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    repo_root: Option<&str>,
    rec: &EvidenceRecord,
    hash_cache: &mut TargetHashCache,
    subject_specs: &mut BTreeMap<String, BTreeSet<String>>,
    out: &mut Vec<LedgerEvidenceRecord>,
) {
    let Ok(conf) = Confidence::new(rec.confidence.clamp(0.0, 1.0)) else {
        return;
    };
    if rec.kind == "xiryu" {
        let Ok(w) = serde_json::from_str::<XiryuWitness>(&rec.witness_json) else {
            return;
        };
        if w.schema == "xiryu-diff/v1" {
            return;
        }
        let freshness = xiryu_record_freshness(db, indexed_files, repo_root, rec, &w, hash_cache);
        let mut prop_scopes = Vec::new();
        if let Some(sr) = resolve_spec_rel_path(indexed_files, repo_root, rec, &w) {
            subject_specs
                .entry(rec.subject_cell_id.clone())
                .or_default()
                .insert(sr.clone());
            if let Ok(sid) = Id::new(format!("spec:{sr}")) {
                prop_scopes.push(sid);
            }
        }
        let outcome = match (w.status.as_str(), w.scope_kind.as_str()) {
            ("VIOLATION", _) => (EvidenceVerdict::Violated, VerificationScope::Unspecified),
            ("VERIFIED", "unbounded_proof") => {
                (EvidenceVerdict::Verified, VerificationScope::UnboundedProof)
            }
            ("VERIFIED", "bounded_check") => {
                (EvidenceVerdict::Verified, VerificationScope::BoundedCheck)
            }
            _ => return,
        };
        push_ledger(
            out,
            space_id,
            rec,
            (&rec.evidence_id, &rec.subject_cell_id),
            outcome,
            conf,
            freshness,
            None,
            prop_scopes,
        );
    } else if rec.kind == "trace" {
        for (i, cid) in crate::dynamic_evidence::fresh_trace_cells(
            db,
            indexed_files,
            repo_root,
            rec,
            hash_cache,
        )
        .into_iter()
        .enumerate()
        {
            let ev_id = format!("{}#{i}", rec.evidence_id);
            let outcome = (EvidenceVerdict::Observed, VerificationScope::ExecutionTrace);
            push_ledger(
                out,
                space_id,
                rec,
                (&ev_id, &cid),
                outcome,
                conf,
                FreshnessState::Fresh,
                Some(1),
                Vec::new(),
            );
        }
    } else if matches!(rec.kind.as_str(), "coverage" | "lcov") {
        let parsed = serde_json::from_str::<Value>(&rec.witness_json).ok();
        let hits = parsed
            .as_ref()
            .and_then(|v| v.get("hits").and_then(Value::as_u64))
            .unwrap_or(u64::from(rec.confidence > 0.0));
        let exp = parsed
            .as_ref()
            .and_then(|v| v.get("target_code_sha256").and_then(Value::as_str));
        let fresh = crate::dynamic_evidence::cell_sha_matches(
            db,
            indexed_files,
            repo_root,
            &rec.subject_cell_id,
            exp,
            hash_cache,
        );
        let state = if fresh {
            FreshnessState::Fresh
        } else {
            FreshnessState::Stale
        };
        let outcome = (
            EvidenceVerdict::Observed,
            VerificationScope::CoverageSnapshot,
        );
        push_ledger(
            out,
            space_id,
            rec,
            (&rec.evidence_id, &rec.subject_cell_id),
            outcome,
            conf,
            state,
            Some(hits),
            Vec::new(),
        );
    }
}

fn xiryu_record_freshness(
    db: &CodeGraphDb,
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    repo_root: Option<&str>,
    rec: &EvidenceRecord,
    witness: &XiryuWitness,
    hash_cache: &mut TargetHashCache,
) -> FreshnessState {
    if check_stale(indexed_files, repo_root, rec, witness).is_some() {
        return FreshnessState::Stale;
    }
    if let Some(expected_spec_sha) = witness.spec_sha256.as_deref() {
        let Some(rel) = resolve_spec_rel_path(indexed_files, repo_root, rec, witness) else {
            return FreshnessState::Stale;
        };
        if hash_cache
            .file_sha256(indexed_files, repo_root, &rel)
            .as_deref()
            != Some(expected_spec_sha)
        {
            return FreshnessState::Stale;
        }
    }
    if witness.matched_ref.is_some()
        || witness.target_code_sha256.is_some()
        || witness.target_symbol_sha256.is_some()
    {
        return match target_code_freshness(
            db,
            indexed_files,
            repo_root,
            &rec.subject_cell_id,
            witness.matched_ref.as_ref(),
            witness.target_code_sha256.as_deref(),
            witness.target_symbol_sha256.as_deref(),
            witness.target_file_norm_sha256.as_deref(),
            hash_cache,
        ) {
            CodeFreshness::Fresh => FreshnessState::Fresh,
            CodeFreshness::SymbolFreshFileChanged => FreshnessState::ContextChanged,
            CodeFreshness::Stale => FreshnessState::Stale,
        };
    }
    FreshnessState::Fresh
}

/// Builds `ReviewStatus::Unreviewed` completion candidates for custom `xiryu` obstructions.
pub fn build_xiryu_completion_candidates(
    space_id: &higher_graphen_core::Id,
    obstructions: &[higher_graphen_reasoning::obstruction::Obstruction],
) -> Result<Vec<higher_graphen_reasoning::completion::CompletionCandidate>> {
    use higher_graphen_core::Id;
    use higher_graphen_reasoning::completion::{
        CompletionCandidate, MissingType, SuggestedStructure,
    };
    use higher_graphen_reasoning::obstruction::ObstructionType;

    let mut out = Vec::new();
    for obs in obstructions {
        let ObstructionType::Custom(ref kind) = obs.obstruction_type else {
            continue;
        };
        let (missing_type, structure_type, action) = match kind.as_str() {
            "unmodeled_code_boundary" => (
                MissingType::Morphism,
                "corresponds_to_or_evidence",
                "Link a spec/DSFL or ingest fresh xiryu evidence",
            ),
            "stale_verification_evidence" => (
                MissingType::Context,
                "fresh_xiryu_evidence",
                "Re-run xiryu check --json --evidence and re-ingest",
            ),
            "verification_violation" => (
                MissingType::Cell,
                "violation_fix_and_reverify",
                "Inspect counterexample and fix spec or code",
            ),
            "asymmetric_contract_drift" => (
                MissingType::Morphism,
                "contract_alignment_and_reverify",
                "Align code and spec changes and re-run xiryu diff/check",
            ),
            "unmodeled_caller_entry" => (
                MissingType::Morphism,
                "caller_entry_verification",
                "Model this caller entry in xiryu spec or consolidate into the canonical path",
            ),
            _ => continue,
        };
        let suggested = SuggestedStructure::new(
            structure_type,
            format!("{action}: {}", obs.explanation.summary),
        )?
        .with_structure_id(Id::new(format!("suggested:{}", obs.id))?);
        out.push(CompletionCandidate::new(
            Id::new(format!("candidate:{}", obs.id))?,
            space_id.clone(),
            missing_type,
            suggested,
            vec![obs.id.clone()],
            obs.explanation.summary.clone(),
            obs.provenance.confidence,
        )?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assurance_tier_ordering_matches_contract() {
        assert!(AssuranceTier::UnboundedProof > AssuranceTier::BoundedCheck);
        assert!(AssuranceTier::BoundedCheck > AssuranceTier::Executed);
        assert!(AssuranceTier::Executed > AssuranceTier::UnitTested);
        assert!(AssuranceTier::UnitTested > AssuranceTier::Unverified);
    }
}

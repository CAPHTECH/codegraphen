//! Per-symbol assurance heatmap computed from persisted `evidence_records`
//! and materialized `dbsp_test_reach` without forging `ReviewStatus::Accepted`.

use crate::error::Result;
use crate::model::EvidenceRecord;
use crate::storage::{CodeGraphDb, IndexedFileRecord};
use crate::sync::CODE_SPACE_ID;
use crate::xiryu::{check_stale, current_code_sha256, match_indexed_path, XiryuWitness};
use crate::xiryu_contract::is_target_code_fresh;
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
    /// Reached by at least one test in materialized `dbsp_test_reach`.
    UnitTested,
    /// Observed by dynamic coverage (`lcov`/`coverage` with `hits > 0`) or execution `trace`.
    DynamicVerified,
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
            Self::DynamicVerified => "dynamic_verified",
            Self::BoundedCheck => "bounded_check",
            Self::UnboundedProof => "unbounded_proof",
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
    /// Symbols with dynamic verification hits (`lcov`, `coverage`, `trace`).
    pub dynamic_verified: usize,
    /// Symbols reached by at least one test via `dbsp_test_reach`.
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
            "assurance: unbounded_proof={} bounded_check={} dynamic_verified={} unit_tested={} unverified={} (total={})",
            self.unbounded_proof,
            self.bounded_check,
            self.dynamic_verified,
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

    fn record_tier(&mut self, tier: AssuranceTier) {
        self.total_symbols += 1;
        match tier {
            AssuranceTier::UnboundedProof => self.unbounded_proof += 1,
            AssuranceTier::BoundedCheck => self.bounded_check += 1,
            AssuranceTier::DynamicVerified => self.dynamic_verified += 1,
            AssuranceTier::UnitTested => self.unit_tested += 1,
            AssuranceTier::Unverified => self.unverified += 1,
        }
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

#[derive(Default)]
struct CellSignals {
    best_proof: Option<AssuranceTier>,
    dynamic: bool,
    stale_proof: bool,
    violated_proof: bool,
    kinds: BTreeSet<String>,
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
    let tested_pks = load_tested_pks(conn)?;
    let records = load_all_evidence_records(conn)?;

    let has_xiryu = records.iter().any(|r| r.kind == "xiryu");
    let indexed_files = if has_xiryu {
        db.load_indexed_files()?
    } else {
        BTreeMap::new()
    };
    let repo_root = if has_xiryu {
        db.load_repo_root()?
    } else {
        None
    };

    let mut signals: BTreeMap<String, CellSignals> = BTreeMap::new();
    for rec in &records {
        apply_evidence_record(db, &indexed_files, repo_root.as_deref(), rec, &mut signals);
    }

    let mut counts = AssuranceCounts::default();
    let mut entries = Vec::with_capacity(callables.len());
    for (cell_pk, cell_id, label, rel_path) in callables {
        let sig = signals.get(&cell_id);
        let mut tier = if tested_pks.contains(&cell_pk) {
            AssuranceTier::UnitTested
        } else {
            AssuranceTier::Unverified
        };
        let mut stale_proof = false;
        let mut violated_proof = false;
        let mut kinds = Vec::new();
        if let Some(s) = sig {
            if s.dynamic && tier < AssuranceTier::DynamicVerified {
                tier = AssuranceTier::DynamicVerified;
            }
            if !s.violated_proof {
                if let Some(pt) = s.best_proof {
                    if pt > tier {
                        tier = pt;
                    }
                }
            }
            stale_proof = s.stale_proof && tier < AssuranceTier::BoundedCheck;
            violated_proof = s.violated_proof;
            kinds = s.kinds.iter().cloned().collect();
        }
        if stale_proof {
            counts.stale_proofs += 1;
        }
        if violated_proof {
            counts.violated_proofs += 1;
        }
        counts.record_tier(tier);
        entries.push(SymbolAssurance {
            cell_id,
            label,
            rel_path,
            tier,
            evidence_kinds: kinds,
            stale_proof,
            violated_proof,
        });
    }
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
        .filter(|e| e.tier >= AssuranceTier::DynamicVerified)
        .collect();
    verified.sort_by(|a, b| b.tier.cmp(&a.tier).then_with(|| a.cell_id.cmp(&b.cell_id)));
    verified.truncate(cap);

    Ok(AssuranceSummary {
        counts,
        attention,
        verified,
    })
}

/// Summary returned by `codegraphen evidence`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct EvidenceSummaryReport {
    /// Action (`"ingest"` or `"summary"`).
    pub action: String,
    /// Count of records ingested or currently stored.
    pub record_count: usize,
    /// Count of distinct covered symbols.
    pub distinct_symbols: usize,
    /// Breakdown by evidence kind.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_kind: BTreeMap<String, usize>,
    /// Top causal/evidence hotspot lines.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hotspots: Vec<String>,
    /// Count of verified SCIP edges promoted into primary `hg_incidences`.
    #[serde(default)]
    pub promoted_edges: usize,
    /// Count of ambiguous `possible_calls` edges cleared by SCIP promotion.
    #[serde(default)]
    pub cleared_possible_edges: usize,
    /// Per-symbol assurance heatmap summary (for `action = "summary"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assurance: Option<AssuranceSummary>,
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

fn load_tested_pks(conn: &rusqlite::Connection) -> Result<BTreeSet<i64>> {
    let mut stmt = conn.prepare("SELECT DISTINCT target_pk FROM dbsp_test_reach")?;
    let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
    rows.collect::<rusqlite::Result<BTreeSet<_>>>()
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

fn apply_evidence_record(
    db: &CodeGraphDb,
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    repo_root: Option<&str>,
    rec: &EvidenceRecord,
    signals: &mut BTreeMap<String, CellSignals>,
) {
    if rec.kind == "xiryu" {
        apply_xiryu_record(db, indexed_files, repo_root, rec, signals);
        return;
    }
    if is_positive_dynamic_evidence(rec) {
        let entry = signals.entry(rec.subject_cell_id.clone()).or_default();
        entry.dynamic = true;
        entry.kinds.insert(rec.kind.clone());
    }
}

fn apply_xiryu_record(
    db: &CodeGraphDb,
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    repo_root: Option<&str>,
    rec: &EvidenceRecord,
    signals: &mut BTreeMap<String, CellSignals>,
) {
    let Ok(witness) = serde_json::from_str::<XiryuWitness>(&rec.witness_json) else {
        return;
    };
    if witness.schema == "xiryu-diff/v1" {
        return;
    }
    let stale = is_xiryu_record_stale(db, indexed_files, repo_root, rec, &witness);
    let entry = signals.entry(rec.subject_cell_id.clone()).or_default();
    entry.kinds.insert(rec.kind.clone());
    if witness.status == "VIOLATION" {
        if stale {
            entry.stale_proof = true;
        } else {
            entry.violated_proof = true;
        }
        return;
    }
    if witness.status != "VERIFIED" {
        return;
    }
    let tier = match witness.scope_kind.as_str() {
        "unbounded_proof" => AssuranceTier::UnboundedProof,
        "bounded_check" => AssuranceTier::BoundedCheck,
        _ => return,
    };
    if stale {
        entry.stale_proof = true;
        return;
    }
    if entry.best_proof.is_none_or(|prev| tier > prev) {
        entry.best_proof = Some(tier);
    }
}

fn is_xiryu_record_stale(
    db: &CodeGraphDb,
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    repo_root: Option<&str>,
    rec: &EvidenceRecord,
    witness: &XiryuWitness,
) -> bool {
    if check_stale(indexed_files, repo_root, rec, witness).is_some() {
        return true;
    }
    if let Some(expected_spec_sha) = witness.spec_sha256.as_deref() {
        let spec_rel = witness
            .spec
            .as_deref()
            .and_then(|s| match_indexed_path(indexed_files, repo_root, s))
            .or_else(|| {
                rec.target_cell_id
                    .as_deref()
                    .and_then(|t| t.strip_prefix("file:"))
                    .and_then(|s| match_indexed_path(indexed_files, repo_root, s))
            })
            .or_else(|| match_indexed_path(indexed_files, repo_root, &rec.source_uri));
        if let Some(rel) = spec_rel {
            if let Some(actual_sha) = current_code_sha256(indexed_files, repo_root, &rel) {
                if actual_sha != expected_spec_sha {
                    return true;
                }
            }
        }
    }
    if witness.target_code_sha256.is_some() {
        return !is_target_code_fresh(
            db,
            indexed_files,
            repo_root,
            &rec.subject_cell_id,
            witness.matched_ref.as_ref(),
            witness.target_code_sha256.as_deref(),
        );
    }
    false
}

fn is_positive_dynamic_evidence(rec: &EvidenceRecord) -> bool {
    match rec.kind.as_str() {
        "lcov" | "coverage" => {
            let Ok(val) = serde_json::from_str::<Value>(&rec.witness_json) else {
                return true;
            };
            val.get("hits")
                .and_then(Value::as_u64)
                .is_none_or(|hits| hits > 0)
        }
        "trace" => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assurance_tier_ordering_matches_contract() {
        assert!(AssuranceTier::UnboundedProof > AssuranceTier::BoundedCheck);
        assert!(AssuranceTier::BoundedCheck > AssuranceTier::DynamicVerified);
        assert!(AssuranceTier::DynamicVerified > AssuranceTier::UnitTested);
        assert!(AssuranceTier::UnitTested > AssuranceTier::Unverified);
    }

    #[test]
    fn dynamic_evidence_rejects_zero_hits_and_static_kinds() {
        let mk = |kind: &str, witness_json: &str| EvidenceRecord {
            evidence_id: "ev:test".to_owned(),
            kind: kind.to_owned(),
            subject_cell_id: "fn:a".to_owned(),
            target_cell_id: None,
            confidence: 0.9,
            source_uri: "test".to_owned(),
            witness_json: witness_json.to_owned(),
            recorded_at: 0,
        };
        assert!(is_positive_dynamic_evidence(&mk("lcov", r#"{"hits":3}"#)));
        assert!(!is_positive_dynamic_evidence(&mk("lcov", r#"{"hits":0}"#)));
        assert!(is_positive_dynamic_evidence(&mk(
            "coverage",
            r#"{"hits":1}"#
        )));
        assert!(!is_positive_dynamic_evidence(&mk(
            "coverage",
            r#"{"hits":0}"#
        )));
        assert!(is_positive_dynamic_evidence(&mk("trace", r#"{}"#)));
        assert!(!is_positive_dynamic_evidence(&mk("scip", r#"{}"#)));
        assert!(!is_positive_dynamic_evidence(&mk("lsp", r#"{}"#)));
        assert!(!is_positive_dynamic_evidence(&mk("witness", r#"{}"#)));
    }
}

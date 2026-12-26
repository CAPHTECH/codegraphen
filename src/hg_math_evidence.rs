//! Evidence ingestion (LCOV, SCIP, witness, Xiryu) and summary orchestration.

use crate::assurance::build_evidence_summary;
use crate::error::{CodeGraphenError, Result};
use crate::model::{EvidenceRecord, EvidenceSummaryReport};
use crate::storage::CodeGraphDb;
use higher_graphen_core::Id;
use serde_json::Value;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Ingests LCOV, SCIP/LSP JSON, binary SCIP (`index.scip`), or generic witness JSON into
/// `evidence_records`, promoting high-confidence SCIP edges into primary `hg_incidences`.
pub fn run_evidence(
    db: &CodeGraphDb,
    action: &str,
    format: Option<&str>,
    file_path: Option<&Path>,
    limit: usize,
) -> Result<EvidenceSummaryReport> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if action == "ingest" {
        let records = load_and_store_evidence(db, format, file_path, now)?;
        return build_evidence_summary(db, "ingest", records.len(), limit, 0, 0);
    }
    if action == "summary" {
        let count = db.count_evidence_records()?;
        return build_evidence_summary(db, "summary", count, limit, 0, 0);
    }
    Err(CodeGraphenError::InvalidInput(format!(
        "unknown evidence action {action:?}: expected ingest|summary"
    )))
}

/// Mutable variant of [`run_evidence`] that also promotes high-confidence SCIP edges into
/// primary `hg_incidences` (clearing redundant `possible_calls` while keeping `Unreviewed`).
pub fn run_evidence_mut(
    db: &mut CodeGraphDb,
    space_id: &Id,
    action: &str,
    format: Option<&str>,
    file_path: Option<&Path>,
    limit: usize,
) -> Result<EvidenceSummaryReport> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if action == "ingest" {
        let records = load_and_store_evidence(db, format, file_path, now)?;
        let (promoted, cleared) = if format == Some("scip") {
            db.promote_scip_edges(space_id, &records)?
        } else {
            (0, 0)
        };
        crate::storage_sync::try_nonblocking_wal_checkpoint(db.space_store().connection());
        return build_evidence_summary(db, "ingest", records.len(), limit, promoted, cleared);
    }
    run_evidence(db, action, format, file_path, limit)
}

fn load_and_store_evidence(
    db: &CodeGraphDb,
    format: Option<&str>,
    file_path: Option<&Path>,
    now: i64,
) -> Result<Vec<EvidenceRecord>> {
    let path = file_path.ok_or_else(|| {
        CodeGraphenError::InvalidInput("`path` is required for evidence ingest".to_owned())
    })?;
    let fmt = format.unwrap_or("witness");
    let uri = path.to_string_lossy().to_string();
    let records = if fmt == "scip" {
        let bytes = std::fs::read(path)?;
        let index = crate::scip::decode_scip_index(&bytes)?;
        crate::scip::scip_index_to_evidence(db, &index, &uri, now)?
    } else {
        let raw = std::fs::read_to_string(path)?;
        match fmt {
            "lcov" => crate::dynamic_evidence::parse_lcov_evidence(db, &raw, &uri, now)?,
            "trace" => crate::dynamic_evidence::parse_trace_evidence(db, &raw, &uri, now)?,
            "scip-json" | "lsp-calls" | "witness" => parse_json_evidence(db, &raw, fmt, &uri, now)?,
            "xiryu" => crate::xiryu::parse_xiryu_evidence(db, &raw, &uri, now)?,
            other => {
                return Err(CodeGraphenError::InvalidInput(format!(
                    "unsupported evidence format {other:?}: expected lcov|trace|scip|scip-json|lsp-calls|witness|xiryu"
                )));
            }
        }
    };
    for rec in &records {
        db.upsert_evidence_record(rec)?;
    }
    Ok(records)
}

fn parse_json_evidence(
    db: &CodeGraphDb,
    raw: &str,
    fmt: &str,
    uri: &str,
    now: i64,
) -> Result<Vec<EvidenceRecord>> {
    let val: Value = serde_json::from_str(raw)
        .map_err(|e| CodeGraphenError::InvalidInput(format!("invalid evidence JSON: {e}")))?;
    let items = val
        .as_array()
        .cloned()
        .or_else(|| val.get("records").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    let mut out = Vec::new();
    let uri_hash = {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(uri.as_bytes());
        format!(
            "{:02x}{:02x}{:02x}{:02x}",
            digest[0], digest[1], digest[2], digest[3]
        )
    };
    for (idx, item) in items.iter().enumerate() {
        let Some(subj_raw) = item
            .get("subject")
            .or_else(|| item.get("from"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let subject_cell_id = db
            .resolve_target_cell(subj_raw)
            .unwrap_or_else(|_| subj_raw.to_owned());
        let target_cell_id = item
            .get("target")
            .or_else(|| item.get("to"))
            .and_then(Value::as_str)
            .map(|t| db.resolve_target_cell(t).unwrap_or_else(|_| t.to_owned()));
        let confidence = item
            .get("confidence")
            .and_then(Value::as_f64)
            .unwrap_or(0.85)
            .clamp(0.0, 1.0);
        out.push(EvidenceRecord {
            evidence_id: format!("ev:{fmt}:{uri_hash}:{idx}:{subject_cell_id}"),
            kind: fmt.to_owned(),
            subject_cell_id,
            target_cell_id,
            confidence,
            source_uri: uri.to_owned(),
            witness_json: serde_json::to_string(item).unwrap_or_else(|_| "{}".to_owned()),
            recorded_at: now,
        });
    }
    Ok(out)
}

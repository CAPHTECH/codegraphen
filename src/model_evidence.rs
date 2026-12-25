//! Persisted evidence record and summary report types.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One persisted evidence record ingested from LCOV, trace JSONL, SCIP/LSP JSON, witness JSON, or xiryu evidence.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct EvidenceRecord {
    /// Stable evidence identifier.
    pub evidence_id: String,
    /// Kind (`"coverage"`, `"lcov"`, `"trace"`, `"scip"`, `"lsp_call"`, `"witness"`, `"xiryu"`).
    pub kind: String,
    /// Primary subject cell ID.
    pub subject_cell_id: String,
    /// Optional target cell ID for edge evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_cell_id: Option<String>,
    /// Evidence confidence (`0.0..=1.0`).
    pub confidence: f64,
    /// Origin URI / file path.
    pub source_uri: String,
    /// Compact witness payload JSON.
    pub witness_json: String,
    /// Unix epoch seconds when recorded.
    pub recorded_at: i64,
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
    pub assurance: Option<crate::assurance::AssuranceSummary>,
}

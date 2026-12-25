//! Static x dynamic evidence fusion for `codegraphen` (Axis C).
//!
//! Ingests standard LCOV (`--format lcov`, `kind = "coverage"`) and JSONL
//! execution/test traces (`--format trace`, `kind = "trace"`) into
//! `evidence_records`, preserving `ReviewStatus::Unreviewed`.
//! `diff-impact` and `minimal_test_plan` hooks return immediately with zero
//! overhead and zero output change when no dynamic evidence exists.

use crate::dynamic_parse::{
    bad_input, build_file_symbol_index, compute_file_sha256, da_coverage, is_callable,
    match_indexed_file, norm_path, opt_nonempty_str, parse_lcov_sections, resolve_lcov_fn,
    resolve_sym, sanitize, CoverageWitness, TraceCallAgg, TraceWitness,
};
use crate::error::Result;
use crate::model::EvidenceRecord;
use crate::storage::CodeGraphDb;
use higher_graphen_core::{
    Confidence, Id, Provenance, ReviewStatus, Severity, SourceKind, SourceRef,
};
use higher_graphen_evidence::confidence::EvidenceLikelihood;
use higher_graphen_reasoning::obstruction::{
    Obstruction, ObstructionExplanation, ObstructionType, RequiredResolution,
};
use serde_json::Value;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

/// Evidence record kind stored for LCOV dynamic coverage records.
pub const COVERAGE_EVIDENCE_KIND: &str = "coverage";
/// Evidence record kind stored for JSONL execution/test trace records.
pub const TRACE_EVIDENCE_KIND: &str = "trace";
const MAX_TESTS_PER_EDGE: usize = 32;
const TRACE_CONFIDENCE: f64 = 0.90;

/// Parses standard LCOV text (`SF:`, `FN:`, `FNDA:`, `DA:`, `end_of_record`) into
/// [`EvidenceRecord`] rows (`kind = "coverage"`, `ReviewStatus::Unreviewed`).
pub fn parse_lcov_evidence(
    db: &CodeGraphDb,
    raw: &str,
    uri: &str,
    now: i64,
) -> Result<Vec<EvidenceRecord>> {
    let sections = parse_lcov_sections(raw)?;
    let payloads = db.load_all_payloads()?;
    let indexed_files = db.load_indexed_files()?;
    let repo_root = db.load_repo_root()?;
    let file_index = build_file_symbol_index(&payloads);
    let lik = EvidenceLikelihood::new(Confidence::new(0.9)?, Confidence::new(0.2)?)?;
    let cov_conf = (lik.likelihood_ratio() / (lik.likelihood_ratio() + 1.0)).clamp(0.0, 1.0);
    let mut by_id: BTreeMap<String, EvidenceRecord> = BTreeMap::new();

    for sec in sections {
        let Some(matched) = match_indexed_file(&sec.file_path, &file_index) else {
            continue;
        };
        let syms = file_index.get(matched);
        let src_uri = if matched.is_empty() { uri } else { matched };
        let file_sha = compute_file_sha256(&indexed_files, repo_root.as_deref(), matched);
        let mut seen = BTreeSet::new();

        for (fn_name, &hits) in &sec.fn_hits {
            let fn_line = sec.fn_lines.get(fn_name).copied();
            let Some(cell_id) = resolve_lcov_fn(fn_name, fn_line, syms) else {
                continue;
            };
            seen.insert(cell_id.clone());
            let da = payloads
                .get(&cell_id)
                .and_then(|p| da_coverage(&sec.da_hits, p.start_line, p.end_line));
            let (l_hit, l_tot) = da.map_or((None, None), |(_, h, t)| (Some(h), Some(t)));
            merge_cov(
                &mut by_id,
                make_cov_rec(
                    cell_id,
                    hits,
                    fn_name,
                    l_hit,
                    l_tot,
                    file_sha.clone(),
                    src_uri,
                    cov_conf,
                    now,
                ),
            );
        }

        for sym in syms.into_iter().flatten() {
            if !is_callable(&sym.kind) || seen.contains(&sym.id) {
                continue;
            }
            let Some((hits, l_hit, l_tot)) =
                da_coverage(&sec.da_hits, sym.start_line, sym.end_line)
            else {
                continue;
            };
            let rec = make_cov_rec(
                sym.id.clone(),
                hits,
                &sym.name,
                Some(l_hit),
                Some(l_tot),
                file_sha.clone(),
                src_uri,
                cov_conf,
                now,
            );
            merge_cov(&mut by_id, rec);
        }
    }
    Ok(by_id.into_values().collect())
}

/// Parses JSONL dynamic execution traces (`{"caller":..,"callee":..,"test":..}` or
/// `{"test":..,"symbol":..}`) into [`EvidenceRecord`] rows (`kind = "trace"`,
/// `ReviewStatus::Unreviewed`).
pub fn parse_trace_evidence(
    db: &CodeGraphDb,
    raw: &str,
    uri: &str,
    now: i64,
) -> Result<Vec<EvidenceRecord>> {
    let mut calls: BTreeMap<(String, String), TraceCallAgg> = BTreeMap::new();
    let mut hits: BTreeMap<(String, String), u64> = BTreeMap::new();
    let mut count = 0usize;

    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ln = idx + 1;
        let val: Value = serde_json::from_str(trimmed)
            .map_err(|e| bad_input(format!("invalid trace JSONL at line {ln}: {e}")))?;
        let obj = val.as_object().ok_or_else(|| {
            bad_input(format!("invalid trace JSONL at line {ln}: expected object"))
        })?;

        let caller = opt_nonempty_str(obj, "caller", ln)?;
        let callee = opt_nonempty_str(obj, "callee", ln)?;
        let test = opt_nonempty_str(obj, "test", ln)?;
        let symbol = opt_nonempty_str(obj, "symbol", ln)?;
        let mut ok = false;

        if let (Some(c_raw), Some(d_raw)) = (caller, callee) {
            if let (Some(c_id), Some(d_id)) = (resolve_sym(db, c_raw), resolve_sym(db, d_raw)) {
                let agg = calls.entry((c_id, d_id)).or_default();
                agg.count = agg.count.saturating_add(1);
                if let Some(t_id) = test.and_then(|t_raw| resolve_sym(db, t_raw)) {
                    if agg.tests.len() < MAX_TESTS_PER_EDGE {
                        agg.tests.insert(t_id);
                    }
                }
            }
            ok = true;
        }
        if let (Some(t_raw), Some(s_raw)) = (test, symbol) {
            if let (Some(t_id), Some(s_id)) = (resolve_sym(db, t_raw), resolve_sym(db, s_raw)) {
                let entry = hits.entry((t_id, s_id)).or_insert(0);
                *entry = entry.saturating_add(1);
            }
            ok = true;
        }
        if !ok {
            return Err(bad_input(format!(
                "invalid trace JSONL at line {ln}: expected (caller, callee) or (test, symbol)"
            )));
        }
        count += 1;
    }

    if count == 0 {
        return Err(bad_input("invalid trace JSONL: input is empty"));
    }
    Ok(build_trace_records(calls, hits, uri, now))
}

/// Emits `uncovered_dynamic_target` obstructions (`ReviewStatus::Unreviewed`) for
/// changed production targets with 0 dynamic coverage hits when `coverage` evidence
/// exists. Uses the most recent record per symbol (preferring `kind = "coverage"`
/// over legacy `"lcov"`, and fail-closed on lower `hits` when timestamps tie).
pub fn collect_dynamic_diff_obstructions(
    db: &CodeGraphDb,
    space_id: &Id,
    target_ids: &[String],
) -> Result<Vec<Obstruction>> {
    if target_ids.is_empty() || db.count_evidence_records()? == 0 {
        return Ok(Vec::new());
    }
    let mut records = db.list_evidence_records_by_kind(COVERAGE_EVIDENCE_KIND)?;
    records.extend(db.list_evidence_records_by_kind("lcov")?);
    if records.is_empty() {
        return Ok(Vec::new());
    }

    let (cov_by_cell, cov_files) = latest_coverage_map(&records);
    let spec_cells = db.load_spec_cell_ids()?;
    let prov = Provenance::new(
        SourceRef::new(SourceKind::custom(COVERAGE_EVIDENCE_KIND)?)
            .with_uri("codegraphen://diff-impact")?,
        Confidence::new(1.0)?,
    )
    .with_review_status(ReviewStatus::Unreviewed);
    let ctx_code = Id::new("context:code")?;
    let mut out = Vec::new();

    for tid in target_ids {
        if spec_cells.contains(tid) {
            continue;
        }
        let Some(p) = db.load_payload(tid)? else {
            continue;
        };
        if p.is_test || !is_callable(&p.kind) {
            continue;
        }
        let uncovered = match cov_by_cell.get(tid) {
            Some(c) => c.hits == 0,
            None => cov_files.contains(&norm_path(&p.rel_path)),
        };
        if !uncovered {
            continue;
        }
        let summary = format!(
            "Changed production target `{}` ({}) has 0 dynamic coverage hits in ingested LCOV evidence",
            p.qualified_name, p.rel_path
        );
        let obs = Obstruction::new(
            Id::new(format!("obs:dynamic:uncovered:{}", sanitize(tid)))?,
            space_id.clone(),
            ObstructionType::custom("uncovered_dynamic_target")?,
            ObstructionExplanation::new(summary)?,
            Severity::Medium,
            prov.clone(),
        )
        .with_location_context(ctx_code.clone())
        .with_required_resolution(RequiredResolution::new(
            "Add or run tests covering this target, regenerate LCOV, and re-ingest with `--format lcov`.",
        )?);
        out.push(obs);
    }
    Ok(out)
}

#[derive(Clone, Copy)]
struct LatestCov {
    recorded_at: i64,
    is_coverage_kind: bool,
    hits: u64,
}

fn latest_coverage_map(
    records: &[EvidenceRecord],
) -> (BTreeMap<String, LatestCov>, BTreeSet<String>) {
    let mut cov_by_cell: BTreeMap<String, LatestCov> = BTreeMap::new();
    let mut cov_files: BTreeSet<String> = BTreeSet::new();
    for rec in records {
        let cand = LatestCov {
            recorded_at: rec.recorded_at,
            is_coverage_kind: rec.kind == COVERAGE_EVIDENCE_KIND,
            hits: extract_cov_hits(rec),
        };
        cov_by_cell
            .entry(rec.subject_cell_id.clone())
            .and_modify(|cur| {
                let cand_key = (cand.recorded_at, cand.is_coverage_kind, Reverse(cand.hits));
                let cur_key = (cur.recorded_at, cur.is_coverage_kind, Reverse(cur.hits));
                if cand_key > cur_key {
                    *cur = cand;
                }
            })
            .or_insert(cand);
        cov_files.insert(norm_path(&rec.source_uri));
    }
    (cov_by_cell, cov_files)
}

fn extract_cov_hits(rec: &EvidenceRecord) -> u64 {
    serde_json::from_str::<CoverageWitness>(&rec.witness_json)
        .map(|w| w.hits)
        .ok()
        .or_else(|| {
            serde_json::from_str::<Value>(&rec.witness_json)
                .ok()
                .and_then(|v| v.get("hits").and_then(Value::as_u64))
        })
        .unwrap_or(u64::from(rec.confidence > 0.0))
}

/// Returns dynamically observed `(test_cell_id, target_cell_id)` pairs from `trace`
/// evidence covering `universe_ids`. Returns empty immediately when absent.
pub fn load_dynamic_test_hits(
    db: &CodeGraphDb,
    universe_ids: &[String],
    test_ids: &BTreeSet<String>,
) -> Result<Vec<(String, String)>> {
    if universe_ids.is_empty() || db.count_evidence_records()? == 0 {
        return Ok(Vec::new());
    }
    let records = db.list_evidence_records_by_kind(TRACE_EVIDENCE_KIND)?;
    if records.is_empty() {
        return Ok(Vec::new());
    }
    let u_set: BTreeSet<&str> = universe_ids.iter().map(String::as_str).collect();
    let mut hits: BTreeSet<(String, String)> = BTreeSet::new();

    for rec in &records {
        let Ok(w) = serde_json::from_str::<TraceWitness>(&rec.witness_json) else {
            continue;
        };
        let tgt = rec.target_cell_id.as_deref().filter(|t| u_set.contains(t));
        if w.kind == "test_hit" {
            if let Some(t) = tgt {
                if test_ids.contains(&rec.subject_cell_id) {
                    hits.insert((rec.subject_cell_id.clone(), t.to_owned()));
                }
            }
        } else if w.kind == "call" {
            let subj_in_u = u_set.contains(rec.subject_cell_id.as_str());
            if !subj_in_u && tgt.is_none() {
                continue;
            }
            for test_id in &w.tests {
                if test_ids.contains(test_id) {
                    if subj_in_u {
                        hits.insert((test_id.clone(), rec.subject_cell_id.clone()));
                    }
                    if let Some(t) = tgt {
                        hits.insert((test_id.clone(), t.to_owned()));
                    }
                }
            }
            if test_ids.contains(&rec.subject_cell_id) {
                if let Some(t) = tgt {
                    hits.insert((rec.subject_cell_id.clone(), t.to_owned()));
                }
            }
        }
    }
    Ok(hits.into_iter().collect())
}

#[allow(clippy::too_many_arguments)]
fn make_cov_rec(
    cell_id: String,
    hits: u64,
    fn_name: &str,
    lines_hit: Option<usize>,
    lines_total: Option<usize>,
    target_code_sha256: Option<String>,
    src_uri: &str,
    cov_conf: f64,
    now: i64,
) -> EvidenceRecord {
    let w = CoverageWitness {
        hits,
        covered: hits > 0,
        source: "lcov".to_owned(),
        fn_name: Some(fn_name.to_owned()),
        lines_hit,
        lines_total,
        target_code_sha256,
        review_status: "unreviewed".to_owned(),
    };
    EvidenceRecord {
        evidence_id: format!("ev:coverage:{cell_id}"),
        kind: COVERAGE_EVIDENCE_KIND.to_owned(),
        subject_cell_id: cell_id,
        target_cell_id: None,
        confidence: if hits > 0 { cov_conf } else { 0.0 },
        source_uri: src_uri.to_owned(),
        witness_json: serde_json::to_string(&w).unwrap_or_else(|_| "{}".to_owned()),
        recorded_at: now,
    }
}

fn merge_cov(by_id: &mut BTreeMap<String, EvidenceRecord>, inc: EvidenceRecord) {
    if let Some(ex) = by_id.get_mut(&inc.evidence_id) {
        if let (Ok(mut ew), Ok(iw)) = (
            serde_json::from_str::<CoverageWitness>(&ex.witness_json),
            serde_json::from_str::<CoverageWitness>(&inc.witness_json),
        ) {
            ew.hits = ew.hits.saturating_add(iw.hits);
            ew.covered = ew.hits > 0;
            if ew.target_code_sha256.is_none() {
                ew.target_code_sha256 = iw.target_code_sha256;
            }
            if let Ok(json) = serde_json::to_string(&ew) {
                ex.witness_json = json;
            }
            ex.confidence = ex.confidence.max(inc.confidence);
            return;
        }
    }
    by_id.insert(inc.evidence_id.clone(), inc);
}

fn parse_trace_rec(
    kind: &str,
    count: u64,
    tests: Vec<String>,
    subject_cell_id: String,
    target_cell_id: String,
    uri: &str,
    recorded_at: i64,
) -> EvidenceRecord {
    let prefix = if kind == "call" { "call" } else { "hit" };
    let eid = format!(
        "ev:trace:{prefix}:{}->{}",
        sanitize(&subject_cell_id),
        sanitize(&target_cell_id)
    );
    let w = TraceWitness {
        kind: kind.to_owned(),
        count,
        tests,
        review_status: "unreviewed".to_owned(),
    };
    EvidenceRecord {
        evidence_id: eid,
        kind: TRACE_EVIDENCE_KIND.to_owned(),
        subject_cell_id,
        target_cell_id: Some(target_cell_id),
        confidence: TRACE_CONFIDENCE,
        source_uri: uri.to_owned(),
        witness_json: serde_json::to_string(&w).unwrap_or_else(|_| "{}".to_owned()),
        recorded_at,
    }
}

fn build_trace_records(
    calls: BTreeMap<(String, String), TraceCallAgg>,
    hits: BTreeMap<(String, String), u64>,
    uri: &str,
    now: i64,
) -> Vec<EvidenceRecord> {
    calls
        .into_iter()
        .map(|((a, b), g)| {
            parse_trace_rec(
                "call",
                g.count,
                g.tests.into_iter().collect(),
                a,
                b,
                uri,
                now,
            )
        })
        .chain(
            hits.into_iter()
                .map(|((t, s), n)| parse_trace_rec("test_hit", n, Vec::new(), t, s, uri, now)),
        )
        .collect()
}

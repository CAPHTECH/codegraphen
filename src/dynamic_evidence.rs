//! Static x dynamic evidence fusion for `codegraphen` (Axis C).
//!
//! Ingests standard LCOV (`--format lcov`, `kind = "coverage"`) and JSONL
//! execution/test traces (`--format trace`, `kind = "trace"`) into
//! `evidence_records`, preserving `ReviewStatus::Unreviewed`.
//! `diff-impact` and `minimal_test_plan` hooks return immediately with zero
//! overhead and zero output change when no dynamic evidence exists.

use crate::error::{CodeGraphenError, Result};
use crate::model::{EvidenceRecord, SymbolPayload};
use crate::storage::CodeGraphDb;
use higher_graphen_core::{
    Confidence, Id, Provenance, ReviewStatus, Severity, SourceKind, SourceRef,
};
use higher_graphen_evidence::confidence::EvidenceLikelihood;
use higher_graphen_reasoning::obstruction::{
    Obstruction, ObstructionExplanation, ObstructionType, RequiredResolution,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Evidence record kind stored for LCOV dynamic coverage records.
pub const COVERAGE_EVIDENCE_KIND: &str = "coverage";
/// Evidence record kind stored for JSONL execution/test trace records.
pub const TRACE_EVIDENCE_KIND: &str = "trace";
const MAX_TESTS_PER_EDGE: usize = 32;
const TRACE_CONFIDENCE: f64 = 0.90;

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CoverageWitness {
    hits: u64,
    covered: bool,
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fn_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lines_hit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lines_total: Option<usize>,
    review_status: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct TraceWitness {
    kind: String,
    count: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tests: Vec<String>,
    review_status: String,
}

#[derive(Default)]
struct LcovSection {
    file_path: String,
    fn_lines: BTreeMap<String, usize>,
    fn_hits: BTreeMap<String, u64>,
    da_hits: BTreeMap<usize, u64>,
}

#[derive(Default)]
struct TraceCallAgg {
    count: u64,
    tests: BTreeSet<String>,
}

fn bad_input(msg: impl Into<String>) -> CodeGraphenError {
    CodeGraphenError::InvalidInput(msg.into())
}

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
    let file_index = build_file_symbol_index(&payloads);
    let lik = EvidenceLikelihood::new(Confidence::new(0.9)?, Confidence::new(0.2)?)?;
    let cov_conf = (lik.likelihood_ratio() / (lik.likelihood_ratio() + 1.0)).clamp(0.0, 1.0);
    let mut by_id: BTreeMap<String, EvidenceRecord> = BTreeMap::new();

    for sec in sections {
        let matched = match_indexed_file(&sec.file_path, &file_index);
        let syms = matched.and_then(|rel| file_index.get(rel));
        let src_uri = matched.unwrap_or(&sec.file_path);
        let src_uri = if src_uri.is_empty() { uri } else { src_uri };
        let mut seen = BTreeSet::new();

        for (fn_name, &hits) in &sec.fn_hits {
            let fn_line = sec.fn_lines.get(fn_name).copied();
            let Some(cell_id) = resolve_lcov_fn(db, fn_name, fn_line, syms) else {
                continue;
            };
            seen.insert(cell_id.clone());
            let da = payloads
                .get(&cell_id)
                .and_then(|p| da_coverage(&sec.da_hits, p.start_line, p.end_line));
            let (l_hit, l_tot) = da.map_or((None, None), |(_, h, t)| (Some(h), Some(t)));
            merge_cov(
                &mut by_id,
                make_cov_rec(cell_id, hits, fn_name, l_hit, l_tot, src_uri, cov_conf, now),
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
            let key = (resolve_sym(db, c_raw), resolve_sym(db, d_raw));
            let agg = calls.entry(key).or_default();
            agg.count = agg.count.saturating_add(1);
            if let Some(t_raw) = test {
                if agg.tests.len() < MAX_TESTS_PER_EDGE {
                    agg.tests.insert(resolve_sym(db, t_raw));
                }
            }
            ok = true;
        }
        if let (Some(t_raw), Some(s_raw)) = (test, symbol) {
            let key = (resolve_sym(db, t_raw), resolve_sym(db, s_raw));
            let entry = hits.entry(key).or_insert(0);
            *entry = entry.saturating_add(1);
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
/// exists. Returns immediately with an empty `Vec` when absent.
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

    let mut cov_by_cell: BTreeMap<String, u64> = BTreeMap::new();
    let mut cov_files: BTreeSet<String> = BTreeSet::new();
    for rec in &records {
        let hits = serde_json::from_str::<CoverageWitness>(&rec.witness_json)
            .map(|w| w.hits)
            .ok()
            .or_else(|| {
                serde_json::from_str::<Value>(&rec.witness_json)
                    .ok()
                    .and_then(|v| v.get("hits").and_then(Value::as_u64))
            })
            .unwrap_or(u64::from(rec.confidence > 0.0));
        cov_by_cell
            .entry(rec.subject_cell_id.clone())
            .and_modify(|h| *h = (*h).max(hits))
            .or_insert(hits);
        cov_files.insert(norm_path(&rec.source_uri));
    }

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
            Some(&h) => h == 0,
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

fn parse_lcov_sections(raw: &str) -> Result<Vec<LcovSection>> {
    let mut sections = Vec::new();
    let mut cur: Option<LcovSection> = None;
    for (idx, line) in raw.lines().enumerate() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let ln = idx + 1;
        if let Some(sf) = t.strip_prefix("SF:") {
            let path = norm_path(sf.trim());
            if path.is_empty() {
                return Err(bad_input(format!(
                    "invalid LCOV at line {ln}: empty SF path"
                )));
            }
            if let Some(prev) = cur.take() {
                sections.push(prev);
            }
            cur = Some(LcovSection {
                file_path: path,
                ..LcovSection::default()
            });
        } else if t == "end_of_record" {
            if let Some(sec) = cur.take() {
                sections.push(sec);
            }
        } else if !is_lcov_meta(t) {
            parse_lcov_data(t, ln, &mut cur)?;
        }
    }
    if let Some(sec) = cur.take() {
        sections.push(sec);
    }
    if sections.is_empty() {
        return Err(bad_input("invalid LCOV input: no valid SF records found"));
    }
    Ok(sections)
}

fn parse_lcov_data(t: &str, ln: usize, cur: &mut Option<LcovSection>) -> Result<()> {
    if let Some(rest) = t.strip_prefix("FN:") {
        let (start, name) = parse_fn_spec(rest, ln)?;
        need_sec(cur, ln, "FN")?.fn_lines.insert(name, start);
        return Ok(());
    }
    if let Some(rest) = t.strip_prefix("FNDA:") {
        let (hs, ns) = rest
            .split_once(',')
            .ok_or_else(|| bad_input(format!("invalid LCOV FNDA at line {ln}")))?;
        let hits = parse_num::<u64>(hs, ln, "FNDA hits")?;
        let name = ns.trim();
        if name.is_empty() {
            return Err(bad_input(format!("invalid LCOV FNDA at line {ln}")));
        }
        let sec = need_sec(cur, ln, "FNDA")?;
        let e = sec.fn_hits.entry(name.to_owned()).or_insert(0);
        *e = e.saturating_add(hits);
        return Ok(());
    }
    if let Some(rest) = t.strip_prefix("DA:") {
        let mut it = rest.split(',');
        let line_no = parse_num::<usize>(it.next().unwrap_or_default(), ln, "DA line")?;
        let hs = it
            .next()
            .ok_or_else(|| bad_input(format!("invalid LCOV DA at line {ln}")))?;
        let hits = parse_num::<u64>(hs, ln, "DA hits")?;
        let sec = need_sec(cur, ln, "DA")?;
        let e = sec.da_hits.entry(line_no).or_insert(0);
        *e = e.saturating_add(hits);
        return Ok(());
    }
    Err(bad_input(format!(
        "invalid LCOV directive at line {ln}: {t:?}"
    )))
}

fn parse_num<T: std::str::FromStr>(s: &str, ln: usize, label: &str) -> Result<T> {
    s.trim()
        .parse::<T>()
        .map_err(|_| bad_input(format!("invalid LCOV {label} at line {ln}: {s:?}")))
}

fn parse_fn_spec(rest: &str, ln: usize) -> Result<(usize, String)> {
    let parts: Vec<&str> = rest.splitn(3, ',').collect();
    if parts.len() < 2 {
        return Err(bad_input(format!("invalid LCOV FN at line {ln}")));
    }
    let start = parts[0]
        .trim()
        .parse::<usize>()
        .map_err(|_| bad_input(format!("invalid LCOV FN line at line {ln}: {:?}", parts[0])))?;
    let name = if parts.len() == 3 && parts[1].trim().parse::<usize>().is_ok() {
        parts[2].trim()
    } else {
        rest.split_once(',')
            .map(|(_, n)| n.trim())
            .unwrap_or_default()
    };
    if name.is_empty() {
        return Err(bad_input(format!(
            "invalid LCOV FN at line {ln}: empty name"
        )));
    }
    Ok((start, name.to_owned()))
}

fn need_sec<'a>(
    cur: &'a mut Option<LcovSection>,
    ln: usize,
    dir: &str,
) -> Result<&'a mut LcovSection> {
    cur.as_mut()
        .ok_or_else(|| bad_input(format!("invalid LCOV at line {ln}: {dir} before SF")))
}

fn is_lcov_meta(t: &str) -> bool {
    [
        "TN:", "FNF:", "FNH:", "LF:", "LH:", "BRDA:", "BRF:", "BRH:", "VER:",
    ]
    .iter()
    .any(|p| t.starts_with(p))
}

fn build_file_symbol_index(
    payloads: &BTreeMap<String, SymbolPayload>,
) -> BTreeMap<String, Vec<&SymbolPayload>> {
    let mut map: BTreeMap<String, Vec<&SymbolPayload>> = BTreeMap::new();
    for p in payloads.values() {
        map.entry(norm_path(&p.rel_path)).or_default().push(p);
    }
    for syms in map.values_mut() {
        syms.sort_by_key(|p| (p.start_line, p.end_line, p.id.as_str()));
    }
    map
}

fn match_indexed_file<'a>(
    sf: &str,
    index: &'a BTreeMap<String, Vec<&SymbolPayload>>,
) -> Option<&'a str> {
    let norm = norm_path(sf);
    if let Some((k, _)) = index.get_key_value(&norm) {
        return Some(k.as_str());
    }
    index
        .keys()
        .filter(|rel| {
            norm.ends_with(rel.as_str())
                && norm
                    .as_bytes()
                    .get(norm.len().saturating_sub(rel.len() + 1))
                    == Some(&b'/')
        })
        .max_by_key(|rel| rel.len())
        .map(String::as_str)
}

fn resolve_lcov_fn(
    db: &CodeGraphDb,
    name: &str,
    fn_line: Option<usize>,
    file_syms: Option<&Vec<&SymbolPayload>>,
) -> Option<String> {
    let tail = sym_tail(name);
    if let Some(syms) = file_syms {
        if let Some(line) = fn_line {
            let hit = syms
                .iter()
                .filter(|p| is_callable(&p.kind) && p.start_line <= line && line <= p.end_line)
                .min_by_key(|p| {
                    let mismatch = usize::from(p.name != name && p.name != tail);
                    (mismatch, p.end_line.saturating_sub(p.start_line))
                });
            if let Some(s) = hit {
                return Some(s.id.clone());
            }
        }
        if let Some(s) = syms.iter().find(|p| {
            is_callable(&p.kind) && (p.qualified_name == name || p.name == name || p.name == tail)
        }) {
            return Some(s.id.clone());
        }
    }
    db.resolve_target_cell(name).ok().or_else(|| {
        (tail != name)
            .then(|| db.resolve_target_cell(tail).ok())
            .flatten()
    })
}

fn da_coverage(da: &BTreeMap<usize, u64>, start: usize, end: usize) -> Option<(u64, usize, usize)> {
    let (mut total, mut hit, mut max_h) = (0usize, 0usize, 0u64);
    for (_, &h) in da.range(start..=end) {
        total += 1;
        if h > 0 {
            hit += 1;
            max_h = max_h.max(h);
        }
    }
    (total > 0).then_some((max_h, hit, total))
}

#[allow(clippy::too_many_arguments)]
fn make_cov_rec(
    cell_id: String,
    hits: u64,
    fn_name: &str,
    lines_hit: Option<usize>,
    lines_total: Option<usize>,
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

fn opt_nonempty_str<'a>(
    obj: &'a Map<String, Value>,
    key: &str,
    ln: usize,
) -> Result<Option<&'a str>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.trim())),
        Some(_) => Err(bad_input(format!(
            "invalid trace JSONL at line {ln}: `{key}` must be a non-empty string"
        ))),
    }
}

fn resolve_sym(db: &CodeGraphDb, raw: &str) -> String {
    db.resolve_target_cell(raw)
        .ok()
        .or_else(|| {
            let tail = sym_tail(raw);
            (tail != raw)
                .then(|| db.resolve_target_cell(tail).ok())
                .flatten()
        })
        .unwrap_or_else(|| raw.to_owned())
}

fn is_callable(kind: &str) -> bool {
    matches!(kind, "function" | "method")
}
fn sym_tail(name: &str) -> &str {
    name.rsplit("::")
        .next()
        .and_then(|s| s.rsplit('.').next())
        .unwrap_or(name)
}
fn norm_path(path: &str) -> String {
    let mut norm = path.replace('\\', "/");
    while let Some(s) = norm.strip_prefix("./") {
        norm = s.to_owned();
    }
    norm
}
fn sanitize(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

//! LCOV and JSONL trace parsing and symbol-resolution helpers for `dynamic_evidence`.

use crate::error::{CodeGraphenError, Result};
use crate::model::SymbolPayload;
use crate::storage::{CodeGraphDb, IndexedFileRecord};
use crate::xiryu_symhash::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct CoverageWitness {
    pub(crate) hits: u64,
    pub(crate) covered: bool,
    pub(crate) source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) fn_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) lines_hit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) lines_total: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target_code_sha256: Option<String>,
    pub(crate) review_status: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct TraceWitness {
    pub(crate) kind: String,
    pub(crate) count: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) tests: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target_code_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) subject_code_sha256: Option<String>,
    pub(crate) review_status: String,
}

#[derive(Default)]
pub(crate) struct LcovSection {
    pub(crate) file_path: String,
    pub(crate) fn_lines: BTreeMap<String, usize>,
    pub(crate) fn_hits: BTreeMap<String, u64>,
    pub(crate) da_hits: BTreeMap<usize, u64>,
}

#[derive(Default)]
pub(crate) struct TraceCallAgg {
    pub(crate) count: u64,
    pub(crate) tests: BTreeSet<String>,
}

pub(crate) fn bad_input(msg: impl Into<String>) -> CodeGraphenError {
    CodeGraphenError::InvalidInput(msg.into())
}

pub(crate) fn parse_lcov_sections(raw: &str) -> Result<Vec<LcovSection>> {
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
        } else if is_core_lcov_data(t) {
            parse_lcov_data(t, ln, &mut cur)?;
        } else if !is_lcov_tag_directive(t) {
            return Err(bad_input(format!(
                "invalid LCOV directive at line {ln}: {t:?}"
            )));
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

fn is_core_lcov_data(t: &str) -> bool {
    t.starts_with("FN:") || t.starts_with("FNDA:") || t.starts_with("DA:")
}

/// Returns true for uppercase `TAG:...` LCOV metadata/extension directives (including
/// lcov 2.x `FNL:`, `FNA:`, `VER:`, `TN:`, `BRDA:`, etc.) so unknown tags are ignored
/// without accepting arbitrary non-LCOV text.
fn is_lcov_tag_directive(t: &str) -> bool {
    let Some((tag, _)) = t.split_once(':') else {
        return false;
    };
    let mut bytes = tag.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_uppercase() && bytes.all(|b| b.is_ascii_uppercase() || b == b'_')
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

pub(crate) fn build_file_symbol_index(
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

fn is_external_registry_or_vendor_path(norm: &str) -> bool {
    const SEGMENTS: &[&str] = &[
        ".cargo/registry/",
        ".cargo/git/",
        "node_modules/",
        "site-packages/",
        "dist-packages/",
        ".venv/",
        "venv/",
    ];
    let padded = format!("/{norm}");
    SEGMENTS
        .iter()
        .any(|seg| padded.contains(&format!("/{seg}")))
}

fn is_abs_norm_path(norm: &str) -> bool {
    norm.starts_with('/')
        || (norm.len() >= 3
            && norm.as_bytes()[0].is_ascii_alphabetic()
            && norm.as_bytes()[1] == b':'
            && norm.as_bytes()[2] == b'/')
}

pub(crate) fn match_indexed_file<'a>(
    sf: &str,
    repo_root: Option<&str>,
    index: &'a BTreeMap<String, Vec<&SymbolPayload>>,
) -> Option<&'a str> {
    let norm = norm_path(sf);
    if is_external_registry_or_vendor_path(&norm) {
        return None;
    }
    if is_abs_norm_path(&norm) {
        if let Some(root) = repo_root {
            let mut prefixes = vec![norm_path(root).trim_end_matches('/').to_owned()];
            if let Ok(canon) = std::fs::canonicalize(root) {
                let c = norm_path(&canon.to_string_lossy())
                    .trim_end_matches('/')
                    .to_owned();
                if c != prefixes[0] {
                    prefixes.push(c);
                }
            }
            for prefix in prefixes {
                if !prefix.is_empty() {
                    if let Some(rest) = norm.strip_prefix(&prefix) {
                        if let Some(rel) = rest.strip_prefix('/') {
                            return index.get_key_value(rel).map(|(k, _)| k.as_str());
                        }
                    }
                }
            }
            return None;
        }
    }
    index.get_key_value(&norm).map(|(k, _)| k.as_str())
}

/// Resolves an LCOV `FNDA:` symbol strictly within the matched `SF:` file.
/// Unmatched external files (`file_syms = None`) are never mapped repo-wide.
pub(crate) fn resolve_lcov_fn(
    name: &str,
    fn_line: Option<usize>,
    file_syms: Option<&Vec<&SymbolPayload>>,
) -> Option<String> {
    let syms = file_syms?;
    let tail = sym_tail(name);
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
    if let Some(s) = syms
        .iter()
        .find(|p| is_callable(&p.kind) && (p.qualified_name == name || p.name == name))
    {
        return Some(s.id.clone());
    }
    let tail_matches: Vec<_> = syms
        .iter()
        .filter(|p| is_callable(&p.kind) && p.name == tail)
        .collect();
    (tail_matches.len() == 1).then(|| tail_matches[0].id.clone())
}

/// Computes DA-line coverage for a function span, excluding the declaration line
/// (`start`) when `end > start` so Python `def` lines run at import time do not
/// falsely mark the function covered.
pub(crate) fn da_coverage(
    da: &BTreeMap<usize, u64>,
    start: usize,
    end: usize,
) -> Option<(u64, usize, usize)> {
    if start == 0 || end < start {
        return None;
    }
    let body_start = if end > start { start + 1 } else { start };
    let (mut total, mut hit, mut max_h) = (0usize, 0usize, 0u64);
    for (_, &h) in da.range(body_start..=end) {
        total += 1;
        if h > 0 {
            hit += 1;
            max_h = max_h.max(h);
        }
    }
    (total > 0).then_some((max_h, hit, total))
}

/// Computes lowercase hex SHA-256 for `rel_path` from disk when `repo_root` is set,
/// falling back to the indexed file record watermark.
pub(crate) fn compute_file_sha256(
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    repo_root: Option<&str>,
    rel_path: &str,
) -> Option<String> {
    if let Some(root) = repo_root {
        if let Ok(bytes) = std::fs::read(Path::new(root).join(rel_path)) {
            return Some(sha256_hex(&bytes));
        }
    }
    indexed_files.get(rel_path).map(|f| f.sha256.clone())
}

pub(crate) fn opt_nonempty_str<'a>(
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

/// Resolves a trace symbol strictly via exact cell ID or unambiguous
/// `db.resolve_target_cell(raw)` match; never falls back to a tail name.
pub(crate) fn resolve_sym(db: &CodeGraphDb, raw: &str) -> Option<String> {
    db.resolve_target_cell(raw).ok()
}

pub(crate) fn is_callable(kind: &str) -> bool {
    matches!(kind, "function" | "method")
}

fn sym_tail(name: &str) -> &str {
    name.rsplit("::")
        .next()
        .and_then(|s| s.rsplit('.').next())
        .unwrap_or(name)
}

pub(crate) fn norm_path(path: &str) -> String {
    let mut norm = path.replace('\\', "/");
    while let Some(s) = norm.strip_prefix("./") {
        norm = s.to_owned();
    }
    norm
}

pub(crate) fn sanitize(raw: &str) -> String {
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

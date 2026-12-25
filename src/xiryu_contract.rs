//! `xiryu-contract-evidence/v1` envelope parser and target-code freshness helpers
//! (`CAPHTECH/codegraphen#8`).

use crate::error::{CodeGraphenError, Result};
use crate::storage::{CodeGraphDb, IndexedFileRecord};
use crate::xiryu::{extract_witness, XiryuCodeRef, XiryuWitness};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

/// Expands a `xiryu-contract-evidence/v1` JSON envelope into [`XiryuWitness`] entries.
///
/// Preserves `contract`, `domain`, `spec`, `diff_status`, `judgment_status`,
/// `trace_check_status`, merges structured `evidence.code_refs` with manifest string
/// `records[].code_refs`, normalizes status fail-closed, and forces `review_status = "unreviewed"`.
pub(crate) fn parse_contract_evidence_envelope(val: &Value) -> Result<Vec<XiryuWitness>> {
    let records = val
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            CodeGraphenError::InvalidInput(
                "xiryu-contract-evidence/v1 payload missing `records` array".to_owned(),
            )
        })?;
    let manifest_parent = val
        .get("manifest")
        .and_then(Value::as_str)
        .and_then(|m| Path::new(m).parent())
        .filter(|p| !p.as_os_str().is_empty());

    let mut out = Vec::with_capacity(records.len());
    for rec in records {
        if !rec.is_object() {
            continue;
        }
        let ev = rec.get("evidence").filter(|v| v.is_object());
        let domain = rec.get("domain").and_then(Value::as_str);
        let mut w = extract_witness(ev.unwrap_or(&Value::Null), Some(rec), domain);

        let raw_status = ev
            .and_then(|e| e.get("status").and_then(Value::as_str))
            .or_else(|| rec.get("status").and_then(Value::as_str))
            .unwrap_or(w.status.as_str());
        w.status = normalize_contract_status(raw_status, &w.scope_kind);

        if let Some(spec) = rec.get("spec").and_then(Value::as_str) {
            w.spec = Some(resolve_manifest_spec_path(manifest_parent, spec));
        }
        w.contract = opt_str(rec, "contract");
        w.diff_status = opt_str(rec, "diff_status");
        w.judgment_status = opt_str(rec, "judgment_status");
        w.trace_check_status = opt_str(rec, "trace_check_status");
        w.schema = ev
            .and_then(|e| e.get("schema").and_then(Value::as_str))
            .unwrap_or("xiryu-contract-evidence/v1")
            .to_owned();

        if let Some(arr) = rec.get("code_refs").and_then(Value::as_array) {
            for item in arr {
                let Some(raw) = item.as_str() else {
                    continue;
                };
                let Some(parsed) = parse_code_ref_str(raw) else {
                    continue;
                };
                let dup = w
                    .code_refs
                    .iter()
                    .any(|c| c.path == parsed.path && c.symbol == parsed.symbol);
                if !dup {
                    w.code_refs.push(parsed);
                }
            }
        }
        w.review_status = "unreviewed".to_owned();
        out.push(w);
    }
    Ok(out)
}

fn normalize_contract_status(raw: &str, scope_kind: &str) -> String {
    match raw {
        "PASS" if matches!(scope_kind, "unbounded_proof" | "bounded_check") => {
            "VERIFIED".to_owned()
        }
        "PASS" => "PASS".to_owned(),
        "FAIL" => "VIOLATION".to_owned(),
        other => other.to_owned(),
    }
}

fn resolve_manifest_spec_path(manifest_parent: Option<&Path>, raw_spec: &str) -> String {
    let spec_path = Path::new(raw_spec);
    if !spec_path.is_absolute() {
        if let Some(parent) = manifest_parent {
            let joined = parent.join(spec_path);
            if joined.is_file() {
                return joined.to_string_lossy().into_owned();
            }
        }
    }
    raw_spec.to_owned()
}

fn parse_code_ref_str(raw: &str) -> Option<XiryuCodeRef> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (left, symbol) = match trimmed.split_once('#') {
        Some((p, s)) => {
            let sym = s.trim();
            (p.trim(), (!sym.is_empty()).then(|| sym.to_owned()))
        }
        None => (trimmed, None),
    };
    let (path, line) = match left.rsplit_once(':') {
        Some((p, l)) if !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()) => {
            (p.trim(), l.parse::<usize>().ok())
        }
        _ => (left, None),
    };
    if path.is_empty() {
        return None;
    }
    Some(XiryuCodeRef {
        path: path.replace('\\', "/"),
        symbol,
        line,
        role: "contract".to_owned(),
        decl: None,
        id: None,
    })
}

fn opt_str(obj: &Value, key: &str) -> Option<String> {
    obj.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// Resolves the repository-relative source path for a code cell or `XiryuCodeRef`.
pub(crate) fn target_code_rel_path(
    db: &CodeGraphDb,
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    repo_root: Option<&str>,
    cell_id: &str,
    code_ref: Option<&XiryuCodeRef>,
) -> Option<String> {
    if let Ok(Some(p)) = db.load_payload(cell_id) {
        return Some(p.rel_path);
    }
    if let Some(rest) = cell_id.strip_prefix("file:") {
        return Some(rest.to_owned());
    }
    code_ref.and_then(|cr| match_indexed_path(indexed_files, repo_root, &cr.path))
}

/// Computes the current lowercase hex SHA-256 of `rel_path`, reading disk when available
/// (catching both synced and unsynced edits) and falling back to `indexed_files`.
pub(crate) fn current_code_sha256(
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    repo_root: Option<&str>,
    rel_path: &str,
) -> Option<String> {
    if let Some(root) = repo_root {
        let full = Path::new(root).join(rel_path);
        if let Ok(bytes) = std::fs::read(full) {
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            let digest = hasher.finalize();
            let mut hex = String::with_capacity(digest.len() * 2);
            for b in digest {
                use std::fmt::Write;
                let _ = write!(&mut hex, "{b:02x}");
            }
            return Some(hex);
        }
    }
    indexed_files.get(rel_path).map(|f| f.sha256.clone())
}

/// Returns `true` iff the recorded `target_code_sha256` matches the current file hash.
pub(crate) fn is_target_code_fresh(
    db: &CodeGraphDb,
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    repo_root: Option<&str>,
    cell_id: &str,
    code_ref: Option<&XiryuCodeRef>,
    recorded_sha: Option<&str>,
) -> bool {
    let rel = target_code_rel_path(db, indexed_files, repo_root, cell_id, code_ref);
    let cur = rel
        .as_deref()
        .and_then(|r| current_code_sha256(indexed_files, repo_root, r));
    match (recorded_sha, cur.as_deref()) {
        (Some(exp), Some(actual)) => exp == actual,
        (None, None) => true,
        _ => false,
    }
}

pub(crate) fn match_indexed_path(
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    repo_root: Option<&str>,
    raw_path: &str,
) -> Option<String> {
    let norm = normalize_path(raw_path, repo_root);
    if norm.is_empty() {
        return None;
    }
    if indexed_files.contains_key(&norm) {
        return Some(norm);
    }
    let suffix = format!("/{norm}");
    let mut matches = indexed_files.keys().filter(|k| k.ends_with(&suffix));
    let first = matches.next()?.clone();
    matches.next().is_none().then_some(first)
}

pub(crate) fn normalize_path(raw: &str, repo_root: Option<&str>) -> String {
    let mut s = raw.trim().replace('\\', "/");
    if let Some(root) = repo_root {
        let norm_root = root.trim_end_matches('/').replace('\\', "/");
        if let Some(rest) = s.strip_prefix(&norm_root).and_then(|r| r.strip_prefix('/')) {
            s = rest.to_owned();
        }
    }
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_owned();
    }
    s
}

//! Zero-config discovery and fingerprint-gated auto-ingestion of local
//! evidence artifacts during `sync` (never invokes external processes).

use crate::error::Result;
use crate::storage::CodeGraphDb;
use higher_graphen_core::Id;
use serde_json::Value;
use std::path::{Path, PathBuf};

const AUTO_EVIDENCE_FP_KEY: &str = "auto_evidence_fingerprint";

struct DiscoveredEvidence {
    rel_path: String,
    abs_path: PathBuf,
    format: &'static str,
    fingerprint_part: String,
}

fn file_stamp(path: &Path) -> (u64, u128) {
    let Ok(meta) = std::fs::metadata(path) else {
        return (0, 0);
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    (meta.len(), mtime)
}

fn sniff_json_evidence_format(path: &Path) -> &'static str {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return "witness";
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return "witness";
    };
    if val
        .get("schema")
        .and_then(Value::as_str)
        .is_some_and(|s| s.starts_with("xiryu-"))
    {
        "xiryu"
    } else {
        "witness"
    }
}

fn push_if_file(out: &mut Vec<DiscoveredEvidence>, repo_root: &Path, rel: &str, fmt: &'static str) {
    let abs = repo_root.join(rel);
    if !abs.is_file() {
        return;
    }
    let (len, mtime) = file_stamp(&abs);
    out.push(DiscoveredEvidence {
        rel_path: rel.to_owned(),
        abs_path: abs,
        format: fmt,
        fingerprint_part: format!("{rel}:{fmt}:{len}:{mtime}"),
    });
}

fn discover_evidence_files(repo_root: &Path) -> Vec<DiscoveredEvidence> {
    let mut out = Vec::new();
    push_if_file(&mut out, repo_root, ".codegraphen/index.scip", "scip");

    let ev_dir = repo_root.join(".codegraphen/evidence");
    if ev_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&ev_dir) {
            let mut json_files: Vec<(String, PathBuf)> = entries
                .flatten()
                .filter_map(|e| {
                    let p = e.path();
                    if !p.is_file() {
                        return None;
                    }
                    let name = e.file_name().to_str()?.to_owned();
                    let is_json = name.to_ascii_lowercase().ends_with(".json");
                    is_json.then_some((name, p))
                })
                .collect();
            json_files.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, abs) in json_files {
                let rel = format!(".codegraphen/evidence/{name}");
                let fmt = sniff_json_evidence_format(&abs);
                let (len, mtime) = file_stamp(&abs);
                out.push(DiscoveredEvidence {
                    rel_path: rel.clone(),
                    abs_path: abs,
                    format: fmt,
                    fingerprint_part: format!("{rel}:{fmt}:{len}:{mtime}"),
                });
            }
        }
    }

    for lcov in [
        ".codegraphen/lcov.info",
        "coverage/lcov.info",
        "target/llvm-cov/lcov.info",
        "lcov.info",
    ] {
        push_if_file(&mut out, repo_root, lcov, "lcov");
    }
    push_if_file(&mut out, repo_root, ".codegraphen/trace.jsonl", "trace");
    out
}

fn compute_fingerprint(items: &[DiscoveredEvidence]) -> String {
    if items.is_empty() {
        return String::new();
    }
    items
        .iter()
        .map(|i| i.fingerprint_part.as_str())
        .collect::<Vec<_>>()
        .join("|")
}

/// Read-only check verifying auto-discovered evidence artifacts match the persisted fingerprint.
pub(crate) fn auto_evidence_in_sync(db: &CodeGraphDb, repo_root: &Path, enabled: bool) -> bool {
    if !enabled {
        return true;
    }
    let items = discover_evidence_files(repo_root);
    let expected = compute_fingerprint(&items);
    if expected.is_empty() {
        return true;
    }
    db.space_store()
        .get_meta(AUTO_EVIDENCE_FP_KEY)
        .ok()
        .flatten()
        .as_deref()
        == Some(expected.as_str())
}

/// Discovers and ingests local evidence artifacts when their fingerprint has changed.
/// Malformed individual files are skipped gracefully so `sync` never fails on stray JSON.
pub(crate) fn sync_auto_evidence(
    db: &mut CodeGraphDb,
    space_id: &Id,
    repo_root: &Path,
    enabled: bool,
) -> Result<usize> {
    if !enabled {
        return Ok(0);
    }
    let items = discover_evidence_files(repo_root);
    let fp = compute_fingerprint(&items);
    let stored = db.space_store().get_meta(AUTO_EVIDENCE_FP_KEY)?;
    if fp.is_empty() {
        if stored.as_deref().is_some_and(|v| !v.is_empty()) {
            db.space_store_mut().set_meta(AUTO_EVIDENCE_FP_KEY, "")?;
        }
        return Ok(0);
    }
    if stored.as_deref() == Some(fp.as_str()) {
        return Ok(0);
    }

    let mut ingested = 0usize;
    for item in &items {
        let _ = &item.rel_path;
        if let Ok(rep) = crate::hg_math_cmd::run_evidence_mut(
            db,
            space_id,
            "ingest",
            Some(item.format),
            Some(&item.abs_path),
            20,
        ) {
            ingested += rep.record_count;
        }
    }
    db.space_store_mut().set_meta(AUTO_EVIDENCE_FP_KEY, &fp)?;
    let _ = db
        .space_store()
        .connection()
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    Ok(ingested)
}

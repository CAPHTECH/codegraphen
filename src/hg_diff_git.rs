//! Git diff hunk parsing, contract-delta scanning, and structural commit diffs.

use crate::error::Result;
use crate::storage::CodeGraphDb;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

pub(crate) fn collect_git_diff_text(repo_root: &Path, git_ref: Option<&str>) -> Result<String> {
    let trimmed_ref = git_ref.map(str::trim).filter(|s| !s.is_empty());
    let invocations: Vec<Vec<&str>> = match trimmed_ref {
        Some(r) => vec![vec!["diff", "--unified=0", r]],
        None => vec![
            vec!["diff", "--unified=0"],
            vec!["diff", "--unified=0", "--cached"],
        ],
    };
    let mut combined = String::new();
    for args in invocations {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(&args)
            .output()?;
        if !output.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&text);
    }
    Ok(combined)
}

pub(crate) fn extract_contract_deltas_from_diff(text: &str) -> Vec<String> {
    const MARKERS: &[&str] = &[
        "pub fn ",
        "pub struct ",
        "pub enum ",
        "pub trait ",
        "CREATE TABLE",
        "ALTER TABLE",
        "ADD COLUMN",
        "SCHEMA_VERSION",
        "EXTRACTOR_VERSION",
    ];
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut current_file: Option<String> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("+++ b/") {
            let t = rest.trim();
            current_file = if t == "/dev/null" {
                None
            } else {
                Some(t.to_owned())
            };
            continue;
        }
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        let is_delta = line.starts_with('+') || line.starts_with('-');
        if !is_delta {
            continue;
        }
        let body = line[1..].trim();
        if !MARKERS.iter().any(|m| body.contains(m)) {
            continue;
        }
        let sign = &line[..1];
        let compact: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
        let clipped = if compact.chars().count() > 110 {
            let mut s: String = compact.chars().take(107).collect();
            s.push_str("...");
            s
        } else {
            compact
        };
        let rel = current_file.as_deref().unwrap_or("unknown");
        let formatted = format!("{rel}: {sign}{clipped}");
        if seen.insert(formatted.clone()) {
            out.push(formatted);
            if out.len() >= 12 {
                return out;
            }
        }
    }
    out
}

pub(crate) fn extract_commit_summary(repo_root: &Path, range: &str) -> Option<String> {
    let head_ref = range
        .split_once("..")
        .map(|(_, h)| h.trim_start_matches('.'))
        .unwrap_or(range)
        .trim();
    if head_ref.is_empty() {
        return None;
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["log", "-n", "1", "--format=%h %s%n%b", head_ref])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(3)
        .map(str::to_owned)
        .collect();
    if lines.is_empty() {
        return None;
    }
    let joined = lines.join(" | ");
    if joined.chars().count() > 280 {
        let mut s: String = joined.chars().take(277).collect();
        s.push_str("...");
        Some(s)
    } else {
        Some(joined)
    }
}

pub(crate) fn compute_structural_commit_diff(
    db: &CodeGraphDb,
    repo_root: &Path,
    range: &str,
) -> (Vec<String>, Vec<String>, BTreeSet<String>) {
    let Some((base_ref, head_ref)) = range.split_once("..") else {
        return (Vec::new(), Vec::new(), BTreeSet::new());
    };
    let head_ref = head_ref.trim_start_matches('.');
    let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["diff", "--name-status", base_ref, head_ref])
        .output()
    else {
        return (Vec::new(), Vec::new(), BTreeSet::new());
    };
    if !out.status.success() {
        return (Vec::new(), Vec::new(), BTreeSet::new());
    }
    let reg = crate::analyzer::AnalyzerRegistry::with_defaults();
    let mut crates = BTreeSet::new();

    struct FileDiffWork {
        old_rel: String,
        rel: String,
        before_spec: Option<String>,
        after_spec: Option<String>,
    }
    let mut work_items: Vec<FileDiffWork> = Vec::new();
    let mut batch_specs: Vec<String> = Vec::new();

    for line in String::from_utf8_lossy(&out.stdout).lines().take(40) {
        let mut cols = line.split('\t');
        let Some(status) = cols.next() else {
            continue;
        };
        let Some(rel_raw) = cols.next() else {
            continue;
        };
        let is_rename_or_copy = status.starts_with('R') || status.starts_with('C');
        let old_rel = rel_raw.replace('\\', "/");
        let rel = if is_rename_or_copy {
            cols.next().unwrap_or(rel_raw).replace('\\', "/")
        } else {
            old_rel.clone()
        };
        if let Some(c) = rel
            .strip_prefix("crates/")
            .and_then(|r| r.split('/').next())
        {
            crates.insert(c.to_owned());
        }
        let has_before_analyzer = !status.starts_with('A')
            && !status.starts_with('C')
            && reg.analyzer_for_path(Path::new(&old_rel)).is_some();
        let has_after_analyzer =
            !status.starts_with('D') && reg.analyzer_for_path(Path::new(&rel)).is_some();
        if !has_before_analyzer && !has_after_analyzer {
            continue;
        }
        let before_spec = if has_before_analyzer {
            let s = format!("{base_ref}:{old_rel}");
            batch_specs.push(s.clone());
            Some(s)
        } else {
            None
        };
        let after_spec = if has_after_analyzer {
            let s = format!("{head_ref}:{rel}");
            batch_specs.push(s.clone());
            Some(s)
        } else {
            None
        };
        work_items.push(FileDiffWork {
            old_rel,
            rel,
            before_spec,
            after_spec,
        });
    }

    if work_items.is_empty() {
        return (Vec::new(), Vec::new(), crates);
    }

    let blobs = git_show_blobs_batch(repo_root, &batch_specs);

    // Parallelize per-file tree-sitter extraction across CPU cores while preserving
    // exact deterministic output ordering.
    type FileDiffResult = (String, Option<String>, Vec<String>);
    let extract_one = |an_reg: &crate::analyzer::AnalyzerRegistry,
                       item: &FileDiffWork|
     -> FileDiffResult {
        let before_syms = item
            .before_spec
            .as_deref()
            .and_then(|s| blobs.get(s))
            .zip(an_reg.analyzer_for_path(Path::new(&item.old_rel)))
            .and_then(|(s, analyzer)| analyzer.extract_file(&item.old_rel, s).ok())
            .map(|f| {
                f.symbols
                    .into_iter()
                    .filter(|sy| sy.kind != crate::model::SymbolKind::File)
                    .map(|sy| (sy.qualified_name, (sy.signature, sy.snippet)))
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();
        let after_syms = item
            .after_spec
            .as_deref()
            .and_then(|s| blobs.get(s))
            .zip(an_reg.analyzer_for_path(Path::new(&item.rel)))
            .and_then(|(s, analyzer)| analyzer.extract_file(&item.rel, s).ok())
            .map(|f| {
                f.symbols
                    .into_iter()
                    .filter(|sy| sy.kind != crate::model::SymbolKind::File)
                    .map(|sy| (sy.qualified_name, (sy.signature, sy.snippet)))
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();

        let (mut added, mut sig_chg, mut body_chg, mut removed) = (0usize, 0usize, 0usize, 0usize);
        let mut changed_names = Vec::new();
        for (qname, (asig, asnip)) in &after_syms {
            match before_syms.get(qname) {
                None => {
                    added += 1;
                    changed_names.push(qname.clone());
                }
                Some((bsig, _)) if bsig != asig => {
                    sig_chg += 1;
                    changed_names.push(qname.clone());
                }
                Some((_, bsnip)) if bsnip != asnip => {
                    body_chg += 1;
                    changed_names.push(qname.clone());
                }
                _ => {}
            }
        }
        for qname in before_syms.keys() {
            if !after_syms.contains_key(qname) {
                removed += 1;
            }
        }
        let summary = if added + sig_chg + body_chg + removed > 0 {
            let short = item.rel.rsplit('/').next().unwrap_or(&item.rel);
            let sample: Vec<&str> = changed_names
                .iter()
                .take(4)
                .map(|n| n.rsplit("::").next().unwrap_or(n))
                .collect();
            if sample.is_empty() {
                Some(format!(
                    "{short}: +{added} ~sig:{sig_chg} ~body:{body_chg} -{removed}"
                ))
            } else {
                Some(format!(
                    "{short}: +{added} ~sig:{sig_chg} ~body:{body_chg} -{removed} [{}]",
                    sample.join(", ")
                ))
            }
        } else {
            None
        };
        (item.rel.clone(), summary, changed_names)
    };

    let n_threads = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .min(work_items.len());
    let parsed_results: Vec<FileDiffResult> = if n_threads <= 1 {
        work_items
            .iter()
            .map(|item| extract_one(&reg, item))
            .collect()
    } else {
        let chunk_size = work_items.len().div_ceil(n_threads);
        let mut per_chunk: Vec<Vec<FileDiffResult>> = std::thread::scope(|scope| {
            let handles: Vec<_> = work_items
                .chunks(chunk_size)
                .map(|chunk| {
                    scope.spawn(move || {
                        let local_reg = crate::analyzer::AnalyzerRegistry::with_defaults();
                        chunk
                            .iter()
                            .map(|item| extract_one(&local_reg, item))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| match h.join() {
                    Ok(chunk_res) => chunk_res,
                    Err(payload) => std::panic::resume_unwind(payload),
                })
                .collect()
        });
        let mut flat = Vec::with_capacity(work_items.len());
        for chunk_res in per_chunk.drain(..) {
            flat.extend(chunk_res);
        }
        flat
    };

    let mut summaries = Vec::new();
    let mut matched_ids = Vec::new();
    let mut seen_ids = BTreeSet::new();
    for (rel, summary, changed_names) in parsed_results {
        if let Some(s) = summary {
            summaries.push(s);
        }
        if changed_names.is_empty() {
            continue;
        }
        let file_syms = db.load_file_symbol_ids_by_qname(&rel).unwrap_or_default();
        for qname in changed_names.into_iter().take(12) {
            let resolved = file_syms
                .get(&qname)
                .cloned()
                .or_else(|| db.resolve_target_cell(&qname).ok());
            if let Some(cid) = resolved {
                if seen_ids.insert(cid.clone()) {
                    matched_ids.push(cid);
                }
            }
        }
    }
    (summaries, matched_ids, crates)
}

/// Fetches multiple git blob objects in a single `git cat-file --batch` subprocess,
/// avoiding `2*N` per-file `git show` spawns.
pub(crate) fn git_show_blobs_batch(repo_root: &Path, specs: &[String]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if specs.is_empty() {
        return out;
    }
    // Deduplicate specs while keeping request order so each response aligns 1:1.
    let mut unique_specs: Vec<&str> = Vec::with_capacity(specs.len());
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for s in specs {
        if seen.insert(s.as_str()) {
            unique_specs.push(s.as_str());
        }
    }

    let Ok(mut child) = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return out;
    };

    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.wait();
        return out;
    };
    let Some(stdout) = child.stdout.take() else {
        drop(stdin);
        let _ = child.wait();
        return out;
    };

    let mut payload = String::new();
    for s in &unique_specs {
        payload.push_str(s);
        payload.push('\n');
    }

    std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            let _ = stdin.write_all(payload.as_bytes());
            drop(stdin);
        });

        let mut reader = BufReader::new(stdout);
        let mut header = String::new();
        for &spec in &unique_specs {
            header.clear();
            let Ok(n) = reader.read_line(&mut header) else {
                break;
            };
            if n == 0 {
                break;
            }
            let trimmed = header.trim_end_matches(['\r', '\n']);
            if trimmed.ends_with(" missing") || trimmed.ends_with(" ambiguous") {
                continue;
            }
            let mut parts = trimmed.split_ascii_whitespace();
            let Some(_oid) = parts.next() else {
                continue;
            };
            let Some(obj_type) = parts.next() else {
                continue;
            };
            let Some(size_str) = parts.next() else {
                continue;
            };
            let Ok(size) = size_str.parse::<usize>() else {
                continue;
            };
            let mut buf = vec![0u8; size];
            if reader.read_exact(&mut buf).is_err() {
                break;
            }
            // Consume the single trailing newline emitted after each object body.
            let mut nl = [0u8; 1];
            let _ = reader.read_exact(&mut nl);
            if obj_type == "blob" {
                out.insert(spec.to_owned(), String::from_utf8_lossy(&buf).into_owned());
            }
        }
        let _ = writer.join();
    });
    let _ = child.wait();
    out
}

/// Parses `git diff --unified=0` into changed symbol IDs via `load_symbols_in_line_ranges`.
/// When `git_ref` is empty or `None`, merges both unstaged and staged (`--cached`) diffs.
pub fn resolve_git_diff_symbols(
    db: &CodeGraphDb,
    repo_root: &Path,
    git_ref: Option<&str>,
) -> Result<Vec<String>> {
    let hunks = collect_git_diff_hunks(repo_root, git_ref)?;
    let mut ids = Vec::new();
    let mut seen = BTreeSet::new();
    for (rel_path, ranges) in hunks {
        for cid in db.load_symbols_in_line_ranges(&rel_path, &ranges)? {
            if seen.insert(cid.clone()) {
                ids.push(cid);
            }
        }
    }
    Ok(ids)
}

fn collect_git_diff_hunks(
    repo_root: &Path,
    git_ref: Option<&str>,
) -> Result<BTreeMap<String, Vec<(usize, usize)>>> {
    let text = collect_git_diff_text(repo_root, git_ref)?;
    Ok(parse_unified_diff_hunks(&text))
}

pub(crate) fn resolve_git_diff_breakdown_from_text(
    db: &CodeGraphDb,
    diff_text: &str,
) -> Result<(Vec<String>, BTreeSet<String>)> {
    let hunks = parse_unified_diff_hunks(diff_text);
    let mut all_ids = Vec::new();
    let mut seen_all = BTreeSet::new();
    let mut prod_ids = Vec::new();
    let mut seen_prod = BTreeSet::new();
    let mut co_changed_test_ids = BTreeSet::new();

    for (rel_path, ranges) in hunks {
        let is_test_file = crate::storage::is_test_rel_path(&rel_path);
        for cid in db.load_symbols_in_line_ranges(&rel_path, &ranges)? {
            let is_test = is_test_file || db.load_cell_info(&cid)?.is_some_and(|info| info.is_test);
            if seen_all.insert(cid.clone()) {
                all_ids.push(cid.clone());
            }
            if is_test {
                co_changed_test_ids.insert(cid);
            } else if seen_prod.insert(cid.clone()) {
                prod_ids.push(cid);
            }
        }
        // For dedicated test files (e.g. `tests/issue_12_japanese_word_order.rs`),
        // editing a helper or fixture counts all test callables in that file as co-changed.
        if is_test_file {
            for cid in db.load_symbols_in_line_ranges(&rel_path, &[])? {
                co_changed_test_ids.insert(cid);
            }
        }
    }
    let targets = if !prod_ids.is_empty() {
        prod_ids
    } else {
        all_ids
    };
    Ok((targets, co_changed_test_ids))
}

/// Parses `git diff --unified=0` output into `rel_path -> Vec<(start_line, end_line)>`.
fn parse_unified_diff_hunks(diff: &str) -> BTreeMap<String, Vec<(usize, usize)>> {
    let mut map: BTreeMap<String, Vec<(usize, usize)>> = BTreeMap::new();
    let mut current_file: Option<String> = None;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("+++ b/") {
            let trimmed = rest.trim();
            if trimmed != "/dev/null" {
                current_file = Some(trimmed.to_owned());
            } else {
                current_file = None;
            }
        } else if let Some(hunk) = line.strip_prefix("@@ ") {
            let Some(ref rel_path) = current_file else {
                continue;
            };
            // Parse `+<start>[,<count>]`
            if let Some(plus_part) = hunk.split_whitespace().find(|tok| tok.starts_with('+')) {
                let raw = &plus_part[1..];
                let (start_s, count_s) = raw.split_once(',').unwrap_or((raw, "1"));
                if let Ok(start) = start_s.parse::<usize>() {
                    let count = count_s.parse::<usize>().unwrap_or(1).max(1);
                    let s = start.max(1);
                    let e = s + count - 1;
                    map.entry(rel_path.clone()).or_default().push((s, e));
                }
            }
        }
    }
    map
}

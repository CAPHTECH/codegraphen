//! `xiryu-contract-evidence/v1` envelope parser and target-code freshness helpers
//! (`CAPHTECH/codegraphen#8`).

use crate::analyzer::AnalyzerRegistry;
use crate::error::{CodeGraphenError, Result};
use crate::model::{ExtractedSymbol, SymbolKind};
use crate::storage::{CodeGraphDb, IndexedFileRecord};
use crate::xiryu::{extract_witness, XiryuCodeRef, XiryuWitness};
use crate::xiryu_symhash::{extract_line_span, normalize_symbol_source, sha256_hex};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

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

/// Per-operation cache avoiding repeated disk reads and tree-sitter parses for the same file.
#[derive(Default)]
pub(crate) struct TargetHashCache {
    files: BTreeMap<String, CachedFile>,
}

struct CachedFile {
    file_sha: Option<String>,
    text: Option<String>,
    parsed: bool,
    symbols: Option<Vec<ExtractedSymbol>>,
}

static ANALYZER_REGISTRY: OnceLock<AnalyzerRegistry> = OnceLock::new();

impl TargetHashCache {
    fn ensure_file(
        &mut self,
        indexed_files: &BTreeMap<String, IndexedFileRecord>,
        repo_root: Option<&str>,
        rel_path: &str,
    ) -> &mut CachedFile {
        self.files.entry(rel_path.to_owned()).or_insert_with(|| {
            if let Some(root) = repo_root {
                if let Ok(bytes) = std::fs::read(Path::new(root).join(rel_path)) {
                    let file_sha = Some(sha256_hex(&bytes));
                    let text = String::from_utf8(bytes).ok();
                    return CachedFile {
                        file_sha,
                        text,
                        parsed: false,
                        symbols: None,
                    };
                }
            }
            CachedFile {
                file_sha: indexed_files.get(rel_path).map(|f| f.sha256.clone()),
                text: None,
                parsed: true,
                symbols: None,
            }
        })
    }

    pub(crate) fn file_sha256(
        &mut self,
        indexed_files: &BTreeMap<String, IndexedFileRecord>,
        repo_root: Option<&str>,
        rel_path: &str,
    ) -> Option<String> {
        self.ensure_file(indexed_files, repo_root, rel_path)
            .file_sha
            .clone()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn symbol_sha256(
        &mut self,
        indexed_files: &BTreeMap<String, IndexedFileRecord>,
        repo_root: Option<&str>,
        rel_path: &str,
        cell_id: &str,
        code_ref: Option<&XiryuCodeRef>,
        payload_qname: Option<&str>,
        payload_name: Option<&str>,
        payload_snippet: Option<&str>,
    ) -> Option<String> {
        if cell_id.starts_with("file:") {
            return None;
        }
        let cached = self.ensure_file(indexed_files, repo_root, rel_path);
        if let Some(ref text) = cached.text {
            if !cached.parsed {
                cached.parsed = true;
                let registry = ANALYZER_REGISTRY.get_or_init(AnalyzerRegistry::with_defaults);
                if let Some(analyzer) = registry.analyzer_for_path(Path::new(rel_path)) {
                    cached.symbols = analyzer
                        .extract_file(rel_path, text)
                        .ok()
                        .map(|f| f.symbols);
                }
            }
            let syms = cached.symbols.as_deref()?;
            let target_qname = payload_qname
                .or_else(|| code_ref.and_then(|cr| cr.symbol.as_deref()))
                .or_else(|| symbol_name_from_cell_id(cell_id));
            let sym = find_matching_symbol(syms, cell_id, target_qname, payload_name)?;
            let span = extract_line_span(text, sym.start_line, sym.end_line)?;
            let normalized = normalize_symbol_source(span, rel_path);
            return Some(sha256_hex(normalized.as_bytes()));
        }
        // Only fall back to DB snippet when no repo_root is configured (offline DB mode).
        if repo_root.is_none() {
            if let Some(snippet) = payload_snippet.filter(|s| !s.is_empty()) {
                let normalized = normalize_symbol_source(snippet, rel_path);
                return Some(sha256_hex(normalized.as_bytes()));
            }
        }
        None
    }
}

/// Computes `(target_code_sha256, target_symbol_sha256)` for an anchored code cell or ref.
pub(crate) fn compute_target_hashes(
    db: &CodeGraphDb,
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    repo_root: Option<&str>,
    cell_id: &str,
    code_ref: Option<&XiryuCodeRef>,
    cache: &mut TargetHashCache,
) -> (Option<String>, Option<String>) {
    let Some(rel_path) = target_code_rel_path(db, indexed_files, repo_root, cell_id, code_ref)
    else {
        return (None, None);
    };
    let file_sha = cache.file_sha256(indexed_files, repo_root, &rel_path);
    if cell_id.starts_with("file:") {
        return (file_sha, None);
    }
    let payload = db.load_payload(cell_id).ok().flatten();
    let sym_sha = cache.symbol_sha256(
        indexed_files,
        repo_root,
        &rel_path,
        cell_id,
        code_ref,
        payload.as_ref().map(|p| p.qualified_name.as_str()),
        payload.as_ref().map(|p| p.name.as_str()),
        payload.as_ref().map(|p| p.snippet.as_str()),
    );
    (file_sha, sym_sha)
}

/// Returns `true` iff the anchored target code still matches its recorded hash.
/// Prefers `target_symbol_sha256` when present, with an O(1) whole-file equality fast-path.
#[allow(clippy::too_many_arguments)]
pub(crate) fn is_target_code_fresh(
    db: &CodeGraphDb,
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    repo_root: Option<&str>,
    cell_id: &str,
    code_ref: Option<&XiryuCodeRef>,
    recorded_file_sha: Option<&str>,
    recorded_symbol_sha: Option<&str>,
    cache: &mut TargetHashCache,
) -> bool {
    let rel = target_code_rel_path(db, indexed_files, repo_root, cell_id, code_ref);
    let Some(rel_path) = rel.as_deref() else {
        return recorded_symbol_sha.is_none() && recorded_file_sha.is_none();
    };
    let cur_file_sha = cache.file_sha256(indexed_files, repo_root, rel_path);

    if let (Some(exp_file), Some(act_file)) = (recorded_file_sha, cur_file_sha.as_deref()) {
        if exp_file == act_file {
            return true;
        }
    }

    if let Some(exp_sym) = recorded_symbol_sha {
        let payload = db.load_payload(cell_id).ok().flatten();
        let cur_sym = cache.symbol_sha256(
            indexed_files,
            repo_root,
            rel_path,
            cell_id,
            code_ref,
            payload.as_ref().map(|p| p.qualified_name.as_str()),
            payload.as_ref().map(|p| p.name.as_str()),
            payload.as_ref().map(|p| p.snippet.as_str()),
        );
        return cur_sym.as_deref() == Some(exp_sym);
    }

    match (recorded_file_sha, cur_file_sha.as_deref()) {
        (Some(exp), Some(actual)) => exp == actual,
        (None, None) => true,
        _ => false,
    }
}

/// Emits `code_only` drift obstructions for anchored symbols that were removed or renamed
/// within a file touched by the current `diff-impact` target set.
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_missing_stale_symbol_obstructions(
    db: &CodeGraphDb,
    space_id: &higher_graphen_core::Id,
    missing_stale: &BTreeMap<String, String>,
    target_set: &std::collections::BTreeSet<&str>,
    target_files: &std::collections::BTreeSet<String>,
    ctx_code: &higher_graphen_core::Id,
    prov: &higher_graphen_core::Provenance,
    obstructions: &mut Vec<higher_graphen_reasoning::obstruction::Obstruction>,
) -> Result<()> {
    for (cell_id, rel_path) in missing_stale {
        if cell_id.starts_with("file:") || target_set.contains(cell_id.as_str()) {
            continue;
        }
        let file_cell = format!("file:{rel_path}");
        if !target_files.contains(&file_cell) {
            continue;
        }
        if db.load_payload(cell_id).ok().flatten().is_some() {
            continue;
        }
        let summary = format!(
            "Asymmetric contract drift (code changed since last xiryu evidence ingest): anchored symbol `{cell_id}` in `{rel_path}` was removed or renamed (`target_symbol_sha256` / `target_code_sha256` no longer matches current source)"
        );
        obstructions.push(crate::xiryu_diff::build_drift_obstruction(
            space_id,
            "code_only",
            cell_id,
            summary,
            higher_graphen_core::Severity::High,
            ctx_code.clone(),
            prov.clone(),
        )?);
    }
    Ok(())
}

fn find_matching_symbol<'a>(
    symbols: &'a [ExtractedSymbol],
    cell_id: &str,
    target_qname: Option<&str>,
    target_name: Option<&str>,
) -> Option<&'a ExtractedSymbol> {
    if let Some(sym) = symbols
        .iter()
        .find(|s| s.kind != SymbolKind::File && s.id == cell_id)
    {
        return Some(sym);
    }
    if let Some(qname) = target_qname.map(str::trim).filter(|s| !s.is_empty()) {
        let mut q_matches = symbols
            .iter()
            .filter(|s| s.kind != SymbolKind::File && s.qualified_name == qname);
        if let Some(first) = q_matches.next() {
            return q_matches.next().is_none().then_some(first);
        }
        if !qname.contains("::") && !qname.contains('.') {
            let mut n_matches = symbols
                .iter()
                .filter(|s| s.kind != SymbolKind::File && s.name == qname);
            if let Some(first) = n_matches.next() {
                return n_matches.next().is_none().then_some(first);
            }
        }
    }
    if let Some(name) = target_name.map(str::trim).filter(|s| !s.is_empty()) {
        let qualified_requested = target_qname.is_some_and(|q| q.contains("::") || q.contains('.'));
        if !qualified_requested {
            let mut n_matches = symbols
                .iter()
                .filter(|s| s.kind != SymbolKind::File && s.name == name);
            if let Some(first) = n_matches.next() {
                return n_matches.next().is_none().then_some(first);
            }
        }
    }
    None
}

fn symbol_name_from_cell_id(cell_id: &str) -> Option<&str> {
    let rest = cell_id.strip_prefix("sym:")?;
    for kind in [
        ":function:",
        ":method:",
        ":struct:",
        ":enum:",
        ":trait:",
        ":interface:",
        ":class:",
        ":module:",
        ":type_alias:",
        ":const:",
    ] {
        if let Some((_, qname)) = rest.rsplit_once(kind) {
            let trimmed = qname.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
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

pub(crate) fn xiryu_confidence(status: &str, scope_kind: &str, kernel_certified: bool) -> f64 {
    match (status, scope_kind, kernel_certified) {
        ("VERIFIED", "unbounded_proof", true) => 0.95,
        ("VERIFIED", "unbounded_proof", false) => 0.85,
        ("VERIFIED", "bounded_check", _) => 0.75,
        (_, "single_trace", _) => 0.20,
        _ => 0.10,
    }
}

pub(crate) fn is_xiryu_spec_path(rel_path: &str) -> bool {
    let Some((_, ext)) = rel_path.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "xry" | "dsl" | "aflow" | "sqlm" | "xrytt"
    )
}

pub(crate) fn has_xiryu_presence(
    indexed_files: &BTreeMap<String, IndexedFileRecord>,
    records: &[crate::model::EvidenceRecord],
) -> bool {
    !records.is_empty() || indexed_files.keys().any(|p| is_xiryu_spec_path(p))
}

pub(crate) fn sanitize_id_part(raw: &str) -> String {
    let out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        "unknown".to_owned()
    } else {
        out
    }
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

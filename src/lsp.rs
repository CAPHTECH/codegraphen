//! Zero-daemon on-demand stdio JSON-RPC 2.0 LSP client for disambiguating
//! ambiguous `possible_calls` edges into verified `calls` edges (`source_kind: custom:lsp`,
//! strictly `ReviewStatus::Unreviewed`).

use crate::error::{CodeGraphenError, Result};
pub use crate::lsp_util::{
    default_lsp_command, detect_installed_lsp_servers, server_family_for_name,
};
use crate::lsp_util::{
    extract_definition_locations, file_uri_to_rel_path, find_call_positions, lsp_init_options,
    lsp_install_hint, lsp_language_id, path_to_file_uri, read_lsp_message, resolve_lsp_override,
    short_callee_name, write_lsp_message,
};
use crate::model::{EvidenceRecord, EvidenceSummaryReport};
use crate::storage::CodeGraphDb;
use higher_graphen_core::Id;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufReader, Read};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_TIMEOUT_MS: u64 = 15_000;
const WARMUP_MAX_SECS: u64 = 30;
const LSP_CONFIDENCE: f64 = 0.98;

struct LspClient {
    child: Child,
    pgid: u32,
    stdin: ChildStdin,
    rx: Receiver<Value>,
    stderr_buf: Arc<Mutex<String>>,
    next_id: i64,
    timeout: Duration,
}

#[cfg(unix)]
fn signal_process_group(pgid: u32, sig: &str) -> bool {
    if pgid == 0 || pgid == std::process::id() {
        return false;
    }
    let neg = format!("-{pgid}");
    let flag = format!("-{sig}");
    let ok = Command::new("kill")
        .args([&flag, "--", &neg])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if ok {
        return true;
    }
    Command::new("kill")
        .args([&flag, &neg])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

impl LspClient {
    fn spawn(cmd_argv: &[String], repo_root: &Path, timeout_ms: u64) -> Result<Self> {
        let Some((program, args)) = cmd_argv.split_first() else {
            return Err(CodeGraphenError::InvalidInput(
                "LSP command must not be empty".to_owned(),
            ));
        };
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(repo_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|err| {
            CodeGraphenError::InvalidInput(format!("failed to spawn LSP `{program}`: {err}"))
        })?;
        let pgid = child.id();
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CodeGraphenError::InvalidInput(
                "failed to open LSP stdio".to_owned(),
            ));
        };
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        if let Some(mut stderr) = child.stderr.take() {
            let buf_ref = Arc::clone(&stderr_buf);
            thread::spawn(move || {
                let mut chunk = [0u8; 512];
                while let Ok(n) = stderr.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut guard) = buf_ref.lock() {
                        if guard.len() < 2048 {
                            guard.push_str(&String::from_utf8_lossy(&chunk[..n]));
                        }
                    }
                }
            });
        }
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(msg)) = read_lsp_message(&mut reader) {
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            pgid,
            stdin,
            rx,
            stderr_buf,
            next_id: 1,
            timeout: Duration::from_millis(timeout_ms),
        })
    }

    fn stderr_summary(&self) -> String {
        for _ in 0..5 {
            if self
                .stderr_buf
                .lock()
                .ok()
                .is_some_and(|s| !s.trim().is_empty())
            {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let raw = self
            .stderr_buf
            .lock()
            .ok()
            .map(|s| s.clone())
            .unwrap_or_default();
        raw.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("; ")
            .chars()
            .take(240)
            .collect()
    }

    fn send_raw(&mut self, msg: &Value) -> Result<()> {
        write_lsp_message(&mut self.stdin, msg)
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.send_raw(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send_raw(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        let deadline = std::time::Instant::now() + self.timeout;
        loop {
            let now = std::time::Instant::now();
            if now >= deadline {
                return Err(CodeGraphenError::InvalidInput(format!(
                    "LSP request `{method}` timed out after {}ms",
                    self.timeout.as_millis()
                )));
            }
            let remaining = deadline.saturating_duration_since(now);
            let msg = self.rx.recv_timeout(remaining).map_err(|_| {
                CodeGraphenError::InvalidInput(format!(
                    "LSP server exited or timed out during `{method}`"
                ))
            })?;
            let msg_id = msg.get("id");
            let has_method = msg.get("method").is_some();
            if has_method && msg_id.is_some() {
                let rid = msg_id.cloned().unwrap_or(Value::Null);
                let _ =
                    self.send_raw(&json!({ "jsonrpc": "2.0", "id": rid, "result": Value::Null }));
                continue;
            }
            if has_method {
                // Ignore asynchronous server notifications.
                continue;
            }
            if msg_id.and_then(Value::as_i64) == Some(id) {
                if let Some(err) = msg.get("error") {
                    return Err(CodeGraphenError::InvalidInput(format!(
                        "LSP `{method}` error: {err}"
                    )));
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    fn initialize(&mut self, repo_root: &Path, server_name: &str, family: &str) -> Result<()> {
        let root_uri = path_to_file_uri(repo_root);
        let root_name = repo_root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("workspace");
        let init_opts = lsp_init_options(server_name, family);
        let _ = self.request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": root_uri,
                "workspaceFolders": [{ "uri": root_uri, "name": root_name }],
                "initializationOptions": init_opts,
                "capabilities": {
                    "window": { "workDoneProgress": true },
                    "experimental": { "serverStatusNotification": true },
                    "textDocument": { "definition": { "linkSupport": true } }
                }
            }),
        )?;
        self.notify("initialized", json!({}))
    }

    fn wait_for_warmup(&mut self, max_wait: Duration) {
        let deadline = std::time::Instant::now() + max_wait;
        let mut active: BTreeSet<String> = BTreeSet::new();
        let mut saw_progress = false;
        while let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) {
            let poll_ms = if !saw_progress {
                150
            } else if !active.is_empty() {
                2_000
            } else {
                400
            };
            let Ok(msg) = self
                .rx
                .recv_timeout(rem.min(Duration::from_millis(poll_ms)))
            else {
                if active.is_empty() {
                    break;
                }
                continue;
            };
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            if !method.is_empty() && msg.get("id").is_some() {
                let rid = msg.get("id").cloned().unwrap_or(Value::Null);
                let _ =
                    self.send_raw(&json!({ "jsonrpc": "2.0", "id": rid, "result": Value::Null }));
            } else if method == "$/progress" {
                saw_progress = true;
                let tok = msg
                    .pointer("/params/token")
                    .map(|v| v.to_string())
                    .unwrap_or_default();
                match msg.pointer("/params/value/kind").and_then(Value::as_str) {
                    Some("begin") => {
                        active.insert(tok);
                    }
                    Some("end") => {
                        active.remove(&tok);
                    }
                    _ => {}
                }
            } else if method == "experimental/serverStatus" {
                saw_progress = true;
                let q = msg
                    .pointer("/params/quiescent")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if q && active.is_empty() {
                    break;
                }
            }
        }
    }

    fn did_open(&mut self, abs_path: &Path, lang_id: &str, text: &str) -> Result<()> {
        let uri = path_to_file_uri(abs_path);
        self.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri, "languageId": lang_id, "version": 1, "text": text } }))
    }

    fn did_close(&mut self, abs_path: &Path) {
        let uri = path_to_file_uri(abs_path);
        let _ = self.notify(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": uri } }),
        );
    }

    fn definition(&mut self, abs_path: &Path, line: usize, character: usize) -> Result<Value> {
        let uri = path_to_file_uri(abs_path);
        self.request("textDocument/definition", json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": character } }))
    }

    fn shutdown_cleanly(&mut self) {
        let prev = self.timeout;
        self.timeout = Duration::from_millis(500);
        let _ = self.request("shutdown", Value::Null);
        let _ = self.notify("exit", Value::Null);
        let deadline = std::time::Instant::now() + Duration::from_millis(150);
        while std::time::Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        self.timeout = prev;
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        self.shutdown_cleanly();
        #[cfg(unix)]
        if signal_process_group(self.pgid, "TERM") {
            thread::sleep(Duration::from_millis(50));
            let _ = signal_process_group(self.pgid, "KILL");
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct QuerySite {
    caller_id: String,
    caller_rel: String,
    lang: String,
    start_line: usize,
    end_line: usize,
    callee_name: String,
    candidate_callee_ids: Vec<String>,
}

fn group_query_sites(
    db: &CodeGraphDb,
    pairs: &[(String, String, String)],
) -> Result<BTreeMap<String, BTreeMap<String, Vec<QuerySite>>>> {
    let mut grouped: BTreeMap<String, BTreeMap<String, Vec<QuerySite>>> = BTreeMap::new();
    let mut index_by_key: BTreeMap<(String, String), (String, String, usize)> = BTreeMap::new();
    for (caller_id, callee_id, callee_label) in pairs {
        let short_name = short_callee_name(callee_label);
        if short_name.is_empty() {
            continue;
        }
        let key = (caller_id.clone(), short_name.clone());
        if let Some((fam, rel, idx)) = index_by_key.get(&key) {
            if let Some(site) = grouped
                .get_mut(fam)
                .and_then(|m| m.get_mut(rel))
                .and_then(|v| v.get_mut(*idx))
            {
                if !site.candidate_callee_ids.contains(callee_id) {
                    site.candidate_callee_ids.push(callee_id.clone());
                }
            }
            continue;
        }
        let Ok(Some(payload)) = db.load_payload(caller_id) else {
            continue;
        };
        let fam = crate::sync::language_family_for_id(&payload.language).to_owned();
        let rel = payload.rel_path.clone();
        let list = grouped
            .entry(fam.clone())
            .or_default()
            .entry(rel.clone())
            .or_default();
        let idx = list.len();
        list.push(QuerySite {
            caller_id: caller_id.clone(),
            caller_rel: payload.rel_path,
            lang: payload.language,
            start_line: payload.start_line,
            end_line: payload.end_line,
            callee_name: short_name,
            candidate_callee_ids: vec![callee_id.clone()],
        });
        index_by_key.insert(key, (fam, rel, idx));
    }
    Ok(grouped)
}

fn query_family_with_lsp(
    db: &CodeGraphDb,
    repo_root: &Path,
    family: &str,
    cmd_argv: &[String],
    files: &BTreeMap<String, Vec<QuerySite>>,
    now: i64,
    notes: &mut Vec<String>,
) -> (Vec<EvidenceRecord>, Vec<(String, String)>) {
    let server_name = cmd_argv
        .first()
        .and_then(|p| Path::new(p).file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "lsp".to_owned());
    let hint = lsp_install_hint(&server_name, family);
    let mut client = match LspClient::spawn(cmd_argv, repo_root, DEFAULT_TIMEOUT_MS) {
        Ok(c) => c,
        Err(err) => {
            notes.push(format!(
                "lsp_spawn_failed:{server_name}:{err} | hint: {hint}"
            ));
            return (Vec::new(), Vec::new());
        }
    };
    if let Err(err) = client.initialize(repo_root, &server_name, family) {
        let stderr = client.stderr_summary();
        if stderr.is_empty() {
            notes.push(format!(
                "lsp_init_failed:{server_name}:{err} | hint: {hint}"
            ));
        } else {
            notes.push(format!(
                "lsp_init_failed:{server_name}:{err} | stderr: {stderr} | hint: {hint}"
            ));
        }
        return (Vec::new(), Vec::new());
    }
    client.wait_for_warmup(Duration::from_secs(WARMUP_MAX_SECS));

    let mut records = Vec::new();
    let mut refuted_pairs = Vec::new();
    let mut seen_edges = BTreeSet::new();
    for (rel_path, sites) in files {
        let abs_path = repo_root.join(rel_path);
        let Ok(source) = fs::read_to_string(&abs_path) else {
            continue;
        };
        let lang_id = sites
            .first()
            .map(|s| lsp_language_id(&s.lang))
            .unwrap_or("plaintext");
        if let Err(err) = client.did_open(&abs_path, lang_id, &source) {
            notes.push(format!("lsp_did_open_failed:{rel_path}:{err}"));
            continue;
        }
        for site in sites {
            let positions =
                find_call_positions(&source, site.start_line, site.end_line, &site.callee_name);
            if positions.is_empty() {
                continue;
            }
            let mut all_external = true;
            for (line0, col0) in positions {
                let result = match client.definition(&abs_path, line0, col0) {
                    Ok(val) => val,
                    Err(err) => {
                        all_external = false;
                        notes.push(format!(
                            "lsp_definition_failed:{}:{}:{}",
                            site.caller_rel,
                            line0 + 1,
                            err
                        ));
                        continue;
                    }
                };
                let locs = extract_definition_locations(&result);
                if locs.is_empty() {
                    all_external = false;
                    continue;
                }
                for (uri, def_line0) in locs {
                    if !uri.starts_with("file://") {
                        all_external = false;
                        continue;
                    }
                    let Some(def_rel) = file_uri_to_rel_path(&uri, repo_root) else {
                        continue;
                    };
                    // Any definition resolving under repo_root (including .venv/node_modules,
                    // which may hold a copy of the repo's own package) must NOT refute in-repo
                    // `possible_calls` candidates as external.
                    all_external = false;
                    let def_line1 = def_line0 + 1;
                    let targets = db
                        .load_symbols_in_line_ranges(&def_rel, &[(def_line1, def_line1)])
                        .unwrap_or_default();
                    let target_id = targets.iter().find(|cid| {
                        matches!(db.load_payload(cid), Ok(Some(p)) if p.start_line <= def_line1 && def_line1 <= p.end_line)
                    });
                    let Some(target_id) = target_id else {
                        continue;
                    };
                    if target_id == &site.caller_id
                        || !seen_edges.insert((site.caller_id.clone(), target_id.clone()))
                    {
                        continue;
                    }
                    records.push(EvidenceRecord {
                        evidence_id: format!("ev:lsp:call:{}->{}", site.caller_id, target_id),
                        kind: "lsp".to_owned(),
                        subject_cell_id: site.caller_id.clone(),
                        target_cell_id: Some(target_id.clone()),
                        confidence: LSP_CONFIDENCE,
                        source_uri: format!("lsp://{server_name}"),
                        witness_json: format!(
                            "{{\"rel\":\"calls\",\"line\":{},\"def_line\":{def_line1},\"lsp\":\"{server_name}\"}}",
                            line0 + 1
                        ),
                        recorded_at: now,
                    });
                }
            }
            if all_external {
                for cand_id in &site.candidate_callee_ids {
                    refuted_pairs.push((site.caller_id.clone(), cand_id.clone()));
                }
            }
        }
        client.did_close(&abs_path);
    }
    (records, refuted_pairs)
}

/// Returns `true` when `lsp-resolve` produced zero records/clearances due to an LSP startup/init failure.
#[must_use]
pub fn has_lsp_startup_failure(report: &EvidenceSummaryReport) -> bool {
    report.record_count == 0
        && report.cleared_possible_edges == 0
        && report.hotspots.iter().any(|h| {
            h.starts_with("lsp_spawn_failed:")
                || h.starts_with("lsp_init_failed:")
                || h.starts_with("lsp_unavailable:")
        })
}

/// Runs on-demand hybrid LSP disambiguation for ambiguous `possible_calls` edges,
/// persisting `EvidenceRecord` (`kind: "lsp"`) and atomically promoting confirmed edges
/// as `source_kind: custom:lsp` with `ReviewStatus::Unreviewed`.
pub fn run_lsp_disambiguation(
    db: &mut CodeGraphDb,
    space_id: &Id,
    repo_root: &Path,
    target: Option<&str>,
    lsp_cmd: Option<&str>,
    limit: usize,
) -> Result<EvidenceSummaryReport> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let target_filter = match target {
        Some(t) if !t.trim().is_empty() => Some(db.resolve_target_cell(t.trim())?),
        _ => None,
    };
    let pairs = db.load_possible_call_pairs(target_filter.as_deref(), limit.max(1))?;
    if pairs.is_empty() {
        return Ok(EvidenceSummaryReport {
            action: "lsp-resolve".to_owned(),
            record_count: 0,
            distinct_symbols: 0,
            by_kind: BTreeMap::new(),
            hotspots: vec!["no ambiguous possible_calls matched filter".to_owned()],
            promoted_edges: 0,
            cleared_possible_edges: 0,
            assurance: None,
        });
    }

    let grouped = group_query_sites(db, &pairs)?;
    let mut notes = Vec::new();
    let mut all_records = Vec::new();
    let mut all_refuted = Vec::new();
    let explicit_override = lsp_cmd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(resolve_lsp_override);
    let mut matched_explicit = false;
    for (family, files) in &grouped {
        let cmd_opt = match explicit_override.as_ref() {
            Some((argv, Some(only_fam))) if *only_fam != family.as_str() => {
                notes.push(format!(
                    "lsp_skipped_family:{family}: explicit server targets {only_fam}"
                ));
                continue;
            }
            Some((argv, _)) => {
                matched_explicit = true;
                Some(argv.clone())
            }
            None => default_lsp_command(family),
        };
        let Some(cmd_argv) = cmd_opt else {
            notes.push(format!(
                "lsp_unavailable:{family}: {}",
                lsp_install_hint("", family)
            ));
            continue;
        };
        let (recs, refuted) =
            query_family_with_lsp(db, repo_root, family, &cmd_argv, files, now, &mut notes);
        all_records.extend(recs);
        all_refuted.extend(refuted);
    }
    if let Some((argv, Some(only_fam))) = explicit_override.as_ref() {
        if !matched_explicit && !argv.is_empty() {
            let fams: Vec<&str> = grouped.keys().map(String::as_str).collect();
            notes.push(format!(
                "lsp_unavailable:{only_fam}: explicit `{}` found no matching calls (repo has: {})",
                argv[0],
                fams.join(", ")
            ));
        }
    }

    for rec in &all_records {
        db.upsert_evidence_record(rec)?;
    }
    let (promoted, cleared_promoted) =
        db.promote_verified_edges(space_id, "lsp", "codegraphen://lsp", &all_records)?;
    let cleared_refuted = db.clear_refuted_possible_calls(space_id, &all_refuted)?;
    if cleared_refuted > 0 {
        notes.push(format!(
            "lsp_refuted_external_calls: cleared {cleared_refuted} possible_calls edge(s) defined outside repo"
        ));
    }
    let cleared = cleared_promoted + cleared_refuted;

    let mut distinct = BTreeSet::new();
    let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
    for rec in &all_records {
        distinct.insert(rec.subject_cell_id.clone());
        *by_kind.entry(rec.kind.clone()).or_insert(0) += 1;
    }
    let mut hotspots: Vec<String> = all_records
        .iter()
        .take(limit)
        .map(|r| {
            format!(
                "[lsp {:.2}] {} -> {}",
                r.confidence,
                r.subject_cell_id,
                r.target_cell_id.as_deref().unwrap_or("-")
            )
        })
        .collect();
    hotspots.extend(notes);

    Ok(EvidenceSummaryReport {
        action: "lsp-resolve".to_owned(),
        record_count: all_records.len(),
        distinct_symbols: distinct.len(),
        by_kind,
        hotspots,
        promoted_edges: promoted,
        cleared_possible_edges: cleared,
        assurance: None,
    })
}

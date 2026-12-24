//! Zero-daemon on-demand stdio JSON-RPC 2.0 LSP client for disambiguating
//! ambiguous `possible_calls` edges into verified `calls` edges (`source_kind: custom:lsp`,
//! strictly `ReviewStatus::Unreviewed`).

use crate::error::{CodeGraphenError, Result};
use crate::model::{EvidenceRecord, EvidenceSummaryReport};
use crate::storage::CodeGraphDb;
use higher_graphen_core::Id;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_TIMEOUT_MS: u64 = 15_000;
const WARMUP_MAX_SECS: u64 = 30;
const LSP_CONFIDENCE: f64 = 0.98;

struct LspClient {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<Value>,
    next_id: i64,
    timeout: Duration,
}

impl LspClient {
    fn spawn(cmd_argv: &[String], repo_root: &Path, timeout_ms: u64) -> Result<Self> {
        let Some((program, args)) = cmd_argv.split_first() else {
            return Err(CodeGraphenError::InvalidInput(
                "LSP command must not be empty".to_owned(),
            ));
        };
        let mut child = Command::new(program)
            .args(args)
            .current_dir(repo_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| {
                CodeGraphenError::InvalidInput(format!("failed to spawn LSP `{program}`: {err}"))
            })?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CodeGraphenError::InvalidInput(
                "failed to open LSP stdio".to_owned(),
            ));
        };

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
            stdin,
            rx,
            next_id: 1,
            timeout: Duration::from_millis(timeout_ms),
        })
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

    fn initialize(&mut self, repo_root: &Path) -> Result<()> {
        let root_uri = path_to_file_uri(repo_root);
        let _ = self.request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": root_uri,
                "initializationOptions": { "checkOnSave": false },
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
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write_lsp_message(writer: &mut impl Write, msg: &Value) -> Result<()> {
    let body = serde_json::to_vec(msg)
        .map_err(|e| CodeGraphenError::InvalidInput(format!("LSP JSON encode error: {e}")))?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()?;
    Ok(())
}

fn read_lsp_message(reader: &mut impl BufRead) -> Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let bytes = reader.read_line(&mut line)?;
        if bytes == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((key, val)) = trimmed.split_once(':') {
            if key.trim().eq_ignore_ascii_case("content-length") {
                content_length = val.trim().parse::<usize>().ok();
            }
        }
    }
    let Some(len) = content_length else {
        return Ok(None);
    };
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let val: Value = serde_json::from_slice(&buf)
        .map_err(|e| CodeGraphenError::InvalidInput(format!("LSP JSON decode error: {e}")))?;
    Ok(Some(val))
}

fn binary_in_path(name: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return true;
        }
        #[cfg(windows)]
        {
            if dir.join(format!("{name}.exe")).is_file()
                || dir.join(format!("{name}.cmd")).is_file()
            {
                return true;
            }
        }
    }
    false
}

/// Returns a default installed LSP command for `lang_family`, if one is found on `PATH`.
#[must_use]
pub fn default_lsp_command(lang_family: &str) -> Option<Vec<String>> {
    let candidates: &[&[&str]] = match lang_family {
        "rust" => &[&["rust-analyzer"]],
        "js_ts" => &[&["typescript-language-server", "--stdio"]],
        "python" => &[
            &["basedpyright-langserver", "--stdio"],
            &["pyright-langserver", "--stdio"],
        ],
        "go" => &[&["gopls"]],
        "c_cpp" => &[&["clangd"]],
        "java" => &[&["jdtls"]],
        "csharp" => &[&["csharp-ls"], &["omnisharp", "-lsp"]],
        "kotlin" => &[&["kotlin-language-server"]],
        "swift" => &[&["sourcekit-lsp"]],
        "php" => &[&["intelephense", "--stdio"]],
        _ => &[],
    };
    for argv in candidates {
        if let Some(first) = argv.first() {
            if binary_in_path(first) {
                return Some(argv.iter().map(|s| (*s).to_owned()).collect());
            }
        }
    }
    None
}

fn lsp_language_id(lang: &str) -> &str {
    match lang {
        "tsx" => "typescriptreact",
        "javascript" => "javascript",
        "c" => "c",
        "cpp" => "cpp",
        "csharp" => "csharp",
        other => other,
    }
}

fn path_to_file_uri(path: &Path) -> String {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let posix = abs.to_string_lossy().replace('\\', "/");
    let encoded: String = posix
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                (b as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect();
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

fn file_uri_to_rel_path(uri: &str, repo_root: &Path) -> Option<String> {
    let stripped = uri.strip_prefix("file://")?;
    let decoded = percent_decode(stripped);
    let path =
        if decoded.len() >= 3 && decoded.as_bytes()[0] == b'/' && decoded.as_bytes()[2] == b':' {
            PathBuf::from(&decoded[1..])
        } else {
            PathBuf::from(&decoded)
        };
    let canon_root = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let canon_path = fs::canonicalize(&path).unwrap_or(path);
    let rel = canon_path.strip_prefix(&canon_root).ok()?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Locates a 0-based `(line, utf16_col)` occurrence of a call to `callee` within `[start_line..=end_line]`.
fn find_call_position(
    source: &str,
    start_line: usize,
    end_line: usize,
    callee: &str,
) -> Option<(usize, usize)> {
    if callee.is_empty() {
        return None;
    }
    let lines: Vec<&str> = source.lines().collect();
    let first_idx = start_line.saturating_sub(1);
    let last_idx = end_line.min(lines.len());
    let mut fallback: Option<(usize, usize)> = None;
    for (idx, line_text) in lines.iter().enumerate().take(last_idx).skip(first_idx) {
        let mut search_from = 0usize;
        while let Some(rel) = line_text[search_from..].find(callee) {
            let pos = search_from + rel;
            let after = pos + callee.len();
            let left_ok = pos == 0 || !is_ident_byte(line_text.as_bytes()[pos - 1]);
            let right_ok = after >= line_text.len() || !is_ident_byte(line_text.as_bytes()[after]);
            if left_ok && right_ok {
                let utf16_col = line_text[..pos].encode_utf16().count();
                let tail = line_text[after..].trim_start();
                if tail.starts_with('(') {
                    return Some((idx, utf16_col));
                }
                if fallback.is_none() && idx > first_idx {
                    fallback = Some((idx, utf16_col));
                }
            }
            search_from = after;
        }
    }
    fallback
}

fn extract_definition_locations(result: &Value) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let push_one = |item: &Value, out: &mut Vec<(String, usize)>| {
        if let (Some(uri), Some(line)) = (
            item.get("targetUri").and_then(Value::as_str),
            item.pointer("/targetSelectionRange/start/line")
                .or_else(|| item.pointer("/targetRange/start/line"))
                .and_then(Value::as_u64),
        ) {
            out.push((uri.to_owned(), line as usize));
        } else if let (Some(uri), Some(line)) = (
            item.get("uri").and_then(Value::as_str),
            item.pointer("/range/start/line").and_then(Value::as_u64),
        ) {
            out.push((uri.to_owned(), line as usize));
        }
    };
    if let Some(arr) = result.as_array() {
        for item in arr {
            push_one(item, &mut out);
        }
    } else if result.is_object() {
        push_one(result, &mut out);
    }
    out
}

fn parse_cmd_override(lsp_cmd: &str) -> Vec<String> {
    lsp_cmd.split_whitespace().map(str::to_owned).collect()
}

struct QuerySite {
    caller_id: String,
    caller_rel: String,
    lang: String,
    start_line: usize,
    end_line: usize,
    callee_name: String,
}

fn group_query_sites(
    db: &CodeGraphDb,
    pairs: &[(String, String, String)],
) -> Result<BTreeMap<String, BTreeMap<String, Vec<QuerySite>>>> {
    let mut grouped: BTreeMap<String, BTreeMap<String, Vec<QuerySite>>> = BTreeMap::new();
    let mut seen_caller_callee = BTreeSet::new();
    for (caller_id, _callee_id, callee_label) in pairs {
        let short_name = callee_label
            .rsplit("::")
            .next()
            .unwrap_or(callee_label)
            .trim()
            .to_owned();
        if short_name.is_empty()
            || !seen_caller_callee.insert((caller_id.clone(), short_name.clone()))
        {
            continue;
        }
        let Ok(Some(payload)) = db.load_payload(caller_id) else {
            continue;
        };
        let fam = crate::sync::language_family_for_id(&payload.language).to_owned();
        grouped
            .entry(fam)
            .or_default()
            .entry(payload.rel_path.clone())
            .or_default()
            .push(QuerySite {
                caller_id: caller_id.clone(),
                caller_rel: payload.rel_path,
                lang: payload.language,
                start_line: payload.start_line,
                end_line: payload.end_line,
                callee_name: short_name,
            });
    }
    Ok(grouped)
}

fn query_family_with_lsp(
    db: &CodeGraphDb,
    repo_root: &Path,
    cmd_argv: &[String],
    files: &BTreeMap<String, Vec<QuerySite>>,
    now: i64,
    notes: &mut Vec<String>,
) -> Vec<EvidenceRecord> {
    let server_name = cmd_argv
        .first()
        .and_then(|p| Path::new(p).file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "lsp".to_owned());
    let mut client = match LspClient::spawn(cmd_argv, repo_root, DEFAULT_TIMEOUT_MS) {
        Ok(c) => c,
        Err(err) => {
            notes.push(format!("lsp_spawn_failed:{server_name}:{err}"));
            return Vec::new();
        }
    };
    if let Err(err) = client.initialize(repo_root) {
        notes.push(format!("lsp_init_failed:{server_name}:{err}"));
        return Vec::new();
    }
    client.wait_for_warmup(Duration::from_secs(WARMUP_MAX_SECS));

    let mut records = Vec::new();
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
            let Some((line0, col0)) =
                find_call_position(&source, site.start_line, site.end_line, &site.callee_name)
            else {
                continue;
            };
            let result = match client.definition(&abs_path, line0, col0) {
                Ok(val) => val,
                Err(err) => {
                    notes.push(format!(
                        "lsp_definition_failed:{}:{}:{}",
                        site.caller_rel,
                        line0 + 1,
                        err
                    ));
                    continue;
                }
            };
            for (uri, def_line0) in extract_definition_locations(&result) {
                let Some(def_rel) = file_uri_to_rel_path(&uri, repo_root) else {
                    continue;
                };
                let def_line1 = def_line0 + 1;
                let Ok(targets) =
                    db.load_symbols_in_line_ranges(&def_rel, &[(def_line1, def_line1)])
                else {
                    continue;
                };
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
        client.did_close(&abs_path);
    }
    records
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
        });
    }

    let grouped = group_query_sites(db, &pairs)?;
    let mut notes = Vec::new();
    let mut all_records = Vec::new();
    for (family, files) in &grouped {
        let cmd_opt = match lsp_cmd {
            Some(raw) if !raw.trim().is_empty() => Some(parse_cmd_override(raw)),
            _ => default_lsp_command(family),
        };
        let Some(cmd_argv) = cmd_opt else {
            notes.push(format!(
                "lsp_unavailable:{family}: install an LSP server or pass --lsp-cmd"
            ));
            continue;
        };
        all_records.extend(query_family_with_lsp(
            db, repo_root, &cmd_argv, files, now, &mut notes,
        ));
    }

    for rec in &all_records {
        db.upsert_evidence_record(rec)?;
    }
    let (promoted, cleared) =
        db.promote_verified_edges(space_id, "lsp", "codegraphen://lsp", &all_records)?;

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
    })
}

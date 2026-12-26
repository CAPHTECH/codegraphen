//! Integration tests for Axis D:
//! - D1: Per-symbol Assurance Heatmap (freshness, violation gate, `audit` gating, no truncation)
//! - D2: Multi-Language LSP selection, initialization options, dep-path pruning, and live probe

use codegraphen::assurance::{compute_assurance_heatmap, AssuranceTier};
use codegraphen::lsp::{detect_installed_lsp_servers, server_family_for_name};
use codegraphen::{sync_repository, AnalyzerRegistry, CodeGraphDb, CodeGraphQuery, EvidenceRecord};
use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("codegraphen_axis_d_{tag}_{nanos}"));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_file(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(path, contents).expect("write file");
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn find_cell_id(db_path: &Path, needle: &str) -> String {
    let conn = Connection::open(db_path).expect("open conn");
    conn.query_row(
        "SELECT cell_id FROM hg_cells WHERE cell_id LIKE ?1 AND cell_type IN ('code.function', 'code.method') LIMIT 1",
        rusqlite::params![format!("%{needle}%")],
        |r| r.get(0),
    )
    .unwrap_or_else(|_| panic!("missing cell matching {needle}"))
}

fn make_xiryu_rec(
    id: &str,
    subject_cell_id: &str,
    spec: &str,
    spec_sha256: &str,
    target_code_sha256: Option<&str>,
    status: &str,
    scope_kind: &str,
) -> EvidenceRecord {
    let witness = json!({
        "schema": "xiryu-evidence/v1",
        "spec": spec,
        "status": status,
        "scope_kind": scope_kind,
        "spec_sha256": spec_sha256,
        "target_code_sha256": target_code_sha256,
        "kernel_certified": scope_kind == "unbounded_proof",
        "code_refs": [],
        "review_status": "unreviewed"
    });
    EvidenceRecord {
        evidence_id: id.to_owned(),
        kind: "xiryu".to_owned(),
        subject_cell_id: subject_cell_id.to_owned(),
        target_cell_id: Some(format!("file:{spec}")),
        confidence: 0.9,
        source_uri: spec.to_owned(),
        witness_json: witness.to_string(),
        recorded_at: 100,
    }
}

#[test]
fn d1_assurance_heatmap_orders_tiers_and_blocks_stale_or_violated_proofs() {
    let dir = make_temp_dir("d1_tiers");
    let db_path = dir.join("index.db");
    let spec_text = "state S { x: 0..10 }\naction inc() { x' = x }\n";
    let vio_spec_text = "state V { y: 0..2 }\naction bad() { y' = y }\n";
    let code_text = "\
pub fn f_unbounded() {}
pub fn f_bounded() {}
pub fn f_stale_spec() {}
pub fn f_stale_code() {}
pub fn f_violated() {}
pub fn f_dynamic() {}
pub fn f_zero_cov_and_scip() {}
pub fn f_tested() {}
pub fn f_unverified() {}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn covers_f_tested() {
        f_tested();
        f_stale_spec();
    }
}
";
    write_file(&dir, "specs/demo.xry", spec_text);
    write_file(&dir, "specs/vio.xry", vio_spec_text);
    write_file(&dir, "src/lib.rs", code_text);
    sync_repository(&dir, &db_path, &AnalyzerRegistry::with_defaults()).expect("sync");

    let spec_sha = sha256_hex(spec_text.as_bytes());
    let vio_spec_sha = sha256_hex(vio_spec_text.as_bytes());
    let code_sha = sha256_hex(code_text.as_bytes());
    let db = CodeGraphDb::open(&db_path).expect("open db");

    let id_unb = find_cell_id(&db_path, "f_unbounded");
    let id_bnd = find_cell_id(&db_path, "f_bounded");
    let id_ss = find_cell_id(&db_path, "f_stale_spec");
    let id_sc = find_cell_id(&db_path, "f_stale_code");
    let id_vio = find_cell_id(&db_path, "f_violated");
    let id_dyn = find_cell_id(&db_path, "f_dynamic");
    let id_zero = find_cell_id(&db_path, "f_zero_cov_and_scip");
    let id_tst = find_cell_id(&db_path, "f_tested");
    let id_unv = find_cell_id(&db_path, "f_unverified");

    // 1. Fresh unbounded_proof -> unbounded_proof
    db.upsert_evidence_record(&make_xiryu_rec(
        "ev:1",
        &id_unb,
        "specs/demo.xry",
        &spec_sha,
        Some(&code_sha),
        "VERIFIED",
        "unbounded_proof",
    ))
    .expect("upsert");
    // 2. Fresh bounded_check -> bounded_check
    db.upsert_evidence_record(&make_xiryu_rec(
        "ev:2",
        &id_bnd,
        "specs/demo.xry",
        &spec_sha,
        Some(&code_sha),
        "VERIFIED",
        "bounded_check",
    ))
    .expect("upsert");
    // 3. Stale spec_sha256 -> MUST NOT count as unbounded_proof; reached by test -> unit_tested
    db.upsert_evidence_record(&make_xiryu_rec(
        "ev:3",
        &id_ss,
        "specs/demo.xry",
        "0000000000000000",
        Some(&code_sha),
        "VERIFIED",
        "unbounded_proof",
    ))
    .expect("upsert");
    // 4. Stale target_code_sha256 + lcov hits=2 -> MUST NOT count as unbounded_proof; falls back to executed
    db.upsert_evidence_record(&make_xiryu_rec(
        "ev:4",
        &id_sc,
        "specs/demo.xry",
        &spec_sha,
        Some("deadbeefdeadbeef"),
        "VERIFIED",
        "unbounded_proof",
    ))
    .expect("upsert");
    db.upsert_evidence_record(&EvidenceRecord {
        evidence_id: "ev:4:lcov".to_owned(),
        kind: "lcov".to_owned(),
        subject_cell_id: id_sc.clone(),
        target_cell_id: None,
        confidence: 0.85,
        source_uri: "lcov.info".to_owned(),
        witness_json: format!(r#"{{"hits":2,"target_code_sha256":"{code_sha}"}}"#),
        recorded_at: 100,
    })
    .expect("upsert");
    // 5. Fresh unbounded_proof PLUS non-stale VIOLATION (on specs/vio.xry) -> blocked from proof tier!
    db.upsert_evidence_record(&make_xiryu_rec(
        "ev:5:ok",
        &id_vio,
        "specs/vio.xry",
        &vio_spec_sha,
        Some(&code_sha),
        "VERIFIED",
        "unbounded_proof",
    ))
    .expect("upsert");
    db.upsert_evidence_record(&make_xiryu_rec(
        "ev:5:vio",
        &id_vio,
        "specs/vio.xry",
        &vio_spec_sha,
        Some(&code_sha),
        "VIOLATION",
        "single_trace",
    ))
    .expect("upsert");
    // 6. Dynamic coverage hit -> executed
    db.upsert_evidence_record(&EvidenceRecord {
        evidence_id: "ev:6".to_owned(),
        kind: "lcov".to_owned(),
        subject_cell_id: id_dyn.clone(),
        target_cell_id: None,
        confidence: 0.85,
        source_uri: "lcov.info".to_owned(),
        witness_json: format!(r#"{{"hits":5,"target_code_sha256":"{code_sha}"}}"#),
        recorded_at: 100,
    })
    .expect("upsert");
    // 7. Zero-hit coverage + SCIP static evidence -> MUST stay unverified
    db.upsert_evidence_record(&EvidenceRecord {
        evidence_id: "ev:7:cov".to_owned(),
        kind: "coverage".to_owned(),
        subject_cell_id: id_zero.clone(),
        target_cell_id: None,
        confidence: 0.5,
        source_uri: "lcov.info".to_owned(),
        witness_json: r#"{"hits":0}"#.to_owned(),
        recorded_at: 100,
    })
    .expect("upsert");
    db.upsert_evidence_record(&EvidenceRecord {
        evidence_id: "ev:7:scip".to_owned(),
        kind: "scip".to_owned(),
        subject_cell_id: id_zero.clone(),
        target_cell_id: Some(id_dyn.clone()),
        confidence: 0.99,
        source_uri: "index.scip".to_owned(),
        witness_json: r#"{}"#.to_owned(),
        recorded_at: 100,
    })
    .expect("upsert");
    drop(db);

    let db = CodeGraphDb::open(&db_path).expect("reopen");
    let (counts, entries) = compute_assurance_heatmap(&db).expect("heatmap");
    let tier_of = |cid: &str| -> AssuranceTier {
        entries
            .iter()
            .find(|e| e.cell_id == cid)
            .unwrap_or_else(|| panic!("missing entry for {cid}"))
            .tier
    };

    assert_eq!(tier_of(&id_unb), AssuranceTier::UnboundedProof);
    assert_eq!(tier_of(&id_bnd), AssuranceTier::BoundedCheck);
    assert_eq!(tier_of(&id_ss), AssuranceTier::UnitTested);
    assert_eq!(tier_of(&id_sc), AssuranceTier::Executed);
    assert_eq!(tier_of(&id_vio), AssuranceTier::Unverified);
    assert_eq!(tier_of(&id_dyn), AssuranceTier::Executed);
    assert_eq!(tier_of(&id_zero), AssuranceTier::Unverified);
    assert_eq!(tier_of(&id_tst), AssuranceTier::UnitTested);
    assert_eq!(tier_of(&id_unv), AssuranceTier::Unverified);

    assert_eq!(counts.total_symbols, 9);
    assert_eq!(counts.unbounded_proof, 1);
    assert_eq!(counts.bounded_check, 1);
    assert_eq!(counts.executed, 2);
    assert_eq!(counts.unit_tested, 2);
    assert_eq!(counts.unverified, 3);
    assert_eq!(counts.stale_proofs, 2);
    assert_eq!(counts.violated_proofs, 1);
    assert_eq!(
        counts.unbounded_proof
            + counts.bounded_check
            + counts.executed
            + counts.unit_tested
            + counts.unverified,
        counts.total_symbols
    );

    // Unsynced spec edit on disk MUST immediately invalidate fresh unbounded_proof!
    write_file(&dir, "specs/demo.xry", "state S { x: 0..20 }\n");
    let (after_edit, _) = compute_assurance_heatmap(&db).expect("heatmap after edit");
    assert_eq!(after_edit.unbounded_proof, 0);
    assert_eq!(after_edit.bounded_check, 0);
    drop(db);

    // Surface compactly in `evidence --action summary` and `audit` (when evidence exists).
    let bin = env!("CARGO_BIN_EXE_codegraphen");
    let ev_out = Command::new(bin)
        .args([
            "--repo",
            dir.to_str().expect("dir"),
            "--db",
            db_path.to_str().expect("db"),
            "--json",
            "evidence",
            "--action",
            "summary",
        ])
        .output()
        .expect("evidence summary");
    assert!(ev_out.status.success());
    let ev_json: Value = serde_json::from_slice(&ev_out.stdout).expect("ev json");
    assert_eq!(ev_json["assurance"]["counts"]["total_symbols"], 9);
    assert_eq!(ev_json["assurance"]["counts"]["unbounded_proof"], 0);
    assert!(
        ev_json["assurance"]["counts"]["stale_proofs"]
            .as_u64()
            .unwrap()
            >= 2
    );

    let aud_out = Command::new(bin)
        .args([
            "--repo",
            dir.to_str().expect("dir"),
            "--db",
            db_path.to_str().expect("db"),
            "--json",
            "audit",
        ])
        .output()
        .expect("audit");
    assert!(aud_out.status.success());
    let aud_json: Value = serde_json::from_slice(&aud_out.stdout).expect("audit json");
    assert_eq!(aud_json["assurance"]["total_symbols"], 9);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn d1_audit_omits_assurance_without_evidence_and_no_20_record_truncation() {
    let dir = make_temp_dir("d1_gate_trunc");
    let db_path = dir.join("index.db");
    let mut code = String::new();
    for i in 0..25 {
        code.push_str(&format!("pub fn fn_{i:02}() {{}}\n"));
    }
    write_file(&dir, "src/lib.rs", &code);
    write_file(&dir, "specs/s.xry", "state S { x: 0..1 }\n");
    sync_repository(&dir, &db_path, &AnalyzerRegistry::with_defaults()).expect("sync");

    // 1. Zero evidence records -> `audit` omits `assurance` completely (zero bloat!).
    let bin = env!("CARGO_BIN_EXE_codegraphen");
    let aud_empty = Command::new(bin)
        .args([
            "--repo",
            dir.to_str().expect("dir"),
            "--db",
            db_path.to_str().expect("db"),
            "--json",
            "audit",
        ])
        .output()
        .expect("audit empty");
    assert!(aud_empty.status.success());
    let aud_json: Value = serde_json::from_slice(&aud_empty.stdout).expect("json");
    assert!(
        aud_json.get("assurance").is_none(),
        "audit must omit assurance when no evidence records exist: {aud_json}"
    );
    let aud_txt = Command::new(bin)
        .args([
            "--repo",
            dir.to_str().expect("dir"),
            "--db",
            db_path.to_str().expect("db"),
            "audit",
        ])
        .output()
        .expect("audit txt");
    assert!(
        !String::from_utf8_lossy(&aud_txt.stdout).contains("assurance:"),
        "text audit must omit assurance line when no evidence records exist"
    );

    // 1b. Zero evidence records -> `evidence --action summary` omits `attention`/`verified` noise.
    let ev_empty = Command::new(bin)
        .args([
            "--repo",
            dir.to_str().expect("dir"),
            "--db",
            db_path.to_str().expect("db"),
            "--json",
            "evidence",
            "--action",
            "summary",
        ])
        .output()
        .expect("ev empty");
    assert!(ev_empty.status.success());
    let ev_empty_json: Value = serde_json::from_slice(&ev_empty.stdout).expect("ev json");
    assert_eq!(ev_empty_json["assurance"]["counts"]["total_symbols"], 25);
    assert!(
        ev_empty_json["assurance"].get("attention").is_none(),
        "0-evidence summary must omit alphabetical attention noise: {ev_empty_json}"
    );

    // 2. Insert 25 unbounded_proof records -> verify all 25 counted (no LIMIT 20 truncation)
    //    in both `assurance.counts` and `by_kind` / `distinct_symbols`.
    let spec_sha = sha256_hex(b"state S { x: 0..1 }\n");
    let code_sha = sha256_hex(code.as_bytes());
    let db = CodeGraphDb::open(&db_path).expect("open");
    for i in 0..25 {
        let cid = find_cell_id(&db_path, &format!("fn_{i:02}"));
        db.upsert_evidence_record(&make_xiryu_rec(
            &format!("ev:fn:{i:02}"),
            &cid,
            "specs/s.xry",
            &spec_sha,
            Some(&code_sha),
            "VERIFIED",
            "unbounded_proof",
        ))
        .expect("upsert");
    }
    let (counts, _) = compute_assurance_heatmap(&db).expect("heatmap");
    assert_eq!(counts.total_symbols, 25);
    assert_eq!(counts.unbounded_proof, 25);
    drop(db);

    let ev_full = Command::new(bin)
        .args([
            "--repo",
            dir.to_str().expect("dir"),
            "--db",
            db_path.to_str().expect("db"),
            "--json",
            "evidence",
            "--action",
            "summary",
        ])
        .output()
        .expect("ev full");
    assert!(ev_full.status.success());
    let ev_full_json: Value = serde_json::from_slice(&ev_full.stdout).expect("ev full json");
    assert_eq!(ev_full_json["by_kind"]["xiryu"], 25);
    assert_eq!(ev_full_json["distinct_symbols"], 25);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn d2_multi_lang_explicit_server_filtering_and_dep_path_refutation() {
    let dir = make_temp_dir("d2_multilang");
    let db_path = dir.join("index.db");
    write_file(
        &dir,
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &dir,
        "src/lib.rs",
        "pub struct A;\nimpl A { pub fn run(&self) {} }\n\
         pub struct B;\nimpl B { pub fn run(&self) {} }\n\
         pub fn rust_caller(a: &A) { a.run(); }\n",
    );
    write_file(
        &dir,
        "app/service.py",
        "class WorkerA:\n    def execute(self):\n        return 1\n\
         class WorkerB:\n    def execute(self):\n        return 2\n\
         def py_caller(w):\n    return w.execute()\n",
    );
    write_file(
        &dir,
        ".venv/lib/python3.12/site-packages/ext.py",
        "def execute():\n    return 9\n",
    );
    sync_repository(&dir, &db_path, &AnalyzerRegistry::with_defaults()).expect("sync");

    // Explicit bare server matching wrong language family reports unavailable cleanly.
    let mut query = CodeGraphQuery::open(&db_path).expect("query");
    let mismatch = query
        .lsp_disambiguate(&dir, None, Some("gopls"), 20)
        .expect("mismatch graceful");
    assert_eq!(mismatch.record_count, 0);
    let notes = mismatch.hotspots.join("\n");
    assert!(
        notes.contains("lsp_skipped_family:") && notes.contains("lsp_unavailable:go:"),
        "expected family mismatch diagnostics: {notes}"
    );
    assert_eq!(server_family_for_name("pyright-langserver"), Some("python"));

    // Verify mock LSP sees workspaceFolders + language-specific initializationOptions
    // and does NOT refute unindexed `.venv/...` paths located under repo_root (H7).
    let init_log = dir.join("init_log.json");
    let venv_uri = format!(
        "file://{}",
        fs::canonicalize(dir.join(".venv/lib/python3.12/site-packages/ext.py"))
            .expect("canon")
            .to_string_lossy()
            .replace('\\', "/")
    );
    let mock_path = dir.join("mock_multi_lsp.py");
    let mock_py = format!(
        r#"import json, sys
LOG = {init_log:?}
VENV_URI = {venv_uri:?}
def read_msg():
    cl = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line: return None
        s = line.decode("ascii").strip()
        if not s: break
        if s.lower().startswith("content-length:"): cl = int(s.split(":", 1)[1].strip())
    if cl is None: return None
    return json.loads(sys.stdin.buffer.read(cl).decode("utf-8"))
def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {{len(data)}}\r\n\r\n".encode("ascii") + data)
    sys.stdout.buffer.flush()
while True:
    msg = read_msg()
    if msg is None: break
    m = msg.get("method")
    if m == "initialize":
        with open(LOG, "a") as f:
            f.write(json.dumps(msg["params"]) + "\n")
        send_msg({{"jsonrpc":"2.0","id":msg["id"],"result":{{"capabilities":{{"definitionProvider":True}}}}}})
    elif m == "textDocument/definition":
        uri = msg["params"]["textDocument"]["uri"]
        if uri.endswith(".py"):
            res = [{{"uri": VENV_URI, "range": {{"start": {{"line": 0, "character": 4}}, "end": {{"line": 0, "character": 11}}}}}}]
        else:
            res = []
        send_msg({{"jsonrpc":"2.0","id":msg["id"],"result":res}})
    elif m == "shutdown":
        send_msg({{"jsonrpc":"2.0","id":msg["id"],"result":None}})
    elif m == "exit":
        break
"#,
        init_log = init_log.to_string_lossy(),
        venv_uri = venv_uri,
    );
    fs::write(&mock_path, mock_py).expect("write mock");

    let lsp_cmd = format!("python3 {}", mock_path.to_string_lossy());
    let report = query
        .lsp_disambiguate(&dir, None, Some(&lsp_cmd), 20)
        .expect("mock multi lsp run");
    let log_text = fs::read_to_string(&init_log).expect("read init log");
    let lines: Vec<Value> = log_text
        .lines()
        .map(|l| serde_json::from_str(l).expect("init json"))
        .collect();
    assert!(!lines.is_empty());
    assert!(lines.iter().all(|p| p["workspaceFolders"].is_array()));
    // At least one non-rust init received empty `{}` initializationOptions.
    assert!(
        lines
            .iter()
            .any(|p| p["initializationOptions"] == json!({})),
        "expected empty init options for non-rust server: {lines:?}"
    );
    assert_eq!(
        report.cleared_possible_edges, 0,
        "H7: .venv path under repo_root must not auto-refute in-repo possible_calls: {report:?}"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn d2_live_rust_analyzer_probe_if_installed() {
    let installed = detect_installed_lsp_servers();
    if !installed.iter().any(|(_, bin)| *bin == "rust-analyzer") {
        eprintln!("rust-analyzer not installed; skipping live D2 probe");
        return;
    }
    // Skip when `rust-analyzer` on PATH is an uninstalled rustup proxy shim.
    let runnable = Command::new("rust-analyzer")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());
    if !runnable {
        eprintln!("rust-analyzer is not runnable (missing component/shim); skipping live D2 probe");
        return;
    }
    let dir = make_temp_dir("d2_live_ra");
    let db_path = dir.join("index.db");
    write_file(
        &dir,
        "Cargo.toml",
        "[package]\nname = \"live_ra_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &dir,
        "src/lib.rs",
        "pub struct LocalErr;\n\
         impl LocalErr { pub fn code(&self) -> i32 { 1 } }\n\
         pub struct OtherErr;\n\
         impl OtherErr { pub fn code(&self) -> i32 { 2 } }\n\
         pub fn call_local(e: &LocalErr) -> i32 { e.code() }\n\
         pub fn call_ext() -> Option<i32> { std::process::Command::new(\"true\").status().ok().and_then(|s| s.code()) }\n",
    );
    sync_repository(&dir, &db_path, &AnalyzerRegistry::with_defaults()).expect("sync");

    let mut query = CodeGraphQuery::open(&db_path).expect("open query");
    let t0 = std::time::Instant::now();
    let report = query
        .lsp_disambiguate(&dir, None, None, 10)
        .expect("live rust-analyzer");
    let elapsed_ms = t0.elapsed().as_millis();
    eprintln!(
        "live rust-analyzer: elapsed_ms={elapsed_ms} records={} promoted={} cleared={} hotspots={:?}",
        report.record_count, report.promoted_edges, report.cleared_possible_edges, report.hotspots
    );
    assert!(
        !codegraphen::lsp::has_lsp_startup_failure(&report),
        "live rust-analyzer failed to start: {report:?}"
    );
    assert!(
        report.promoted_edges >= 1
            || report.cleared_possible_edges >= 1
            || report.record_count >= 1,
        "expected rust-analyzer to resolve or refute ambiguous code() calls: {report:?}"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn d1_symbol_sha_preserves_assurance_on_comment_and_sibling_edits() {
    let dir = make_temp_dir("d1_symhash");
    let db_path = dir.join("index.db");
    let spec_text = "state S { x: 0..10 }\naction inc() { x' = x }\n";
    let code_v1 = "\
pub fn target_fn(x: i32) -> i32 {
    x + 1
}
pub fn sibling_fn() -> i32 {
    10
}
";
    write_file(&dir, "specs/demo.xry", spec_text);
    write_file(&dir, "src/lib.rs", code_v1);
    sync_repository(&dir, &db_path, &AnalyzerRegistry::with_defaults()).expect("sync");

    let db = CodeGraphDb::open(&db_path).expect("open db");
    let id_target = find_cell_id(&db_path, "target_fn");
    let raw = json!({
        "schema": "xiryu-evidence/v1",
        "spec": "specs/demo.xry",
        "status": "VERIFIED",
        "scope_kind": "unbounded_proof",
        "kernel_certified": true,
        "code_refs": [
            { "path": "src/lib.rs", "symbol": "target_fn", "role": "impl" }
        ]
    })
    .to_string();
    let records =
        codegraphen::xiryu::parse_xiryu_evidence(&db, &raw, "specs/demo.xry", 100).expect("parse");
    assert!(!records.is_empty());
    for rec in &records {
        db.upsert_evidence_record(rec).expect("upsert");
    }

    let tier_of = |db: &CodeGraphDb| -> (AssuranceTier, usize) {
        let (counts, entries) = compute_assurance_heatmap(db).expect("heatmap");
        let tier = entries
            .iter()
            .find(|e| e.cell_id == id_target)
            .expect("target entry")
            .tier;
        (tier, counts.stale_proofs)
    };

    assert_eq!(tier_of(&db), (AssuranceTier::UnboundedProof, 0));

    // Pure comment-only / whitespace edit MUST keep UnboundedProof (CodeFreshness::Fresh).
    let code_comment_only = "\
// header comment added
pub fn target_fn(x: i32) -> i32 {
    // inline comment inside target_fn
    x + 1
}

pub fn sibling_fn() -> i32 {
    10
}
";
    write_file(&dir, "src/lib.rs", code_comment_only);
    assert_eq!(tier_of(&db), (AssuranceTier::UnboundedProof, 0));

    // Re-syncing after pure comment-only edit must also keep UnboundedProof.
    drop(db);
    sync_repository(&dir, &db_path, &AnalyzerRegistry::with_defaults()).expect("resync");
    let db = CodeGraphDb::open(&db_path).expect("reopen db");
    assert_eq!(tier_of(&db), (AssuranceTier::UnboundedProof, 0));

    // Sibling code edit in same file -> SymbolFreshFileChanged -> fail-closed demotion!
    let code_comment_sibling = "\
// header comment added
pub fn extra_above() -> i32 { 0 }
pub fn target_fn(x: i32) -> i32 {
    // inline comment inside target_fn
    x + 1
}
pub fn sibling_fn() -> i32 {
    42
}
";
    write_file(&dir, "src/lib.rs", code_comment_sibling);
    assert_eq!(tier_of(&db), (AssuranceTier::Unverified, 1));

    // Real logic edit inside target_fn MUST also demote assurance and mark stale.
    let code_logic_edit = "\
// header comment added
pub fn extra_above() -> i32 { 0 }
pub fn target_fn(x: i32) -> i32 {
    x + 2
}
pub fn sibling_fn() -> i32 {
    42
}
";
    write_file(&dir, "src/lib.rs", code_logic_edit);
    assert_eq!(tier_of(&db), (AssuranceTier::Unverified, 1));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn d1_h1_h2_h4_m1_m2_m3_assurance_regressions() {
    let dir = make_temp_dir("d1_regressions");
    let db_path = dir.join("index.db");
    let spec_ok = "state S { x: 0..2 }\n";
    let spec_shared = "state V { x: 0..2 }\n";
    let code_a = "const MAX: u64 = 10;\npub fn sym_const_ctx() -> u64 { MAX }\npub fn sym_hashless() {}\npub fn sym_missing_spec() {}\npub fn sym_spec_victim() {}\npub fn sym_spec_vio() {}\npub fn sym_caller() {}\npub fn sym_callee() {}\npub fn sym_hit() {}\npub fn sym_stale_cov() {}\n";
    let code_b = "pub fn file_vio_a() {}\npub fn file_vio_b() {}\n";
    write_file(&dir, "specs/ok.xry", spec_ok);
    write_file(&dir, "specs/shared.xry", spec_shared);
    write_file(&dir, "src/a.rs", code_a);
    write_file(&dir, "src/b.rs", code_b);
    sync_repository(&dir, &db_path, &AnalyzerRegistry::with_defaults()).expect("sync");

    let spec_ok_sha = sha256_hex(spec_ok.as_bytes());
    let spec_shared_sha = sha256_hex(spec_shared.as_bytes());
    let code_b_sha = sha256_hex(code_b.as_bytes());
    let db = CodeGraphDb::open(&db_path).expect("open");

    let id_const = find_cell_id(&db_path, "sym_const_ctx");
    let id_hashless = find_cell_id(&db_path, "sym_hashless");
    let id_mspec = find_cell_id(&db_path, "sym_missing_spec");
    let id_svictim = find_cell_id(&db_path, "sym_spec_victim");
    let id_svio = find_cell_id(&db_path, "sym_spec_vio");
    let id_caller = find_cell_id(&db_path, "sym_caller");
    let id_callee = find_cell_id(&db_path, "sym_callee");
    let id_hit = find_cell_id(&db_path, "sym_hit");
    let id_scov = find_cell_id(&db_path, "sym_stale_cov");
    let id_fv_a = find_cell_id(&db_path, "file_vio_a");
    let id_fv_b = find_cell_id(&db_path, "file_vio_b");

    // C2: Ingest real witness for sym_const_ctx then edit `const MAX` -> demoted.
    let raw_const = json!({
        "schema": "xiryu-evidence/v1", "spec": "specs/ok.xry", "status": "VERIFIED",
        "scope_kind": "unbounded_proof", "spec_sha256": spec_ok_sha, "kernel_certified": true,
        "code_refs": [{ "path": "src/a.rs", "symbol": "sym_const_ctx", "role": "action" }]
    })
    .to_string();
    for r in codegraphen::xiryu::parse_xiryu_evidence(&db, &raw_const, "specs/ok.xry", 1).unwrap() {
        db.upsert_evidence_record(&r).unwrap();
    }
    // H1: Legacy hashless witness with matched_ref = Some(...) -> stale!
    db.upsert_evidence_record(&EvidenceRecord {
        evidence_id: "ev:h1".to_owned(),
        kind: "xiryu".to_owned(),
        subject_cell_id: id_hashless.clone(),
        target_cell_id: Some("file:specs/ok.xry".to_owned()),
        confidence: 0.9,
        source_uri: "specs/ok.xry".to_owned(),
        witness_json: json!({
            "schema": "xiryu-evidence/v1", "spec": "specs/ok.xry", "status": "VERIFIED",
            "scope_kind": "unbounded_proof", "spec_sha256": spec_ok_sha, "kernel_certified": true,
            "matched_ref": { "path": "src/a.rs", "symbol": "sym_hashless", "role": "action" },
            "code_refs": [], "review_status": "unreviewed"
        })
        .to_string(),
        recorded_at: 1,
    })
    .unwrap();
    // H2: Unresolvable spec path with spec_sha256 -> stale!
    db.upsert_evidence_record(&make_xiryu_rec(
        "ev:h2",
        &id_mspec,
        "specs/nonexistent.xry",
        "deadbeef",
        None,
        "VERIFIED",
        "unbounded_proof",
    ))
    .unwrap();
    // H4 (spec propagation): sym_spec_victim VERIFIED on shared.xry, sym_spec_vio VIOLATION on shared.xry.
    db.upsert_evidence_record(&make_xiryu_rec(
        "ev:h4:svictim",
        &id_svictim,
        "specs/shared.xry",
        &spec_shared_sha,
        None,
        "VERIFIED",
        "unbounded_proof",
    ))
    .unwrap();
    db.upsert_evidence_record(&make_xiryu_rec(
        "ev:h4:svio",
        &id_svio,
        "specs/shared.xry",
        &spec_shared_sha,
        None,
        "VIOLATION",
        "single_trace",
    ))
    .unwrap();
    // H4 (file:<rel> propagation): VIOLATION on file:src/b.rs propagates to file_vio_a and file_vio_b.
    db.upsert_evidence_record(&make_xiryu_rec(
        "ev:h4:fva",
        &id_fv_a,
        "specs/ok.xry",
        &spec_ok_sha,
        Some(&code_b_sha),
        "VERIFIED",
        "unbounded_proof",
    ))
    .unwrap();
    db.upsert_evidence_record(&make_xiryu_rec(
        "ev:h4:file_vio",
        "file:src/b.rs",
        "specs/ok.xry",
        &spec_ok_sha,
        Some(&code_b_sha),
        "VIOLATION",
        "single_trace",
    ))
    .unwrap();
    // M2 + N3: trace `call` credits both caller and callee only with fresh hashes; `test_hit` credits target only.
    let code_a_edited = code_a.replace("MAX: u64 = 10", "MAX: u64 = 999999");
    let code_a_edited_sha = sha256_hex(code_a_edited.as_bytes());
    db.upsert_evidence_record(&EvidenceRecord {
        evidence_id: "ev:m2:call".to_owned(),
        kind: "trace".to_owned(),
        subject_cell_id: id_caller.clone(),
        target_cell_id: Some(id_callee.clone()),
        confidence: 0.9,
        source_uri: "trace.jsonl".to_owned(),
        witness_json: format!(
            r#"{{"kind":"call","count":1,"subject_code_sha256":"{code_a_edited_sha}","target_code_sha256":"{code_a_edited_sha}"}}"#
        ),
        recorded_at: 1,
    })
    .unwrap();
    db.upsert_evidence_record(&EvidenceRecord {
        evidence_id: "ev:m2:hit".to_owned(),
        kind: "trace".to_owned(),
        subject_cell_id: id_svio.clone(),
        target_cell_id: Some(id_hit.clone()),
        confidence: 0.9,
        source_uri: "trace.jsonl".to_owned(),
        witness_json: format!(
            r#"{{"kind":"test_hit","count":1,"target_code_sha256":"{code_a_edited_sha}"}}"#
        ),
        recorded_at: 1,
    })
    .unwrap();
    // M3: Stale target_code_sha256 on coverage record MUST NOT grant Executed.
    db.upsert_evidence_record(&EvidenceRecord {
        evidence_id: "ev:m3:stale_cov".to_owned(),
        kind: "coverage".to_owned(),
        subject_cell_id: id_scov.clone(),
        target_cell_id: None,
        confidence: 0.9,
        source_uri: "lcov.info".to_owned(),
        witness_json: r#"{"hits":5,"target_code_sha256":"00000000"}"#.to_owned(),
        recorded_at: 1,
    })
    .unwrap();
    // Edit const MAX in src/a.rs to trigger SymbolFreshFileChanged for sym_const_ctx.
    write_file(&dir, "src/a.rs", &code_a_edited);

    let (_, entries) = compute_assurance_heatmap(&db).expect("heatmap");
    let find = |cid: &str| entries.iter().find(|e| e.cell_id == cid).unwrap();
    assert_eq!(find(&id_const).tier, AssuranceTier::Unverified);
    assert!(find(&id_const).stale_proof);
    assert_eq!(find(&id_hashless).tier, AssuranceTier::Unverified);
    assert!(find(&id_hashless).stale_proof);
    assert_eq!(find(&id_mspec).tier, AssuranceTier::Unverified);
    assert!(find(&id_mspec).stale_proof);
    assert!(find(&id_svictim).violated_proof);
    assert_eq!(find(&id_svictim).tier, AssuranceTier::Unverified);
    assert!(find(&id_fv_a).violated_proof);
    assert_eq!(find(&id_fv_a).tier, AssuranceTier::Unverified);
    assert!(find(&id_fv_b).violated_proof);
    assert_eq!(find(&id_caller).tier, AssuranceTier::Executed);
    assert_eq!(find(&id_callee).tier, AssuranceTier::Executed);
    assert_eq!(find(&id_hit).tier, AssuranceTier::Executed);
    assert_eq!(find(&id_svio).tier, AssuranceTier::Unverified);
    assert_eq!(find(&id_scov).tier, AssuranceTier::Unverified);
    assert_eq!(
        serde_json::to_value(AssuranceTier::Executed).unwrap(),
        "executed"
    );

    // M1: verified list MUST exclude violated and stale symbols.
    let summary = codegraphen::assurance::compute_assurance_summary(&db, 10).unwrap();
    assert!(summary
        .verified
        .iter()
        .all(|e| !e.violated_proof && !e.stale_proof));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn n3_dynamic_coverage_and_trace_fail_closed() {
    let dir = make_temp_dir("n3_fail_closed");
    let db_path = dir.join("index.db");
    let code = "pub fn latest_zero() {}\npub fn legacy_hashless() {}\npub fn trace_hashless() {}\npub fn trace_stale() {}\npub fn trace_caller() {}\npub fn trace_callee_stale() {}\n";
    write_file(&dir, "src/lib.rs", code);
    sync_repository(&dir, &db_path, &AnalyzerRegistry::with_defaults()).expect("sync");
    let sha = sha256_hex(code.as_bytes());
    let db = CodeGraphDb::open(&db_path).expect("open");

    let id_zero = find_cell_id(&db_path, "latest_zero");
    let id_legacy = find_cell_id(&db_path, "legacy_hashless");
    let id_t_hashless = find_cell_id(&db_path, "trace_hashless");
    let id_t_stale = find_cell_id(&db_path, "trace_stale");
    let id_caller = find_cell_id(&db_path, "trace_caller");
    let id_callee_stale = find_cell_id(&db_path, "trace_callee_stale");

    // (a) Old lcov hits=5 + newer coverage hits=0 -> Unverified
    db.upsert_evidence_record(&EvidenceRecord {
        evidence_id: "ev:n3:old_hit".to_owned(),
        kind: "lcov".to_owned(),
        subject_cell_id: id_zero.clone(),
        target_cell_id: None,
        confidence: 0.9,
        source_uri: "lcov.info".to_owned(),
        witness_json: format!(r#"{{"hits":5,"target_code_sha256":"{sha}"}}"#),
        recorded_at: 10,
    })
    .unwrap();
    db.upsert_evidence_record(&EvidenceRecord {
        evidence_id: "ev:n3:new_zero".to_owned(),
        kind: "coverage".to_owned(),
        subject_cell_id: id_zero.clone(),
        target_cell_id: None,
        confidence: 0.0,
        source_uri: "lcov.info".to_owned(),
        witness_json: format!(r#"{{"hits":0,"target_code_sha256":"{sha}"}}"#),
        recorded_at: 20,
    })
    .unwrap();
    // (b) Hashless legacy lcov hits=5 -> Unverified
    db.upsert_evidence_record(&EvidenceRecord {
        evidence_id: "ev:n3:legacy_hashless".to_owned(),
        kind: "lcov".to_owned(),
        subject_cell_id: id_legacy.clone(),
        target_cell_id: None,
        confidence: 0.9,
        source_uri: "lcov.info".to_owned(),
        witness_json: r#"{"hits":5}"#.to_owned(),
        recorded_at: 10,
    })
    .unwrap();
    // (c) Hashless / stale trace -> Unverified
    db.upsert_evidence_record(&EvidenceRecord {
        evidence_id: "ev:n3:trace_hashless".to_owned(),
        kind: "trace".to_owned(),
        subject_cell_id: id_legacy.clone(),
        target_cell_id: Some(id_t_hashless.clone()),
        confidence: 0.9,
        source_uri: "trace.jsonl".to_owned(),
        witness_json: r#"{"kind":"test_hit","count":1}"#.to_owned(),
        recorded_at: 10,
    })
    .unwrap();
    db.upsert_evidence_record(&EvidenceRecord {
        evidence_id: "ev:n3:trace_stale".to_owned(),
        kind: "trace".to_owned(),
        subject_cell_id: id_legacy.clone(),
        target_cell_id: Some(id_t_stale.clone()),
        confidence: 0.9,
        source_uri: "trace.jsonl".to_owned(),
        witness_json: r#"{"kind":"test_hit","count":1,"target_code_sha256":"deadbeef"}"#.to_owned(),
        recorded_at: 10,
    })
    .unwrap();
    db.upsert_evidence_record(&EvidenceRecord {
        evidence_id: "ev:n3:trace_call_stale".to_owned(),
        kind: "trace".to_owned(),
        subject_cell_id: id_caller.clone(),
        target_cell_id: Some(id_callee_stale.clone()),
        confidence: 0.9,
        source_uri: "trace.jsonl".to_owned(),
        witness_json: format!(
            r#"{{"kind":"call","count":1,"subject_code_sha256":"{sha}","target_code_sha256":"deadbeef"}}"#
        ),
        recorded_at: 10,
    })
    .unwrap();

    let (_, entries) = compute_assurance_heatmap(&db).expect("heatmap");
    let tier = |cid: &str| entries.iter().find(|e| e.cell_id == cid).unwrap().tier;
    for cid in [
        &id_zero,
        &id_legacy,
        &id_t_hashless,
        &id_t_stale,
        &id_caller,
        &id_callee_stale,
    ] {
        assert_eq!(
            tier(cid),
            AssuranceTier::Unverified,
            "{cid} must be Unverified"
        );
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn hg_v016_schema_v5_mat_views_morphisms_drift_and_subgraph_integration() {
    use higher_graphen_core::{Confidence, Id, Provenance, ReviewStatus, SourceKind, SourceRef};
    use higher_graphen_evidence::ledger::{
        evaluate_record_freshness, is_record_fresh, AssuranceEvalConfig, EvidenceQuery,
        EvidenceVerdict, FreshnessState, LedgerEvidenceRecord, VerificationScope, Watermark,
    };
    use higher_graphen_reasoning::correspondence::{detect_functorial_drift, DriftDirection};
    use higher_graphen_store_sqlite::SQLITE_SCHEMA_VERSION;
    use higher_graphen_structure::morphism::{Morphism, MorphismType};
    use higher_graphen_structure::space::{
        extract_k_hop_store_in, Space, SpaceWriter, SubgraphExtractInput, TraversalDirection,
    };
    use std::collections::{BTreeMap, BTreeSet};

    assert_eq!(SQLITE_SCHEMA_VERSION, "6");
    let dir = make_temp_dir("hg_v017_schema_v6");
    let db_path = dir.join("index.db");
    write_file(
        &dir,
        "src/lib.rs",
        "pub fn alpha() {}\npub fn beta() { alpha(); }\n#[test]\nfn t_beta() { beta(); }\n",
    );
    sync_repository(&dir, &db_path, &AnalyzerRegistry::with_defaults()).expect("sync");

    let mut db = CodeGraphDb::open(&db_path).expect("open");
    assert_eq!(
        db.space_store()
            .get_meta("hg_sqlite_schema_version")
            .expect("meta")
            .as_deref(),
        Some("6")
    );
    let legacy_ev_tbl: Option<i64> = db
        .space_store()
        .connection()
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'evidence_records'",
            [],
            |r| r.get(0),
        )
        .ok();
    assert!(
        legacy_ev_tbl.is_none(),
        "legacy evidence_records table must not exist"
    );
    let sp = Id::new(codegraphen::sync::CODE_SPACE_ID).expect("space id");

    // 1. Verify `codegraphen:test_reach` is automatically registered with v0.16 view filters.
    let views = db
        .space_store()
        .list_materialized_reach_views(&sp)
        .expect("list views");
    let reach_view = views
        .iter()
        .find(|v| v.view_id == codegraphen::storage::TEST_REACH_VIEW_ID)
        .expect("test_reach view registered");
    assert_eq!(reach_view.priority_relation_types, vec!["calls"]);
    assert_eq!(
        reach_view.source_context_id.as_ref().map(Id::as_str),
        Some("context:test")
    );
    assert_eq!(
        reach_view.source_cell_types,
        vec!["code.function", "code.method"]
    );
    assert_eq!(
        reach_view.exclude_target_contexts,
        vec![Id::new("context:test").expect("ctx")]
    );
    assert_eq!(
        reach_view.exclude_target_cell_types,
        vec!["code.unresolved"]
    );
    assert_eq!(reach_view.max_depth, 6);
    assert_eq!(reach_view.max_visited_per_source, Some(256));

    let alpha_id = Id::new(find_cell_id(&db_path, "alpha")).expect("alpha id");
    let test_id = Id::new(find_cell_id(&db_path, "t_beta")).expect("test id");
    let reach_to_alpha = db
        .space_store()
        .query_materialized_reach_to_with_priority(
            &sp,
            codegraphen::storage::TEST_REACH_VIEW_ID,
            &alpha_id,
        )
        .expect("reach to alpha");
    assert_eq!(reach_to_alpha, vec![(test_id.clone(), 2, true)]);

    // 2. Verify `hg_evidence` roundtrip + 3-state watermark freshness (ContextChanged fails closed).
    let ev = LedgerEvidenceRecord::unreviewed(
        "ev:hg:v16",
        sp.clone(),
        "xiryu",
        alpha_id.clone(),
        EvidenceVerdict::Verified,
        VerificationScope::BoundedCheck,
        Confidence::new(0.9).expect("conf"),
        "specs/demo.xry",
        1,
    )
    .expect("ev")
    .with_watermarks(vec![
        Watermark::new("required", "ok").expect("wm req"),
        Watermark::context_hint("file_ctx", "changed").expect("wm ctx"),
    ]);
    db.space_store_mut().upsert_evidence(&ev).expect("upsert");
    assert_eq!(
        db.space_store()
            .list_evidence(&sp, &EvidenceQuery::default())
            .expect("list")
            .len(),
        1
    );
    let current = BTreeMap::from([
        ("required".to_owned(), "ok".to_owned()),
        ("file_ctx".to_owned(), "ok".to_owned()),
    ]);
    let cfg = AssuranceEvalConfig::default();
    assert_eq!(
        evaluate_record_freshness(&ev, &current, &cfg),
        FreshnessState::ContextChanged
    );
    assert!(!is_record_fresh(&ev, &current, &cfg));

    // 3. Verify bounded k-hop subgraph extraction directly from SqliteSpaceStore.
    let full_extract = extract_k_hop_store_in(
        db.space_store(),
        &SubgraphExtractInput::new(sp.clone())
            .with_seed_cell_ids([alpha_id.clone()])
            .with_relation_types(["calls"])
            .expect("rels")
            .in_direction(TraversalDirection::Both)
            .with_max_depth(3)
            .with_max_cells(16),
    )
    .expect("full extract");
    assert!(!full_extract.truncated);
    assert!(full_extract.admitted_cell_ids.contains(&alpha_id));
    let capped_extract = extract_k_hop_store_in(
        db.space_store(),
        &SubgraphExtractInput::new(sp.clone())
            .with_seed_cell_ids([alpha_id.clone()])
            .with_relation_types(["calls"])
            .expect("rels")
            .in_direction(TraversalDirection::Both)
            .with_max_depth(3)
            .with_max_cells(1),
    )
    .expect("capped extract");
    assert!(capped_extract.truncated);
    assert_eq!(capped_extract.admitted_cell_ids.len(), 1);

    // 4. Verify `hg_morphisms` persistence + `detect_functorial_drift` (Unreviewed invariant).
    let spec_space = Id::new("space:spec:demo").expect("spec space");
    db.space_store_mut()
        .create_space(Space::new(spec_space.clone(), "Demo Spec"))
        .expect("create spec space");
    let spec_cell = Id::new("spec:alpha").expect("spec cell");
    let prov = Provenance::new(
        SourceRef::new(SourceKind::Code)
            .with_uri("specs/demo.xry")
            .expect("uri"),
        Confidence::new(0.8).expect("conf"),
    )
    .with_review_status(ReviewStatus::Accepted);
    let m = Morphism {
        id: Id::new("morph:v16:demo").expect("mid"),
        source_space_id: spec_space,
        target_space_id: sp.clone(),
        name: "demo-spec-code".to_owned(),
        morphism_type: MorphismType::Custom("spec_code".to_owned()),
        cell_mapping: BTreeMap::from([(spec_cell.clone(), alpha_id.clone())]),
        relation_mapping: BTreeMap::new(),
        preserved_invariant_ids: Vec::new(),
        lost_structure: Vec::new(),
        distortion: Vec::new(),
        composable_with: Vec::new(),
        provenance: prov.clone(),
    };
    db.space_store_mut().upsert_morphism(&m).expect("upsert m");
    let listed = db
        .space_store()
        .list_morphisms(None, Some(&sp))
        .expect("list m");
    assert!(listed.iter().any(|x| x.id == m.id));
    let drift = detect_functorial_drift(&m, &BTreeSet::from([spec_cell]), &BTreeSet::new(), &prov)
        .expect("drift");
    assert!(!drift.commutative);
    assert_eq!(drift.findings.len(), 1);
    assert_eq!(drift.findings[0].direction, DriftDirection::SourceOnly);
    assert_eq!(drift.obstructions.len(), 1);
    assert_eq!(
        drift.obstructions[0].provenance.review_status,
        ReviewStatus::Unreviewed
    );

    // 5. Verify legacy `evidence_records` migrates into `hg_evidence` and is dropped on open.
    drop(db);
    {
        let raw = rusqlite::Connection::open(&db_path).expect("raw open");
        raw.execute_batch(
            "CREATE TABLE evidence_records (
                 evidence_id TEXT PRIMARY KEY,
                 kind TEXT NOT NULL,
                 subject_cell_id TEXT NOT NULL,
                 target_cell_id TEXT,
                 confidence REAL NOT NULL,
                 source_uri TEXT NOT NULL,
                 witness_json TEXT NOT NULL,
                 recorded_at INTEGER NOT NULL
             );
             INSERT INTO evidence_records VALUES (
                 'ev:legacy:mig', 'witness', 'fn:alpha', NULL, 0.75, 'legacy.json', '{\"ok\":true}', 42
             );",
        )
        .expect("seed legacy evidence_records");
    }
    let reopened = CodeGraphDb::open(&db_path).expect("reopen migrated");
    let has_legacy: Option<i64> = reopened
        .space_store()
        .connection()
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'evidence_records'",
            [],
            |r| r.get(0),
        )
        .ok();
    assert!(
        has_legacy.is_none(),
        "legacy evidence_records must be dropped after migration"
    );
    assert!(
        reopened
            .list_all_evidence_records()
            .expect("list all")
            .iter()
            .any(|r| r.evidence_id == "ev:legacy:mig"),
        "expected migrated row in hg_evidence"
    );
    let _ = fs::remove_dir_all(dir);
}

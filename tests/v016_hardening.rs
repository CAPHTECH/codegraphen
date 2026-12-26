//! Hardening tests: stdlib stub suppression, grouped `use` expansion,
//! WAL truncation, and zero-config evidence/federation auto-discovery.

use codegraphen::{sync_repository, AnalyzerRegistry, CodeGraphDb, CODE_SPACE_ID};
use higher_graphen_core::Id;
use rusqlite::Connection;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

struct TempGuard(PathBuf);
impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "codegraphen_v016_{tag}_{}_{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(p, content).expect("write file");
}

#[test]
fn suppresses_stdlib_prelude_stubs_but_keeps_external_and_deleted_stubs() {
    let dir = temp_dir("stdlib_suppress");
    let _guard = TempGuard(dir.clone());
    let db_path = dir.join(".codegraphen/index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &dir,
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(&dir, "src/helpers.rs", "pub fn local_helper() {}\n");
    write_file(
        &dir,
        "src/lib.rs",
        r#"use std::fs;
use std::collections::BTreeMap;
use crate::helpers::local_helper;

pub fn run_all(v: Option<String>) -> Result<Vec<String>, ()> {
    let _ = fs::write("a", "b");
    let mut out = Vec::new();
    let s = String::new();
    let _m = BTreeMap::new();
    let _ = s.to_owned();
    let _ = v.expect("present");
    out.push(s);
    local_helper();
    let _ = Some(out.clone());
    Ok(out)
}

pub fn call_external() {
    ext_crate::compute();
}
"#,
    );

    let r1 = sync_repository(&dir, &db_path, &registry).expect("initial sync");
    let conn = Connection::open(&db_path).expect("open db");
    let unresolved: Vec<String> = conn
        .prepare(
            "SELECT cell_id FROM hg_cells WHERE cell_type = 'code.unresolved' ORDER BY cell_id",
        )
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("collect");

    assert!(
        unresolved
            .iter()
            .any(|id| id.contains("ext_crate::compute")),
        "external non-stdlib crate call must remain unresolved, got: {unresolved:?}"
    );
    for forbidden in [
        "std::",
        "Vec::",
        "String::",
        "BTreeMap::",
        ":Ok",
        ":Some",
        "to_owned",
        "expect",
        "local_helper",
    ] {
        assert!(
            !unresolved.iter().any(|id| id.contains(forbidden)),
            "stdlib/prelude/local stub {forbidden:?} should be suppressed or resolved, got: {unresolved:?}"
        );
    }
    assert_eq!(r1.unresolved_cells, unresolved.len());

    // Deleting helpers.rs must turn local_helper into an unresolved stub (preserving rebind parity).
    fs::remove_file(dir.join("src/helpers.rs")).expect("remove helpers.rs");
    sync_repository(&dir, &db_path, &registry).expect("sync after delete");
    let unresolved_after: Vec<String> = conn
        .prepare(
            "SELECT cell_id FROM hg_cells WHERE cell_type = 'code.unresolved' ORDER BY cell_id",
        )
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("collect");
    assert!(
        unresolved_after
            .iter()
            .any(|id| id.contains("local_helper")),
        "deleted internal symbol must emit unresolved stub, got: {unresolved_after:?}"
    );
}

#[test]
fn expands_grouped_rust_use_declarations_without_brace_soup() {
    let dir = temp_dir("grouped_use");
    let _guard = TempGuard(dir.clone());
    let db_path = dir.join(".codegraphen/index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &dir,
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(&dir, "src/alpha.rs", "pub fn one() {}\npub fn two() {}\n");
    write_file(
        &dir,
        "src/lib.rs",
        "mod alpha;\nuse crate::alpha::{one, two as two_alias};\n\npub fn main_fn() { one(); two_alias(); }\n",
    );

    sync_repository(&dir, &db_path, &registry).expect("sync");
    let conn = Connection::open(&db_path).expect("open db");
    let brace_unresolved: i64 = conn
        .query_row(
            "SELECT count(*) FROM hg_cells WHERE cell_type = 'code.unresolved' AND cell_id LIKE '%{%'",
            [],
            |r| r.get(0),
        )
        .expect("count");
    assert_eq!(
        brace_unresolved, 0,
        "grouped use must not emit brace-soup unresolved cells"
    );

    let resolved_imports: i64 = conn
        .query_row(
            "SELECT count(*) FROM hg_incidences i
             JOIN hg_cells ct ON ct.cell_pk = i.to_pk
             WHERE i.relation_type = 'imports' AND ct.cell_type = 'code.function'",
            [],
            |r| r.get(0),
        )
        .expect("count imports");
    assert!(
        resolved_imports >= 2,
        "expected both grouped imports to resolve to functions, got {resolved_imports}"
    );
}

#[test]
fn wal_is_truncated_after_sync() {
    let dir = temp_dir("wal_trunc");
    let _guard = TempGuard(dir.clone());
    let db_path = dir.join(".codegraphen/index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(&dir, "src/lib.rs", "pub fn hello() -> i32 { 42 }\n");
    sync_repository(&dir, &db_path, &registry).expect("initial sync");

    let wal_path = dir.join(".codegraphen/index.db-wal");
    let wal_len = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    assert_eq!(wal_len, 0, "WAL must be absent or 0 bytes after sync");

    // Also verify after incremental modification.
    write_file(
        &dir,
        "src/lib.rs",
        "pub fn hello() -> i32 { 43 }\npub fn world() {}\n",
    );
    sync_repository(&dir, &db_path, &registry).expect("incremental sync");
    let wal_len2 = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    assert_eq!(
        wal_len2, 0,
        "WAL must be absent or 0 bytes after incremental sync"
    );
}

#[test]
fn auto_discovers_local_evidence_with_unreviewed_status_and_respects_opt_out() {
    let dir = temp_dir("auto_evidence");
    let _guard = TempGuard(dir.clone());
    let db_path = dir.join(".codegraphen/index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &dir,
        "src/lib.rs",
        "pub fn compute(x: i32) -> i32 { x + 1 }\n",
    );
    write_file(&dir, "specs/demo.xry", "spec demo\naction compute\n");
    write_file(
        &dir,
        ".codegraphen/evidence/xiryu.json",
        r#"{
  "schema": "xiryu-check/v1",
  "exit_code": 0,
  "results": [{
    "spec": "specs/demo.xry",
    "status": "VERIFIED",
    "exit_code": 0,
    "mode": "induction",
    "steps": 1,
    "detail": "INFINITE-STEP VERIFIED (k-Induction)",
    "evidence": {
      "spec_sha256": "deadbeef",
      "scope_kind": "unbounded_proof",
      "bound_steps": null,
      "kernel_certified": true,
      "code_refs": [{"path": "src/lib.rs", "symbol": "compute", "line": 1, "role": "action", "decl": null, "id": null}]
    }
  }]
}"#,
    );
    write_file(
        &dir,
        ".codegraphen/lcov.info",
        "TN:\nSF:src/lib.rs\nFN:1,compute\nFNDA:1,compute\nDA:1,1\nend_of_record\n",
    );

    sync_repository(&dir, &db_path, &registry).expect("sync with auto evidence");
    let conn = Connection::open(&db_path).expect("open db");
    let ev_rows: Vec<String> = conn
        .prepare("SELECT review_status FROM hg_evidence")
        .expect("prep")
        .query_map([], |r| r.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("collect");
    assert!(
        ev_rows.len() >= 2,
        "expected both xiryu and lcov evidence auto-ingested, got {ev_rows:?}"
    );
    assert!(
        ev_rows.iter().all(|s| s == "unreviewed"),
        "all auto-ingested evidence must stay unreviewed, got {ev_rows:?}"
    );

    // Second sync should be a clean no-op.
    let second = sync_repository(&dir, &db_path, &registry).expect("second sync");
    assert_eq!(second.files_added, 0);
    assert_eq!(second.files_modified, 0);

    // Opt-out in a fresh directory must skip auto-ingestion.
    let dir_off = temp_dir("auto_evidence_off");
    let _guard_off = TempGuard(dir_off.clone());
    let db_off = dir_off.join(".codegraphen/index.db");
    write_file(
        &dir_off,
        ".codegraphen.toml",
        "[sync]\nauto_discover = false\n",
    );
    write_file(
        &dir_off,
        "src/lib.rs",
        "pub fn compute(x: i32) -> i32 { x + 1 }\n",
    );
    write_file(
        &dir_off,
        ".codegraphen/lcov.info",
        "TN:\nSF:src/lib.rs\nFN:1,compute\nFNDA:1,compute\nDA:1,1\nend_of_record\n",
    );
    sync_repository(&dir_off, &db_off, &registry).expect("sync opted out");
    let conn_off = Connection::open(&db_off).expect("open db_off");
    let cnt_off: i64 = conn_off
        .query_row("SELECT count(*) FROM hg_evidence", [], |r| r.get(0))
        .expect("count");
    assert_eq!(
        cnt_off, 0,
        "auto_discover = false must skip auto-evidence ingest"
    );
}

#[test]
fn auto_discovers_sibling_federation_without_config_and_respects_opt_out() {
    let parent = temp_dir("sib_auto_ws");
    let _guard = TempGuard(parent.clone());
    let up = parent.join("upstream");
    let down = parent.join("downstream");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &up,
        "Cargo.toml",
        "[package]\nname = \"up_core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &up,
        "src/lib.rs",
        "pub fn shared_kernel_fn(x: i32) -> i32 { x * 2 }\n",
    );
    sync_repository(&up, &up.join(".codegraphen/index.db"), &registry).expect("sync upstream 1");

    write_file(
        &down,
        "Cargo.toml",
        "[package]\nname = \"down_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nup_core = { path = \"../upstream\" }\n",
    );
    write_file(
        &down,
        "src/lib.rs",
        "use up_core::shared_kernel_fn;\npub fn invoke_shared() -> i32 { shared_kernel_fn(5) }\n",
    );
    sync_repository(&down, &down.join(".codegraphen/index.db"), &registry)
        .expect("sync downstream");

    // Re-sync upstream with ZERO `.codegraphen.toml` anywhere -> auto-discovers downstream sibling!
    sync_repository(&up, &up.join(".codegraphen/index.db"), &registry).expect("sync upstream 2");
    let up_db = CodeGraphDb::open(&up.join(".codegraphen/index.db")).expect("open up db");
    let sp = Id::new(CODE_SPACE_ID).expect("space id");
    let morphs = up_db
        .space_store()
        .list_morphisms(Some(&sp), None)
        .expect("list morphisms");
    assert!(
        morphs
            .iter()
            .any(|m| m.id.as_str() == "morph:fed:downstream"),
        "expected auto-discovered morph:fed:downstream, got: {:?}",
        morphs.iter().map(|m| m.id.as_str()).collect::<Vec<_>>()
    );

    // Opt-out removes the auto-discovered morphism cleanly.
    write_file(
        &up,
        ".codegraphen.toml",
        "[federation]\nauto_discover = false\n",
    );
    sync_repository(&up, &up.join(".codegraphen/index.db"), &registry)
        .expect("sync upstream opt-out");
    let up_db2 = CodeGraphDb::open(&up.join(".codegraphen/index.db")).expect("open up db 2");
    let morphs2 = up_db2
        .space_store()
        .list_morphisms(Some(&sp), None)
        .expect("list morphisms 2");
    assert!(
        !morphs2
            .iter()
            .any(|m| m.id.as_str() == "morph:fed:downstream"),
        "auto_discover = false must drop auto-discovered morphism"
    );
}

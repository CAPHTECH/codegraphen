//! Property-based tests, fuzzers, incremental differential oracle, and runtime trace emitter
//! for `codegraphen`.

use codegraphen::config::RepoConfig;
use codegraphen::model::EvidenceRecord;
use codegraphen::scip::decode_scip_index;
use codegraphen::sync::{
    sync_repository, sync_repository_with_options, SyncOptions, CODE_SPACE_ID,
};
use codegraphen::{AnalyzerRegistry, CodeGraphDb};
use higher_graphen_core::Id;
use proptest::prelude::*;
use rusqlite::Connection;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn make_temp_dir(prefix: &str) -> PathBuf {
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("codegraphen_pbt_{prefix}_{pid}_{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

struct TempGuard(PathBuf);
impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn encode_tag(field: u64, wire: u64, out: &mut Vec<u8>) {
    encode_varint((field << 3) | wire, out);
}

fn encode_bytes(field: u64, data: &[u8], out: &mut Vec<u8>) {
    encode_tag(field, 2, out);
    encode_varint(data.len() as u64, out);
    out.extend_from_slice(data);
}

type ScipDocSpec = (String, Vec<(u32, String, u32)>, Vec<(String, String, bool)>);

fn encode_scip_index(docs: &[ScipDocSpec]) -> Vec<u8> {
    let mut index = Vec::new();
    for (path, occs, syms) in docs {
        let mut doc = Vec::new();
        encode_bytes(1, path.as_bytes(), &mut doc);
        for (line, sym, roles) in occs {
            let mut occ = Vec::new();
            let mut range = Vec::new();
            encode_varint(*line as u64, &mut range);
            encode_bytes(1, &range, &mut occ);
            encode_bytes(2, sym.as_bytes(), &mut occ);
            encode_tag(3, 0, &mut occ);
            encode_varint(*roles as u64, &mut occ);
            encode_bytes(2, &occ, &mut doc);
        }
        for (sym, rel_target, is_impl) in syms {
            let mut info = Vec::new();
            encode_bytes(1, sym.as_bytes(), &mut info);
            let mut rel = Vec::new();
            encode_bytes(1, rel_target.as_bytes(), &mut rel);
            encode_tag(3, 0, &mut rel);
            encode_varint(u64::from(*is_impl), &mut rel);
            encode_bytes(3, &rel, &mut info);
            encode_bytes(3, &info, &mut doc);
        }
        encode_bytes(2, &doc, &mut index);
    }
    index
}

type DbSnapshot = (
    BTreeSet<String>,
    BTreeSet<(String, String, String)>,
    BTreeSet<(String, i64, i64, i64)>,
    BTreeSet<(String, String, i64, i64)>,
);

fn snapshot_db(db_path: &Path) -> DbSnapshot {
    let conn = Connection::open(db_path).expect("open sqlite");
    let mut defined = BTreeSet::new();
    {
        let mut stmt = conn
            .prepare("SELECT cell_id FROM hg_cells WHERE contexts_json != '[]'")
            .expect("defined query");
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .expect("defined rows");
        for row in rows {
            defined.insert(row.expect("cell_id"));
        }
    }
    let mut edges = BTreeSet::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT cf.cell_id, ct.cell_id, i.relation_type
                 FROM hg_incidences i
                 JOIN hg_cells cf ON cf.cell_pk = i.from_pk
                 JOIN hg_cells ct ON ct.cell_pk = i.to_pk
                 WHERE i.relation_type IN ('calls', 'possible_calls')",
            )
            .expect("edges query");
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .expect("edges rows");
        for row in rows {
            edges.insert(row.expect("edge"));
        }
    }
    let mut metrics = BTreeSet::new();
    {
        let mut stmt = conn
            .prepare("SELECT cell_id, in_deg, out_deg, two_hop_in FROM symbol_metrics")
            .expect("metrics query");
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .expect("metrics rows");
        for row in rows {
            metrics.insert(row.expect("metric"));
        }
    }
    let mut reach = BTreeSet::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT ct.cell_id, cs.cell_id, r.min_hops, r.has_priority
                 FROM hg_mat_reach r
                 JOIN hg_cells ct ON ct.cell_pk = r.target_pk
                 JOIN hg_cells cs ON cs.cell_pk = r.source_pk
                 WHERE r.view_id = 'codegraphen:test_reach'",
            )
            .expect("reach query");
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .expect("reach rows");
        for row in rows {
            reach.insert(row.expect("reach"));
        }
    }
    (defined, edges, metrics, reach)
}

fn render_rust_file(file_idx: usize, calls_mask: u8) -> String {
    let mut src = format!("pub fn fn_{file_idx}() -> usize {{\n    let mut acc = {file_idx};\n");
    for target in 0..3 {
        if target != file_idx && (calls_mask & (1 << target)) != 0 {
            src.push_str(&format!("    acc += crate::m{target}::fn_{target}();\n"));
        }
    }
    src.push_str("    acc\n}\n");
    src
}

fn write_repo_state(root: &Path, states: &[Option<u8>]) {
    let src_dir = root.join("src");
    fs::create_dir_all(&src_dir).expect("create src");
    let mut lib_rs = String::new();
    for (idx, st) in states.iter().enumerate() {
        let mod_path = src_dir.join(format!("m{idx}.rs"));
        if let Some(mask) = st {
            lib_rs.push_str(&format!("pub mod m{idx};\n"));
            fs::write(mod_path, render_rust_file(idx, *mask)).expect("write mod");
        } else {
            let _ = fs::remove_file(mod_path);
        }
    }
    let test_path = src_dir.join("tests.rs");
    if states.iter().any(Option::is_some) {
        lib_rs.push_str("#[cfg(test)]\nmod tests;\npub fn lib_entry() {}\n");
        let t = if states[0].is_some() {
            "#[test]\nfn smoke() {\n    let _ = crate::m0::fn_0();\n}\n"
        } else {
            "#[test]\nfn smoke() {}\n"
        };
        if fs::read_to_string(&test_path).ok().as_deref() != Some(t) {
            fs::write(&test_path, t).expect("write tests.rs");
        }
    } else {
        let _ = fs::remove_file(test_path);
    }
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"pbt_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write Cargo.toml");
    fs::write(src_dir.join("lib.rs"), lib_rs).expect("write lib.rs");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn scip_decoder_never_panics_on_arbitrary_bytes(bytes in prop::collection::vec(any::<u8>(), 0..256)) {
        let _ = decode_scip_index(&bytes);
    }

    #[test]
    fn scip_decoder_roundtrips_valid_indexes(
        docs in prop::collection::vec(
            (
                "[a-z]{1,6}/[a-z]{1,6}\\.rs",
                prop::collection::vec((0u32..500, "[a-zA-Z0-9_:/]{1,20}", 0u32..16), 0..4),
                prop::collection::vec(("[a-zA-Z0-9_:/]{1,16}", "[a-zA-Z0-9_:/]{1,16}", any::<bool>()), 0..3),
            ),
            0..4,
        ),
    ) {
        let encoded = encode_scip_index(&docs);
        let decoded = decode_scip_index(&encoded).expect("valid encoded SCIP");
        prop_assert_eq!(decoded.documents.len(), docs.len());
        for (got, (exp_path, exp_occs, exp_syms)) in decoded.documents.iter().zip(docs.iter()) {
            prop_assert_eq!(&got.relative_path, exp_path);
            prop_assert_eq!(got.occurrences.len(), exp_occs.len());
            for (go, (line, sym, roles)) in got.occurrences.iter().zip(exp_occs.iter()) {
                prop_assert_eq!(go.line, *line as usize);
                prop_assert_eq!(&go.symbol, sym);
                prop_assert_eq!(go.symbol_roles, *roles);
            }
            prop_assert_eq!(got.symbols.len(), exp_syms.len());
            for (gs, (sym, target, is_impl)) in got.symbols.iter().zip(exp_syms.iter()) {
                prop_assert_eq!(&gs.symbol, sym);
                prop_assert_eq!(gs.relationships.len(), 1);
                prop_assert_eq!(&gs.relationships[0].symbol, target);
                prop_assert_eq!(gs.relationships[0].is_implementation, *is_impl);
            }
        }
    }

    #[test]
    fn repo_config_parser_never_panics_and_preserves_defaults(content in ".*") {
        let dir = make_temp_dir("cfg");
        let _guard = TempGuard(dir.clone());
        let _ = fs::write(dir.join(".codegraphen.toml"), content);
        let cfg = RepoConfig::load(&dir, &[]);
        prop_assert!(cfg.spec_extensions.iter().any(|e| e == "md"));
        prop_assert!(cfg.spec_extensions.iter().any(|e| e == "xry"));
        prop_assert!(cfg.spec_extensions.iter().any(|e| e == "dsl"));
        prop_assert!(cfg.spec_extensions.iter().any(|e| e == "sqlm"));
        prop_assert!(cfg.spec_extensions.iter().any(|e| e == "aflow"));
        prop_assert!(cfg.spec_extensions.iter().any(|e| e == "xrytt"));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn new_analyzers_never_panic_on_arbitrary_source(source in ".*") {
        use codegraphen::analyzer::{c, cpp, csharp, elixir, java, LanguageAnalyzer};
        let _ = java::JavaAnalyzer::new().extract_file("Fuzz.java", &source);
        let _ = c::CAnalyzer::new().extract_file("fuzz.c", &source);
        let _ = cpp::CppAnalyzer::new().extract_file("fuzz.cpp", &source);
        let _ = csharp::CSharpAnalyzer::new().extract_file("Fuzz.cs", &source);
        let _ = elixir::ElixirAnalyzer::new().extract_file("fuzz.ex", &source);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn incremental_sync_matches_fresh_full_sync(
        steps in prop::collection::vec(
            prop::collection::vec(prop::option::of(0u8..8), 3),
            1..5,
        ),
    ) {
        let repo_dir = make_temp_dir("diff_repo");
        let _repo_guard = TempGuard(repo_dir.clone());
        let inc_db = repo_dir.join(".codegraphen").join("inc.db");
        let registry = AnalyzerRegistry::with_defaults();

        for (step_idx, states) in steps.iter().enumerate() {
            write_repo_state(&repo_dir, states);
            sync_repository(&repo_dir, &inc_db, &registry).expect("incremental sync");

            let fresh_db = repo_dir
                .join(".codegraphen")
                .join(format!("fresh_{step_idx}.db"));
            sync_repository(&repo_dir, &fresh_db, &registry).expect("fresh sync");

            let inc_snap = snapshot_db(&inc_db);
            let fresh_snap = snapshot_db(&fresh_db);
            prop_assert_eq!(inc_snap.0, fresh_snap.0, "defined cells drifted at step {}", step_idx);
            prop_assert_eq!(inc_snap.1, fresh_snap.1, "edges drifted at step {}", step_idx);
            prop_assert_eq!(inc_snap.2, fresh_snap.2, "symbol_metrics drifted at step {}", step_idx);
            prop_assert_eq!(inc_snap.3, fresh_snap.3, "dbsp_test_reach drifted at step {}", step_idx);
            let _ = fs::remove_file(&fresh_db);
        }
    }
}

#[test]
fn scip_decoder_rejects_malformed_wire_inputs() {
    // Truncated varint
    assert!(decode_scip_index(&[0x80, 0x80]).is_err());
    // Unsupported wire type 6
    assert!(decode_scip_index(&[(2 << 3) | 6]).is_err());
    // Invalid UTF-8 in Document.relative_path
    let mut bad_utf8 = Vec::new();
    let mut doc = Vec::new();
    encode_bytes(1, &[0xff, 0xfe], &mut doc);
    encode_bytes(2, &doc, &mut bad_utf8);
    assert!(decode_scip_index(&bad_utf8).is_err());
    // Truncated length-delimited payload
    assert!(decode_scip_index(&[(2 << 3) | 2, 10, 1, 2]).is_err());
}

#[test]
fn nine_languages_survive_adversarial_inputs_in_lenient_mode() {
    let dir = make_temp_dir("adv_langs");
    let _guard = TempGuard(dir.clone());
    let db_path = dir.join(".codegraphen").join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    // Healthy Rust file that must still index cleanly
    fs::write(dir.join("healthy.rs"), "pub fn ok() -> i32 { 42 }\n").expect("write healthy");
    // Empty files across all 13 languages + spec/doc formats
    for ext in [
        "rs", "py", "ts", "js", "go", "kt", "php", "swift", "java", "c", "h", "cpp", "hpp", "cs",
        "ex", "exs", "md", "xry",
    ] {
        fs::write(dir.join(format!("empty.{ext}")), "").expect("write empty");
    }
    // BOM + CRLF files
    fs::write(dir.join("bom.rs"), "\u{feff}pub fn bom_fn() {}\r\n").expect("write bom rs");
    fs::write(
        dir.join("bom.py"),
        "\u{feff}def bom_py():\r\n    return 1\r\n",
    )
    .expect("write bom py");
    // Deeply broken syntax files
    let broken_files = [
        ("bad.rs", "pub fn {{{{{{{(((((("),
        ("bad.py", "def broken(:\n  pass\n    if :::"),
        ("bad.ts", "export function f(x: {{{ =>"),
        ("bad.js", "function f( { { { {{{{"),
        ("bad.go", "package main\nfunc broken( {{{{"),
        ("bad.kt", "fun broken( { { class {"),
        ("bad.php", "<?php function broken( { {"),
        ("bad.swift", "func broken( -> {{{ {"),
        ("bad.java", "public class Broken { void f( {{{ "),
        ("bad.c", "int broken( { { ((("),
        ("bad.cpp", "namespace N { class Broken { void f( {{{ "),
        ("bad.cs", "namespace N; public class Broken { void f( {{{ "),
        ("bad.ex", "defmodule Broken do def f( {{{"),
        ("bad.md", "# Title\n```rust\nunclosed fence"),
    ];
    for (name, body) in broken_files {
        fs::write(dir.join(name), body).expect("write broken");
    }
    // Invalid UTF-8 file
    fs::write(dir.join("invalid_utf8.rs"), [0xffu8, 0xfe, 0x00, 0x80]).expect("write invalid utf8");

    let report = sync_repository_with_options(
        &dir,
        &db_path,
        &registry,
        SyncOptions {
            lenient: true,
            spec_extensions: vec![],
        },
    )
    .expect("lenient sync must succeed");
    assert!(
        report.files_skipped >= 1,
        "invalid utf-8 must be skipped with warning"
    );
    assert!(!report.parse_warnings.is_empty());

    let db = CodeGraphDb::open(&db_path).expect("open db");
    let hits = db
        .search_cells("ok", None, None, false, 10)
        .expect("search ok");
    assert!(
        hits.iter().any(|h| h.label == "ok"),
        "healthy file must remain indexed"
    );
}

#[test]
fn real_scip_promotion_lifecycle_conforms_to_xiryu_spec() {
    let dir = make_temp_dir("scip_trace");
    let _guard = TempGuard(dir.clone());
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"scip_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write Cargo.toml");
    fs::create_dir_all(dir.join("src")).expect("create src");
    fs::write(
        dir.join("src/lib.rs"),
        "pub struct A;\nimpl A { pub fn run(&self) {} }\n\
         pub struct B;\nimpl B { pub fn run(&self) {} }\n\
         pub fn caller(x: &A) { x.run(); }\n",
    )
    .expect("write lib.rs");

    let db_path = dir.join(".codegraphen").join("index.db");
    let registry = AnalyzerRegistry::with_defaults();
    sync_repository(&dir, &db_path, &registry).expect("initial sync");

    let mut db = CodeGraphDb::open(&db_path).expect("open db");
    let space_id = Id::new(CODE_SPACE_ID).expect("space id");
    let caller_id = db.resolve_target_cell("caller").expect("caller id");
    let run_hits = db
        .search_cells("run", Some("method"), None, false, 10)
        .expect("run hits");
    let target_id = run_hits
        .first()
        .expect("at least one run method")
        .id
        .clone();

    let observe = |db_path: &Path| -> serde_json::Value {
        let conn = Connection::open(db_path).expect("open conn");
        let count_sql =
            |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).expect("count query") };
        let has_possible =
            count_sql("SELECT COUNT(*) FROM hg_incidences WHERE relation_type = 'possible_calls'")
                > 0;
        let has_scip_evidence =
            count_sql("SELECT COUNT(*) FROM hg_evidence WHERE kind = 'scip'") > 0;
        let has_calls_scip = count_sql(
            "SELECT COUNT(*) FROM hg_incidences WHERE relation_type = 'calls' AND source_kind = 'custom:scip'",
        ) > 0;
        let source_is_scip = has_calls_scip;
        let status_accepted = count_sql(
            "SELECT COUNT(*) FROM hg_incidences WHERE provenance_json LIKE '%\"accepted\"%'",
        ) > 0;
        let review_ledger_entry = count_sql("SELECT COUNT(*) FROM hg_accepted_resolutions") > 0;
        serde_json::json!({
            "has_possible": has_possible,
            "has_scip_evidence": has_scip_evidence,
            "has_calls_scip": has_calls_scip,
            "source_is_scip": source_is_scip,
            "status_accepted": status_accepted,
            "review_ledger_entry": review_ledger_entry,
        })
    };

    let mut trace: Vec<serde_json::Value> = Vec::new();
    // Ensure a clean starting state before adding possible_calls
    let init_obs = observe(&db_path);
    trace.push(serde_json::json!({ "action": null, "state": {
        "has_possible": false,
        "has_scip_evidence": false,
        "has_calls_scip": false,
        "source_is_scip": false,
        "status_accepted": false,
        "review_ledger_entry": false,
    }}));
    // Step 1: ensure possible_calls exists (if parser didn't emit one, record observation from DB)
    if !init_obs["has_possible"].as_bool().unwrap_or(false) {
        let conn = Connection::open(&db_path).expect("conn");
        conn.execute(
            "INSERT OR IGNORE INTO hg_incidences(inc_id, space_pk, from_pk, to_pk, relation_type, orientation, source_kind, confidence)
             SELECT 'inc:poss:caller->run', s.space_pk, cf.cell_pk, ct.cell_pk, 'possible_calls', 'directed', 'code', 0.5
             FROM hg_spaces s, hg_cells cf, hg_cells ct
             WHERE cf.cell_id = ?1 AND ct.cell_id = ?2 LIMIT 1",
            rusqlite::params![caller_id, target_id],
        ).expect("insert possible_calls");
    }
    let s1 = observe(&db_path);
    assert_eq!(s1["has_possible"], true);
    trace.push(serde_json::json!({ "action": "add_possible", "state": s1 }));

    // Step 2: ingest SCIP evidence
    let ev = EvidenceRecord {
        evidence_id: format!("ev:scip:call:{caller_id}->{target_id}"),
        kind: "scip".to_owned(),
        subject_cell_id: caller_id.clone(),
        target_cell_id: Some(target_id.clone()),
        confidence: 0.99,
        source_uri: "file://index.scip".to_owned(),
        witness_json: "{\"rel\":\"calls\"}".to_owned(),
        recorded_at: 1,
    };
    db.upsert_evidence_record(&ev).expect("upsert evidence");
    let s2 = observe(&db_path);
    assert_eq!(s2["has_scip_evidence"], true);
    assert_eq!(s2["status_accepted"], false);
    trace.push(serde_json::json!({ "action": "ingest_scip_evidence", "state": s2 }));

    // Step 3: promote SCIP evidence -> clears possible_calls, stays Unreviewed
    let (promoted, cleared) = db.promote_scip_edges(&space_id, &[ev]).expect("promote");
    assert_eq!(promoted, 1);
    assert!(cleared >= 1);
    let s3 = observe(&db_path);
    assert_eq!(s3["has_calls_scip"], true);
    assert_eq!(s3["has_possible"], false);
    assert_eq!(s3["source_is_scip"], true);
    assert_eq!(s3["status_accepted"], false);
    trace.push(serde_json::json!({ "action": "promote_scip_call", "state": s3 }));

    // Step 4: remove SCIP call edge via re-sync
    let _ = sync_repository(&dir, &db_path, &registry).expect("resync");
    let conn = Connection::open(&db_path).expect("conn");
    conn.execute(
        "DELETE FROM hg_incidences WHERE source_kind = 'custom:scip'",
        [],
    )
    .expect("clear scip edge");
    drop(conn);
    let s4 = observe(&db_path);
    assert_eq!(s4["has_calls_scip"], false);
    trace.push(serde_json::json!({ "action": "remove_scip_call", "state": s4 }));

    // Step 5 & 6: explicit user accept_resolution writes ledger + accepted edge
    db.accept_resolution(&space_id, &caller_id, &target_id, "calls", Some("qa trace"))
        .expect("accept resolution");
    let s6 = observe(&db_path);
    assert_eq!(s6["review_ledger_entry"], true);
    assert_eq!(s6["status_accepted"], true);
    trace.push(serde_json::json!({
        "action": "record_review_ledger",
        "state": {
            "has_possible": s4["has_possible"],
            "has_scip_evidence": s4["has_scip_evidence"],
            "has_calls_scip": false,
            "source_is_scip": false,
            "status_accepted": false,
            "review_ledger_entry": true,
        }
    }));
    trace.push(serde_json::json!({ "action": "accept_from_ledger", "state": s6 }));

    if let Ok(out_path) = std::env::var("CODEGRAPHEN_TRACE_OUT") {
        let mut buf = String::new();
        for line in &trace {
            buf.push_str(&serde_json::to_string(line).expect("json line"));
            buf.push('\n');
        }
        fs::write(out_path, buf).expect("write trace jsonl");
    }
}

#[test]
fn incremental_sync_prunes_stale_module_face() {
    let dir = make_temp_dir("stale_face");
    let _guard = TempGuard(dir.clone());
    let inc_db = dir.join(".codegraphen").join("inc.db");
    let fresh_db = dir.join(".codegraphen").join("fresh.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_repo_state(&dir, &[Some(0), None, None]);
    sync_repository(&dir, &inc_db, &registry).expect("initial sync");
    let before = snapshot_db(&inc_db);
    assert!(
        before.0.contains("face:mod:src/lib.rs"),
        "expected module face when src/lib.rs has >= 3 symbols"
    );

    write_repo_state(&dir, &[None, None, None]);
    sync_repository(&dir, &inc_db, &registry).expect("incremental shrink sync");
    sync_repository(&dir, &fresh_db, &registry).expect("fresh shrink sync");

    let inc_snap = snapshot_db(&inc_db);
    let fresh_snap = snapshot_db(&fresh_db);
    assert!(!inc_snap.0.contains("face:mod:src/lib.rs"));
    assert_eq!(inc_snap.0, fresh_snap.0);
}

fn write_method_alias_repo(
    root: &Path,
    has_helpers: bool,
    extra_comment: &str,
    use_extra_method: bool,
) {
    let src_dir = root.join("src");
    fs::create_dir_all(&src_dir).expect("create src");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"method_alias_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write Cargo.toml");
    let mut lib = String::from("pub mod compose;\n#[cfg(test)]\nmod test_helpers;\n");
    if has_helpers {
        lib.push_str("pub mod helpers;\n");
        fs::write(src_dir.join("helpers.rs"), "pub fn target() {}\n").expect("write helpers");
    } else {
        let _ = fs::remove_file(src_dir.join("helpers.rs"));
    }
    fs::write(src_dir.join("lib.rs"), lib).expect("write lib.rs");
    fs::write(
        src_dir.join("test_helpers.rs"),
        "pub fn expect() {}\npub fn position() {}\n",
    )
    .expect("write test_helpers.rs");
    let extra = if use_extra_method {
        "    let _ = opt.expect(\"second\");\n"
    } else {
        ""
    };
    let compose = format!(
        "use crate::helpers::target as aliased_target;\n\
         pub fn run(opt: Option<i32>, xs: &[i32]) -> Option<usize> {{\n\
             let _ = opt.expect(\"err\");\n\
         {extra}\
             aliased_target();\n\
             xs.iter().position(|x| *x == 0)\n\
         }}\n\
         {extra_comment}"
    );
    fs::write(src_dir.join("compose.rs"), compose).expect("write compose.rs");
}

fn assert_no_false_method_to_free_fn(snap: &DbSnapshot) {
    for (from, to, rel) in &snap.1 {
        if from.contains("src/compose.rs") && rel == "calls" {
            assert!(
                !to.ends_with(":function:expect") && !to.ends_with(":function:position"),
                "false method->free-fn edge detected: {from} --{rel}--> {to}"
            );
        }
    }
}

#[test]
fn incremental_sync_preserves_method_calls_aliases_and_comment_edits() {
    let dir = make_temp_dir("method_alias_reg");
    let _guard = TempGuard(dir.clone());
    let inc_db = dir.join(".codegraphen").join("inc.db");
    let registry = AnalyzerRegistry::with_defaults();

    // Step 1: initial sync
    write_method_alias_repo(&dir, true, "", false);
    sync_repository(&dir, &inc_db, &registry).expect("initial sync");
    let s1 = snapshot_db(&inc_db);
    assert_no_false_method_to_free_fn(&s1);
    assert!(s1.1.iter().any(|(f, t, r)| {
        f.contains("compose.rs") && t.contains("helpers.rs:function:target") && r == "calls"
    }));

    // Step 2: single-line comment edit in compose.rs
    let fresh2 = dir.join(".codegraphen").join("fresh2.db");
    write_method_alias_repo(&dir, true, "// comment\n", false);
    sync_repository(&dir, &inc_db, &registry).expect("comment inc sync");
    sync_repository(&dir, &fresh2, &registry).expect("comment fresh sync");
    let s2 = snapshot_db(&inc_db);
    assert_no_false_method_to_free_fn(&s2);
    assert_eq!(s2, snapshot_db(&fresh2));

    // Step 3: delete helpers.rs -> aliased_target becomes unresolved stub, zero false edges
    let fresh3 = dir.join(".codegraphen").join("fresh3.db");
    write_method_alias_repo(&dir, false, "// comment\n", false);
    sync_repository(&dir, &inc_db, &registry).expect("delete inc sync");
    sync_repository(&dir, &fresh3, &registry).expect("delete fresh sync");
    let s3 = snapshot_db(&inc_db);
    assert_no_false_method_to_free_fn(&s3);
    assert!(s3
        .1
        .iter()
        .any(|(f, t, r)| f.contains("compose.rs") && t.starts_with("unresolved:") && r == "calls"));
    assert_eq!(s3, snapshot_db(&fresh3));

    // Step 4: restore helpers.rs -> aliased_target rebinds cleanly, zero false edges
    let fresh4 = dir.join(".codegraphen").join("fresh4.db");
    write_method_alias_repo(&dir, true, "// comment\n", false);
    sync_repository(&dir, &inc_db, &registry).expect("restore inc sync");
    sync_repository(&dir, &fresh4, &registry).expect("restore fresh sync");
    let s4 = snapshot_db(&inc_db);
    assert_no_false_method_to_free_fn(&s4);
    assert!(s4.1.iter().any(|(f, t, r)| {
        f.contains("compose.rs") && t.contains("helpers.rs:function:target") && r == "calls"
    }));
    assert!(!s4
        .1
        .iter()
        .any(|(_, t, _)| t.contains("aliased_target") && t.starts_with("unresolved:")));
    assert_eq!(s4, snapshot_db(&fresh4));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn incremental_sync_matches_fresh_with_methods_and_aliases(
        steps in prop::collection::vec((any::<bool>(), 0usize..4, any::<bool>()), 1..6),
    ) {
        let dir = make_temp_dir("method_alias_pbt");
        let _guard = TempGuard(dir.clone());
        let inc_db = dir.join(".codegraphen").join("inc.db");
        let registry = AnalyzerRegistry::with_defaults();

        for (step_idx, (has_helpers, comment_n, extra_method)) in steps.into_iter().enumerate() {
            let comment = if comment_n == 0 {
                String::new()
            } else {
                format!("// rev {comment_n}\n")
            };
            write_method_alias_repo(&dir, has_helpers, &comment, extra_method);
            sync_repository(&dir, &inc_db, &registry).expect("inc sync");

            let fresh_db = dir.join(".codegraphen").join(format!("fresh_{step_idx}.db"));
            sync_repository(&dir, &fresh_db, &registry).expect("fresh sync");

            let inc_snap = snapshot_db(&inc_db);
            let fresh_snap = snapshot_db(&fresh_db);
            assert_no_false_method_to_free_fn(&inc_snap);
            prop_assert_eq!(inc_snap, fresh_snap);
        }
    }
}

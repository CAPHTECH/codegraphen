//! Integration tests for Axis C: Static x Dynamic Evidence Fusion
//! (LCOV coverage + JSONL execution traces).

use codegraphen::{sync_repository, AnalyzerRegistry, CodeGraphDb, CodeGraphQuery};
use higher_graphen_core::ReviewStatus;
use higher_graphen_reasoning::obstruction::{Obstruction, ObstructionType};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn make_temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "codegraphen_axis_c_{label}_{}_{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(path, content).expect("write file");
}

fn run_cli(repo: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_codegraphen"))
        .current_dir(repo)
        .args(args)
        .output()
        .expect("run codegraphen cli")
}

fn is_obs_type(o: &Obstruction, name: &str) -> bool {
    matches!(&o.obstruction_type, ObstructionType::Custom(s) if s == name)
}

fn build_multilang_repo(label: &str) -> PathBuf {
    let repo = make_temp_dir(label);
    write_file(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &repo,
        "src/lib.rs",
        r#"pub fn covered_rust() -> i32 {
    1 + 1
}

pub fn uncovered_rust() -> i32 {
    2 + 2
}

pub fn uninstrumented_rust() -> i32 {
    3 + 3
}

pub fn dyn_target() -> i32 {
    42
}

pub fn dyn_callee() -> i32 {
    7
}

pub fn entry_fn() -> i32 {
    0
}

#[test]
fn test_covers_rust() {
    assert_eq!(covered_rust(), 2);
}

#[test]
fn test_dyn_runner() {
    assert_eq!(1, 1);
}

#[test]
fn test_e2e() {
    assert_eq!(2, 2);
}
"#,
    );
    write_file(
        &repo,
        "src/other.rs",
        r#"pub fn other_file_fn() -> i32 {
    99
}
"#,
    );
    write_file(
        &repo,
        "pkg/app.py",
        r#"def py_covered(x):
    y = x + 1
    return y

def py_uncovered(x):
    z = x * 2
    return z
"#,
    );
    let db_path = repo.join(".codegraphen/index.db");
    sync_repository(&repo, &db_path, &AnalyzerRegistry::default()).expect("sync repo");
    repo
}

#[test]
fn lcov_ingest_multilang_and_review_status_unreviewed() {
    let repo = build_multilang_repo("lcov_multilang");
    let db_path = repo.join(".codegraphen/index.db");
    let lcov_path = repo.join("coverage.info");
    let abs_lib = repo.join("src/lib.rs").to_string_lossy().replace('\\', "/");

    let lcov = format!(
        "TN:unit\n\
SF:{abs_lib}\n\
FN:1,demo::covered_rust\n\
FN:5,demo::uncovered_rust\n\
FNDA:7,demo::covered_rust\n\
FNDA:0,demo::uncovered_rust\n\
DA:1,7\n\
DA:2,7\n\
DA:5,0\n\
DA:6,0\n\
end_of_record\n\
SF:pkg/app.py\n\
DA:1,4\n\
DA:2,4\n\
DA:3,4\n\
DA:5,0\n\
DA:6,0\n\
DA:7,0\n\
end_of_record\n"
    );
    fs::write(&lcov_path, lcov).expect("write lcov");

    let q = CodeGraphQuery::open(&db_path).expect("open query");
    let report = q
        .evidence("ingest", Some("lcov"), Some(&lcov_path), 20)
        .expect("ingest lcov");
    assert!(report.record_count >= 4, "got {}", report.record_count);

    let db = CodeGraphDb::open(&db_path).expect("open db");
    let cov_records = db
        .list_evidence_records_by_kind("coverage")
        .expect("list coverage");
    assert!(cov_records.len() >= 4, "records: {cov_records:?}");

    let covered_id = db
        .resolve_target_cell("covered_rust")
        .expect("covered_rust");
    let uncovered_id = db
        .resolve_target_cell("uncovered_rust")
        .expect("uncovered_rust");
    let py_cov_id = db.resolve_target_cell("py_covered").expect("py_covered");
    let py_uncov_id = db
        .resolve_target_cell("py_uncovered")
        .expect("py_uncovered");

    let by_subj: std::collections::BTreeMap<_, _> = cov_records
        .iter()
        .map(|r| (r.subject_cell_id.as_str(), r))
        .collect();

    let r_cov = by_subj.get(covered_id.as_str()).expect("covered_rust rec");
    assert!(r_cov.confidence > 0.0);
    assert_eq!(r_cov.source_uri, "src/lib.rs");
    assert!(r_cov.witness_json.contains("\"hits\":7"));
    assert!(r_cov.witness_json.contains("\"covered\":true"));
    assert!(r_cov
        .witness_json
        .contains("\"review_status\":\"unreviewed\""));

    let r_uncov = by_subj
        .get(uncovered_id.as_str())
        .expect("uncovered_rust rec");
    assert_eq!(r_uncov.confidence, 0.0);
    assert!(r_uncov.witness_json.contains("\"hits\":0"));
    assert!(r_uncov.witness_json.contains("\"covered\":false"));
    assert!(r_uncov
        .witness_json
        .contains("\"review_status\":\"unreviewed\""));

    let r_py_cov = by_subj.get(py_cov_id.as_str()).expect("py_covered rec");
    assert!(r_py_cov.confidence > 0.0);
    assert_eq!(r_py_cov.source_uri, "pkg/app.py");
    assert!(r_py_cov.witness_json.contains("\"covered\":true"));

    let r_py_uncov = by_subj.get(py_uncov_id.as_str()).expect("py_uncovered rec");
    assert_eq!(r_py_uncov.confidence, 0.0);
    assert!(r_py_uncov.witness_json.contains("\"covered\":false"));

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn diff_impact_flags_uncovered_dynamic_targets_and_clears_on_reingest() {
    let repo = build_multilang_repo("diff_gap");
    let db_path = repo.join(".codegraphen/index.db");
    let q = CodeGraphQuery::open(&db_path).expect("open query");

    // Zero-impact gate: before dynamic evidence, zero obstructions for all targets.
    let before_uncov = q
        .diff_impact_full(
            Some(&repo),
            &["uncovered_rust".to_owned()],
            None,
            None,
            3,
            None,
            false,
            &[],
        )
        .expect("diff before");
    assert!(before_uncov.obstructions.is_empty());

    // Ingest LCOV where `covered_rust` is hit and `uncovered_rust` has 0 hits,
    // while `src/other.rs` is NOT instrumented at all.
    let lcov_path = repo.join("cov.info");
    fs::write(
        &lcov_path,
        "SF:src/lib.rs\nFN:1,covered_rust\nFN:5,uncovered_rust\nFNDA:5,covered_rust\nFNDA:0,uncovered_rust\nend_of_record\n",
    )
    .expect("write lcov");
    q.evidence("ingest", Some("lcov"), Some(&lcov_path), 20)
        .expect("ingest lcov");

    // Covered target -> no uncovered_dynamic_target obstruction.
    let d_cov = q
        .diff_impact_full(
            Some(&repo),
            &["covered_rust".to_owned()],
            None,
            None,
            3,
            None,
            false,
            &[],
        )
        .expect("diff covered");
    assert!(
        !d_cov
            .obstructions
            .iter()
            .any(|o| is_obs_type(o, "uncovered_dynamic_target")),
        "covered target should not be flagged: {:?}",
        d_cov.obstructions
    );

    // Uncovered target (hits == 0) -> flagged with ReviewStatus::Unreviewed.
    let d_uncov = q
        .diff_impact_full(
            Some(&repo),
            &["uncovered_rust".to_owned()],
            None,
            None,
            3,
            None,
            false,
            &[],
        )
        .expect("diff uncovered");
    let obs = d_uncov
        .obstructions
        .iter()
        .find(|o| is_obs_type(o, "uncovered_dynamic_target"))
        .expect("expected uncovered_dynamic_target obstruction");
    assert_eq!(obs.provenance.review_status, ReviewStatus::Unreviewed);
    assert!(obs.explanation.summary.contains("uncovered_rust"));

    // Production function in an instrumented file with no FNDA/DA entry -> flagged.
    let d_missing_in_inst = q
        .diff_impact_full(
            Some(&repo),
            &["uninstrumented_rust".to_owned()],
            None,
            None,
            3,
            None,
            false,
            &[],
        )
        .expect("diff missing in instrumented file");
    assert!(
        d_missing_in_inst
            .obstructions
            .iter()
            .any(|o| is_obs_type(o, "uncovered_dynamic_target")),
        "expected gap for unhit prod fn in instrumented file"
    );

    // Production function in a NON-instrumented file -> NOT falsely flagged.
    let d_other = q
        .diff_impact_full(
            Some(&repo),
            &["other_file_fn".to_owned()],
            None,
            None,
            3,
            None,
            false,
            &[],
        )
        .expect("diff other file");
    assert!(
        !d_other
            .obstructions
            .iter()
            .any(|o| is_obs_type(o, "uncovered_dynamic_target")),
        "non-instrumented file should not be falsely flagged"
    );

    // Test function in instrumented file -> NOT flagged.
    let d_test = q
        .diff_impact_full(
            Some(&repo),
            &["test_dyn_runner".to_owned()],
            None,
            None,
            3,
            None,
            false,
            &[],
        )
        .expect("diff test fn");
    assert!(!d_test
        .obstructions
        .iter()
        .any(|o| is_obs_type(o, "uncovered_dynamic_target")));

    // Re-ingest with hits > 0 clears the obstruction.
    fs::write(
        &lcov_path,
        "SF:src/lib.rs\nFN:1,covered_rust\nFN:5,uncovered_rust\nFNDA:5,covered_rust\nFNDA:3,uncovered_rust\nend_of_record\n",
    )
    .expect("rewrite lcov");
    q.evidence("ingest", Some("lcov"), Some(&lcov_path), 20)
        .expect("re-ingest lcov");
    let d_after = q
        .diff_impact_full(
            Some(&repo),
            &["uncovered_rust".to_owned()],
            None,
            None,
            3,
            None,
            false,
            &[],
        )
        .expect("diff after reingest");
    assert!(!d_after
        .obstructions
        .iter()
        .any(|o| is_obs_type(o, "uncovered_dynamic_target")));

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn trace_ingest_supplements_minimal_test_plan() {
    let repo = build_multilang_repo("trace_plan");
    let db_path = repo.join(".codegraphen/index.db");
    let q = CodeGraphQuery::open(&db_path).expect("open query");

    // Before trace ingest: neither `dyn_target` nor `dyn_callee` is statically reached by tests.
    let before = q
        .diff_impact_full(
            Some(&repo),
            &["dyn_target".to_owned(), "dyn_callee".to_owned()],
            None,
            None,
            3,
            None,
            false,
            &[],
        )
        .expect("diff before trace");
    assert_eq!(before.minimal_test_plan.direct_targets_covered, 0);
    assert!(before.minimal_test_plan.selected_tests.is_empty());

    // Ingest JSONL trace via CLI covering both schemas (with repeated edge aggregation).
    let trace_path = repo.join("trace.jsonl");
    fs::write(
        &trace_path,
        r#"{"test":"test_dyn_runner","symbol":"dyn_target"}
{"test":"test_dyn_runner","symbol":"dyn_target"}
{"caller":"entry_fn","callee":"dyn_callee","test":"test_e2e"}
"#,
    )
    .expect("write trace");
    let out = run_cli(
        &repo,
        &[
            "evidence",
            "--action",
            "ingest",
            "--format",
            "trace",
            "--path",
            trace_path.to_str().expect("trace path str"),
        ],
    );
    assert!(
        out.status.success(),
        "cli failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let db = CodeGraphDb::open(&db_path).expect("open db");
    let trace_recs = db
        .list_evidence_records_by_kind("trace")
        .expect("list trace");
    assert_eq!(trace_recs.len(), 2, "aggregated trace recs: {trace_recs:?}");
    for rec in &trace_recs {
        assert!(rec
            .witness_json
            .contains("\"review_status\":\"unreviewed\""));
    }
    let hit_rec = trace_recs
        .iter()
        .find(|r| r.witness_json.contains("\"kind\":\"test_hit\""))
        .expect("test_hit record");
    assert!(hit_rec.witness_json.contains("\"count\":2"));

    // After trace ingest: minimal_test_plan covers BOTH dynamic targets!
    let after = q
        .diff_impact_full(
            Some(&repo),
            &["dyn_target".to_owned(), "dyn_callee".to_owned()],
            None,
            None,
            3,
            None,
            false,
            &[],
        )
        .expect("diff after trace");
    assert_eq!(after.minimal_test_plan.direct_targets_covered, 2);
    let selected: Vec<&str> = after
        .minimal_test_plan
        .selected_tests
        .iter()
        .map(|t| t.label.as_str())
        .collect();
    assert!(
        selected.iter().any(|s| s.contains("test_dyn_runner")),
        "missing test_dyn_runner in {selected:?}"
    );
    assert!(
        selected.iter().any(|s| s.contains("test_e2e")),
        "missing test_e2e in {selected:?}"
    );

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn malformed_lcov_and_trace_inputs_are_rejected() {
    let repo = build_multilang_repo("malformed");
    let db_path = repo.join(".codegraphen/index.db");
    let q = CodeGraphQuery::open(&db_path).expect("open query");

    let bad_lcov = [
        ("empty", ""),
        ("garbage", "not lcov at all\nhello world\n"),
        ("fnda_before_sf", "FNDA:1,covered_rust\nend_of_record\n"),
        (
            "bad_fnda_hits",
            "SF:src/lib.rs\nFNDA:abc,covered_rust\nend_of_record\n",
        ),
        ("bad_da_format", "SF:src/lib.rs\nDA:10\nend_of_record\n"),
        ("empty_sf", "SF:\nDA:1,1\nend_of_record\n"),
    ];
    for (name, body) in bad_lcov {
        let p = repo.join(format!("bad_{name}.info"));
        fs::write(&p, body).expect("write bad lcov");
        let res = q.evidence("ingest", Some("lcov"), Some(&p), 10);
        assert!(res.is_err(), "expected LCOV error for case `{name}`");
    }

    let bad_trace = [
        ("empty", "   \n\n"),
        ("bad_json", "{not json}\n"),
        ("non_object", "[1,2,3]\n"),
        ("missing_fields", "{\"foo\":\"bar\"}\n"),
        (
            "non_string_field",
            "{\"test\":123,\"symbol\":\"dyn_target\"}\n",
        ),
    ];
    for (name, body) in bad_trace {
        let p = repo.join(format!("bad_{name}.jsonl"));
        fs::write(&p, body).expect("write bad trace");
        let res = q.evidence("ingest", Some("trace"), Some(&p), 10);
        assert!(res.is_err(), "expected trace error for case `{name}`");
    }

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn zero_impact_gate_with_no_dynamic_evidence() {
    let repo = build_multilang_repo("zero_impact");
    let out = run_cli(
        &repo,
        &[
            "--json",
            "diff-impact",
            "--targets",
            "covered_rust,uncovered_rust",
        ],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).expect("parse json");
    let obs_empty = val
        .get("obstructions")
        .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty));
    assert!(
        obs_empty,
        "expected zero obstructions without dynamic evidence: {val}"
    );

    // Ingest non-dynamic evidence (witness); dynamic gate must still be a no-op.
    let witness_path = repo.join("witness.json");
    fs::write(
        &witness_path,
        r#"[{"subject":"covered_rust","confidence":0.9}]"#,
    )
    .expect("write witness");
    let ing = run_cli(
        &repo,
        &[
            "evidence",
            "--action",
            "ingest",
            "--format",
            "witness",
            "--path",
            witness_path.to_str().expect("str"),
        ],
    );
    assert!(ing.status.success());

    let out_after = run_cli(
        &repo,
        &[
            "--json",
            "diff-impact",
            "--targets",
            "covered_rust,uncovered_rust",
        ],
    );
    assert!(out_after.status.success());
    assert_eq!(
        out.stdout, out_after.stdout,
        "diff-impact JSON changed with non-dynamic evidence present"
    );

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn non_test_symbol_in_trace_cannot_poison_minimal_test_plan() {
    let repo = build_multilang_repo("trace_no_poison");
    let db_path = repo.join(".codegraphen/index.db");
    let trace_path = repo.join("poison.jsonl");
    fs::write(
        &trace_path,
        r#"{"test":"covered_rust","symbol":"dyn_target"}
{"caller":"entry_fn","callee":"dyn_callee","test":"covered_rust"}
"#,
    )
    .expect("write poison trace");

    let q = CodeGraphQuery::open(&db_path).expect("open query");
    q.evidence("ingest", Some("trace"), Some(&trace_path), 20)
        .expect("ingest poison trace");

    let report = q
        .diff_impact_full(
            Some(&repo),
            &["dyn_target".to_owned(), "dyn_callee".to_owned()],
            None,
            None,
            3,
            None,
            false,
            &[],
        )
        .expect("diff after poison trace");
    assert_eq!(report.minimal_test_plan.direct_targets_covered, 0);
    assert!(
        report.minimal_test_plan.selected_tests.is_empty(),
        "production symbol poisoned minimal_test_plan: {:?}",
        report.minimal_test_plan.selected_tests
    );

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn legacy_lcov_kind_records_are_honored_in_diff_impact() {
    let repo = build_multilang_repo("legacy_lcov");
    let db_path = repo.join(".codegraphen/index.db");
    let db = CodeGraphDb::open(&db_path).expect("open db");
    let cov_id = db
        .resolve_target_cell("covered_rust")
        .expect("covered_rust");
    let uncov_id = db
        .resolve_target_cell("uncovered_rust")
        .expect("uncovered_rust");
    db.upsert_evidence_record(&codegraphen::EvidenceRecord {
        evidence_id: format!("ev:lcov:{cov_id}"),
        kind: "lcov".to_owned(),
        subject_cell_id: cov_id,
        target_cell_id: None,
        confidence: 0.82,
        source_uri: "src/lib.rs".to_owned(),
        witness_json: r#"{"hits":5}"#.to_owned(),
        recorded_at: 1,
    })
    .expect("upsert legacy covered");
    db.upsert_evidence_record(&codegraphen::EvidenceRecord {
        evidence_id: format!("ev:lcov:{uncov_id}"),
        kind: "lcov".to_owned(),
        subject_cell_id: uncov_id,
        target_cell_id: None,
        confidence: 0.0,
        source_uri: "src/lib.rs".to_owned(),
        witness_json: r#"{"hits":0}"#.to_owned(),
        recorded_at: 1,
    })
    .expect("upsert legacy uncovered");

    let q = CodeGraphQuery::open(&db_path).expect("open query");
    let d_cov = q
        .diff_impact_full(
            Some(&repo),
            &["covered_rust".to_owned()],
            None,
            None,
            3,
            None,
            false,
            &[],
        )
        .expect("diff covered");
    assert!(!d_cov
        .obstructions
        .iter()
        .any(|o| is_obs_type(o, "uncovered_dynamic_target")));

    let d_uncov = q
        .diff_impact_full(
            Some(&repo),
            &["uncovered_rust".to_owned()],
            None,
            None,
            3,
            None,
            false,
            &[],
        )
        .expect("diff uncovered");
    let obs = d_uncov
        .obstructions
        .iter()
        .find(|o| is_obs_type(o, "uncovered_dynamic_target"))
        .expect("legacy lcov hits=0 should emit uncovered_dynamic_target");
    assert_eq!(obs.provenance.review_status, ReviewStatus::Unreviewed);

    let _ = fs::remove_dir_all(&repo);
}

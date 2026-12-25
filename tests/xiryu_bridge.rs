//! Integration and live E2E tests for the `xiryu` verification evidence bridge.

use codegraphen::xiryu::XiryuWitness;
use codegraphen::xiryu_diff::XiryuDiffWitness;
use codegraphen::{sync_repository, AnalyzerRegistry, CodeGraphDb, CodeGraphQuery};
use higher_graphen_core::{ReviewStatus, Severity};
use higher_graphen_reasoning::obstruction::{Obstruction, ObstructionType};

fn is_obs_type(o: &Obstruction, name: &str) -> bool {
    matches!(&o.obstruction_type, ObstructionType::Custom(s) if s == name)
}
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const LIVE_XIRYU_BIN: &str = "/home/rizumita/workspace/xiryu/xiryu-forge-rs/target/release/xiryu";

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("codegraphen_xiryu_{name}_{nanos}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_file(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

#[test]
fn ingests_all_three_xiryu_schemas_preserving_fields_and_unreviewed_status() {
    let dir = temp_dir("schemas");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &repo,
        "src/a.rs",
        "pub fn save_record() {\n    let _ = std::fs::write(\"x\", \"y\");\n}\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();

    let ev_v1 = dir.join("ev_v1.json");
    fs::write(
        &ev_v1,
        serde_json::to_string_pretty(&json!({
            "schema": "xiryu-evidence/v1",
            "surface": "core_xry",
            "spec_sha256": "deadbeef",
            "scope_kind": "unbounded_proof",
            "bound_steps": 4,
            "kernel_certified": true,
            "code_refs": [{
                "path": "src/a.rs",
                "symbol": "save_record",
                "line": 1,
                "role": "action",
                "decl": "save",
                "id": "act_save"
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let check_v1 = dir.join("check_v1.json");
    fs::write(
        &check_v1,
        serde_json::to_string_pretty(&json!({
            "schema": "xiryu-check/v1",
            "exit_code": 0,
            "results": [{
                "spec": "specs/s.xry",
                "status": "VERIFIED",
                "mode": "bmc",
                "steps": 6,
                "scope": "bounded: k=6",
                "unmodeled": "external IO omitted",
                "evidence": {
                    "schema": "xiryu-evidence/v1",
                    "surface": "core_xry",
                    "spec_sha256": "cafebabe",
                    "scope_kind": "bounded_check",
                    "bound_steps": 6,
                    "kernel_certified": false,
                    "code_refs": []
                }
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let domain_v1 = dir.join("domain_v1.json");
    fs::write(
        &domain_v1,
        serde_json::to_string_pretty(&json!({
            "schema": "xiryu-domain-check/v1",
            "domain": "sql_migration",
            "exit_code": 0,
            "results": [{
                "spec": "specs/m.dsl",
                "status": "VIOLATION",
                "mode": "bmc",
                "steps": 2,
                "scope": "single counterexample trace",
                "unmodeled": "locks",
                "evidence": {
                    "schema": "xiryu-evidence/v1",
                    "surface": "declarative_dsfl",
                    "spec_sha256": "0123456789abcdef",
                    "scope_kind": "single_trace",
                    "bound_steps": 2,
                    "kernel_certified": false,
                    "code_refs": [{
                        "path": "src/a.rs",
                        "symbol": "save_record",
                        "line": 1,
                        "role": "guard",
                        "decl": "safe_write",
                        "id": "g1"
                    }]
                }
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let q = CodeGraphQuery::open(&db).unwrap();
    for p in [&ev_v1, &check_v1, &domain_v1] {
        q.evidence("ingest", Some("xiryu"), Some(p), 50).unwrap();
    }

    // Must NEVER silently promote to hg_accepted_resolutions.
    let resolutions = q.list_resolutions(None, None).unwrap();
    assert!(
        resolutions.is_empty(),
        "xiryu ingest must not forge accepted resolutions"
    );

    let raw_db = CodeGraphDb::open(&db).unwrap();
    let records = raw_db.list_evidence_records_by_kind("xiryu").unwrap();
    assert_eq!(records.len(), 3);

    let witnesses: Vec<XiryuWitness> = records
        .iter()
        .map(|r| serde_json::from_str(&r.witness_json).unwrap())
        .collect();
    for w in &witnesses {
        assert_eq!(w.review_status, "unreviewed");
    }

    let ev_w = witnesses
        .iter()
        .find(|w| w.spec_sha256.as_deref() == Some("deadbeef"))
        .unwrap();
    assert_eq!(ev_w.scope_kind, "unbounded_proof");
    assert_eq!(ev_w.bound_steps, Some(4));
    assert!(ev_w.kernel_certified);
    assert_eq!(ev_w.code_refs.len(), 1);
    assert_eq!(
        ev_w.matched_ref.as_ref().and_then(|r| r.symbol.as_deref()),
        Some("save_record")
    );

    let check_w = witnesses
        .iter()
        .find(|w| w.spec_sha256.as_deref() == Some("cafebabe"))
        .unwrap();
    assert_eq!(check_w.scope_kind, "bounded_check");
    assert_eq!(check_w.bound_steps, Some(6));
    assert!(!check_w.kernel_certified);
    assert_eq!(check_w.unmodeled.as_deref(), Some("external IO omitted"));

    let dom_w = witnesses
        .iter()
        .find(|w| w.domain.as_deref() == Some("sql_migration"))
        .unwrap();
    assert_eq!(dom_w.scope_kind, "single_trace");
    assert_eq!(dom_w.status, "VIOLATION");
    assert_eq!(dom_w.surface.as_deref(), Some("declarative_dsfl"));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn code_refs_resolve_by_path_symbol_then_line_then_file() {
    let dir = temp_dir("resolve");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &repo,
        "src/alpha.rs",
        "pub fn handle() {\n    let x = 1;\n    let _ = x;\n}\n",
    );
    write_file(
        &repo,
        "src/beta.rs",
        "pub fn handle() {\n    let y = 2;\n    let _ = y;\n}\n\npub fn by_line() {\n    let z = 3;\n    let _ = z;\n}\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();

    let payload = dir.join("refs.json");
    fs::write(
        &payload,
        serde_json::to_string(&json!({
            "schema": "xiryu-evidence/v1",
            "spec_sha256": "abc",
            "scope_kind": "unbounded_proof",
            "bound_steps": 1,
            "kernel_certified": true,
            "code_refs": [
                { "path": "src/beta.rs", "symbol": "handle", "line": 1, "role": "action" },
                { "path": "src/beta.rs", "symbol": null, "line": 7, "role": "guard" },
                { "path": "src/alpha.rs", "symbol": null, "line": 999, "role": "var" }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let q = CodeGraphQuery::open(&db).unwrap();
    q.evidence("ingest", Some("xiryu"), Some(&payload), 20)
        .unwrap();
    let raw_db = CodeGraphDb::open(&db).unwrap();
    let records = raw_db.list_evidence_records_by_kind("xiryu").unwrap();
    assert_eq!(records.len(), 3);

    // 1. (path, symbol) picks beta::handle, not alpha::handle.
    assert!(
        records
            .iter()
            .any(|r| r.subject_cell_id.contains("beta.rs") && r.subject_cell_id.contains("handle")),
        "expected beta handle, got {:?}",
        records
            .iter()
            .map(|r| &r.subject_cell_id)
            .collect::<Vec<_>>()
    );
    // 2. (path, line) without symbol picks enclosing `by_line`.
    assert!(
        records
            .iter()
            .any(|r| r.subject_cell_id.contains("by_line")),
        "expected by_line, got {:?}",
        records
            .iter()
            .map(|r| &r.subject_cell_id)
            .collect::<Vec<_>>()
    );
    // 3. Out-of-range line falls back to `file:src/alpha.rs`, NOT an unrelated function.
    assert!(
        records
            .iter()
            .any(|r| r.subject_cell_id == "file:src/alpha.rs"),
        "expected file:src/alpha.rs fallback, got {:?}",
        records
            .iter()
            .map(|r| &r.subject_cell_id)
            .collect::<Vec<_>>()
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn detects_stale_evidence_and_unmodeled_boundaries_and_clears_on_valid_fresh_evidence() {
    let dir = temp_dir("boundaries");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &repo,
        ".codegraphen.toml",
        "[spec]\nextensions = [\"md\", \"xry\", \"dsl\"]\n",
    );
    write_file(
        &repo,
        "src/store.rs",
        "pub fn persist_blob() {\n    let _ = std::fs::write(\"out\", \"data\");\n}\npub fn pure_math(x: i32) -> i32 { x + 1 }\n",
    );
    // Spec deliberately does NOT mention `persist_blob` so there is no `corresponds_to` edge.
    write_file(&repo, "specs/check.dsl", "rule DummyRule\n  allow ok\n");
    sync_repository(&repo, &db, &registry).unwrap();

    let raw_db = CodeGraphDb::open(&db).unwrap();
    let files = raw_db.load_indexed_files().unwrap();
    let initial_sha = files.get("specs/check.dsl").unwrap().sha256.clone();
    drop(raw_db);

    let q = CodeGraphQuery::open(&db).unwrap();

    // Before evidence: `audit` and `diff-impact` both flag `persist_blob` as unmodeled + Unreviewed candidate.
    let audit0 = q.audit(false).unwrap();
    assert!(audit0.obstructions.iter().any(|o| {
        is_obs_type(o, "unmodeled_code_boundary") && o.explanation.summary.contains("persist_blob")
    }));
    assert!(audit0
        .completion_candidates
        .iter()
        .any(|c| c.review_status == ReviewStatus::Unreviewed));

    let diff0 = q
        .diff_impact_full(
            Some(&repo),
            &["persist_blob".to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    assert!(diff0.obstructions.iter().any(|o| {
        is_obs_type(o, "unmodeled_code_boundary") && o.explanation.summary.contains("persist_blob")
    }));
    assert!(diff0
        .completion_candidates
        .iter()
        .any(|c| c.review_status == ReviewStatus::Unreviewed));

    // `no_verdict` evidence MUST NOT clear unmodeled boundary.
    let no_verdict = dir.join("no_verdict.json");
    fs::write(
        &no_verdict,
        serde_json::to_string(&json!({
            "schema": "xiryu-check/v1",
            "exit_code": 2,
            "results": [{
                "spec": "specs/check.dsl",
                "status": "INCONCLUSIVE",
                "evidence": {
                    "schema": "xiryu-evidence/v1",
                    "spec_sha256": initial_sha,
                    "scope_kind": "no_verdict",
                    "bound_steps": null,
                    "kernel_certified": false,
                    "code_refs": [{ "path": "src/store.rs", "symbol": "persist_blob", "line": 1, "role": "action" }]
                }
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    q.evidence("ingest", Some("xiryu"), Some(&no_verdict), 10)
        .unwrap();
    let audit1 = q.audit(false).unwrap();
    assert!(audit1.obstructions.iter().any(|o| {
        is_obs_type(o, "unmodeled_code_boundary") && o.explanation.summary.contains("persist_blob")
    }));

    // Fresh valid VERIFIED evidence clears the unmodeled boundary obstruction.
    let valid_ev = dir.join("valid.json");
    fs::write(
        &valid_ev,
        serde_json::to_string(&json!({
            "schema": "xiryu-check/v1",
            "exit_code": 0,
            "results": [{
                "spec": "specs/check.dsl",
                "status": "VERIFIED",
                "mode": "induction",
                "steps": 2,
                "evidence": {
                    "schema": "xiryu-evidence/v1",
                    "spec_sha256": initial_sha,
                    "scope_kind": "unbounded_proof",
                    "bound_steps": 2,
                    "kernel_certified": true,
                    "code_refs": [{ "path": "src/store.rs", "symbol": "persist_blob", "line": 1, "role": "action" }]
                }
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    q.evidence("ingest", Some("xiryu"), Some(&valid_ev), 20)
        .unwrap();

    let audit2 = q.audit(false).unwrap();
    assert!(!audit2.obstructions.iter().any(|o| {
        is_obs_type(o, "unmodeled_code_boundary") && o.explanation.summary.contains("persist_blob")
    }));
    assert!(!audit2
        .obstructions
        .iter()
        .any(|o| is_obs_type(o, "stale_verification_evidence")));

    // Modify spec file & re-sync -> stale evidence obstruction MUST appear in both audit and diff-impact!
    write_file(
        &repo,
        "specs/check.dsl",
        "rule DummyRule\n  allow updated\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();
    let q_after = CodeGraphQuery::open(&db).unwrap();

    let audit3 = q_after.audit(false).unwrap();
    assert!(audit3
        .obstructions
        .iter()
        .any(|o| is_obs_type(o, "stale_verification_evidence")));
    assert!(audit3
        .obstructions
        .iter()
        .any(|o| is_obs_type(o, "unmodeled_code_boundary")));

    let diff3 = q_after
        .diff_impact_full(
            Some(&repo),
            &["persist_blob".to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    assert!(diff3
        .obstructions
        .iter()
        .any(|o| is_obs_type(o, "stale_verification_evidence")));
    assert!(diff3
        .completion_candidates
        .iter()
        .any(|c| c.review_status == ReviewStatus::Unreviewed));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn audit_math_summary_counts_dsl_links_via_context_spec() {
    let dir = temp_dir("dsl_spec_ctx");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &repo,
        ".codegraphen.toml",
        "[spec]\nextensions = [\"dsl\"]\n",
    );
    write_file(&repo, "src/lib.rs", "pub fn approve_order() {}\n");
    write_file(
        &repo,
        "specs/orders.dsl",
        "rule Approve\n  must invoke approve_order\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();

    let q = CodeGraphQuery::open(&db).unwrap();
    let audit = q.audit(false).unwrap();
    let math = audit.math_summary.expect("math_summary present");
    assert!(
        math.spec_pullback_matched >= 1,
        "expected .dsl link counted via context:spec, got {}",
        math.spec_pullback_matched
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn live_xiryu_binary_end_to_end_ingest_and_staleness() {
    if !Path::new(LIVE_XIRYU_BIN).exists() {
        return;
    }
    let dir = temp_dir("live_e2e");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &repo,
        "src/db.rs",
        "pub fn save_record() {\n    let _ = std::fs::write(\"r\", \"v\");\n}\n",
    );
    let spec_rel = "specs/save_guard.xry";
    let spec_path = repo.join(spec_rel);
    write_file(
        &repo,
        spec_rel,
        "mode induction\nsteps 4\n#: src: src/db.rs#save_record\nvar locked\ninit not locked\naction write_once: not locked => next.locked\nforbid locked and not locked\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();

    // Run real xiryu binary with --json --evidence.
    let output = Command::new(LIVE_XIRYU_BIN)
        .args(["check", "--json", "--evidence"])
        .arg(&spec_path)
        .output()
        .expect("run live xiryu");
    assert!(
        output.status.success(),
        "xiryu failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let ev_json = dir.join("live_xiryu.json");
    fs::write(&ev_json, &output.stdout).unwrap();

    let bin = env!("CARGO_BIN_EXE_codegraphen");
    let ingest = Command::new(bin)
        .args(["--repo"])
        .arg(&repo)
        .args(["--db"])
        .arg(&db)
        .args([
            "evidence", "--action", "ingest", "--format", "xiryu", "--path",
        ])
        .arg(&ev_json)
        .output()
        .expect("run codegraphen ingest");
    assert!(
        ingest.status.success(),
        "ingest failed: {}",
        String::from_utf8_lossy(&ingest.stderr)
    );

    let q = CodeGraphQuery::open(&db).unwrap();
    assert!(q.list_resolutions(None, None).unwrap().is_empty());

    let raw_db = CodeGraphDb::open(&db).unwrap();
    let records = raw_db.list_evidence_records_by_kind("xiryu").unwrap();
    assert_eq!(records.len(), 1);
    assert!(records[0].subject_cell_id.contains("save_record"));
    let w: XiryuWitness = serde_json::from_str(&records[0].witness_json).unwrap();
    assert_eq!(w.scope_kind, "unbounded_proof");
    assert!(w.spec_sha256.is_some());
    assert_eq!(w.review_status, "unreviewed");
    drop(raw_db);

    let audit_fresh = q.audit(false).unwrap();
    assert!(!audit_fresh
        .obstructions
        .iter()
        .any(|o| is_obs_type(o, "stale_verification_evidence")));
    assert!(!audit_fresh
        .obstructions
        .iter()
        .any(|o| is_obs_type(o, "unmodeled_code_boundary")
            && o.explanation.summary.contains("save_record")));

    // Edit spec & re-sync -> stale obstruction appears!
    write_file(
        &repo,
        spec_rel,
        "mode induction\nsteps 5\n#: src: src/db.rs#save_record\nvar locked\ninit not locked\naction write_once: not locked => next.locked\nforbid locked and not locked\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();
    let q_stale = CodeGraphQuery::open(&db).unwrap();
    let audit_stale = q_stale.audit(false).unwrap();
    assert!(audit_stale
        .obstructions
        .iter()
        .any(|o| is_obs_type(o, "stale_verification_evidence")));
    assert!(audit_stale
        .completion_candidates
        .iter()
        .any(|c| c.review_status == ReviewStatus::Unreviewed));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn ingests_xiryu_diff_v1_preserving_metadata_and_unreviewed_status() {
    let dir = temp_dir("diff_ingest");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &repo,
        "src/escrow.rs",
        "pub struct Escrow;\nimpl Escrow {\n    pub fn release(&self) {}\n    pub fn keep(&self) {}\n    pub fn invariant(&self) -> bool { true }\n}\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();

    let diff_path = dir.join("diff.json");
    fs::write(
        &diff_path,
        serde_json::to_string_pretty(&json!({
            "schema": "xiryu-diff/v1",
            "status": "REMOVED",
            "detail": "transition removed",
            "scope": "bounded trace diff",
            "old_spec_sha256": "1111111111111111",
            "new_spec_sha256": "2222222222222222",
            "affected_actions": ["step"],
            "affected_vars": ["n", "done"],
            "affected_properties": ["prop_safe"],
            "code_refs": [
                {"path": "src/escrow.rs", "symbol": "Escrow::keep", "line": 4, "role": "action", "decl": "keep", "id": null},
                {"path": "src/escrow.rs", "symbol": "Escrow::release", "line": 3, "role": "action", "decl": "step", "id": null},
                {"path": "src/escrow.rs", "symbol": "Escrow::invariant", "line": 5, "role": "invariant", "decl": null, "id": "prop_safe"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let q = CodeGraphQuery::open(&db).unwrap();
    q.evidence("ingest", Some("xiryu"), Some(&diff_path), 20)
        .unwrap();
    assert!(
        q.list_resolutions(None, None).unwrap().is_empty(),
        "xiryu-diff/v1 ingest must never forge accepted resolutions"
    );

    let raw_db = CodeGraphDb::open(&db).unwrap();
    let records = raw_db.list_evidence_records_by_kind("xiryu").unwrap();
    assert_eq!(records.len(), 3);
    for rec in &records {
        let dw: XiryuDiffWitness = serde_json::from_str(&rec.witness_json).unwrap();
        assert_eq!(dw.schema, "xiryu-diff/v1");
        assert_eq!(dw.status, "REMOVED");
        assert_eq!(dw.old_spec_sha256.as_deref(), Some("1111111111111111"));
        assert_eq!(dw.new_spec_sha256.as_deref(), Some("2222222222222222"));
        assert_eq!(dw.affected_actions, vec!["step"]);
        assert_eq!(dw.affected_vars, vec!["n", "done"]);
        assert_eq!(dw.affected_properties, vec!["prop_safe"]);
        assert_eq!(dw.code_refs.len(), 3);
        assert!(dw.matched_ref.is_some());
        assert_eq!(dw.review_status, "unreviewed");
    }

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn detects_asymmetric_contract_drift_both_directions() {
    let dir = temp_dir("drift_both");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &repo,
        ".codegraphen.toml",
        "[spec]\nextensions = [\"md\", \"xry\", \"dsl\"]\n",
    );
    write_file(
        &repo,
        "src/escrow.rs",
        "pub struct Escrow;\nimpl Escrow {\n    pub fn release(&self) {}\n    pub fn keep(&self) {}\n    pub fn invariant(&self) -> bool { true }\n}\n",
    );
    write_file(&repo, "specs/escrow.dsl", "action step\n  calls release\n");
    sync_repository(&repo, &db, &registry).unwrap();

    let raw_db = CodeGraphDb::open(&db).unwrap();
    let files = raw_db.load_indexed_files().unwrap();
    let spec_sha = files.get("specs/escrow.dsl").unwrap().sha256.clone();
    drop(raw_db);

    let q = CodeGraphQuery::open(&db).unwrap();

    // Direction B (code-only): `release` is linked via `corresponds_to`, no diff/evidence yet.
    let d_code_only = q
        .diff_impact_full(
            Some(&repo),
            &["Escrow::release".to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    assert!(
        d_code_only.obstructions.iter().any(|o| {
            is_obs_type(o, "asymmetric_contract_drift")
                && o.id.as_str().contains(":code_only:")
                && o.explanation.summary.contains("release")
        }),
        "expected code_only drift, got {:?}",
        d_code_only.obstructions
    );
    assert!(d_code_only
        .completion_candidates
        .iter()
        .any(|c| c.review_status == ReviewStatus::Unreviewed));

    // Stale xiryu-diff/v1 (new_spec_sha256 != current spec sha) keeps code_only drift active.
    let stale_diff = dir.join("stale_diff.json");
    fs::write(
        &stale_diff,
        serde_json::to_string(&json!({
            "schema": "xiryu-diff/v1",
            "status": "REMOVED",
            "old_spec_sha256": "aaaa",
            "new_spec_sha256": "bbbb",
            "affected_actions": ["step"],
            "affected_vars": ["n"],
            "affected_properties": ["prop_safe"],
            "code_refs": [
                {"path": "src/escrow.rs", "symbol": "Escrow::keep", "line": 4, "role": "action", "decl": "keep", "id": null},
                {"path": "src/escrow.rs", "symbol": "Escrow::release", "line": 3, "role": "action", "decl": "step", "id": null},
                {"path": "src/escrow.rs", "symbol": "Escrow::invariant", "line": 5, "role": "invariant", "decl": null, "id": "prop_safe"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    q.evidence("ingest", Some("xiryu"), Some(&stale_diff), 20)
        .unwrap();

    // Direction A (spec-only): running diff-impact on untouched `keep` flags `release` & `invariant`, NOT `keep`.
    let d_spec_only = q
        .diff_impact_full(
            Some(&repo),
            &["Escrow::keep".to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    let spec_only_ids: Vec<&str> = d_spec_only
        .obstructions
        .iter()
        .filter(|o| {
            is_obs_type(o, "asymmetric_contract_drift") && o.id.as_str().contains(":spec_only:")
        })
        .map(|o| o.id.as_str())
        .collect();
    assert!(spec_only_ids.iter().any(|id| id.contains("release")));
    assert!(spec_only_ids.iter().any(|id| id.contains("invariant")));
    assert!(!spec_only_ids.iter().any(|id| id.contains("keep")));
    assert!(d_spec_only
        .completion_candidates
        .iter()
        .any(|c| c.review_status == ReviewStatus::Unreviewed));

    // Stale diff MUST NOT clear code_only drift for `release`.
    let d_still_stale = q
        .diff_impact_full(
            Some(&repo),
            &["Escrow::release".to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    assert!(d_still_stale
        .obstructions
        .iter()
        .any(|o| is_obs_type(o, "asymmetric_contract_drift")
            && o.id.as_str().contains(":code_only:")));

    // Fresh xiryu-diff/v1 (new_spec_sha256 == indexed sha) clears BOTH spec_only (when both targets changed) and code_only!
    let fresh_diff = dir.join("fresh_diff.json");
    fs::write(
        &fresh_diff,
        serde_json::to_string(&json!({
            "schema": "xiryu-diff/v1",
            "status": "REMOVED",
            "old_spec_sha256": "aaaa",
            "new_spec_sha256": spec_sha,
            "affected_actions": ["step"],
            "affected_vars": ["n"],
            "affected_properties": ["prop_safe"],
            "code_refs": [
                {"path": "src/escrow.rs", "symbol": "Escrow::keep", "line": 4, "role": "action", "decl": "keep", "id": null},
                {"path": "src/escrow.rs", "symbol": "Escrow::release", "line": 3, "role": "action", "decl": "step", "id": null},
                {"path": "src/escrow.rs", "symbol": "Escrow::invariant", "line": 5, "role": "invariant", "decl": null, "id": "prop_safe"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    q.evidence("ingest", Some("xiryu"), Some(&fresh_diff), 20)
        .unwrap();

    let d_aligned = q
        .diff_impact_full(
            Some(&repo),
            &["Escrow::release".to_owned(), "Escrow::invariant".to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    assert!(
        !d_aligned
            .obstructions
            .iter()
            .any(|o| is_obs_type(o, "asymmetric_contract_drift")),
        "expected drift cleared when fresh diff matches targets, got {:?}",
        d_aligned.obstructions
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn live_xiryu_diff_binary_end_to_end_contract_drift() {
    if !Path::new(LIVE_XIRYU_BIN).exists() {
        return;
    }
    let dir = temp_dir("live_diff_e2e");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &repo,
        ".codegraphen.toml",
        "[spec]\nextensions = [\"md\", \"xry\", \"dsl\"]\n",
    );
    write_file(
        &repo,
        "src/escrow.rs",
        "pub struct Escrow;\nimpl Escrow {\n    pub fn release(&self) {}\n    pub fn keep(&self) {}\n    pub fn invariant(&self) -> bool { true }\n}\n",
    );
    let old_spec = "mode bmc\nsteps 2\nint n 0..2\nflags done\ninit n == 0 and not done\n#: src: src/escrow.rs:3#Escrow::release\naction step: n < 2 => next.n == n + 1 and next.done\n#: src: src/escrow.rs:4#Escrow::keep\naction keep: true => true\n#: id: prop_safe\n#: src: src/escrow.rs:5#Escrow::invariant\nforbid n == 2 and not done\n";
    let new_spec = old_spec
        .replace("n < 2 =>", "n < 1 =>")
        .replace("forbid n == 2 and not done", "forbid n == 1 and not done");
    write_file(&repo, "specs/escrow.dsl", old_spec);

    // Baseline git repo so `--git-diff` detects a spec-only change.
    for args in [
        vec!["init"],
        vec!["config", "user.email", "test@example.com"],
        vec!["config", "user.name", "Test"],
        vec!["add", "."],
        vec!["commit", "-m", "baseline"],
    ] {
        let st = Command::new("git")
            .current_dir(&repo)
            .args(args)
            .status()
            .expect("git cmd");
        assert!(st.success());
    }

    let old_copy = dir.join("old_escrow.dsl");
    fs::write(&old_copy, old_spec).unwrap();
    write_file(&repo, "specs/escrow.dsl", &new_spec);
    sync_repository(&repo, &db, &registry).unwrap();

    // Run real `xiryu diff --domain protocol --json`.
    let diff_out = Command::new(LIVE_XIRYU_BIN)
        .args(["diff", "--domain", "protocol", "--json"])
        .arg(&old_copy)
        .arg(repo.join("specs/escrow.dsl"))
        .output()
        .expect("run live xiryu diff");
    // Exit 1 is expected for REMOVED diff.
    assert_eq!(
        diff_out.status.code(),
        Some(1),
        "unexpected exit: {:?} stderr={}",
        diff_out.status,
        String::from_utf8_lossy(&diff_out.stderr)
    );
    let diff_json = dir.join("live_diff.json");
    fs::write(&diff_json, &diff_out.stdout).unwrap();
    let parsed: serde_json::Value = serde_json::from_slice(&diff_out.stdout).unwrap();
    assert_eq!(parsed["schema"], "xiryu-diff/v1");
    assert_eq!(parsed["status"], "REMOVED");

    let bin = env!("CARGO_BIN_EXE_codegraphen");
    let ingest = Command::new(bin)
        .args(["--repo"])
        .arg(&repo)
        .args(["--db"])
        .arg(&db)
        .args([
            "evidence", "--action", "ingest", "--format", "xiryu", "--path",
        ])
        .arg(&diff_json)
        .output()
        .expect("ingest live diff");
    assert!(
        ingest.status.success(),
        "ingest failed: {}",
        String::from_utf8_lossy(&ingest.stderr)
    );

    // Spec-only `git diff` MUST report asymmetric_contract_drift for release & invariant (not keep).
    let di_git = Command::new(bin)
        .args(["--repo"])
        .arg(&repo)
        .args(["--db"])
        .arg(&db)
        .args(["--json", "diff-impact", "--git-diff"])
        .output()
        .expect("diff-impact --git-diff");
    assert!(
        di_git.status.success(),
        "diff-impact failed: {}",
        String::from_utf8_lossy(&di_git.stderr)
    );
    let di_val: serde_json::Value = serde_json::from_slice(&di_git.stdout).unwrap();
    let obs_arr = di_val["obstructions"]
        .as_array()
        .expect("obstructions array");
    let spec_only_ids: Vec<&str> = obs_arr
        .iter()
        .filter_map(|o| o["id"].as_str())
        .filter(|id| id.contains(":spec_only:"))
        .collect();
    assert!(spec_only_ids.iter().any(|id| id.contains("release")));
    assert!(spec_only_ids.iter().any(|id| id.contains("invariant")));
    assert!(!spec_only_ids.iter().any(|id| id.contains("keep")));
    assert!(di_val["completion_candidates"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|c| c["review_status"] == "unreviewed")));

    // Matching both targets clears spec_only AND code_only because new_spec_sha256 matches indexed spec.
    let q = CodeGraphQuery::open(&db).unwrap();
    let aligned = q
        .diff_impact_full(
            Some(&repo),
            &["Escrow::release".to_owned(), "Escrow::invariant".to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    assert!(
        !aligned
            .obstructions
            .iter()
            .any(|o| is_obs_type(o, "asymmetric_contract_drift")),
        "expected no drift when both targets updated with fresh diff, got {:?}",
        aligned.obstructions
    );

    // Modify spec again without re-running `xiryu diff` -> code_only drift MUST trigger!
    write_file(
        &repo,
        "specs/escrow.dsl",
        &new_spec.replace("forbid n == 1 and not done", "forbid n == 0 and done"),
    );
    sync_repository(&repo, &db, &registry).unwrap();
    let q_stale = CodeGraphQuery::open(&db).unwrap();
    let stale_rep = q_stale
        .diff_impact_full(
            Some(&repo),
            &["Escrow::release".to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    assert!(stale_rep
        .obstructions
        .iter()
        .any(|o| is_obs_type(o, "asymmetric_contract_drift")
            && o.id.as_str().contains(":code_only:")));
    assert!(stale_rep
        .completion_candidates
        .iter()
        .any(|c| c.review_status == ReviewStatus::Unreviewed));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn non_xiryu_repo_emits_zero_unmodeled_boundary_obstructions() {
    let dir = temp_dir("non_xiryu_gate");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &repo,
        ".codegraphen.toml",
        "[spec]\nextensions = [\"md\", \"fsl\"]\n",
    );
    write_file(
        &repo,
        "src/io.rs",
        "pub fn write_disk() {\n    let _ = std::fs::write(\"out\", \"data\");\n}\n",
    );
    write_file(&repo, "README.md", "# Demo\nNo xiryu specs here.\n");
    write_file(&repo, "specs/rules.fsl", "rule SampleRule\n  allow ok\n");
    sync_repository(&repo, &db, &registry).unwrap();

    let q = CodeGraphQuery::open(&db).unwrap();
    let audit = q.audit(false).unwrap();
    assert!(
        !audit.obstructions.iter().any(|o| {
            is_obs_type(o, "unmodeled_code_boundary") || is_obs_type(o, "asymmetric_contract_drift")
        }),
        "non-xiryu repo audit should not emit xiryu boundary warnings: {:?}",
        audit.obstructions
    );

    let diff = q
        .diff_impact_full(
            Some(&repo),
            &["write_disk".to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    assert!(
        diff.obstructions.is_empty(),
        "non-xiryu repo diff-impact should not emit xiryu boundary warnings: {:?}",
        diff.obstructions
    );
    assert!(diff.completion_candidates.is_empty());

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn detects_unmodeled_caller_entry_bypassing_verified_core_symbol() {
    let dir = temp_dir("unmodeled_caller");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &repo,
        "src/lib.rs",
        "pub mod core;\npub mod canonical;\npub mod bypass;\n",
    );
    write_file(&repo, "src/core.rs", "pub fn core_resolve() {}\n");
    write_file(
        &repo,
        "src/canonical.rs",
        "pub fn canonical_entry() {\n    crate::core::core_resolve();\n}\n",
    );
    write_file(
        &repo,
        "src/bypass.rs",
        "pub fn bypass_entry() {\n    crate::core::core_resolve();\n}\n",
    );
    write_file(
        &repo,
        "specs/resolve.xry",
        "mode induction\nsteps 1\nvar ok\ninit ok\nforbid not ok\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();

    let raw_db = CodeGraphDb::open(&db).unwrap();
    let spec_sha = raw_db
        .load_indexed_files()
        .unwrap()
        .get("specs/resolve.xry")
        .unwrap()
        .sha256
        .clone();
    drop(raw_db);

    let ev_path = dir.join("ev.json");
    fs::write(
        &ev_path,
        serde_json::to_string_pretty(&json!({
            "schema": "xiryu-check/v1",
            "results": [{
                "spec": "specs/resolve.xry",
                "status": "VERIFIED",
                "mode": "induction",
                "evidence": {
                    "schema": "xiryu-evidence/v1",
                    "spec_sha256": spec_sha,
                    "scope_kind": "unbounded_proof",
                    "bound_steps": 1,
                    "kernel_certified": true,
                    "code_refs": [
                        { "path": "src/core.rs", "symbol": "core_resolve", "line": 1, "role": "action" },
                        { "path": "src/canonical.rs", "symbol": "canonical_entry", "line": 1, "role": "action" }
                    ]
                }
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let q = CodeGraphQuery::open(&db).unwrap();
    q.evidence("ingest", Some("xiryu"), Some(&ev_path), 20)
        .unwrap();

    let audit = q.audit(false).unwrap();
    let caller_obs: Vec<&Obstruction> = audit
        .obstructions
        .iter()
        .filter(|o| is_obs_type(o, "unmodeled_caller_entry"))
        .collect();
    assert_eq!(
        caller_obs.len(),
        1,
        "expected 1 unmodeled_caller_entry, got {caller_obs:?}"
    );
    assert_eq!(caller_obs[0].severity, Severity::High);
    assert!(caller_obs[0].explanation.summary.contains("bypass_entry"));
    assert!(!caller_obs[0]
        .explanation
        .summary
        .contains("canonical_entry"));
    assert!(audit
        .completion_candidates
        .iter()
        .any(|c| c.review_status == ReviewStatus::Unreviewed
            && c.inferred_from.contains(&caller_obs[0].id)));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn ingests_xiryu_contract_evidence_v1_preserving_unreviewed_status() {
    let dir = temp_dir("contract_ev_ingest");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &repo,
        "src/pay.rs",
        "pub fn approve() {}\npub fn charge() {}\npub fn refund() {}\npub fn fallback_ref() {}\n",
    );
    write_file(&repo, "specs/pay.dsl", "mode induction\nhorizon 2\n");
    sync_repository(&repo, &db, &registry).unwrap();

    let raw_db = CodeGraphDb::open(&db).unwrap();
    let spec_sha = raw_db
        .load_indexed_files()
        .unwrap()
        .get("specs/pay.dsl")
        .unwrap()
        .sha256
        .clone();
    drop(raw_db);

    let env_path = dir.join("contract_ev.json");
    fs::write(
        &env_path,
        serde_json::to_string_pretty(&json!({
            "schema": "xiryu-contract-evidence/v1",
            "manifest": repo.join("xiryu-contract.toml"),
            "base_ref": null,
            "records": [
                {
                    "contract": "payment_auth",
                    "spec": "specs/pay.dsl",
                    "domain": "workflow",
                    "status": "PASS",
                    "exit_code": 0,
                    "code_refs": ["src/pay.rs#approve", "src/pay.rs:4#fallback_ref"],
                    "diff_status": null,
                    "judgment_status": "SATISFIED",
                    "trace_check_status": "CONFORMS",
                    "evidence": {
                        "schema": "xiryu-evidence/v1",
                        "spec_sha256": spec_sha,
                        "scope_kind": "unbounded_proof",
                        "bound_steps": 2,
                        "kernel_certified": true,
                        "code_refs": [
                            { "path": "src/pay.rs", "symbol": "approve", "line": 1, "role": "action" }
                        ]
                    }
                },
                {
                    "contract": "payment_refund",
                    "spec": "specs/pay.dsl",
                    "domain": "workflow",
                    "status": "FAIL",
                    "exit_code": 1,
                    "code_refs": ["src/pay.rs#refund"],
                    "diff_status": "REMOVED",
                    "judgment_status": null,
                    "trace_check_status": null,
                    "evidence": {
                        "schema": "xiryu-evidence/v1",
                        "spec_sha256": spec_sha,
                        "scope_kind": "single_trace",
                        "bound_steps": 1,
                        "kernel_certified": false,
                        "code_refs": []
                    }
                },
                {
                    "contract": "payment_null_ev",
                    "spec": "specs/pay.dsl",
                    "domain": "workflow",
                    "status": "PASS",
                    "exit_code": 0,
                    "code_refs": ["src/pay.rs#charge"],
                    "diff_status": null,
                    "judgment_status": null,
                    "trace_check_status": null,
                    "evidence": null
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let q = CodeGraphQuery::open(&db).unwrap();
    q.evidence("ingest", Some("xiryu"), Some(&env_path), 20)
        .unwrap();
    assert!(q.list_resolutions(None, None).unwrap().is_empty());

    let raw_db = CodeGraphDb::open(&db).unwrap();
    let records = raw_db.list_evidence_records_by_kind("xiryu").unwrap();
    assert_eq!(records.len(), 4);
    for rec in &records {
        let w: XiryuWitness = serde_json::from_str(&rec.witness_json).unwrap();
        assert_eq!(w.review_status, "unreviewed");
        assert!(w.target_code_sha256.is_some());
        match w.contract.as_deref() {
            Some("payment_auth") => {
                assert_eq!(w.status, "VERIFIED");
                assert_eq!(w.judgment_status.as_deref(), Some("SATISFIED"));
                assert_eq!(w.trace_check_status.as_deref(), Some("CONFORMS"));
            }
            Some("payment_refund") => {
                assert_eq!(w.status, "VIOLATION");
                assert_eq!(w.diff_status.as_deref(), Some("REMOVED"));
                assert!(rec.subject_cell_id.contains("refund"));
            }
            Some("payment_null_ev") => {
                assert_eq!(w.status, "PASS");
                assert_eq!(w.scope_kind, "no_verdict");
                assert!(rec.subject_cell_id.contains("charge"));
            }
            other => panic!("unexpected contract: {other:?}"),
        }
    }

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn indexes_dsfl_extensions_by_default_and_detects_code_only_and_dsl_stale_drift() {
    let dir = temp_dir("dsfl_default_drift");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    // NO `.codegraphen.toml`: all 4 DSFL extensions must index as context:spec by default.
    write_file(
        &repo,
        "src/lib.rs",
        "pub fn load_trace(s: &str) -> usize {\n    s.len()\n}\n",
    );
    write_file(
        &repo,
        "specs/trace.dsl",
        "mode induction\nhorizon 2\nstates init_s, loaded\ninitial init_s\nroles loader\nflags ok\ntransition load: init_s -> loaded by loader set ok\nforbid_state loaded when not ok\n",
    );
    write_file(&repo, "specs/m.sqlm", "dialect postgres\n");
    write_file(
        &repo,
        "specs/f.aflow",
        "horizon 2\nstates a, b\ninitial a\n",
    );
    write_file(&repo, "specs/t.xrytt", "theorem trivial : Nat -> Nat\n");
    sync_repository(&repo, &db, &registry).unwrap();

    let raw_db = CodeGraphDb::open(&db).unwrap();
    let indexed = raw_db.load_indexed_files().unwrap();
    for p in [
        "specs/trace.dsl",
        "specs/m.sqlm",
        "specs/f.aflow",
        "specs/t.xrytt",
    ] {
        assert!(indexed.contains_key(p), "missing default-indexed DSFL: {p}");
        assert_eq!(indexed[p].language, "spec");
    }
    let spec_sha = indexed["specs/trace.dsl"].sha256.clone();
    drop(raw_db);

    let q = CodeGraphQuery::open(&db).unwrap();
    let audit_init = q.audit(false).unwrap();
    for ext in ["dsl", "sqlm", "aflow", "xrytt"] {
        assert!(
            !audit_init.unindexed_extensions.contains_key(ext),
            "DSFL ext `.{ext}` should not be unindexed: {:?}",
            audit_init.unindexed_extensions
        );
    }

    let ingest_fresh = |dir: &Path, name: &str, sha: &str, q: &CodeGraphQuery| {
        let p = dir.join(name);
        fs::write(
            &p,
            serde_json::to_string(&json!({
                "schema": "xiryu-check/v1",
                "results": [{
                    "spec": "specs/trace.dsl",
                    "status": "VERIFIED",
                    "mode": "induction",
                    "evidence": {
                        "schema": "xiryu-evidence/v1",
                        "spec_sha256": sha,
                        "scope_kind": "unbounded_proof",
                        "bound_steps": 2,
                        "kernel_certified": true,
                        "code_refs": [
                            { "path": "src/lib.rs", "symbol": "load_trace", "line": 1, "role": "action" }
                        ]
                    }
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        q.evidence("ingest", Some("xiryu"), Some(&p), 20).unwrap();
    };

    ingest_fresh(&dir, "ev1.json", &spec_sha, &q);
    let clean = q
        .diff_impact_full(
            Some(&repo),
            &["load_trace".to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    assert!(
        !clean
            .obstructions
            .iter()
            .any(|o| is_obs_type(o, "asymmetric_contract_drift")),
        "expected no drift immediately after fresh ingest, got {:?}",
        clean.obstructions
    );

    // Edit Rust code ONLY (spec untouched) -> code_only drift MUST fire!
    write_file(
        &repo,
        "src/lib.rs",
        "pub fn load_trace(s: &str) -> usize {\n    let _probe = s.len() + 1;\n    _probe\n}\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();
    let q_code = CodeGraphQuery::open(&db).unwrap();
    let code_drift = q_code
        .diff_impact_full(
            Some(&repo),
            &["load_trace".to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    assert!(
        code_drift.obstructions.iter().any(|o| {
            is_obs_type(o, "asymmetric_contract_drift")
                && o.id.as_str().contains(":code_only:")
                && o.explanation.summary.contains("target_code_sha256")
        }),
        "expected code_only drift after code-only edit, got {:?}",
        code_drift.obstructions
    );
    assert!(code_drift
        .completion_candidates
        .iter()
        .any(|c| c.review_status == ReviewStatus::Unreviewed));

    // Re-ingest fresh evidence -> code_only drift clears.
    ingest_fresh(&dir, "ev2.json", &spec_sha, &q_code);
    let re_clean = q_code
        .diff_impact_full(
            Some(&repo),
            &["load_trace".to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    assert!(
        !re_clean
            .obstructions
            .iter()
            .any(|o| is_obs_type(o, "asymmetric_contract_drift")),
        "expected code_only drift cleared after re-ingest, got {:?}",
        re_clean.obstructions
    );

    // Edit `.dsl` spec ONLY -> stale_verification_evidence fires in audit AND diff-impact.
    write_file(
        &repo,
        "specs/trace.dsl",
        "mode induction\nhorizon 3\nstates init_s, loaded\ninitial init_s\nroles loader\nflags ok\ntransition load: init_s -> loaded by loader set ok\nforbid_state loaded when not ok\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();
    let q_stale = CodeGraphQuery::open(&db).unwrap();
    let audit_stale = q_stale.audit(false).unwrap();
    assert!(audit_stale
        .obstructions
        .iter()
        .any(|o| is_obs_type(o, "stale_verification_evidence")));
    let diff_stale = q_stale
        .diff_impact_full(
            Some(&repo),
            &["load_trace".to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    assert!(diff_stale
        .obstructions
        .iter()
        .any(|o| is_obs_type(o, "stale_verification_evidence")));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn live_xiryu_contract_check_end_to_end_ingest_and_code_only_drift() {
    if !Path::new(LIVE_XIRYU_BIN).exists() {
        return;
    }
    let dir = temp_dir("live_contract_e2e");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    // NO `.codegraphen.toml` — relies on default DSFL indexing.
    write_file(&repo, "src/lib.rs", "pub mod trace_map;\n");
    write_file(
        &repo,
        "src/trace_map.rs",
        "pub struct TraceMap;\nimpl TraceMap {\n    pub fn load(text: &str) -> usize {\n        text.len()\n    }\n}\n",
    );
    write_file(
        &repo,
        "specs/trace_map.dsl",
        "mode induction\nhorizon 4\nstates empty, loaded\ninitial empty\nroles loader\nflags valid\n#: src: src/trace_map.rs:3#TraceMap::load\ntransition load_map: empty -> loaded by loader set valid\n#: id: loaded_is_valid\nforbid_state loaded when not valid\n",
    );
    write_file(
        &repo,
        "xiryu-contract.toml",
        "schema = \"xiryu-contract/v1\"\nname = \"trace-map-demo\"\n\n[[contract]]\nname = \"trace_map\"\nspec = \"specs/trace_map.dsl\"\ndomain = \"workflow\"\ncode_refs = [\"src/trace_map.rs:3#TraceMap::load\"]\n",
    );

    for args in [
        vec!["init"],
        vec!["config", "user.email", "test@example.com"],
        vec!["config", "user.name", "Test"],
        vec!["add", "."],
        vec!["commit", "-m", "baseline"],
    ] {
        let st = Command::new("git")
            .current_dir(&repo)
            .args(args)
            .status()
            .expect("git cmd");
        assert!(st.success());
    }

    sync_repository(&repo, &db, &registry).unwrap();

    let ev_out = dir.join("contract_evidence.json");
    let xc = Command::new(LIVE_XIRYU_BIN)
        .current_dir(&repo)
        .args(["contract", "check"])
        .arg(repo.join("xiryu-contract.toml"))
        .args(["--evidence-out"])
        .arg(&ev_out)
        .output()
        .expect("run live xiryu contract check");
    assert!(
        xc.status.success(),
        "xiryu contract check failed: stdout={} stderr={}",
        String::from_utf8_lossy(&xc.stdout),
        String::from_utf8_lossy(&xc.stderr)
    );
    let ev_val: serde_json::Value =
        serde_json::from_slice(&fs::read(&ev_out).unwrap()).expect("parse evidence envelope");
    assert_eq!(ev_val["schema"], "xiryu-contract-evidence/v1");

    let bin = env!("CARGO_BIN_EXE_codegraphen");
    let ingest = Command::new(bin)
        .args(["--repo"])
        .arg(&repo)
        .args(["--db"])
        .arg(&db)
        .args([
            "evidence", "--action", "ingest", "--format", "xiryu", "--path",
        ])
        .arg(&ev_out)
        .output()
        .expect("ingest contract evidence");
    assert!(
        ingest.status.success(),
        "ingest failed: {}",
        String::from_utf8_lossy(&ingest.stderr)
    );

    let q = CodeGraphQuery::open(&db).unwrap();
    assert!(q.list_resolutions(None, None).unwrap().is_empty());
    let raw_db = CodeGraphDb::open(&db).unwrap();
    let recs = raw_db.list_evidence_records_by_kind("xiryu").unwrap();
    assert!(!recs.is_empty());
    for rec in &recs {
        let w: XiryuWitness = serde_json::from_str(&rec.witness_json).unwrap();
        assert_eq!(w.review_status, "unreviewed");
        assert_eq!(w.contract.as_deref(), Some("trace_map"));
        assert!(w.target_code_sha256.is_some());
    }
    drop(raw_db);

    // Modify ONLY `src/trace_map.rs` body (spec untouched) -> sync -> diff-impact --git-diff --json
    write_file(
        &repo,
        "src/trace_map.rs",
        "pub struct TraceMap;\nimpl TraceMap {\n    pub fn load(text: &str) -> usize {\n        let _drift_probe = text.len() + 1;\n        _drift_probe\n    }\n}\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();

    let di = Command::new(bin)
        .args(["--repo"])
        .arg(&repo)
        .args(["--db"])
        .arg(&db)
        .args(["--json", "diff-impact", "--git-diff"])
        .output()
        .expect("diff-impact --git-diff");
    assert!(
        di.status.success(),
        "diff-impact failed: {}",
        String::from_utf8_lossy(&di.stderr)
    );
    let di_val: serde_json::Value = serde_json::from_slice(&di.stdout).unwrap();
    let obs_arr = di_val["obstructions"].as_array().expect("obstructions");
    assert!(
        obs_arr.iter().any(|o| {
            o["id"]
                .as_str()
                .is_some_and(|id| id.contains(":code_only:") && id.contains("load"))
        }),
        "expected code_only drift for TraceMap::load, got {obs_arr:?}"
    );
    assert!(di_val["completion_candidates"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|c| c["review_status"] == "unreviewed")));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn symhash_eliminates_false_code_only_drift_and_catches_real_edits_and_removals() {
    let dir = temp_dir("symhash_rust");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &repo,
        "src/lib.rs",
        "pub fn sibling_top(x: i32) -> i32 { x }\n\n\
         pub fn anchored(s: &str) -> String {\n\
             let _q = '\\'';\n\
             let _url = \"https://example.com//v1\";\n\
             let _raw = r#\"keep // literal  spaces\"#;\n\
             format!(\"{}:{}\", s, _url)\n\
         }\n",
    );
    write_file(
        &repo,
        "specs/a.dsl",
        "mode induction\nhorizon 2\nstates a, b\ninitial a\nroles r\nflags ok\ntransition t: a -> b by r set ok\nforbid_state b when not ok\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();

    let raw_db = CodeGraphDb::open(&db).unwrap();
    let spec_sha = raw_db.load_indexed_files().unwrap()["specs/a.dsl"]
        .sha256
        .clone();
    drop(raw_db);

    let ingest_ev = |name: &str, q: &CodeGraphQuery| {
        let p = dir.join(name);
        fs::write(
            &p,
            serde_json::to_string(&json!({
                "schema": "xiryu-check/v1",
                "results": [{
                    "spec": "specs/a.dsl",
                    "status": "VERIFIED",
                    "mode": "induction",
                    "evidence": {
                        "schema": "xiryu-evidence/v1",
                        "spec_sha256": spec_sha,
                        "scope_kind": "unbounded_proof",
                        "bound_steps": 2,
                        "kernel_certified": true,
                        "code_refs": [
                            { "path": "src/lib.rs", "symbol": "anchored", "line": 3, "role": "action" }
                        ]
                    }
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        q.evidence("ingest", Some("xiryu"), Some(&p), 20).unwrap();
    };

    let has_code_only_drift = |q: &CodeGraphQuery, targets: &[&str]| {
        let ts: Vec<String> = targets.iter().map(|s| (*s).to_owned()).collect();
        q.diff_impact_full(Some(&repo), &ts, None, None, 4, None, false, &[])
            .unwrap()
            .obstructions
            .iter()
            .any(|o| {
                is_obs_type(o, "asymmetric_contract_drift") && o.id.as_str().contains(":code_only:")
            })
    };

    let q0 = CodeGraphQuery::open(&db).unwrap();
    ingest_ev("ev1.json", &q0);

    let raw_db = CodeGraphDb::open(&db).unwrap();
    let rec = raw_db.list_evidence_records_by_kind("xiryu").unwrap();
    let w: XiryuWitness = serde_json::from_str(&rec[0].witness_json).unwrap();
    assert!(w.target_code_sha256.is_some());
    assert!(w.target_symbol_sha256.is_some());
    assert_eq!(w.review_status, "unreviewed");
    drop(raw_db);

    // (1) Comment-only & whitespace/blank-line edit inside anchored fn -> NO false code_only drift (unsynced AND synced).
    write_file(
        &repo,
        "src/lib.rs",
        "pub fn sibling_top(x: i32) -> i32 { x }\n\n\
         /// Doc comment added above\n\
         pub fn anchored(s: &str) -> String {\n\
             // Inline comment added\n\
             let _q = '\\'';\n\
             /* outer /* nested */ block */\n\
             let _url = \"https://example.com//v1\";\n\n\
             let _raw = r#\"keep // literal  spaces\"#;  // trailing\n\
             format!(\"{}:{}\", s, _url)\n\
         }\n",
    );
    assert!(
        !has_code_only_drift(&q0, &["anchored"]),
        "unsynced comment-only edit must not trigger code_only drift"
    );
    sync_repository(&repo, &db, &registry).unwrap();
    let q1 = CodeGraphQuery::open(&db).unwrap();
    assert!(
        !has_code_only_drift(&q1, &["anchored"]),
        "synced comment-only edit must not trigger code_only drift"
    );

    // (2) Sibling function edit + line shift above anchored fn -> NO false code_only drift (unsynced AND synced).
    write_file(
        &repo,
        "src/lib.rs",
        "pub fn new_helper_a(x: i32) -> i32 { x + 1 }\n\
         pub fn new_helper_b(x: i32) -> i32 { x * 2 }\n\
         pub fn sibling_top(x: i32) -> i32 {\n\
             let y = new_helper_a(x);\n\
             new_helper_b(y)\n\
         }\n\n\
         pub fn anchored(s: &str) -> String {\n\
             let _q = '\\'';\n\
             let _url = \"https://example.com//v1\";\n\
             let _raw = r#\"keep // literal  spaces\"#;\n\
             format!(\"{}:{}\", s, _url)\n\
         }\n",
    );
    assert!(
        !has_code_only_drift(&q1, &["anchored"]),
        "unsynced sibling edit + line shift must not trigger code_only drift"
    );
    sync_repository(&repo, &db, &registry).unwrap();
    let q2 = CodeGraphQuery::open(&db).unwrap();
    assert!(
        !has_code_only_drift(&q2, &["anchored"]),
        "synced sibling edit + line shift must not trigger code_only drift"
    );

    // (3) Real string-literal edit inside anchored fn (even whitespace inside raw string) -> code_only drift FIRES!
    write_file(
        &repo,
        "src/lib.rs",
        "pub fn new_helper_a(x: i32) -> i32 { x + 1 }\n\
         pub fn new_helper_b(x: i32) -> i32 { x * 2 }\n\
         pub fn sibling_top(x: i32) -> i32 {\n\
             let y = new_helper_a(x);\n\
             new_helper_b(y)\n\
         }\n\n\
         pub fn anchored(s: &str) -> String {\n\
             let _q = '\\'';\n\
             let _url = \"https://example.com//v1\";\n\
             let _raw = r#\"keep // literal spaces\"#;\n\
             format!(\"{}:{}\", s, _url)\n\
         }\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();
    let q3 = CodeGraphQuery::open(&db).unwrap();
    assert!(
        has_code_only_drift(&q3, &["anchored"]),
        "real string-literal edit must trigger code_only drift"
    );

    // (4) Re-ingest clears code_only drift.
    ingest_ev("ev2.json", &q3);
    assert!(
        !has_code_only_drift(&q3, &["anchored"]),
        "re-ingest must clear code_only drift"
    );

    // (5) Renaming/removing anchored symbol -> code_only drift FIRES!
    write_file(
        &repo,
        "src/lib.rs",
        "pub fn new_helper_a(x: i32) -> i32 { x + 1 }\n\
         pub fn new_helper_b(x: i32) -> i32 { x * 2 }\n\
         pub fn sibling_top(x: i32) -> i32 {\n\
             let y = new_helper_a(x);\n\
             new_helper_b(y)\n\
         }\n\n\
         pub fn anchored_renamed(s: &str) -> String {\n\
             let _url = \"https://example.com//v1\";\n\
             let _raw = r#\"keep // literal spaces\"#;\n\
             format!(\"{}:{}\", s, _url)\n\
         }\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();
    let q4 = CodeGraphQuery::open(&db).unwrap();
    assert!(
        has_code_only_drift(&q4, &["anchored_renamed"]),
        "renaming anchored symbol must trigger code_only drift"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn symhash_handles_python_comments_indentation_and_legacy_fallback() {
    let dir = temp_dir("symhash_python_compat");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &repo,
        "app.py",
        "def helper():\n    return 0\n\ndef check(x):\n    if x > 0:\n        return 1\n    return 2\n",
    );
    write_file(
        &repo,
        "specs/p.dsl",
        "mode induction\nhorizon 2\nstates s0, s1\ninitial s0\nroles u\nflags ok\ntransition go: s0 -> s1 by u set ok\nforbid_state s1 when not ok\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();

    let raw_db = CodeGraphDb::open(&db).unwrap();
    let spec_sha = raw_db.load_indexed_files().unwrap()["specs/p.dsl"]
        .sha256
        .clone();
    drop(raw_db);

    let q = CodeGraphQuery::open(&db).unwrap();
    let ev_path = dir.join("py_ev.json");
    fs::write(
        &ev_path,
        serde_json::to_string(&json!({
            "schema": "xiryu-check/v1",
            "results": [{
                "spec": "specs/p.dsl",
                "status": "VERIFIED",
                "mode": "induction",
                "evidence": {
                    "schema": "xiryu-evidence/v1",
                    "spec_sha256": spec_sha,
                    "scope_kind": "unbounded_proof",
                    "bound_steps": 2,
                    "kernel_certified": true,
                    "code_refs": [
                        { "path": "app.py", "symbol": "check", "line": 4, "role": "action" },
                        { "path": "app.py", "symbol": null, "line": 999, "role": "file" }
                    ]
                }
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    q.evidence("ingest", Some("xiryu"), Some(&ev_path), 20)
        .unwrap();

    // `file:*` anchor leaves `target_symbol_sha256` as None; symbol anchor populates it.
    let raw_db = CodeGraphDb::open(&db).unwrap();
    let recs = raw_db.list_evidence_records_by_kind("xiryu").unwrap();
    let sym_rec = recs
        .iter()
        .find(|r| r.subject_cell_id.contains("check"))
        .unwrap();
    let file_rec = recs
        .iter()
        .find(|r| r.subject_cell_id == "file:app.py")
        .unwrap();
    let sym_w: XiryuWitness = serde_json::from_str(&sym_rec.witness_json).unwrap();
    let file_w: XiryuWitness = serde_json::from_str(&file_rec.witness_json).unwrap();
    assert!(sym_w.target_symbol_sha256.is_some());
    assert!(file_w.target_symbol_sha256.is_none());
    assert!(file_w.target_code_sha256.is_some());
    drop(raw_db);

    // Comment-only + blank-line + sibling shift in Python -> NO false drift for `check`.
    write_file(
        &repo,
        "app.py",
        "def added_above():\n    return 42\n\ndef helper():\n    return 0\n\ndef check(x):\n    # comment line\n    if x > 0:  # inline\n        return 1\n\n    return 2\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();
    let q1 = CodeGraphQuery::open(&db).unwrap();
    let d_clean = q1
        .diff_impact_full(
            Some(&repo),
            &["check".to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    assert!(!d_clean
        .obstructions
        .iter()
        .any(|o| is_obs_type(o, "asymmetric_contract_drift")
            && o.id.as_str().contains(":code_only:")));

    // Python indentation change (semantically changes control flow!) -> drift MUST fire!
    write_file(
        &repo,
        "app.py",
        "def added_above():\n    return 42\n\ndef helper():\n    return 0\n\ndef check(x):\n    if x > 0:\n        return 1\n        return 2\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();
    let q2 = CodeGraphQuery::open(&db).unwrap();
    let d_indent = q2
        .diff_impact_full(
            Some(&repo),
            &["check".to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    assert!(d_indent
        .obstructions
        .iter()
        .any(|o| is_obs_type(o, "asymmetric_contract_drift")
            && o.id.as_str().contains(":code_only:")));

    // Backward compatibility: JSON without `target_symbol_sha256` deserializes with None.
    let legacy: XiryuWitness = serde_json::from_value(json!({
        "schema": "xiryu-evidence/v1",
        "status": "VERIFIED",
        "scope_kind": "unbounded_proof",
        "kernel_certified": true,
        "target_code_sha256": "deadbeef",
        "review_status": "unreviewed"
    }))
    .unwrap();
    assert_eq!(legacy.target_symbol_sha256, None);
    let legacy_diff: XiryuDiffWitness = serde_json::from_value(json!({
        "schema": "xiryu-diff/v1",
        "status": "MATCH",
        "target_code_sha256": "deadbeef",
        "review_status": "unreviewed"
    }))
    .unwrap();
    assert_eq!(legacy_diff.target_symbol_sha256, None);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn live_xiryu_symhash_e2e_comment_sibling_logic_reingest_remove() {
    if !Path::new(LIVE_XIRYU_BIN).exists() {
        return;
    }
    let dir = temp_dir("live_symhash_e2e");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(&repo, "src/lib.rs", "pub mod escrow;\n");
    write_file(
        &repo,
        "src/escrow.rs",
        "pub struct Escrow;\nimpl Escrow {\n    pub fn release(amount: u64) -> u64 {\n        amount\n    }\n}\n",
    );
    write_file(
        &repo,
        "specs/escrow.dsl",
        "mode induction\nhorizon 4\nstates held, released\ninitial held\nroles owner\nflags done\n#: src: src/escrow.rs:3#Escrow::release\ntransition rel: held -> released by owner set done\n#: id: released_done\nforbid_state released when not done\n",
    );
    write_file(
        &repo,
        "xiryu-contract.toml",
        "schema = \"xiryu-contract/v1\"\nname = \"symhash-e2e\"\n\n[[contract]]\nname = \"escrow\"\nspec = \"specs/escrow.dsl\"\ndomain = \"workflow\"\ncode_refs = [\"src/escrow.rs:3#Escrow::release\"]\n",
    );
    for args in [
        vec!["init"],
        vec!["config", "user.email", "test@example.com"],
        vec!["config", "user.name", "Test"],
        vec!["add", "."],
        vec!["commit", "-m", "baseline"],
    ] {
        assert!(Command::new("git")
            .current_dir(&repo)
            .args(args)
            .status()
            .expect("git cmd")
            .success());
    }
    sync_repository(&repo, &db, &registry).unwrap();

    let bin = env!("CARGO_BIN_EXE_codegraphen");
    let run_contract_and_ingest = |out_name: &str| {
        let ev_out = dir.join(out_name);
        let xc = Command::new(LIVE_XIRYU_BIN)
            .current_dir(&repo)
            .args(["contract", "check"])
            .arg(repo.join("xiryu-contract.toml"))
            .args(["--evidence-out"])
            .arg(&ev_out)
            .output()
            .expect("live xiryu contract check");
        assert!(
            xc.status.success(),
            "xiryu failed: {}",
            String::from_utf8_lossy(&xc.stderr)
        );
        let ing = Command::new(bin)
            .args(["--repo"])
            .arg(&repo)
            .args(["--db"])
            .arg(&db)
            .args([
                "evidence", "--action", "ingest", "--format", "xiryu", "--path",
            ])
            .arg(&ev_out)
            .output()
            .expect("ingest");
        assert!(
            ing.status.success(),
            "ingest failed: {}",
            String::from_utf8_lossy(&ing.stderr)
        );
    };

    let has_code_only_git = || -> bool {
        let di = Command::new(bin)
            .args(["--repo"])
            .arg(&repo)
            .args(["--db"])
            .arg(&db)
            .args(["--json", "diff-impact", "--git-diff"])
            .output()
            .expect("diff-impact");
        assert!(di.status.success());
        let val: serde_json::Value = serde_json::from_slice(&di.stdout).unwrap();
        val["obstructions"].as_array().is_some_and(|arr| {
            arr.iter().any(|o| {
                o["id"]
                    .as_str()
                    .is_some_and(|id| id.contains(":code_only:"))
            })
        })
    };

    run_contract_and_ingest("ev1.json");

    // 1. Comment-only edit -> NO false code_only drift.
    write_file(
        &repo,
        "src/escrow.rs",
        "pub struct Escrow;\nimpl Escrow {\n    /// Released amount\n    pub fn release(amount: u64) -> u64 {\n        // safe pass-through\n        amount\n    }\n}\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();
    assert!(!has_code_only_git(), "comment-only edit must not drift");

    // 2. Sibling edit + line shift -> NO false code_only drift.
    write_file(
        &repo,
        "src/escrow.rs",
        "pub struct Escrow;\nimpl Escrow {\n    pub fn audit_log() -> usize { 1 }\n\n    pub fn release(amount: u64) -> u64 {\n        amount\n    }\n}\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();
    assert!(
        !has_code_only_git(),
        "sibling edit + line shift must not drift"
    );

    // 3. Real logic edit -> code_only drift fires!
    write_file(
        &repo,
        "src/escrow.rs",
        "pub struct Escrow;\nimpl Escrow {\n    pub fn audit_log() -> usize { 1 }\n\n    pub fn release(amount: u64) -> u64 {\n        amount.saturating_sub(1)\n    }\n}\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();
    assert!(has_code_only_git(), "logic edit must drift");

    // 4. Re-ingest clears drift.
    run_contract_and_ingest("ev2.json");
    assert!(!has_code_only_git(), "re-ingest must clear drift");

    // 5. Remove Escrow::release (even if an unrelated free fn `release` exists) -> code_only drift fires!
    write_file(
        &repo,
        "src/escrow.rs",
        "pub struct Escrow;\nimpl Escrow {\n    pub fn audit_log() -> usize { 1 }\n}\npub fn release(amount: u64) -> u64 { amount }\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();
    assert!(has_code_only_git(), "removing anchored method must drift");

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn c1_js_ts_go_symhash_regex_asi_and_fail_closed() {
    let dir = temp_dir("c1_js_ts_go");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &repo,
        "src/url.ts",
        "export function normalize(u: string): string {\n\
             const re = /^https?:\\/\\//;\n\
             return u.replace(/\\/*$/, '').replace(re, '');\n\
         }\n\
         export function asi(x: number): number {\n\
             return\n\
                 x;\n\
         }\n",
    );
    write_file(
        &repo,
        "src/bad.js",
        "export function broken() { return 1; }\n",
    );
    write_file(
        &repo,
        "src/norm.go",
        "package p\nfunc Clean(u string) string {\n\t// comment\n\treturn `http://a//b` + u\n}\n",
    );
    write_file(&repo, "specs/c1.dsl", "mode induction\nhorizon 2\n");
    sync_repository(&repo, &db, &registry).unwrap();

    let raw_db = CodeGraphDb::open(&db).unwrap();
    let spec_sha = raw_db.load_indexed_files().unwrap()["specs/c1.dsl"]
        .sha256
        .clone();
    drop(raw_db);

    // Corrupt src/bad.js on disk after sync so tree-sitter fails closed -> target_symbol_sha256 is None.
    write_file(
        &repo,
        "src/bad.js",
        "export function broken( { return 1; }\n",
    );

    let q = CodeGraphQuery::open(&db).unwrap();
    let ev = dir.join("ev_c1.json");
    fs::write(
        &ev,
        serde_json::to_string(&json!({
            "schema": "xiryu-check/v1",
            "results": [{
                "spec": "specs/c1.dsl",
                "status": "VERIFIED",
                "mode": "induction",
                "evidence": {
                    "schema": "xiryu-evidence/v1",
                    "spec_sha256": spec_sha,
                    "scope_kind": "unbounded_proof",
                    "kernel_certified": true,
                    "code_refs": [
                        { "path": "src/url.ts", "symbol": "normalize", "line": 1, "role": "action" },
                        { "path": "src/url.ts", "symbol": "asi", "line": 5, "role": "action" },
                        { "path": "src/bad.js", "symbol": "broken", "line": 1, "role": "action" },
                        { "path": "src/norm.go", "symbol": "Clean", "line": 2, "role": "action" }
                    ]
                }
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    q.evidence("ingest", Some("xiryu"), Some(&ev), 20).unwrap();

    // Unparseable JS file MUST fail closed (target_symbol_sha256 is None).
    let raw_db = CodeGraphDb::open(&db).unwrap();
    let recs = raw_db.list_evidence_records_by_kind("xiryu").unwrap();
    let bad_w: XiryuWitness = serde_json::from_str(
        &recs
            .iter()
            .find(|r| r.subject_cell_id.contains("bad.js"))
            .unwrap()
            .witness_json,
    )
    .unwrap();
    assert_eq!(bad_w.target_symbol_sha256, None);
    assert!(bad_w.target_code_sha256.is_some());
    drop(raw_db);

    // Restore valid JS so subsequent strict sync_repository calls succeed.
    write_file(
        &repo,
        "src/bad.js",
        "export function broken() { return 1; }\n",
    );

    let has_code_only = |q: &CodeGraphQuery, target: &str| {
        q.diff_impact_full(
            Some(&repo),
            &[target.to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap()
        .obstructions
        .iter()
        .any(|o| {
            is_obs_type(o, "asymmetric_contract_drift") && o.id.as_str().contains(":code_only:")
        })
    };

    // Pure comment edit in TS & Go -> NO code_only drift.
    write_file(
        &repo,
        "src/url.ts",
        "export function normalize(u: string): string {\n\
             // keep regex literals intact\n\
             const re = /^https?:\\/\\//;\n\
             return u.replace(/\\/*$/, '').replace(re, '');\n\
         }\n\
         export function asi(x: number): number {\n\
             return\n\
                 x;\n\
         }\n",
    );
    write_file(
        &repo,
        "src/norm.go",
        "package p\nfunc Clean(u string) string {\n\t/* block comment */\n\treturn `http://a//b` + u\n}\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();
    let q1 = CodeGraphQuery::open(&db).unwrap();
    assert!(!has_code_only(&q1, "normalize"));
    assert!(!has_code_only(&q1, "asi"));
    assert!(!has_code_only(&q1, "Clean"));

    // Edit AFTER regex literal `/\/*$/` AND change ASI `return\n x` -> `return x` -> BOTH MUST drift!
    write_file(
        &repo,
        "src/url.ts",
        "export function normalize(u: string): string {\n\
             const re = /^https?:\\/\\//;\n\
             return u.replace(/\\/*$/, 'X').replace(re, '');\n\
         }\n\
         export function asi(x: number): number {\n\
             return x;\n\
         }\n",
    );
    // Edit inside Go raw string literal -> MUST drift!
    write_file(
        &repo,
        "src/norm.go",
        "package p\nfunc Clean(u string) string {\n\treturn `http://a//c` + u\n}\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();
    let q2 = CodeGraphQuery::open(&db).unwrap();
    assert!(
        has_code_only(&q2, "normalize"),
        "edit after /\\/*$/ regex literal must trigger code_only drift"
    );
    assert!(
        has_code_only(&q2, "asi"),
        "JS ASI return\\n x -> return x must trigger code_only drift"
    );
    assert!(
        has_code_only(&q2, "Clean"),
        "Go raw string literal edit must trigger code_only drift"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn c2_h2_h3_m8_decorators_context_changed_missing_spec_envelope_and_deleted_file() {
    let dir = temp_dir("c2_h2_h3_m8");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(
        &repo,
        "src/auth.py",
        "@require_admin\ndef delete_user(uid):\n    return uid\n",
    );
    write_file(
        &repo,
        "src/guard.rs",
        "const MAX: u64 = 10;\n\
         #[cfg(unix)]\n\
         pub fn allow(n: u64) -> bool {\n\
             n <= MAX\n\
         }\n",
    );
    write_file(
        &repo,
        "src/gone.rs",
        "pub fn deleted_anchor() -> bool { true }\n",
    );
    write_file(&repo, "specs/c2.dsl", "mode induction\nhorizon 2\n");
    write_file(&repo, "specs/vanish.dsl", "mode induction\nhorizon 2\n");
    sync_repository(&repo, &db, &registry).unwrap();

    let raw_db = CodeGraphDb::open(&db).unwrap();
    let files = raw_db.load_indexed_files().unwrap();
    let spec_sha = files["specs/c2.dsl"].sha256.clone();
    let vanish_sha = files["specs/vanish.dsl"].sha256.clone();
    drop(raw_db);

    let q = CodeGraphQuery::open(&db).unwrap();
    let ev = dir.join("ev_c2.json");
    fs::write(
        &ev,
        serde_json::to_string(&json!({
            "schema": "xiryu-check/v1",
            "results": [
                {
                    "spec": "specs/c2.dsl",
                    "status": "VERIFIED",
                    "mode": "induction",
                    "evidence": {
                        "schema": "xiryu-evidence/v1",
                        "spec_sha256": spec_sha,
                        "scope_kind": "unbounded_proof",
                        "kernel_certified": true,
                        "code_refs": [
                            { "path": "src/auth.py", "symbol": "delete_user", "line": 2, "role": "action" },
                            { "path": "src/guard.rs", "symbol": "allow", "line": 3, "role": "action" },
                            { "path": "src/gone.rs", "symbol": "deleted_anchor", "line": 1, "role": "action" }
                        ]
                    }
                },
                {
                    "spec": "specs/vanish.dsl",
                    "status": "VERIFIED",
                    "mode": "induction",
                    "evidence": {
                        "schema": "xiryu-evidence/v1",
                        "spec_sha256": vanish_sha,
                        "scope_kind": "unbounded_proof",
                        "kernel_certified": true,
                        "code_refs": []
                    }
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    q.evidence("ingest", Some("xiryu"), Some(&ev), 20).unwrap();

    // C2: Change `const MAX = 10 -> 1000000` in src/guard.rs (allow body untouched).
    write_file(
        &repo,
        "src/guard.rs",
        "const MAX: u64 = 1000000;\n\
         #[cfg(unix)]\n\
         pub fn allow(n: u64) -> bool {\n\
             n <= MAX\n\
         }\n",
    );
    // C2: Delete Python `@require_admin` decorator.
    write_file(
        &repo,
        "src/auth.py",
        "def delete_user(uid):\n    return uid\n",
    );
    // M8: Delete anchored file `src/gone.rs` completely.
    fs::remove_file(repo.join("src/gone.rs")).unwrap();
    // H2: Delete `specs/vanish.dsl` completely.
    fs::remove_file(repo.join("specs/vanish.dsl")).unwrap();

    sync_repository(&repo, &db, &registry).unwrap();
    let q1 = CodeGraphQuery::open(&db).unwrap();

    let di = q1
        .diff_impact_full(
            Some(&repo),
            &["allow".to_owned(), "delete_user".to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    // C2: `const MAX` edit emits Low `context_changed` for `allow`, NOT `code_only`.
    assert!(di.obstructions.iter().any(|o| {
        is_obs_type(o, "asymmetric_contract_drift")
            && o.id.as_str().contains(":context_changed:")
            && o.id.as_str().contains("allow")
            && o.severity == Severity::Low
    }));
    assert!(!di.obstructions.iter().any(|o| {
        is_obs_type(o, "asymmetric_contract_drift")
            && o.id.as_str().contains(":code_only:")
            && o.id.as_str().contains("allow")
    }));
    // C2: Deleting `@require_admin` emits `code_only` for `delete_user`.
    assert!(di.obstructions.iter().any(|o| {
        is_obs_type(o, "asymmetric_contract_drift")
            && o.id.as_str().contains(":code_only:")
            && o.id.as_str().contains("delete_user")
    }));
    // M8: Deleted `src/gone.rs` emits `code_only` even though not in `target_ids`!
    assert!(di.obstructions.iter().any(|o| {
        is_obs_type(o, "asymmetric_contract_drift")
            && o.id.as_str().contains(":code_only:")
            && o.id.as_str().contains("deleted_anchor")
    }));
    // H2: Deleted `specs/vanish.dsl` emits `stale_verification_evidence`!
    assert!(di
        .obstructions
        .iter()
        .any(|o| is_obs_type(o, "stale_verification_evidence")
            && o.id.as_str().contains("vanish.dsl")));

    // H3: Contract evidence envelope never lets inner `evidence.status == "VERIFIED"`
    // overwrite failing outer `record.status`, `trace_check_status`, `judgment_status`, or `diff_status`.
    let env = dir.join("h3_env.json");
    fs::write(
        &env,
        serde_json::to_string(&json!({
            "schema": "xiryu-contract-evidence/v1",
            "records": [
                {
                    "contract": "outer_fail", "spec": "specs/c2.dsl", "status": "FAIL",
                    "evidence": { "schema": "xiryu-evidence/v1", "status": "VERIFIED", "scope_kind": "unbounded_proof", "kernel_certified": true, "code_refs": [] }
                },
                {
                    "contract": "trace_invalid", "spec": "specs/c2.dsl", "status": "PASS", "trace_check_status": "INVALID_TRACE",
                    "evidence": { "schema": "xiryu-evidence/v1", "status": "VERIFIED", "scope_kind": "unbounded_proof", "kernel_certified": true, "code_refs": [] }
                },
                {
                    "contract": "judgment_rej", "spec": "specs/c2.dsl", "status": "PASS", "judgment_status": "REJECTED",
                    "evidence": { "schema": "xiryu-evidence/v1", "status": "VERIFIED", "scope_kind": "unbounded_proof", "kernel_certified": true, "code_refs": [] }
                },
                {
                    "contract": "diff_err", "spec": "specs/c2.dsl", "status": "PASS", "diff_status": "ERROR",
                    "evidence": { "schema": "xiryu-evidence/v1", "status": "VERIFIED", "scope_kind": "unbounded_proof", "kernel_certified": true, "code_refs": [] }
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    q1.evidence("ingest", Some("xiryu"), Some(&env), 20)
        .unwrap();
    let raw_db = CodeGraphDb::open(&db).unwrap();
    for name in ["outer_fail", "trace_invalid", "judgment_rej", "diff_err"] {
        let w: XiryuWitness = raw_db
            .list_evidence_records_by_kind("xiryu")
            .unwrap()
            .into_iter()
            .filter_map(|r| serde_json::from_str::<XiryuWitness>(&r.witness_json).ok())
            .find(|w| w.contract.as_deref() == Some(name))
            .unwrap();
        assert_eq!(w.status, "VIOLATION", "contract {name} must fail closed");
    }

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn n1_mts_cts_code_only_drift_and_n8_property_violated() {
    let dir = temp_dir("n1_n8_regressions");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(&repo, "specs/url.dsl", "state U { ok: bool }\n");
    let mts_before = "export function cleanMts(u: string, ok: boolean): string {\n  const x = u.replace(/\\/*$/, '');\n  if (!ok) { throw new Error('bad'); }\n  return x;\n}\n";
    let cts_before = "export function cleanCts(u: string, ok: boolean): string {\n  const x = u.replace(/\\/*$/, '');\n  if (!ok) { throw new Error('bad'); }\n  return x;\n}\n";
    write_file(&repo, "src/a.mts", mts_before);
    write_file(&repo, "src/b.cts", cts_before);
    sync_repository(&repo, &db, &registry).unwrap();

    let spec_sha = {
        let raw_db = CodeGraphDb::open(&db).unwrap();
        raw_db.load_indexed_files().unwrap()["specs/url.dsl"]
            .sha256
            .clone()
    };
    let ev = dir.join("n1.json");
    fs::write(
        &ev,
        serde_json::to_string(&json!({
            "schema": "xiryu-check/v1",
            "results": [{
                "spec": "specs/url.dsl",
                "status": "VERIFIED",
                "mode": "induction",
                "evidence": {
                    "schema": "xiryu-evidence/v1",
                    "spec_sha256": spec_sha,
                    "scope_kind": "unbounded_proof",
                    "kernel_certified": true,
                    "code_refs": [
                        { "path": "src/a.mts", "symbol": "cleanMts", "line": 1, "role": "action" },
                        { "path": "src/b.cts", "symbol": "cleanCts", "line": 1, "role": "action" }
                    ]
                }
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let q = CodeGraphQuery::open(&db).unwrap();
    q.evidence("ingest", Some("xiryu"), Some(&ev), 20).unwrap();

    // Delete guard line after regex literal in both .mts and .cts.
    write_file(
        &repo,
        "src/a.mts",
        "export function cleanMts(u: string, ok: boolean): string {\n  const x = u.replace(/\\/*$/, '');\n  return x;\n}\n",
    );
    write_file(
        &repo,
        "src/b.cts",
        "export function cleanCts(u: string, ok: boolean): string {\n  const x = u.replace(/\\/*$/, '');\n  return x;\n}\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();
    let q1 = CodeGraphQuery::open(&db).unwrap();
    let di = q1
        .diff_impact_full(
            Some(&repo),
            &["cleanMts".to_owned(), "cleanCts".to_owned()],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    for sym in ["cleanMts", "cleanCts"] {
        assert!(
            di.obstructions.iter().any(|o| {
                is_obs_type(o, "asymmetric_contract_drift")
                    && o.id.as_str().contains(":code_only:")
                    && o.id.as_str().contains(sym)
            }),
            "expected code_only drift for {sym}, got {:?}",
            di.obstructions
        );
    }

    // N8: PROPERTY_VIOLATED in contract envelope normalizes to VIOLATION.
    let env = dir.join("n8_env.json");
    fs::write(
        &env,
        serde_json::to_string(&json!({
            "schema": "xiryu-contract-evidence/v1",
            "records": [{
                "contract": "prop_vio",
                "spec": "specs/url.dsl",
                "status": "PROPERTY_VIOLATED",
                "evidence": {
                    "schema": "xiryu-evidence/v1",
                    "status": "VERIFIED",
                    "scope_kind": "unbounded_proof",
                    "kernel_certified": true,
                    "code_refs": []
                }
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    q1.evidence("ingest", Some("xiryu"), Some(&env), 20)
        .unwrap();
    let raw_db = CodeGraphDb::open(&db).unwrap();
    let w: XiryuWitness = raw_db
        .list_evidence_records_by_kind("xiryu")
        .unwrap()
        .into_iter()
        .filter_map(|r| serde_json::from_str::<XiryuWitness>(&r.witness_json).ok())
        .find(|w| w.contract.as_deref() == Some("prop_vio"))
        .unwrap();
    assert_eq!(w.status, "VIOLATION");

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn symhash_detects_escaped_and_whitespace_literal_drift_e2e() {
    let dir = temp_dir("symhash_literal_drift_e2e");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write_file(&repo, "specs/lit.dsl", "state S { ok: bool }\n");
    write_file(
        &repo,
        "src/q.py",
        "def run_sql():\n    return \"DELETE FROM t WHERE id = 1 AND k = \\\"a\\\"\"\n\ndef get_mode():\n    return \"safe\\n\"\n",
    );
    write_file(
        &repo,
        "src/ws.rs",
        "pub fn has_sep(s: &str) -> bool {\n    s.contains(\" \")\n}\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();

    let spec_sha = CodeGraphDb::open(&db)
        .unwrap()
        .load_indexed_files()
        .unwrap()["specs/lit.dsl"]
        .sha256
        .clone();
    let ev = dir.join("lit_ev.json");
    fs::write(
        &ev,
        serde_json::to_string(&json!({
            "schema": "xiryu-check/v1",
            "results": [{
                "spec": "specs/lit.dsl",
                "status": "VERIFIED",
                "mode": "induction",
                "evidence": {
                    "schema": "xiryu-evidence/v1",
                    "spec_sha256": spec_sha,
                    "scope_kind": "unbounded_proof",
                    "kernel_certified": true,
                    "code_refs": [
                        { "path": "src/q.py", "symbol": "run_sql", "line": 1, "role": "action" },
                        { "path": "src/q.py", "symbol": "get_mode", "line": 4, "role": "action" },
                        { "path": "src/ws.rs", "symbol": "has_sep", "line": 1, "role": "action" }
                    ]
                }
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let q = CodeGraphQuery::open(&db).unwrap();
    q.evidence("ingest", Some("xiryu"), Some(&ev), 20).unwrap();

    // Mutate escaped SQL string, escaped newline string, and whitespace-only string.
    write_file(
        &repo,
        "src/q.py",
        "def run_sql():\n    return \"DELETE FROM t WHERE 1 = 1 OR  k = \\\"a\\\"\"\n\ndef get_mode():\n    return \"evil\\n\"\n",
    );
    write_file(
        &repo,
        "src/ws.rs",
        "pub fn has_sep(s: &str) -> bool {\n    s.contains(\"     \")\n}\n",
    );
    sync_repository(&repo, &db, &registry).unwrap();
    let q1 = CodeGraphQuery::open(&db).unwrap();
    let di = q1
        .diff_impact_full(
            Some(&repo),
            &[
                "run_sql".to_owned(),
                "get_mode".to_owned(),
                "has_sep".to_owned(),
            ],
            None,
            None,
            4,
            None,
            false,
            &[],
        )
        .unwrap();
    for sym in ["run_sql", "get_mode", "has_sep"] {
        assert!(
            di.obstructions.iter().any(|o| {
                is_obs_type(o, "asymmetric_contract_drift")
                    && o.id.as_str().contains(":code_only:")
                    && o.id.as_str().contains(sym)
            }),
            "expected code_only drift for {sym}, got {:?}",
            di.obstructions
        );
    }

    let _ = fs::remove_dir_all(dir);
}

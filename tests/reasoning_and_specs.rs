//! Integration tests for Pillars A + B + C:
//! - Rust macro call extraction, higher-order function references, `use` aliases
//! - Ambiguous `possible_calls` preservation and trait dispatch
//! - HigherGraphen `ModelChecker` (`verify`) and `IncidenceConsistencyEngine` (`audit`)
//! - Multi-context `.md`, `.xry`, and `.codegraphen.toml` `.fsl` specs linked via `corresponds_to`
//! - Guaranteed `impact` report and MCP smoke tests

use codegraphen::{sync_repository, AnalyzerRegistry, CodeGraphQuery};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("codegraphen_hg_{tag}_{nanos}"));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(full, content).expect("write file");
}

#[test]
fn captures_rust_macro_calls_fn_refs_and_use_aliases() {
    let dir = temp_dir("pillar_a");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/alpha.rs",
        "pub fn compute(x: i32) -> i32 { x + 1 }\npub fn transform(x: i32) -> i32 { x * 2 }\n",
    );
    write(
        &repo,
        "src/beta.rs",
        "pub fn compute(x: i32) -> i32 { x - 1 }\n",
    );
    write(
        &repo,
        "src/checker.rs",
        r#"
pub struct Checker;
impl Checker {
    pub fn check(&self) -> bool { true }
}
"#,
    );
    write(
        &repo,
        "src/caller.rs",
        r#"
use crate::alpha::compute as run_compute;
use crate::alpha::transform;
use crate::checker::Checker;

pub fn pipeline(items: Vec<i32>) -> Vec<i32> {
    items.into_iter().map(transform).collect()
}

#[test]
fn test_macros_and_alias() {
    let c = Checker;
    assert_eq!(run_compute(1), 2);
    assert!(c.check());
    assert!(matches!(run_compute(2), 3));
}
"#,
    );

    let report = sync_repository(&repo, &db, &registry).expect("sync");
    assert_eq!(report.files_added, 4);

    let q = CodeGraphQuery::open(&db).expect("open query");

    // 1. `use ... as run_compute` resolves inside assert_eq!/matches! directly to alpha::compute!
    let impact_alpha = q
        .impact("sym:src/alpha.rs:function:compute", 3)
        .expect("impact alpha compute");
    assert!(
        impact_alpha
            .definite_test_callers
            .iter()
            .any(|n| n.label == "test_macros_and_alias"),
        "expected macro test caller for alpha::compute, got {:?}",
        impact_alpha.definite_test_callers
    );

    // 2. Method call `c.check()` inside `assert!(...)` is captured!
    let impact_check = q.impact("Checker::check", 3).expect("impact check");
    assert!(impact_check
        .definite_test_callers
        .iter()
        .any(|n| n.label == "test_macros_and_alias"));

    // 3. Higher-order function reference `.map(transform)` appears as candidate caller.
    let impact_transform = q.impact("transform", 3).expect("impact transform");
    assert!(impact_transform
        .candidate_callers
        .iter()
        .any(|c| c.label == "pipeline" && c.relation_type == "references"));

    // 4. `callers` with include_tests=false reports hidden test caller count.
    let (_, omitted) = q
        .callers_with_omitted("Checker::check", "calls", 2, false)
        .expect("callers omitted");
    assert_eq!(omitted, 1);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn ambiguous_calls_emit_possible_calls_and_blocking_obstruction() {
    let dir = temp_dir("ambig");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/a.rs",
        "pub struct A;\nimpl A { pub fn validate(&self) {} }\n",
    );
    write(
        &repo,
        "src/b.rs",
        "pub struct B;\nimpl B { pub fn validate(&self) {} }\n",
    );
    write(
        &repo,
        "src/use_it.rs",
        "pub fn run(x: &dyn std::fmt::Debug) { x.validate(); }\n",
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("open query");

    let impact = q.impact("A::validate", 3).expect("impact A::validate");
    assert_eq!(impact.coverage_status, "open_with_obstructions");
    assert!(
        impact.candidate_callers.iter().any(|c| c.label == "run"
            && c.relation_type == "possible_calls"
            && c.confidence_pct == 50),
        "candidates: {:?}",
        impact.candidate_callers
    );
    assert!(impact
        .obstructions
        .iter()
        .any(|o| o.id.as_str().starts_with("obs:ambiguous:")));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn model_checker_verify_and_incidence_audit() {
    let dir = temp_dir("verify_audit");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/flow.rs",
        r#"
pub fn entry_safe() { auth_guard(); }
pub fn auth_guard() { db_write(); }
pub fn entry_bypass() { db_write(); }
pub fn db_write() {}
pub fn pure_calc() {}
"#,
    );
    write(
        &repo,
        "src/bad_dep.rs",
        r#"
pub fn prod_calling_test() { helper_test(); }
#[test]
pub fn helper_test() {}
"#,
    );
    // Add 4 unindexed .fsl files (without .codegraphen.toml yet).
    for i in 0..4 {
        write(&repo, &format!("specs/m{i}.fsl"), "model M {}\n");
    }

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("open query");

    // always_before satisfied when all paths pass through guard.
    let ok = q
        .verify("entry_safe", Some("auth_guard"), "db_write", 8, false)
        .expect("verify ok");
    assert_eq!(ok.status, "satisfied");

    // always_before violated when bypass exists.
    let bad = q
        .verify("entry_bypass", Some("auth_guard"), "db_write", 8, false)
        .expect("verify bad");
    assert_eq!(bad.status, "violated");
    assert!(!bad.witness_nodes.is_empty());

    // forbidden safe vs unsafe.
    let safe = q
        .verify("pure_calc", None, "db_write", 8, false)
        .expect("verify safe");
    assert_eq!(safe.status, "safe");
    let unsafe_res = q
        .verify("entry_safe", None, "db_write", 8, false)
        .expect("verify unsafe");
    assert_eq!(unsafe_res.status, "unsafe");
    assert!(!unsafe_res.witness_nodes.is_empty());

    // audit flags prod -> test context mismatch AND unindexed .fsl files!
    let audit = q.audit(true).expect("audit");
    assert_eq!(audit.unindexed_extensions.get("fsl"), Some(&4));
    assert!(audit
        .obstructions
        .iter()
        .any(|o| o.id.as_str() == "obs:unindexed_extensions"));
    assert!(audit
        .obstructions
        .iter()
        .any(|o| format!("{:?}", o.obstruction_type).contains("ContextMismatch")));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn indexes_md_xry_and_configured_fsl_in_spec_context_without_polluting_calls() {
    let dir = temp_dir("specs");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        ".codegraphen.toml",
        "[spec]\nextensions = [\"md\", \"xry\", \"fsl\"]\n",
    );
    write(
        &repo,
        "src/claims.rs",
        "pub fn cut_claims() {}\npub fn caller_fn() { cut_claims(); }\n",
    );
    write(
        &repo,
        "docs/design.md",
        "# Claims Pipeline\n\n## Cutting\nWe invoke `cut_claims` after validation.\n",
    );
    write(
        &repo,
        "specs/claims.xry",
        "invariant cut_preserves_order: cut_claims\n",
    );
    write(
        &repo,
        "specs/claims.fsl",
        "rule CutRule\n  must invoke cut_claims\n",
    );

    let report = sync_repository(&repo, &db, &registry).expect("sync with specs");
    assert_eq!(report.files_added, 4);

    let q = CodeGraphQuery::open(&db).expect("open query");

    // Spec context search finds Markdown, Xry, and FSL items.
    let spec_hits = q
        .search_in_context("cut", None, None, Some("spec"), false, 20)
        .expect("spec search");
    assert!(spec_hits
        .iter()
        .any(|h| h.rel_path.as_deref() == Some("docs/design.md")));
    assert!(spec_hits
        .iter()
        .any(|h| h.rel_path.as_deref() == Some("specs/claims.xry")));
    assert!(spec_hits
        .iter()
        .any(|h| h.rel_path.as_deref() == Some("specs/claims.fsl")));

    // `calls` graph stays clean (only caller_fn).
    let callers = q.callers("cut_claims", "calls", 2, true).expect("callers");
    assert_eq!(callers.len(), 1);
    assert_eq!(callers[0].label, "caller_fn");

    // `impact` surfaces all 3 spec/doc links!
    let impact = q.impact("cut_claims", 3).expect("impact");
    assert!(impact
        .spec_references
        .iter()
        .any(|s| s.rel_path.as_deref() == Some("docs/design.md")));
    assert!(impact
        .spec_references
        .iter()
        .any(|s| s.rel_path.as_deref() == Some("specs/claims.xry")));
    assert!(impact
        .spec_references
        .iter()
        .any(|s| s.rel_path.as_deref() == Some("specs/claims.fsl")));

    // Zero unindexed .fsl extensions remain.
    let audit = q.audit(false).expect("audit");
    assert!(!audit.unindexed_extensions.contains_key("fsl"));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn mcp_serves_impact_verify_and_audit_tools() {
    let dir = temp_dir("mcp_reasoning");
    let repo = dir.join("repo");
    write(
        &repo,
        "src/lib.rs",
        "pub fn api() { guard(); }\npub fn guard() { sink(); }\npub fn sink() {}\n",
    );

    let bin = env!("CARGO_BIN_EXE_codegraphen");
    let mut child = Command::new(bin)
        .args(["--repo"])
        .arg(&repo)
        .args(["mcp", "--auto-sync"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut call = |id: i64, name: &str, args: Value| -> Value {
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        });
        writeln!(stdin, "{req}").expect("write mcp");
        stdin.flush().expect("flush mcp");
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read mcp");
        serde_json::from_str(&line).expect("parse mcp")
    };

    let imp = call(1, "codegraph_impact", json!({ "target": "sink" }));
    assert_eq!(imp["result"]["isError"], false);
    assert!(imp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("status: closed"));

    let ver = call(
        2,
        "codegraph_verify",
        json!({ "from": "api", "before": "guard", "target": "sink" }),
    );
    assert_eq!(ver["result"]["isError"], false);
    assert!(ver["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("SATISFIED"));

    let aud = call(3, "codegraph_audit", json!({ "check_test_coverage": true }));
    assert_eq!(aud["result"]["isError"], false);
    assert!(aud["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("audit space:codegraphen"));

    drop(stdin);
    let _ = child.wait();
    let _ = fs::remove_dir_all(dir);
}

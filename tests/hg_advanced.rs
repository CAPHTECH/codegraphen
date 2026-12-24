//! Integration tests covering all 5 advanced HigherGraphen engines wired into `codegraphen v0.5.0`:
//! 1. Weighted set-cover minimal test selection + unified `diff-impact` (including `--git-diff`)
//! 2. VOI `recommended_observations` ranking
//! 3. Multi-hop `abstract_interpretation::run_fixpoint` (`definite` vs `possible` propagation)
//! 4. Two-seed bounded `cut` (`min_cut_cell_sets` & `articulation_points`, including `from > to`)
//! 5. `.codegraphen.toml` `[[invariants]]` (`forbidden`, `always_before`, `acyclic`) & `correspondence`
//! 6. MCP JSON-RPC calls for `codegraph_diff_impact`, `codegraph_cut`, `codegraph_overview(level="crates")`

use codegraphen::{sync_repository, AnalyzerRegistry, CodeGraphQuery};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("codegraphen_hg_adv_{tag}_{nanos}"));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(path, content).expect("write file");
}

#[test]
fn diff_impact_selects_minimal_tests_and_reports_uncovered_targets() {
    let dir = temp_dir("minimal_tests");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        r#"
pub fn alpha() {}
pub fn beta() {}
pub fn gamma_untested() {}

#[test]
fn covers_both() {
    alpha();
    beta();
}

#[test]
fn covers_alpha_only() {
    alpha();
}

#[test]
fn covers_beta_only() {
    beta();
}
"#,
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");
    let rep = q
        .diff_impact(
            Some(&repo),
            &[
                "alpha".to_owned(),
                "beta".to_owned(),
                "gamma_untested".to_owned(),
            ],
            None,
            3,
            None,
        )
        .expect("diff_impact");

    assert_eq!(rep.source, "explicit");
    assert_eq!(rep.minimal_test_plan.total_reachable_tests, 3);
    assert_eq!(
        rep.minimal_test_plan.selected_tests.len(),
        1,
        "expected greedy weighted set cover to pick single covering test: {:?}",
        rep.minimal_test_plan
    );
    assert_eq!(rep.minimal_test_plan.selected_tests[0].label, "covers_both");
    assert!(
        rep.minimal_test_plan
            .uncovered_targets
            .iter()
            .any(|t| t == "gamma_untested"),
        "expected gamma_untested in uncovered_targets: {:?}",
        rep.minimal_test_plan.uncovered_targets
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn abstract_interpretation_propagates_possible_callers_multi_hop_and_ranks_voi() {
    let dir = temp_dir("abs_interp_voi");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        r#"
pub trait Handler {
    fn handle(&self);
}

pub struct RealHandler;
impl Handler for RealHandler {
    fn handle(&self) {}
}

pub fn dispatch<H: Handler>(h: &H) {
    h.handle();
}

pub fn prod_entry<H: Handler>(h: &H) {
    dispatch(h);
}
"#,
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");
    let imp = q
        .impact("RealHandler[Handler]::handle", 3)
        .expect("impact impl method");

    // `prod_entry` calls `dispatch` (definite), which calls `handle` via non-definite edge ->
    // abstract interpretation must propagate `prod_entry` as multi-hop `possible_flow`!
    assert!(
        imp.propagated_possible_callers
            .iter()
            .any(|n| n.label == "prod_entry"),
        "expected multi-hop possible caller `prod_entry`: {:?}",
        imp.propagated_possible_callers
    );
    assert!(
        !imp.recommended_observations.is_empty(),
        "expected VOI recommendation for non-definite candidate"
    );
    assert!(imp.recommended_observations[0].expected_information_gain > 0.0);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cut_finds_bottleneck_even_when_source_id_gt_target_id() {
    let dir = temp_dir("cut_reverse");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        r#"
pub fn z_entry() {
    mid_gate();
}
pub fn mid_gate() {
    a_sink();
}
pub fn a_sink() {}
"#,
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");
    let cut = q.cut("z_entry", "a_sink", 6).expect("cut");
    assert!(cut.reachable);
    assert!(
        cut.min_cut_sets
            .iter()
            .any(|set| set.len() == 1 && set[0].label == "mid_gate"),
        "expected [mid_gate] min cut: {:?}",
        cut.min_cut_sets
    );
    let formatted = codegraphen::format::format_cut(&cut);
    assert!(formatted.contains("mid_gate"));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn evaluates_toml_invariants_and_spec_correspondences() {
    let dir = temp_dir("invariants_and_corr");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        ".codegraphen.toml",
        r#"
[[invariants]]
id = "no-domain-to-infra"
kind = "forbidden"
from = "src/domain"
to = "src/infra"
severity = "high"
max_depth = 6

[[invariants]]
id = "must-auth-before-write"
kind = "always_before"
from = "api_write"
guard = "require_auth"
to = "db_write"
severity = "critical"

[[invariants]]
id = "no-cycles"
kind = "acyclic"
scope = "src/domain"
severity = "medium"
"#,
    );
    write(
        &repo,
        "src/domain/service.rs",
        "pub fn handle_order() { crate::infra::db_write(); }\npub fn api_write() { crate::infra::db_write(); }\npub fn require_auth() {}\npub fn cycle_a() { cycle_b(); }\npub fn cycle_b() { cycle_a(); }\n",
    );
    write(&repo, "src/infra/db.rs", "pub fn db_write() {}\n");
    write(
        &repo,
        "docs/spec.md",
        "# Orders\n\n`handle_order` persists an order directly.\n",
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");
    let audit = q
        .audit_with_repo(Some(&repo), false)
        .expect("audit with repo invariants");
    let rule_ids: Vec<&str> = audit
        .invariant_violations
        .iter()
        .map(|v| v.rule_id.as_str())
        .collect();
    assert!(
        rule_ids.contains(&"no-domain-to-infra"),
        "expected forbidden violation: {rule_ids:?}"
    );
    assert!(
        rule_ids.contains(&"must-auth-before-write"),
        "expected always_before violation: {rule_ids:?}"
    );
    assert!(
        rule_ids.contains(&"no-cycles"),
        "expected acyclic violation: {rule_ids:?}"
    );
    assert!(
        !audit.spec_correspondences.is_empty(),
        "expected spec correspondence findings for untested spec-linked `handle_order`"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn mcp_serves_diff_impact_cut_and_overview_levels() {
    let dir = temp_dir("mcp_v050");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "crates/core-a/Cargo.toml",
        "[package]\nname = \"core-a\"\nversion = \"0.1.0\"\n",
    );
    write(
        &repo,
        "crates/core-a/src/lib.rs",
        "pub fn leaf() {}\npub fn gate() { leaf(); }\npub fn entry() { gate(); }\n",
    );
    sync_repository(&repo, &db, &registry).expect("sync");

    let bin = env!("CARGO_BIN_EXE_codegraphen");
    let mut child = Command::new(bin)
        .args([
            "--db",
            db.to_str().unwrap(),
            "--repo",
            repo.to_str().unwrap(),
            "mcp",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn mcp");

    let requests = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"codegraph_overview","arguments":{"level":"crates","budget":10}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"codegraph_cut","arguments":{"from":"entry","to":"leaf"}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"codegraph_diff_impact","arguments":{"targets":["leaf"]}}}),
    ];
    {
        let stdin = child.stdin.as_mut().unwrap();
        for req in &requests {
            writeln!(stdin, "{req}").unwrap();
        }
    }
    let out = child.wait_with_output().expect("wait mcp");
    assert!(out.status.success());
    let lines: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 4);
    assert!(lines[1]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("level: crates"));
    assert!(lines[2]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("gate"));
    assert!(lines[3]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("diff-impact [explicit]"));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn callers_reports_omitted_non_definite_candidate_count() {
    let dir = temp_dir("callers_omitted_cands");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        r#"
pub struct Locator;
impl Locator {
    pub fn python_loc(&self) {}
}

pub fn typed_caller(l: &Locator) {
    l.python_loc();
}

pub fn untyped_caller<T>(x: T) {
    x.python_loc();
}
"#,
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");
    let (nodes, omitted_tests, omitted_candidates) = q
        .callers_with_notes("Locator::python_loc", "calls", 2, false)
        .expect("callers_with_notes");
    assert!(nodes.iter().any(|n| n.label == "typed_caller"));
    assert_eq!(omitted_tests, 0);
    assert_eq!(omitted_candidates, 1);

    let text = codegraphen::format::format_hops_grouped_with_notes(
        &nodes,
        omitted_tests,
        omitted_candidates,
    );
    assert!(
        text.contains("(+1 non-definite candidate caller(s) omitted; use `impact` to inspect)"),
        "unexpected callers text:\n{text}"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cli_diff_impact_accepts_valueless_git_diff_flag() {
    let dir = temp_dir("cli_git_diff");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        "pub fn alpha() -> i32 { 1 }\npub fn caller() -> i32 { alpha() }\n",
    );
    assert!(Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "init"])
        .status()
        .expect("git init")
        .success());
    assert!(Command::new("git")
        .args([
            "-C",
            repo.to_str().unwrap(),
            "config",
            "user.email",
            "test@example.com",
        ])
        .status()
        .expect("git email")
        .success());
    assert!(Command::new("git")
        .args([
            "-C",
            repo.to_str().unwrap(),
            "config",
            "user.name",
            "Test User",
        ])
        .status()
        .expect("git name")
        .success());
    assert!(Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "add", "."])
        .status()
        .expect("git add")
        .success());
    assert!(Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "commit", "-m", "init"])
        .status()
        .expect("git commit")
        .success());

    // Modify working tree without committing or staging, then re-sync.
    write(
        &repo,
        "src/lib.rs",
        "pub fn alpha() -> i32 { 2 }\npub fn caller() -> i32 { alpha() }\n",
    );
    sync_repository(&repo, &db, &registry).expect("sync");

    let bin = env!("CARGO_BIN_EXE_codegraphen");
    let out = Command::new(bin)
        .args([
            "--db",
            db.to_str().unwrap(),
            "--repo",
            repo.to_str().unwrap(),
            "diff-impact",
            "--git-diff",
        ])
        .output()
        .expect("run diff-impact --git-diff");
    assert!(
        out.status.success(),
        "diff-impact --git-diff failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("diff-impact [git_diff]") && stdout.contains("alpha"),
        "expected alpha in diff-impact output:\n{stdout}"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn minimal_tests_reaches_deep_and_possible_call_tests_without_hub_weight_drowning() {
    let dir = temp_dir("minimal_tests_deep");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        r#"
pub fn core_a() {}
pub fn hop1() { core_a(); }
pub fn hop2() { hop1(); }
pub fn hop3() { hop2(); }
pub fn hop4() { hop3(); }

#[test]
fn deep_integration_test() {
    hop4();
}

pub struct Dyn;
impl Dyn {
    pub fn core_b(&self) {}
}

pub fn via_generic<T>(x: T) {
    x.core_b();
}

#[test]
fn possible_call_test() {
    via_generic(Dyn);
}
"#,
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");
    let rep = q
        .diff_impact(
            Some(&repo),
            &["core_a".to_owned(), "Dyn::core_b".to_owned()],
            None,
            2,
            None,
        )
        .expect("diff_impact");
    let plan = &rep.minimal_test_plan;
    assert_eq!(plan.direct_targets_total, 2);
    assert_eq!(
        plan.direct_targets_covered, 2,
        "expected both deep and possible_calls targets covered: {plan:?}"
    );
    let selected: Vec<&str> = plan
        .selected_tests
        .iter()
        .map(|t| t.label.as_str())
        .collect();
    assert!(
        selected.contains(&"deep_integration_test"),
        "missing depth-5 test: {selected:?}"
    );
    assert!(
        selected.contains(&"possible_call_test"),
        "missing possible_calls test: {selected:?}"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn voi_next_best_check_always_has_positive_gain_even_for_high_conf_candidates() {
    let dir = temp_dir("voi_positive_gain");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        r#"
pub fn helper(x: i32) -> i32 { x + 1 }

pub struct Runner;
impl Runner {
    pub fn invoke(&self) {}
}

pub fn ref_user(v: Option<i32>) -> Option<i32> {
    v.map(helper)
}

pub fn dyn_user<T>(x: T) {
    x.invoke();
}
"#,
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");

    for sym in ["helper", "Runner::invoke"] {
        let imp = q.impact(sym, 2).expect("impact");
        assert!(
            !imp.recommended_observations.is_empty(),
            "expected VOI recommendation for {sym}"
        );
        let top = &imp.recommended_observations[0];
        assert!(
            top.expected_information_gain > 0.0,
            "expected positive VOI gain for {sym}, got {top:?}"
        );
        assert!(
            top.net_value > 0.0,
            "expected positive net value for {sym}, got {top:?}"
        );
    }

    let _ = fs::remove_dir_all(dir);
}

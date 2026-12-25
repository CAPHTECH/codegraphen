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

#[test]
fn minimal_tests_auto_deepens_past_default_depth_for_uncovered_targets() {
    let dir = temp_dir("minimal_tests_auto_deepen");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        r#"
pub fn deep_leaf() {}
pub fn h1() { deep_leaf(); }
pub fn h2() { h1(); }
pub fn h3() { h2(); }
pub fn h4() { h3(); }
pub fn h5() { h4(); }
pub fn h6() { h5(); }
pub fn h7() { h6(); }
pub fn h8() { h7(); }

#[test]
fn deep_e2e_test() {
    h8();
}
"#,
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");
    let rep = q
        .diff_impact(Some(&repo), &["deep_leaf".to_owned()], None, 3, None)
        .expect("diff_impact");
    let plan = &rep.minimal_test_plan;
    assert!(plan.auto_deepened, "expected auto_deepened=true: {plan:?}");
    assert!(
        plan.searched_depth >= 10,
        "expected searched_depth>=10: {plan:?}"
    );
    assert_eq!(plan.direct_targets_covered, 1, "plan: {plan:?}");
    let t = plan
        .selected_tests
        .iter()
        .find(|t| t.label == "deep_e2e_test")
        .expect("deep_e2e_test selected");
    assert_eq!(
        t.min_depth, 9,
        "expected exact hop depth 9 to deep_leaf: {t:?}"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn minimal_tests_prefers_close_and_co_changed_tests_over_distant_catch_all() {
    let dir = temp_dir("minimal_tests_tiered");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"sample_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &repo,
        "src/lib.rs",
        r#"
pub fn word_order_fix() -> i32 { 1 }
pub fn helper_fix() -> i32 { 1 }
pub fn helper_mid() -> i32 { helper_fix() }

pub fn c1() -> i32 { word_order_fix() + helper_fix() }
pub fn c2() -> i32 { c1() }
pub fn c3() -> i32 { c2() }
pub fn c4() -> i32 { c3() }
pub fn c5() -> i32 { c4() }
pub fn c6() -> i32 { c5() }
pub fn c7() -> i32 { c6() }

#[test]
fn close_helper_unit_test() {
    let _ = helper_mid();
}

#[test]
fn broad_e2e_catch_all() {
    let _ = c7();
}
"#,
    );
    write(
        &repo,
        "tests/issue_12_japanese_word_order.rs",
        r#"
fn call_fix() -> i32 {
    sample_pkg::word_order_fix()
}

#[test]
fn test_japanese_word_order() {
    assert_eq!(call_fix(), 1);
}
"#,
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
        .args(["-C", repo.to_str().unwrap(), "commit", "-m", "baseline"])
        .status()
        .expect("git commit")
        .success());

    // Modify both prod functions and the dedicated regression test file.
    write(
        &repo,
        "src/lib.rs",
        r#"
pub fn word_order_fix() -> i32 { 2 }
pub fn helper_fix() -> i32 { 2 }
pub fn helper_mid() -> i32 { helper_fix() }

pub fn c1() -> i32 { word_order_fix() + helper_fix() }
pub fn c2() -> i32 { c1() }
pub fn c3() -> i32 { c2() }
pub fn c4() -> i32 { c3() }
pub fn c5() -> i32 { c4() }
pub fn c6() -> i32 { c5() }
pub fn c7() -> i32 { c6() }

#[test]
fn close_helper_unit_test() {
    let _ = helper_mid();
}

#[test]
fn broad_e2e_catch_all() {
    let _ = c7();
}
"#,
    );
    write(
        &repo,
        "tests/issue_12_japanese_word_order.rs",
        r#"
fn call_fix() -> i32 {
    sample_pkg::word_order_fix()
}

#[test]
fn test_japanese_word_order() {
    assert_eq!(call_fix(), 2);
}
"#,
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");
    let rep = q
        .diff_impact(Some(&repo), &[], None, 15, None)
        .expect("diff_impact --depth 15");
    let plan = &rep.minimal_test_plan;
    assert_eq!(plan.direct_targets_total, 2, "plan: {plan:?}");
    assert_eq!(plan.direct_targets_covered, 2, "plan: {plan:?}");

    let co_changed = plan
        .selected_tests
        .iter()
        .find(|t| t.label == "test_japanese_word_order")
        .expect("expected dedicated co-changed test to be selected");
    assert!(
        co_changed.co_changed,
        "expected co_changed=true: {co_changed:?}"
    );
    assert!(
        plan.selected_tests
            .iter()
            .any(|t| t.label == "close_helper_unit_test"),
        "expected close depth-2 unit test to be selected: {plan:?}"
    );
    assert!(
        !plan
            .selected_tests
            .iter()
            .any(|t| t.label == "broad_e2e_catch_all"),
        "expected distant 8-hop catch-all NOT to displace co-changed/close tests: {plan:?}"
    );

    let formatted = codegraphen::format::format_diff_impact(&rep);
    assert!(
        formatted.contains("[changed]"),
        "expected [changed] tag in formatted output:\n{formatted}"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn minimal_tests_hints_depth_when_targets_remain_uncovered() {
    let dir = temp_dir("minimal_tests_hint");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        r#"
pub fn very_deep_leaf() {}
pub fn n1() { very_deep_leaf(); }
pub fn n2() { n1(); }
pub fn n3() { n2(); }
pub fn n4() { n3(); }
pub fn n5() { n4(); }
pub fn n6() { n5(); }
pub fn n7() { n6(); }
pub fn n8() { n7(); }
pub fn n9() { n8(); }
pub fn n10() { n9(); }
pub fn n11() { n10(); }
pub fn n12() { n11(); }
pub fn n13() { n12(); }
pub fn n14() { n13(); }

#[test]
fn very_deep_test() {
    n14();
}
"#,
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");

    let rep = q
        .diff_impact(Some(&repo), &["very_deep_leaf".to_owned()], None, 3, None)
        .expect("diff_impact default depth");
    let plan = &rep.minimal_test_plan;
    assert!(plan.auto_deepened, "expected auto_deepened=true: {plan:?}");
    assert_eq!(plan.searched_depth, 12, "plan: {plan:?}");
    assert!(
        plan.uncovered_targets.iter().any(|t| t == "very_deep_leaf"),
        "expected very_deep_leaf uncovered at depth 12: {plan:?}"
    );
    let formatted = codegraphen::format::format_diff_impact(&rep);
    assert!(
        formatted.contains("pass --depth 16 to search deeper"),
        "expected depth hint in output:\n{formatted}"
    );

    let rep_deep = q
        .diff_impact(Some(&repo), &["very_deep_leaf".to_owned()], None, 16, None)
        .expect("diff_impact depth 16");
    let plan_deep = &rep_deep.minimal_test_plan;
    assert_eq!(plan_deep.direct_targets_covered, 1, "plan: {plan_deep:?}");
    assert!(
        plan_deep
            .selected_tests
            .iter()
            .any(|t| t.label == "very_deep_test"),
        "expected very_deep_test at depth 16: {plan_deep:?}"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cut_uses_st_intersection_to_avoid_fanout_truncation() {
    let dir = temp_dir("cut_st_intersect");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    let mut src = String::from(
        "pub fn sink() {}\npub fn gate() { sink(); }\npub fn entry() {\n    gate();\n",
    );
    for i in 0..70 {
        src.push_str(&format!("    dead_{i:02}();\n"));
    }
    src.push_str("}\n");
    for i in 0..70 {
        src.push_str(&format!("pub fn dead_{i:02}() {{}}\n"));
    }
    write(&repo, "src/lib.rs", &src);

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");
    let cut = q.cut("entry", "sink", 8).expect("cut");
    assert!(cut.reachable);
    assert!(
        !cut.truncated,
        "expected exact s-t cut untruncated: {cut:?}"
    );
    assert!(
        cut.min_cut_sets
            .iter()
            .any(|set| set.len() == 1 && set[0].label == "gate"),
        "expected [gate] min cut despite 70 dead-end callees: {:?}",
        cut.min_cut_sets
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn voi_next_best_check_includes_inline_site_snippet() {
    let dir = temp_dir("voi_inline_snippet");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        r#"
pub struct Service;
impl Service {
    pub fn execute(&self) {}
}

pub fn dynamic_dispatch<T>(svc: T) {
    svc.execute();
}
"#,
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");
    let imp = q.impact("Service::execute", 2).expect("impact");
    assert!(!imp.recommended_observations.is_empty());
    let top = &imp.recommended_observations[0];
    let snip = top
        .site_snippet
        .as_deref()
        .expect("expected inline site_snippet on VOI recommendation");
    assert!(
        snip.contains("dynamic_dispatch"),
        "unexpected snippet: {snip:?}"
    );
    let formatted = codegraphen::format::format_impact(&imp);
    assert!(
        formatted.contains(snip),
        "expected formatted impact to inline snippet:\n{formatted}"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn diff_impact_formats_large_target_sets_compactly() {
    let dir = temp_dir("compact_diff_fmt");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    let mut src = String::new();
    let mut targets = Vec::new();
    for i in 0..10 {
        src.push_str(&format!("pub fn fn_{i}() {{}}\n"));
        targets.push(format!("fn_{i}"));
    }
    src.push_str("#[test]\nfn covers_all() {\n");
    for i in 0..10 {
        src.push_str(&format!("    fn_{i}();\n"));
    }
    src.push_str("}\n");
    write(&repo, "src/lib.rs", &src);

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");
    let rep = q
        .diff_impact(Some(&repo), &targets, None, 3, None)
        .expect("diff_impact");
    let formatted = codegraphen::format::format_diff_impact(&rep);
    assert!(
        formatted.contains("10 targets across 1 files: lib.rs (10)"),
        "expected compact file-grouped target summary:\n{formatted}"
    );
    assert!(
        formatted.contains("(+5 more)"),
        "expected capped covers list with (+5 more):\n{formatted}"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn suggested_test_commands_uses_double_dash_and_keeps_all_selected_tests() {
    let dir = temp_dir("suggested_cmds");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &repo,
        "src/lib.rs",
        "pub fn f1() {}\n\
         pub fn f2() {}\n\
         pub fn f3() {}\n\
         pub fn f4() {}\n\
         pub fn f5() {}\n\
         pub fn g1() {}\n\
         pub fn g2() {}\n\
         #[cfg(test)]\n\
         mod tests {\n\
             use super::*;\n\
             #[test] fn test_f1() { f1(); }\n\
             #[test] fn test_f2() { f2(); }\n\
             #[test] fn test_f3() { f3(); }\n\
             #[test] fn test_f4() { f4(); }\n\
             #[test] fn test_f5() { f5(); }\n\
         }\n",
    );
    write(
        &repo,
        "tests/extra.rs",
        "#[test] fn extra_one() { demo::g1(); }\n\
         #[test] fn extra_two() { demo::g2(); }\n",
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");
    let targets: Vec<String> = ["f1", "f2", "f3", "f4", "f5", "g1", "g2"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let rep = q
        .diff_impact(Some(&repo), &targets, None, 4, None)
        .expect("diff_impact");
    let plan = &rep.minimal_test_plan;
    assert!(
        plan.selected_tests.len() >= 7,
        "expected all 7 tests selected, got {:?}",
        plan.selected_tests
    );

    let root_cmd = plan
        .suggested_test_commands
        .iter()
        .find(|c| c.starts_with("cargo test -- "))
        .unwrap_or_else(|| {
            panic!(
                "expected `cargo test -- ...`, got {:?}",
                plan.suggested_test_commands
            )
        });
    for name in ["test_f1", "test_f2", "test_f3", "test_f4", "test_f5"] {
        assert!(
            root_cmd.contains(name),
            "missing `{name}` in suggested command: {root_cmd}"
        );
    }

    let extra_cmd = plan
        .suggested_test_commands
        .iter()
        .find(|c| c.starts_with("cargo test --test extra -- "))
        .unwrap_or_else(|| {
            panic!(
                "expected `cargo test --test extra -- ...`, got {:?}",
                plan.suggested_test_commands
            )
        });
    for name in ["extra_one", "extra_two"] {
        assert!(
            extra_cmd.contains(name),
            "missing `{name}` in extra command: {extra_cmd}"
        );
    }

    let formatted = codegraphen::format::format_diff_impact(&rep);
    assert!(formatted.contains(root_cmd));
    assert!(formatted.contains(extra_cmd));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn suggested_test_commands_formats_python_unittest_without_cargo_test() {
    let dir = temp_dir("py_unittest_cmds");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"poly\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&repo, "src/lib.rs", "pub fn rs_fn() {}\n");
    write(
        &repo,
        "tests/rs_check.rs",
        "#[test] fn rs_ok() { poly::rs_fn(); }\n",
    );
    write(
        &repo,
        "guard.py",
        "def check_pack():\n    return True\n\ndef check_other():\n    return True\n",
    );
    write(
        &repo,
        "tests/test_guard.py",
        "import unittest\nfrom guard import check_pack, check_other\n\nclass GuardTest(unittest.TestCase):\n    def test_sql_pack_fields_are_closed(self):\n        self.assertTrue(check_pack())\n\ndef test_standalone():\n    assert check_other()\n",
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");
    let rep = q
        .diff_impact(
            Some(&repo),
            &[
                "rs_fn".to_owned(),
                "check_pack".to_owned(),
                "check_other".to_owned(),
            ],
            None,
            4,
            None,
        )
        .expect("diff_impact");
    let cmds = &rep.minimal_test_plan.suggested_test_commands;
    assert!(
        !cmds
            .iter()
            .any(|c| c.contains("cargo test --test test_guard.py")),
        "Python test leaked into cargo test command: {cmds:?}"
    );
    assert!(
        cmds.iter().any(|c| c.contains(
            "python3 -m unittest tests.test_guard.GuardTest.test_sql_pack_fields_are_closed"
        )),
        "expected unittest class.method command, got: {cmds:?}"
    );
    assert!(
        cmds.iter()
            .any(|c| c.contains("python3 -m unittest tests.test_guard -k test_standalone")),
        "expected unittest standalone -k command, got: {cmds:?}"
    );
    assert!(
        cmds.iter()
            .any(|c| c.contains("cargo test --test rs_check rs_ok")),
        "expected Rust test command preserved, got: {cmds:?}"
    );

    let _ = fs::remove_dir_all(dir);
}

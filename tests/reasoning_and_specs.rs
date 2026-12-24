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

    let ov = call(
        4,
        "codegraph_overview",
        json!({ "seed": "sink", "depth": 2, "budget": 2, "signatures_only": true }),
    );
    assert_eq!(ov["result"]["isError"], false);
    let ov_text = ov["result"]["content"][0]["text"].as_str().unwrap();
    assert!(ov_text.contains("overview [seed: sink, d<=2, level: symbols] | 2/3"));
    assert!(ov_text.contains("1 omitted"));
    assert!(ov_text.contains("pub fn sink()"));

    let acc = call(
        5,
        "codegraph_resolve",
        json!({
            "action": "accept",
            "from": "api",
            "target": "sink",
            "relation": "calls",
            "notes": "confirmed direct fast-path"
        }),
    );
    assert_eq!(acc["result"]["isError"], false);
    let acc_text = acc["result"]["content"][0]["text"].as_str().unwrap();
    assert!(acc_text.contains("accepted [calls]: api"));
    assert!(acc_text.contains("confirmed direct fast-path"));

    let listed = call(6, "codegraph_resolve", json!({ "action": "list" }));
    assert_eq!(listed["result"]["isError"], false);
    assert!(listed["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("accepted resolutions (1)"));

    let rem = call(
        7,
        "codegraph_resolve",
        json!({ "action": "remove", "from": "api", "target": "sink", "relation": "calls" }),
    );
    assert_eq!(rem["result"]["isError"], false);
    assert!(rem["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("removed resolution:"));

    let listed_after = call(8, "codegraph_resolve", json!({ "action": "list" }));
    assert_eq!(listed_after["result"]["isError"], false);
    assert!(listed_after["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("no accepted resolutions"));

    drop(stdin);
    let _ = child.wait();
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn hub_symbol_impact_summarizes_dominators_and_truncates_callers() {
    let dir = temp_dir("hub_dominators");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    // Build a hub symbol `core_hub` called via 2 dominator gateways (`gw_alpha`, `gw_beta`),
    // each called by 15 upstream leaf callers -> 32 total callers (> max_callers = 10).
    let mut src = String::from(
        "pub fn core_hub() {}\n\
         pub fn gw_alpha() { core_hub(); }\n\
         pub fn gw_beta() { core_hub(); }\n",
    );
    for i in 0..15 {
        src.push_str(&format!("pub fn caller_a_{i}() {{ gw_alpha(); }}\n"));
        src.push_str(&format!("pub fn caller_b_{i}() {{ gw_beta(); }}\n"));
    }
    write(&repo, "src/hub.rs", &src);

    sync_repository(&repo, &db, &registry).expect("sync hub");
    let q = CodeGraphQuery::open(&db).expect("open query");

    // Auto-truncation when callers exceed max_callers (10).
    let capped = q
        .impact_with_options("core_hub", 3, Some(10), false)
        .expect("impact capped");
    assert_eq!(capped.total_prod_callers, 32);
    assert_eq!(capped.truncated_callers, 22);
    assert_eq!(capped.definite_prod_callers.len(), 10);
    assert!(
        capped
            .dominator_summary
            .iter()
            .any(|n| n.label == "gw_alpha"),
        "expected gw_alpha in dominator_summary: {:?}",
        capped.dominator_summary
    );
    assert!(
        capped
            .dominator_summary
            .iter()
            .any(|n| n.label == "gw_beta"),
        "expected gw_beta in dominator_summary: {:?}",
        capped.dominator_summary
    );

    let formatted = codegraphen::format::format_impact(&capped);
    assert!(formatted.contains("summary: 32 prod callers"));
    assert!(formatted.contains("dominators ("));
    assert!(formatted.contains("gw_alpha"));
    assert!(formatted.contains("[dom 15]"));
    assert!(!formatted.contains("caller_a_0"));

    // Explicit --summary mode omits all raw callers and still shows dominators.
    let summary = q
        .impact_with_options("core_hub", 3, Some(100), true)
        .expect("impact summary");
    assert!(summary.definite_prod_callers.is_empty());
    assert_eq!(summary.truncated_callers, 32);
    assert!(!summary.dominator_summary.is_empty());

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn overview_budget_returns_prioritized_symbols_and_loss_metrics() {
    let dir = temp_dir("overview_budget");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        r#"
pub fn hub() {}
pub fn mid_a() { hub(); }
pub fn mid_b() { hub(); }
pub fn top_1() { mid_a(); }
pub fn top_2() { mid_a(); }
pub fn top_3() { mid_b(); }
pub fn top_4() { mid_b(); }
pub fn isolated() {}
"#,
    );
    sync_repository(&repo, &db, &registry).expect("sync overview");
    let q = CodeGraphQuery::open(&db).expect("open query");

    // Seeded overview with tight budget=3 over 7 reachable symbols -> 4 omitted.
    let seeded = q.overview(Some("hub"), 2, 3).expect("seeded overview");
    assert_eq!(seeded.entries.len(), 3);
    assert!(seeded.entries[0].is_seed);
    assert_eq!(seeded.entries[0].label, "hub");
    assert_eq!(seeded.loss_metrics.included, 3);
    assert_eq!(seeded.loss_metrics.total, 7);
    assert_eq!(seeded.loss_metrics.omitted_count, 4);
    assert!(seeded.loss_metrics.truncated);
    assert!((seeded.loss_metrics.coverage_ratio - (3.0 / 7.0)).abs() < 1e-6);
    assert!(!seeded.loss_metrics.information_loss.is_empty());

    // Whole-space overview with budget=4.
    let space_ov = q.overview(None, 2, 4).expect("space overview");
    assert_eq!(space_ov.entries.len(), 4);
    assert!(space_ov.loss_metrics.truncated);
    assert_eq!(
        space_ov.loss_metrics.included + space_ov.loss_metrics.omitted_count,
        space_ov.loss_metrics.total
    );

    let text = codegraphen::format::format_overview(&seeded, true);
    assert!(text.contains("overview [seed: hub, d<=2, level: symbols] | 3/7"));
    assert!(text.contains("4 omitted"));
    assert!(text.contains("loss:"));
    assert!(text.contains("pub fn hub()"));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn persistent_resolutions_clear_obstruction_survive_sync_and_gc_on_delete() {
    let dir = temp_dir("resolutions");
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

    sync_repository(&repo, &db, &registry).expect("initial sync");
    let mut q = CodeGraphQuery::open(&db).expect("open query");

    // Before resolution: `A::validate` has an ambiguous_call_resolution obstruction.
    let before = q.impact("A::validate", 3).expect("impact before");
    assert_eq!(before.coverage_status, "open_with_obstructions");
    assert!(before
        .candidate_callers
        .iter()
        .any(|c| c.label == "run" && c.relation_type == "possible_calls"));

    // Accept resolution `run -> A::validate`: clears possible_calls immediately & closes impact!
    let res = q
        .accept_resolution("run", "A::validate", "calls", Some("verified concrete A"))
        .expect("accept resolution");
    assert!(res.changed);
    assert_eq!(res.cleared_possible_edges, 1);

    let after = q.impact("A::validate", 3).expect("impact after");
    assert_eq!(after.coverage_status, "closed");
    assert!(after.candidate_callers.is_empty());
    assert!(after.definite_prod_callers.iter().any(|n| n.label == "run"));
    assert!(!after
        .obstructions
        .iter()
        .any(|o| o.id.as_str().starts_with("obs:ambiguous:")));

    let listed = q.list_resolutions(None, None).expect("list resolutions");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].notes.as_deref(), Some("verified concrete A"));

    // Modify `src/use_it.rs` and re-sync: accepted resolution MUST survive and keep impact closed!
    write(
        &repo,
        "src/use_it.rs",
        "// edited comment\npub fn run(x: &dyn std::fmt::Debug) { x.validate(); }\n",
    );
    let sync2 = sync_repository(&repo, &db, &registry).expect("re-sync after edit");
    assert_eq!(sync2.files_modified, 1);

    let q2 = CodeGraphQuery::open(&db).expect("reopen query");
    let post_sync = q2.impact("A::validate", 3).expect("impact post-sync");
    assert_eq!(post_sync.coverage_status, "closed");
    assert!(post_sync.candidate_callers.is_empty());
    assert!(post_sync
        .definite_prod_callers
        .iter()
        .any(|n| n.label == "run"));
    assert_eq!(
        q2.list_resolutions(None, None)
            .expect("list post-sync")
            .len(),
        1
    );

    // Delete `src/a.rs` and re-sync: stale accepted resolution must be cleaned up gracefully!
    fs::remove_file(repo.join("src/a.rs")).expect("delete a.rs");
    let sync3 = sync_repository(&repo, &db, &registry).expect("sync after delete");
    assert_eq!(sync3.files_deleted, 1);

    let mut q3 = CodeGraphQuery::open(&db).expect("reopen after delete");
    assert!(q3
        .list_resolutions(None, None)
        .expect("list after delete")
        .is_empty());

    // Also test accept + unresolve on surviving symbols.
    let acc_b = q3
        .accept_resolution("run", "B::validate", "calls", None)
        .expect("accept B");
    assert!(acc_b.changed);
    assert_eq!(q3.list_resolutions(None, None).expect("list B").len(), 1);
    let rem_b = q3
        .remove_resolution(Some("run"), Some("B::validate"), "calls", None)
        .expect("unresolve B");
    assert!(rem_b.changed);
    assert!(q3
        .list_resolutions(None, None)
        .expect("list empty")
        .is_empty());

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn prevents_cross_module_same_name_false_positives_in_callers_and_impact() {
    let dir = temp_dir("fix_b_write_needs_space");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    // Formatter module: `formatter::write` legitimately calls `needs_space`.
    write(
        &repo,
        "src/formatter.rs",
        r#"
pub fn needs_space(ch: char) -> bool { ch != '\n' }

pub fn write(out: &mut String, s: &str) {
    if needs_space('a') {
        out.push_str(s);
    }
}

pub fn render_doc(out: &mut String) {
    write(out, "hi");
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_needs_space() {
        assert!(super::needs_space('x'));
    }
}
"#,
    );

    // Legitimate cross-file caller using explicit module qualification.
    write(
        &repo,
        "src/cli.rs",
        r#"
use crate::formatter;

pub fn print_formatted() {
    let mut s = String::new();
    formatter::write(&mut s, "ok");
}
"#,
    );

    // Unrelated module with its own `write` function.
    write(
        &repo,
        "src/other_mod.rs",
        r#"
pub fn write(_path: &str, _data: &str) {}

pub fn save_via_other_mod() {
    write("a", "b");
}
"#,
    );

    // Unrelated file-writing code using `fs::write`, `std::fs::write`, `use std::fs::write`,
    // `other_mod::write`, untyped `.write(...)`, and bare ambiguous `write(...)`.
    write(
        &repo,
        "src/file_saver.rs",
        r#"
use std::fs;
use crate::other_mod;

pub fn save_with_fs_write() {
    let _ = fs::write("/tmp/x", "data");
}

pub fn save_with_std_fs_write() {
    let _ = std::fs::write("/tmp/y", "data");
}

pub fn save_with_other_mod() {
    other_mod::write("/tmp/z", "data");
}

pub fn save_with_untyped_method(w: &mut dyn std::io::Write) {
    let _ = w.write(b"bytes");
}
"#,
    );

    write(
        &repo,
        "src/imported_std_write.rs",
        r#"
use std::fs::write;

pub fn save_with_imported_std_write() {
    let _ = write("/tmp/w", "data");
}
"#,
    );

    write(
        &repo,
        "src/ambiguous_caller.rs",
        r#"
pub fn ambiguous_bare_write() {
    write("/tmp/a", "b");
}
"#,
    );

    sync_repository(&repo, &db, &registry).expect("sync fix_b repo");
    let q = CodeGraphQuery::open(&db).expect("open query");

    // Multi-hop callers of `needs_space` must include ONLY true callers:
    // `formatter::write` (d1), `render_doc` (d2), `print_formatted` (d2), and test `test_needs_space`.
    let impact = q.impact("needs_space", 4).expect("impact needs_space");
    let prod_labels: Vec<&str> = impact
        .definite_prod_callers
        .iter()
        .map(|n| n.label.as_str())
        .collect();
    assert!(
        prod_labels.contains(&"write"),
        "missing direct caller write: {prod_labels:?}"
    );
    assert!(
        prod_labels.contains(&"render_doc"),
        "missing same-file caller render_doc: {prod_labels:?}"
    );
    assert!(
        prod_labels.contains(&"print_formatted"),
        "missing qualified caller print_formatted: {prod_labels:?}"
    );
    assert!(
        impact
            .definite_test_callers
            .iter()
            .any(|n| n.label.contains("test_needs_space")),
        "missing test caller: {:?}",
        impact.definite_test_callers
    );

    // Zero false positives from unrelated file-writing code!
    for bogus in [
        "save_via_other_mod",
        "save_with_fs_write",
        "save_with_std_fs_write",
        "save_with_other_mod",
        "save_with_untyped_method",
        "save_with_imported_std_write",
        "ambiguous_bare_write",
    ] {
        assert!(
            !prod_labels.contains(&bogus),
            "false positive caller {bogus} contaminated needs_space impact: {prod_labels:?}"
        );
    }

    // Same cleanliness for `callers` traversal.
    let callers = q
        .callers("needs_space", "calls", 4, false)
        .expect("callers");
    let caller_labels: Vec<&str> = callers.iter().map(|n| n.label.as_str()).collect();
    assert_eq!(
        caller_labels.len(),
        3,
        "expected exactly 3 prod callers, got {caller_labels:?}"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn resolves_cross_crate_workspace_calls_reexports_and_qualified_paths() {
    let dir = temp_dir("cross_crate_workspace");
    let repo = dir.join("repo");
    let db_fresh = dir.join("fresh.db");
    let db_inc = dir.join("inc.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/core-lib\", \"crates/custom-dir\", \"crates/other-lib\", \"crates/app-cli\"]\n",
    );
    write(
        &repo,
        "crates/core-lib/Cargo.toml",
        "[package]\nname = \"core-lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &repo,
        "crates/core-lib/src/lib.rs",
        "pub mod parser;\npub use parser::parse_expr;\npub fn top_fn() {}\npub fn write(_s: &str) {}\n",
    );
    write(
        &repo,
        "crates/core-lib/src/parser.rs",
        "pub fn parse_expr() {}\npub fn helper_a() {}\npub fn helper_b() {}\npub fn helper_c() {}\npub fn helper_d() {}\n",
    );
    write(
        &repo,
        "crates/core-lib/tests/integration.rs",
        "use core_lib::parse_expr;\n#[test]\nfn test_parse_expr_cross_crate() { parse_expr(); }\n",
    );
    write(
        &repo,
        "crates/custom-dir/Cargo.toml",
        "[package]\nname = \"custom-pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nname = \"custom_api\"\npath = \"src/lib.rs\"\n",
    );
    write(
        &repo,
        "crates/custom-dir/src/lib.rs",
        "mod inner;\npub use inner::deep_fn;\n",
    );
    write(
        &repo,
        "crates/custom-dir/src/inner.rs",
        "pub fn deep_fn() {}\n",
    );
    write(
        &repo,
        "crates/other-lib/Cargo.toml",
        "[package]\nname = \"other-lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &repo,
        "crates/other-lib/src/lib.rs",
        "pub fn write(_p: &str) {}\n",
    );
    write(
        &repo,
        "crates/app-cli/Cargo.toml",
        "[package]\nname = \"app-cli\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncore-lib = { path = \"../core-lib\" }\ncustom-pkg = { path = \"../custom-dir\" }\n",
    );
    write(
        &repo,
        "crates/app-cli/src/main.rs",
        r#"
use core_lib::parse_expr;
use core_lib::parser::{self, helper_a, helper_b};
use core_lib::parser::helper_c;
use core_lib::parser::helper_c as aliased_c;
use core_lib::top_fn;
use core_lib::write;
use custom_api::deep_fn;
use serde_json::from_str;
use std::fs;

fn run_all() {
    parse_expr();
    helper_a();
    helper_b();
    helper_c();
    aliased_c();
    top_fn();
    parser::helper_d();
    core_lib::parse_expr();
    core_lib::parser::helper_d();
    core_lib::top_fn();
    deep_fn();
    write("ok");
    let _ = fs::write("/tmp/x", "y");
    let _ = from_str("z");
}
"#,
    );

    // Fresh index.
    sync_repository(&repo, &db_fresh, &registry).expect("fresh index");
    // Incremental sync after touching main.rs.
    sync_repository(&repo, &db_inc, &registry).expect("initial inc index");
    write(
        &repo,
        "crates/app-cli/src/main.rs",
        &format!(
            "// touched\n{}",
            fs::read_to_string(repo.join("crates/app-cli/src/main.rs")).expect("read main.rs")
        ),
    );
    sync_repository(&repo, &db_inc, &registry).expect("incremental sync");

    for (label, db) in [("fresh", &db_fresh), ("incremental", &db_inc)] {
        let q = CodeGraphQuery::open(db).expect("open query");

        for sym in [
            "parse_expr",
            "helper_a",
            "helper_b",
            "helper_c",
            "helper_d",
            "top_fn",
            "deep_fn",
        ] {
            let impact = q.impact(sym, 1).expect("impact");
            assert!(
                impact
                    .definite_prod_callers
                    .iter()
                    .any(|n| n.label == "run_all"),
                "[{label}] expected run_all in prod callers of {sym}, got {:?}",
                impact.definite_prod_callers
            );
        }

        let pe_impact = q.impact("parse_expr", 1).expect("impact parse_expr");
        assert!(
            pe_impact
                .definite_test_callers
                .iter()
                .any(|n| n.label == "test_parse_expr_cross_crate"),
            "[{label}] expected integration test caller for parse_expr, got {:?}",
            pe_impact.definite_test_callers
        );

        let core_write_id = "sym:crates/core-lib/src/lib.rs:function:write";
        let other_write_id = "sym:crates/other-lib/src/lib.rs:function:write";
        let core_write = q.impact(core_write_id, 1).expect("impact core_lib::write");
        assert!(
            core_write
                .definite_prod_callers
                .iter()
                .any(|n| n.label == "run_all"),
            "[{label}] expected run_all to call core_lib::write, got {:?}",
            core_write.definite_prod_callers
        );
        let other_write = q
            .impact(other_write_id, 1)
            .expect("impact other_lib::write");
        assert!(
            other_write.definite_prod_callers.is_empty(),
            "[{label}] other_lib::write must have zero callers, got {:?}",
            other_write.definite_prod_callers
        );
    }

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn prevents_stdlib_method_false_bindings_and_enforces_cargo_deps() {
    let dir = temp_dir("stdlib_methods_cargo_deps");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/core\", \"crates/tools\"]\n",
    );
    write(
        &repo,
        "crates/core/Cargo.toml",
        "[package]\nname = \"demo-core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &repo,
        "crates/core/src/lib.rs",
        r#"
pub fn use_stdlib_methods(text: &str, m: &std::collections::HashMap<String, i32>) {
    let _ = text.strip_prefix("by");
    let _ = m.keys();
    unrelated_tool_helper();
}
"#,
    );
    write(
        &repo,
        "crates/tools/Cargo.toml",
        "[package]\nname = \"demo-tools\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndemo-core = { path = \"../core\" }\n",
    );
    write(
        &repo,
        "crates/tools/src/lib.rs",
        r#"
pub fn strip_prefix<'a>(s: &'a str, p: &str) -> Option<&'a str> {
    s.strip_prefix(p)
}
pub struct TypedBindings;
impl TypedBindings {
    pub fn keys(&self) -> Vec<String> { Vec::new() }
}
pub fn unrelated_tool_helper() {}
"#,
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("open query");

    for sym in [
        "strip_prefix",
        "TypedBindings::keys",
        "unrelated_tool_helper",
    ] {
        let impact = q.impact(sym, 2).expect("impact");
        assert!(
            impact
                .definite_prod_callers
                .iter()
                .all(|n| n.label != "use_stdlib_methods"),
            "use_stdlib_methods must NOT bind to {sym}: {:?}",
            impact.definite_prod_callers
        );
    }

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn unresolved_same_name_call_marks_impact_open_with_obstructions() {
    let dir = temp_dir("unresolved_same_name_obstruction");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    // Minimal layout with NO Cargo.toml: `crate_a::target_fn()` stays unresolved.
    write(&repo, "crate_a/lib.rs", "pub fn target_fn() {}\n");
    write(
        &repo,
        "crate_b/lib.rs",
        "pub fn caller() { unknown_ext::target_fn(); }\n",
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("open query");

    let impact = q.impact("target_fn", 2).expect("impact target_fn");
    assert_eq!(
        impact.coverage_status, "open_with_obstructions",
        "expected open_with_obstructions when unresolved same-name call exists: {impact:?}"
    );
    assert!(
        impact
            .candidate_callers
            .iter()
            .any(|c| c.label == "caller" && c.relation_type.starts_with("unresolved_call:")),
        "expected caller in candidate_callers: {:?}",
        impact.candidate_callers
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn impact_summary_prioritizes_production_callers_over_tests() {
    let dir = temp_dir("prod_first_summary");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"demo-pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    let mut prod_src = String::from("pub fn parse_kernel_source() {}\n");
    for i in 0..5 {
        prod_src.push_str(&format!(
            "pub fn prod_entry_{i}() {{ parse_kernel_source(); }}\n"
        ));
    }
    let mut test_src = String::from("use demo_pkg::parse_kernel_source;\n");
    for i in 0..40 {
        test_src.push_str(&format!(
            "#[test]\nfn test_case_{i}() {{ parse_kernel_source(); }}\n"
        ));
    }
    write(&repo, "src/lib.rs", &prod_src);
    write(&repo, "tests/many.rs", &test_src);

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("open query");

    // Default max_callers=30: all 5 production callers fit and must be shown upfront.
    let capped = q
        .impact_with_options("parse_kernel_source", 2, Some(30), false)
        .expect("impact capped");
    assert_eq!(capped.total_prod_callers, 5);
    assert_eq!(capped.total_test_callers, 40);
    let formatted = codegraphen::format::format_impact(&capped);
    assert!(
        formatted.contains("prod callers (5):"),
        "expected explicit prod callers section upfront:\n{formatted}"
    );
    assert!(
        formatted.contains("prod_entry_0"),
        "expected prod_entry_0 visible upfront:\n{formatted}"
    );

    // Explicit --summary mode: production callers fitting in the default cap stay upfront,
    // and boundary_summary puts production callers ahead of tests.
    let summary = q
        .impact_with_options("parse_kernel_source", 2, Some(30), true)
        .expect("impact summary");
    assert_eq!(summary.definite_prod_callers.len(), 5);
    assert!(summary.definite_test_callers.is_empty());
    assert!(
        summary
            .boundary_summary
            .first()
            .is_some_and(|n| n.label.starts_with("prod_entry_")),
        "expected prod caller first in boundary_summary: {:?}",
        summary.boundary_summary
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn resolves_same_crate_inline_mod_turbofish_and_dep_reexports() {
    let dir = temp_dir("inline_mod_turbofish_reexport");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/base\", \"crates/facade\", \"crates/cli\"]\n",
    );
    write(
        &repo,
        "crates/base/Cargo.toml",
        "[package]\nname = \"base-lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &repo,
        "crates/base/src/lib.rs",
        "pub struct InnerReq;\nimpl InnerReq { pub fn create() -> Self { Self } }\n",
    );
    write(
        &repo,
        "crates/facade/Cargo.toml",
        "[package]\nname = \"facade-lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nbase-lib = { path = \"../base\" }\n",
    );
    write(
        &repo,
        "crates/facade/src/lib.rs",
        "pub use base_lib::InnerReq;\n",
    );
    write(
        &repo,
        "crates/cli/Cargo.toml",
        "[package]\nname = \"cli-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nfacade-lib = { path = \"../facade\" }\n",
    );
    write(
        &repo,
        "crates/cli/src/lib.rs",
        r#"
pub mod census {
    pub fn json_kinds<T>() {}
}

pub fn call_everything() {
    census::json_kinds::<u32>();
    let _ = facade_lib::InnerReq::create();
}

#[cfg(test)]
mod tests {
    pub fn test_cache_root() {}
    #[test]
    fn runs_inline_qualified() {
        tests::test_cache_root();
        super::census::json_kinds::<String>();
    }
}
"#,
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("open query");

    let jk = q.impact("json_kinds", 1).expect("impact json_kinds");
    assert!(
        jk.definite_prod_callers
            .iter()
            .any(|n| n.label == "call_everything"),
        "missing turbofish caller call_everything: {:?}",
        jk.definite_prod_callers
    );
    assert!(
        jk.definite_test_callers
            .iter()
            .any(|n| n.label.contains("runs_inline_qualified")),
        "missing super::census::json_kinds caller: {:?}",
        jk.definite_test_callers
    );

    let tcr = q
        .impact("test_cache_root", 1)
        .expect("impact test_cache_root");
    assert!(
        tcr.definite_test_callers
            .iter()
            .any(|n| n.label.contains("runs_inline_qualified")),
        "missing inline tests::test_cache_root caller: {:?}",
        tcr.definite_test_callers
    );

    let ir = q
        .impact("InnerReq::create", 1)
        .expect("impact InnerReq::create");
    assert!(
        ir.definite_prod_callers
            .iter()
            .any(|n| n.label == "call_everything"),
        "missing re-exported dep type call facade_lib::InnerReq::create: {:?}",
        ir.definite_prod_callers
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn captures_rust_function_values_in_returns_lets_structs_and_arrays() {
    let dir = temp_dir("fn_values_everywhere");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        r#"
pub fn target() -> i32 { 42 }

pub fn as_value() -> fn() -> i32 {
    target
}

pub fn via_return() -> fn() -> i32 {
    return target;
}

pub fn via_let() -> fn() -> i32 {
    let f: fn() -> i32 = target;
    f
}

pub struct Handler {
    pub cb: fn() -> i32,
}

pub fn via_struct() -> Handler {
    Handler { cb: target }
}

pub fn via_array() -> [fn() -> i32; 1] {
    [target]
}

pub fn shadows_local(target: i32) -> i32 {
    target
}
"#,
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("open query");

    let impact = q.impact("target", 1).expect("impact target");
    assert_eq!(impact.coverage_status, "open_with_obstructions");
    let ref_labels: Vec<&str> = impact
        .candidate_callers
        .iter()
        .filter(|c| c.relation_type == "references")
        .map(|c| c.label.as_str())
        .collect();
    for expected in [
        "as_value",
        "via_return",
        "via_let",
        "via_struct",
        "via_array",
    ] {
        assert!(
            ref_labels.contains(&expected),
            "missing function-value reference from {expected}: {ref_labels:?}"
        );
    }
    assert!(
        !ref_labels.contains(&"shadows_local"),
        "local parameter shadowing `target` must NOT be recorded as a reference: {ref_labels:?}"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn untyped_method_calls_route_to_candidates_and_avoid_command_args_false_binding() {
    let dir = temp_dir("untyped_method_candidates");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        r#"
use std::process::Command;

pub fn invoke_cli() {
    let _ = Command::new("echo").args(["hi"]);
}

pub struct Widget;
impl Widget {
    pub fn frobnicate(&self) {}
}

pub fn call_untyped<T>(x: T) {
    x.frobnicate();
}

#[cfg(test)]
mod tests {
    pub struct Scratch;
    impl Scratch {
        pub fn args(&self) {}
    }
    #[test]
    fn scratch_ok() {
        let s = Scratch;
        s.args();
    }
}
"#,
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");

    // Production `Command::new("echo").args(...)` must NEVER bind to test-only `Scratch::args`.
    let args_imp = q.impact("Scratch::args", 2).expect("impact Scratch::args");
    assert!(
        !args_imp
            .definite_prod_callers
            .iter()
            .any(|n| n.label == "invoke_cli"),
        "Command::args falsely bound to Scratch::args: {:?}",
        args_imp.definite_prod_callers
    );

    // Unknown-receiver `x.frobnicate()` must NOT be promoted to definite `calls`;
    // it must surface as a non-definite candidate (`possible_calls`).
    let frob_imp = q
        .impact("Widget::frobnicate", 2)
        .expect("impact Widget::frobnicate");
    assert!(
        !frob_imp
            .definite_prod_callers
            .iter()
            .any(|n| n.label == "call_untyped"),
        "untyped receiver call should not be definite: {:?}",
        frob_imp.definite_prod_callers
    );
    assert!(
        frob_imp
            .candidate_callers
            .iter()
            .any(|c| c.label == "call_untyped" && c.relation_type == "possible_calls"),
        "expected untyped receiver call as possible_calls candidate: {:?}",
        frob_imp.candidate_callers
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn resolves_rust_mod_path_attr_modules() {
    let dir = temp_dir("mod_path_attr");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        r#"
#[path = "alt/product_impl.rs"]
mod product;

#[path = "alt/cases_impl.rs"]
mod cases;

pub fn entry() {
    product::product_source();
    cases::rejected_domain();
}
"#,
    );
    write(
        &repo,
        "src/alt/product_impl.rs",
        "pub fn product_source() {}\n",
    );
    write(
        &repo,
        "src/alt/cases_impl.rs",
        "pub fn rejected_domain() {}\n",
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");

    let p_imp = q
        .impact("product_source", 2)
        .expect("impact product_source");
    assert!(
        p_imp
            .definite_prod_callers
            .iter()
            .any(|n| n.label == "entry"),
        "missing #[path] mod caller for product::product_source: {:?}",
        p_imp.definite_prod_callers
    );
    let c_imp = q
        .impact("rejected_domain", 2)
        .expect("impact rejected_domain");
    assert!(
        c_imp
            .definite_prod_callers
            .iter()
            .any(|n| n.label == "entry"),
        "missing #[path] mod caller for cases::rejected_domain: {:?}",
        c_imp.definite_prod_callers
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn summary_mode_shows_prod_callers_upfront_and_prod_first_boundary() {
    let dir = temp_dir("summary_prod_upfront");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"hub-demo\"\nversion = \"0.1.0\"\n",
    );
    let mut lib = String::from("pub fn core_fn() {}\n");
    for i in 0..4 {
        lib.push_str(&format!("pub fn prod_{i}() {{ core_fn(); }}\n"));
    }
    write(&repo, "src/lib.rs", &lib);
    let mut tests_rs = String::from("use hub_demo::core_fn;\n");
    for i in 0..35 {
        tests_rs.push_str(&format!("#[test]\nfn t_{i}() {{ core_fn(); }}\n"));
    }
    write(&repo, "tests/fanin.rs", &tests_rs);

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");
    let rep = q
        .impact_with_options("core_fn", 2, Some(30), true)
        .expect("summary");
    let formatted = codegraphen::format::format_impact(&rep);
    assert!(
        formatted.contains("prod callers (4):"),
        "expected prod callers upfront in --summary:\n{formatted}"
    );
    assert!(
        rep.boundary_summary
            .first()
            .is_some_and(|n| n.label.starts_with("prod_")),
        "expected prod caller first in boundary_summary: {:?}",
        rep.boundary_summary
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn captures_fn_values_in_map_and_then_any_including_macros_and_inline_mods() {
    let dir = temp_dir("fn_values_map_and_macros");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        r#"
mod helpers {
    pub fn origin_site_json(x: i32) -> i32 { x }
    pub fn origin_display_name(x: i32) -> Option<i32> { Some(x) }
    pub fn confirms_top(x: &i32) -> bool { *x > 0 }
}

pub fn use_iter(v: Option<i32>, items: &[i32]) -> bool {
    let _ = v.map(helpers::origin_site_json);
    let _ = v.and_then(helpers::origin_display_name);
    items.iter().any(helpers::confirms_top)
}

#[test]
fn use_in_macro() {
    let items = [1, 2];
    let v = Some(1);
    assert!(items.iter().any(helpers::confirms_top));
    assert_eq!(v.map(helpers::origin_site_json), Some(1));
    assert_eq!(v.and_then(helpers::origin_display_name), Some(1));
}
"#,
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");
    for sym in ["origin_site_json", "origin_display_name", "confirms_top"] {
        let imp = q.impact(sym, 1).expect("impact");
        let refs: Vec<&str> = imp
            .candidate_callers
            .iter()
            .filter(|c| c.relation_type == "references")
            .map(|c| c.label.as_str())
            .collect();
        assert!(
            refs.contains(&"use_iter"),
            "missing normal iter value ref to {sym}: {refs:?}"
        );
        assert!(
            refs.contains(&"use_in_macro"),
            "missing macro value ref to {sym}: {refs:?}"
        );
    }

    let _ = fs::remove_dir_all(dir);
}

//! Integration tests for `codegraphen v0.10.0` (MCP `--preset core`, 2-hop
//! `possible_calls` E-Graph trait lifting, `impact --path`, self-verifying `cut`
//! snippets & cone callers, and compact `diff-impact --commit --summary`).

use codegraphen::{format, sync_repository, AnalyzerRegistry, CodeGraphQuery};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("codegraphen_v0100_{name}_{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(p, content).unwrap();
}

#[test]
fn mcp_core_preset_exposes_6_compact_tools_and_dispatches_all() {
    let bin = env!("CARGO_BIN_EXE_codegraphen");
    let root = temp_dir("mcp_core");
    write_file(
        &root,
        "src/lib.rs",
        "pub fn leaf() -> i32 { 1 }\npub fn mid() -> i32 { leaf() }\npub fn entry() -> i32 { mid() }\n",
    );

    let mut child = Command::new(bin)
        .args(["--repo"])
        .arg(&root)
        .args(["mcp", "--auto-sync", "--preset", "core"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut send = |req: Value| -> Value {
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };

    let list_resp = send(json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}));
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 6, "core preset must expose exactly 6 tools");
    let schema_chars = serde_json::to_string(tools).unwrap().len();
    assert!(
        schema_chars / 4 < 1000,
        "core preset schema should be < 1,000 tok, got ~{} tok ({schema_chars} chars)",
        schema_chars / 4
    );

    let inspect = send(json!({
        "jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"codegraph_inspect","arguments":{"mode":"search","pattern":"leaf"}}
    }));
    assert_eq!(inspect["result"]["isError"], false);
    assert!(inspect["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("leaf"));

    let flow = send(json!({
        "jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"codegraph_flow","arguments":{"mode":"cut","from":"entry","to":"leaf"}}
    }));
    assert_eq!(flow["result"]["isError"], false);
    let flow_txt = flow["result"]["content"][0]["text"].as_str().unwrap();
    assert!(flow_txt.contains("to callers in cone:"));
    assert!(flow_txt.contains("cut defs:"));

    let imp = send(json!({
        "jsonrpc":"2.0","id":4,"method":"tools/call",
        "params":{"name":"codegraph_impact","arguments":{"target":"leaf"}}
    }));
    assert_eq!(imp["result"]["isError"], false);

    let stats = send(json!({
        "jsonrpc":"2.0","id":5,"method":"tools/call",
        "params":{"name":"codegraph_analyze","arguments":{"mode":"stats"}}
    }));
    assert_eq!(stats["result"]["isError"], false);
    assert!(stats["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("files: 1"));

    let sync = send(json!({
        "jsonrpc":"2.0","id":6,"method":"tools/call",
        "params":{"name":"codegraph_resolve","arguments":{"action":"sync"}}
    }));
    assert_eq!(sync["result"]["isError"], false);

    drop(stdin);
    assert!(child.wait().unwrap().success());
    std::fs::remove_dir_all(root).ok();
}

#[test]
fn impact_path_disambiguates_and_2hop_egraph_lifts_trait_dispatch() {
    let root = temp_dir("impact_2hop");
    let db_path = root.join(".codegraphen/index.db");
    write_file(
        &root,
        "crates/a/src/lib.rs",
        "pub fn apply_patch() -> i32 { 1 }\n",
    );
    write_file(
        &root,
        "crates/b/src/lib.rs",
        r#"
pub trait Writer { fn apply_patch(&mut self) -> i32; }
pub struct Tx;
impl Tx {
    fn apply_patch_tx(&mut self) -> i32 { apply_patch_conn() }
}
pub struct Store;
impl Writer for Store {
    fn apply_patch(&mut self) -> i32 {
        let mut tx = Tx;
        tx.apply_patch_tx()
    }
}
fn apply_patch_conn() -> i32 { 7 }
pub fn generic_caller<W: Writer>(w: &mut W) -> i32 { w.apply_patch() }
"#,
    );
    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(&root, &db_path, &reg).unwrap();
    let q = CodeGraphQuery::open(&db_path).unwrap();

    // Disambiguate `apply_patch` by crate path substring.
    let imp_a = q
        .impact_filtered(
            "apply_patch",
            Some("crates/a"),
            2,
            Some(20),
            true,
            false,
            Some(&root),
            &[],
        )
        .unwrap();
    assert!(imp_a.target_path.unwrap_or_default().contains("crates/a"));

    // 2-hop wrapper -> trait impl lifts `generic_caller` onto `apply_patch_conn`.
    let imp_conn = q
        .impact_full("apply_patch_conn", 3, Some(20), true, false)
        .unwrap();
    assert_eq!(
        imp_conn.coverage_status, "open_with_obstructions",
        "expected 2-hop trait lifting to surface obstruction"
    );
    assert!(imp_conn
        .behavioral_equiv_members
        .iter()
        .any(|m| m.contains("Writer::apply_patch")));

    std::fs::remove_dir_all(root).ok();
}

#[test]
fn cut_includes_cone_callers_and_snippets_and_compact_diff_impact_includes_commit_summary() {
    let root = temp_dir("cut_diff_compact");
    let db_path = root.join(".codegraphen/index.db");
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?} failed", args);
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

    write_file(
        &root,
        "src/lib.rs",
        "pub fn leaf() -> i32 { 1 }\npub fn gate() -> i32 { leaf() }\npub fn entry() -> i32 { gate() }\n",
    );
    run_git(&["init"]);
    run_git(&["config", "user.email", "t@example.com"]);
    run_git(&["config", "user.name", "T"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "initial commit"]);

    write_file(
        &root,
        "src/lib.rs",
        "pub fn leaf(v: i32) -> i32 { v }\npub fn gate() -> i32 { leaf(2) }\npub fn entry() -> i32 { gate() }\n",
    );
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "feat: add parameter v to leaf"]);
    let sha = run_git(&["rev-parse", "--short", "HEAD"]);

    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(&root, &db_path, &reg).unwrap();
    let q = CodeGraphQuery::open(&db_path).unwrap();

    let c = q.cut_with_options("entry", "leaf", 8, false).unwrap();
    assert!(!c.direct_to_callers_in_cone.is_empty());
    assert!(!c.min_cut_snippets.is_empty());
    let c_txt = format::format_cut(&c);
    assert!(c_txt.contains("to callers in cone:"));
    assert!(c_txt.contains("cut defs:"));

    let d = q
        .diff_impact_full(Some(&root), &[], None, Some(&sha), 3, None, false, &[])
        .unwrap();
    assert!(d
        .commit_summary
        .as_deref()
        .unwrap_or("")
        .contains("add parameter v to leaf"));
    assert!(d
        .file_summaries
        .iter()
        .any(|s| s.contains("[leaf]") || s.contains("leaf")));
    let compact = format::format_diff_impact_compact(&d);
    assert!(compact.contains("commit:"));
    assert!(!compact.contains("covers=["));
    assert!(compact.len() < 4500);

    std::fs::remove_dir_all(root).ok();
}

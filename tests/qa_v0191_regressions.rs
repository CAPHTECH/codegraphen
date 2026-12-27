//! Regression tests for QA findings from v0.19.1:
//! - MCP `--preset core` wrapper dispatch (`scenario`, `flow` param mapping, invalid `mode`)
//! - MCP invalid `--preset` rejection
//! - CLI `--repo <subdir>` root resolution across read subcommands
//! - `.codegraphen.toml` validation (strict fail-closed, lenient warning, `RepoConfig::load` safety)

use codegraphen::{CodeGraphQuery, RepoConfig};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_codegraphen")
}

struct TempGuard(PathBuf);
impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("codegraphen_qa_reg_{tag}_{pid}_{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(full, content).expect("write file");
}

fn run_git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn build_demo_repo(tag: &str) -> PathBuf {
    let dir = make_temp_dir(tag);
    write_file(
        &dir,
        "Cargo.toml",
        "[package]\nname = \"qa_reg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &dir,
        "src/lib.rs",
        "pub trait Worker { fn work(&self) -> i32; }\n\
         pub struct W1;\nimpl Worker for W1 { fn work(&self) -> i32 { leaf() } }\n\
         pub struct W2;\nimpl Worker for W2 { fn work(&self) -> i32 { leaf() + 1 } }\n\
         pub fn dyn_entry(w: &dyn Worker) -> i32 { w.work() }\n\
         pub fn hop_a() -> i32 { hop_b() }\n\
         pub fn hop_b() -> i32 { hop_c() }\n\
         pub fn hop_c() -> i32 { 1 }\n\
         pub fn leaf() -> i32 { 2 }\n\
         pub fn cyc_a() { cyc_b(); }\n\
         pub fn cyc_b() { cyc_a(); }\n",
    );
    run_git(&dir, &["init", "-q"]);
    run_git(&dir, &["config", "user.email", "qa@example.com"]);
    run_git(&dir, &["config", "user.name", "QA Bot"]);
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-q", "-m", "init"]);

    let base_branch = String::from_utf8_lossy(
        &Command::new("git")
            .current_dir(&dir)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .expect("rev-parse")
            .stdout,
    )
    .trim()
    .to_owned();

    let orig = fs::read_to_string(dir.join("src/lib.rs")).expect("read lib.rs");
    run_git(&dir, &["checkout", "-q", "-b", "branch_a"]);
    write_file(
        &dir,
        "src/lib.rs",
        &orig.replace("pub fn leaf() -> i32 { 2 }", "pub fn leaf() -> i32 { 3 }"),
    );
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-q", "-m", "branch_a"]);

    run_git(&dir, &["checkout", "-q", &base_branch]);
    run_git(&dir, &["checkout", "-q", "-b", "branch_b"]);
    write_file(
        &dir,
        "src/lib.rs",
        &orig.replace("pub fn leaf() -> i32 { 2 }", "pub fn leaf() -> i32 { 4 }"),
    );
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-q", "-m", "branch_b"]);

    run_git(&dir, &["checkout", "-q", &base_branch]);
    dir
}

#[test]
fn mcp_core_scenario_and_flow_param_forwarding() {
    let repo = build_demo_repo("mcp_core");
    let _guard = TempGuard(repo.clone());

    let mut child = Command::new(bin())
        .args(["--repo"])
        .arg(&repo)
        .args(["mcp", "--preset", "core", "--auto-sync"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn mcp core");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
    let mut next_id = 1i64;
    let mut call = |name: &str, arguments: Value| -> (bool, String) {
        let req = json!({
            "jsonrpc": "2.0",
            "id": next_id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        });
        next_id += 1;
        writeln!(stdin, "{req}").expect("write");
        stdin.flush().expect("flush");
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read");
        let resp: Value = serde_json::from_str(&line).expect("json");
        let is_err = resp["result"]["isError"].as_bool().unwrap_or(true);
        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        (!is_err, text)
    };

    // scenario what-if & conflicts via codegraph_analyze(mode="scenario")
    let (ok, txt) = call(
        "codegraph_analyze",
        json!({ "mode": "scenario", "target": "hop_b" }),
    );
    assert!(ok, "scenario what-if failed: {txt}");

    let (ok, txt) = call(
        "codegraph_analyze",
        json!({ "mode": "scenario", "scenario_mode": "conflicts", "ref_a": "branch_a", "ref_b": "branch_b" }),
    );
    assert!(ok, "scenario conflicts failed: {txt}");

    // flow path depth=1 must NOT reach 2-hop hop_a -> hop_b -> hop_c
    let (ok, txt) = call(
        "codegraph_flow",
        json!({ "mode": "path", "from": "hop_a", "to": "hop_c", "depth": 1 }),
    );
    assert!(ok, "flow path depth=1 failed: {txt}");
    assert!(
        !txt.contains("hop_a") || !txt.contains("hop_c") || !txt.contains("->"),
        "expected depth=1 to block 2-hop path, got: {txt}"
    );
    let (ok, txt) = call(
        "codegraph_flow",
        json!({ "mode": "path", "from": "hop_a", "to": "hop_c", "depth": 2 }),
    );
    assert!(ok && txt.contains("->"), "expected depth=2 path: {txt}");

    // flow verify depth=1 vs depth=2
    let (ok, txt) = call(
        "codegraph_flow",
        json!({ "mode": "verify", "from": "hop_a", "target": "hop_c", "depth": 1 }),
    );
    assert!(ok, "flow verify depth=1 failed: {txt}");
    assert!(
        !txt.contains("UNSAFE"),
        "expected depth=1 verify not UNSAFE, got: {txt}"
    );
    let (ok, txt) = call(
        "codegraph_flow",
        json!({ "mode": "verify", "from": "hop_a", "target": "hop_c", "depth": 2 }),
    );
    assert!(
        ok && txt.contains("UNSAFE"),
        "expected depth=2 verify UNSAFE, got: {txt}"
    );

    // flow verify include_indirect maps to include_possible
    let (ok, txt_direct) = call(
        "codegraph_flow",
        json!({ "mode": "verify", "from": "dyn_entry", "target": "leaf", "include_indirect": false }),
    );
    assert!(ok && !txt_direct.contains("UNSAFE"), "direct: {txt_direct}");
    let (ok, txt_ind) = call(
        "codegraph_flow",
        json!({ "mode": "verify", "from": "dyn_entry", "target": "leaf", "include_indirect": true }),
    );
    assert!(ok && txt_ind.contains("UNSAFE"), "indirect: {txt_ind}");

    // invalid mode must return isError=true instead of silently falling back
    for tool in ["codegraph_inspect", "codegraph_flow", "codegraph_analyze"] {
        let (ok, txt) = call(tool, json!({ "mode": "bogus_mode" }));
        assert!(
            !ok && txt.contains("invalid `mode`"),
            "{tool} accepted bogus mode: ok={ok} txt={txt}"
        );
    }

    drop(stdin);
    assert!(child.wait().expect("wait").success());
}

#[test]
fn mcp_invalid_preset_fails_closed() {
    let repo = make_temp_dir("bad_preset");
    let _guard = TempGuard(repo.clone());
    write_file(&repo, "src/lib.rs", "pub fn f() {}\n");

    let out = Command::new(bin())
        .args(["--repo"])
        .arg(&repo)
        .args(["mcp", "--preset", "bogus_preset"])
        .output()
        .expect("run mcp");
    assert!(!out.status.success(), "expected non-zero exit");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("invalid MCP preset"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn cli_repo_subdirectory_works_across_read_subcommands() {
    let repo = build_demo_repo("subdir");
    let _guard = TempGuard(repo.clone());

    let idx = Command::new(bin())
        .args(["--repo"])
        .arg(&repo)
        .arg("index")
        .output()
        .expect("index");
    assert!(idx.status.success());

    let sub = repo.join("src");
    let subcommands: &[&[&str]] = &[
        &["stats"],
        &["search", "leaf"],
        &["outline", "src/lib.rs"],
        &["context", "leaf"],
        &["brief", "leaf"],
        &["callers", "leaf"],
        &["callees", "hop_a"],
        &["path", "hop_a", "hop_c"],
        &["cycles"],
        &["cut", "hop_a", "hop_c"],
        &["overview"],
        &["verify", "--from", "hop_a", "--target", "hop_c"],
        &["resolutions"],
        &["topology", "homology"],
        &["evidence", "--action", "summary"],
    ];
    for args in subcommands {
        let out = Command::new(bin())
            .args(["--repo"])
            .arg(&sub)
            .args(*args)
            .output()
            .expect("run subcmd");
        assert!(
            out.status.success(),
            "--repo src/ {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(
        !sub.join(".codegraphen").exists(),
        "must not create nested src/.codegraphen"
    );
}

#[test]
fn config_toml_validation_fail_closed_and_lenient_warning() {
    let repo = make_temp_dir("cfg_val");
    let _guard = TempGuard(repo.clone());
    write_file(&repo, "src/lib.rs", "pub fn f() {}\n");

    let bad_toml = "\
[broken = toml ===
[unknown_sec]
foo = 1
[sync]
auto_discover = maybe
[[invariants]]
kind = \"weird\"
max_depth = 0
";
    write_file(&repo, ".codegraphen.toml", bad_toml);

    // RepoConfig::load never panics, preserves defaults, and reports warnings.
    let cfg = RepoConfig::load(&repo, &[]);
    assert!(cfg.spec_extensions.iter().any(|e| e == "md"));
    assert!(
        cfg.warnings.len() >= 4,
        "expected multiple warnings, got: {:?}",
        cfg.warnings
    );

    // Strict sync fails closed on malformed .codegraphen.toml.
    let strict = Command::new(bin())
        .args(["--repo"])
        .arg(&repo)
        .arg("sync")
        .output()
        .expect("strict sync");
    assert!(!strict.status.success(), "strict sync must fail");
    let stderr = String::from_utf8_lossy(&strict.stderr);
    assert!(stderr.contains("invalid .codegraphen.toml"), "{stderr}");

    // Lenient sync succeeds and surfaces .codegraphen.toml warnings without counting as skipped file.
    let lenient = Command::new(bin())
        .args(["--repo"])
        .arg(&repo)
        .args(["--json", "sync", "--lenient"])
        .output()
        .expect("lenient sync");
    assert!(
        lenient.status.success(),
        "lenient sync failed: {}",
        String::from_utf8_lossy(&lenient.stderr)
    );
    let report: Value = serde_json::from_slice(&lenient.stdout).expect("json");
    assert_eq!(report["files_skipped"], 0);
    let warns = report["parse_warnings"].as_array().expect("parse_warnings");
    assert!(
        warns.iter().any(|w| w["rel_path"] == ".codegraphen.toml"),
        "expected .codegraphen.toml warning in report: {warns:?}"
    );

    // Audit also fails closed when .codegraphen.toml is invalid.
    let db_path = repo.join(".codegraphen/index.db");
    let q = CodeGraphQuery::open_read_only(&db_path).expect("open db");
    let audit_err = q.audit_with_repo(Some(&repo), false).unwrap_err();
    assert!(
        audit_err.to_string().contains("invalid .codegraphen.toml"),
        "unexpected audit error: {audit_err}"
    );
}

#[test]
fn cli_memory_db_rejected_consistently_across_read_commands() {
    for args in [
        &["--db", ":memory:", "stats"][..],
        &["--db", ":memory:", "search", "foo"][..],
        &["--db", ":memory:", "topology", "homology"][..],
    ] {
        let out = Command::new(bin()).args(args).output().expect("run cli");
        assert!(!out.status.success(), "expected failure for {args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("index database not found"),
            "unexpected stderr for {args:?}: {stderr}"
        );
    }
}

#[test]
fn sync_and_index_reject_conflicting_repo_flag_and_positional() {
    let dir_a = make_temp_dir("conflict_a");
    let dir_b = make_temp_dir("conflict_b");
    let _ga = TempGuard(dir_a.clone());
    let _gb = TempGuard(dir_b.clone());
    write_file(&dir_a, "src/lib.rs", "pub fn a() {}\n");
    write_file(&dir_b, "src/lib.rs", "pub fn b() {}\n");

    for sub in ["sync", "index"] {
        let out = Command::new(bin())
            .args([sub, "--repo"])
            .arg(&dir_a)
            .arg(&dir_b)
            .output()
            .expect("run conflict cmd");
        assert!(
            !out.status.success(),
            "{sub} must reject both --repo and positional"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("cannot pass both `--repo` and a positional REPO path"),
            "unexpected stderr for {sub}: {stderr}"
        );
    }
}

#[test]
fn mcp_full_rejects_resolve_sync_while_core_allows_it() {
    let repo = make_temp_dir("resolve_sync_preset");
    let _guard = TempGuard(repo.clone());
    write_file(&repo, "src/lib.rs", "pub fn f() {}\n");

    let run_resolve_sync = |preset: &str| -> (bool, String) {
        let mut child = Command::new(bin())
            .args(["--repo"])
            .arg(&repo)
            .args(["mcp", "--preset", preset])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn mcp");
        let mut stdin = child.stdin.take().expect("stdin");
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "codegraph_resolve", "arguments": { "action": "sync" } }
        });
        writeln!(stdin, "{req}").expect("write");
        stdin.flush().expect("flush");
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read");
        drop(stdin);
        assert!(child.wait().expect("wait").success());
        let resp: Value = serde_json::from_str(&line).expect("json");
        let is_err = resp["result"]["isError"].as_bool().unwrap_or(true);
        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        (!is_err, text)
    };

    let (full_ok, full_txt) = run_resolve_sync("full");
    assert!(
        !full_ok && full_txt.contains("invalid `action`"),
        "full preset must reject resolve(sync): ok={full_ok} txt={full_txt}"
    );
    let (core_ok, core_txt) = run_resolve_sync("core");
    assert!(
        core_ok && core_txt.contains("files:"),
        "core preset must allow resolve(sync): ok={core_ok} txt={core_txt}"
    );
}

#[test]
fn config_toml_rejects_missing_selectors_non_arrays_and_unclosed_arrays() {
    let repo = make_temp_dir("cfg_codex");
    let _guard = TempGuard(repo.clone());

    // 1. Invariant missing required selectors (default forbidden & always_before)
    write_file(
        &repo,
        ".codegraphen.toml",
        "[[invariants]]\nid = \"f1\"\nfrom = \"a\"\n[[invariants]]\nid = \"g1\"\nkind = \"always_before\"\nfrom = \"a\"\nto = \"b\"\n",
    );
    let err = RepoConfig::load_strict(&repo, &[]).unwrap_err().to_string();
    assert!(err.contains("forbidden rule missing `to`"), "{err}");
    assert!(err.contains("always_before rule missing `guard`"), "{err}");

    // 2. Non-array values for array-typed configuration keys
    write_file(
        &repo,
        ".codegraphen.toml",
        "spec_extensions = \"md\"\n[spec]\nextensions = \"txt\"\n[federation]\nlinked_repos = \"../other\"\n",
    );
    let err = RepoConfig::load_strict(&repo, &[]).unwrap_err().to_string();
    assert!(
        err.contains("invalid array") && err.contains("spec_extensions"),
        "{err}"
    );
    assert!(err.contains("[spec].extensions"), "{err}");
    assert!(err.contains("[federation].linked_repos"), "{err}");

    // 3. Unclosed array followed immediately by a valid section header
    write_file(
        &repo,
        ".codegraphen.toml",
        "[spec]\nextensions = [\n[sync]\nauto_discover = true\n",
    );
    let err = RepoConfig::load_strict(&repo, &[]).unwrap_err().to_string();
    assert!(err.contains("unclosed array"), "{err}");
}

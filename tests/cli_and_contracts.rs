//! End-to-end CLI binary tests and MCP JSON-RPC schema contract tests for `codegraphen`.

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_codegraphen")
}

fn make_temp_repo() -> PathBuf {
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("codegraphen_cli_e2e_{pid}_{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).expect("create src");
    fs::create_dir_all(dir.join("docs")).expect("create docs");

    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"cli_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write Cargo.toml");
    fs::write(
        dir.join(".codegraphen.toml"),
        "spec_extensions = [\"md\"]\n\n[[invariants]]\nid = \"no_leak\"\nkind = \"forbidden\"\nfrom = \"entry\"\nto = \"secret_sink\"\nseverity = \"high\"\n",
    )
    .expect("write .codegraphen.toml");
    fs::write(
        dir.join("docs/spec.md"),
        "# CLI Demo\n\nEntry `entry` calls `helper` and avoids `secret_sink`.\n",
    )
    .expect("write spec.md");
    fs::write(
        dir.join("src/lib.rs"),
        "pub fn entry(x: i32) -> i32 {\n    helper(x) + branch_b(x)\n}\n\
         pub fn helper(x: i32) -> i32 {\n    leaf(x)\n}\n\
         pub fn branch_b(x: i32) -> i32 {\n    leaf(x) + 1\n}\n\
         pub fn leaf(x: i32) -> i32 {\n    x * 2\n}\n\
         pub fn secret_sink(x: i32) -> i32 {\n    x - 1\n}\n\
         pub fn cycle_a(x: i32) -> i32 {\n    if x > 0 { cycle_b(x - 1) } else { 0 }\n}\n\
         pub fn cycle_b(x: i32) -> i32 {\n    cycle_a(x)\n}\n\
         pub fn uncovered_fn() -> i32 { 7 }\n\
         #[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn tests_entry() { assert_eq!(entry(2), 9); }\n}\n",
    )
    .expect("write lib.rs");

    // Initialize git repo for diff-impact / scenario / topology cochange.
    run_git(&dir, &["init", "-q"]);
    run_git(&dir, &["config", "user.email", "qa@example.com"]);
    run_git(&dir, &["config", "user.name", "QA Bot"]);
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-q", "-m", "init"]);

    fs::write(
        dir.join("docs/notes.md"),
        "# Notes\n\nSecond commit for cochange.\n",
    )
    .expect("write notes.md");
    let lib_rs = fs::read_to_string(dir.join("src/lib.rs")).expect("read lib.rs");
    fs::write(
        dir.join("src/lib.rs"),
        format!("{lib_rs}\npub fn extra() -> i32 {{ helper(1) }}\n"),
    )
    .expect("update lib.rs");
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-q", "-m", "add extra"]);

    dir
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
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

fn run_cli(repo: &Path, args: &[&str]) -> String {
    let out = Command::new(bin())
        .arg("--repo")
        .arg(repo)
        .args(args)
        .output()
        .expect("run codegraphen");
    assert!(
        out.status.success(),
        "codegraphen {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

struct TempGuard(PathBuf);
impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn cli_exercises_all_subcommands_end_to_end() {
    let repo = make_temp_repo();
    let _guard = TempGuard(repo.clone());

    // index & sync (both text and json)
    let _ = run_cli(&repo, &["index", "--lenient"]);
    let sync_json = run_cli(&repo, &["--json", "sync"]);
    let _: Value = serde_json::from_str(&sync_json).expect("sync json");

    // core query commands
    assert!(run_cli(
        &repo,
        &["search", "helper", "--kind", "function", "--show-ids"]
    )
    .contains("helper"));
    assert!(run_cli(&repo, &["--json", "outline", "src/lib.rs", "--signatures"]).contains("entry"));
    assert!(run_cli(
        &repo,
        &["context", "helper", "--signatures", "--include-tests"]
    )
    .contains("helper"));
    assert!(run_cli(
        &repo,
        &["brief", "helper", "--depth", "2", "--include-tests"]
    )
    .contains("helper"));
    assert!(run_cli(
        &repo,
        &["callers", "leaf", "--depth", "3", "--include-tests"]
    )
    .contains("helper"));
    assert!(run_cli(
        &repo,
        &["callees", "entry", "--depth", "3", "--include-unresolved"]
    )
    .contains("leaf"));
    assert!(run_cli(&repo, &["path", "entry", "leaf", "--include-indirect"]).contains("leaf"));
    assert!(run_cli(&repo, &["cut", "entry", "leaf", "--include-indirect"]).contains("helper"));
    assert!(run_cli(&repo, &["cycles"]).contains("cycle_"));
    assert!(run_cli(&repo, &["--json", "stats"]).contains("defined_cells"));

    // impact / diff-impact / overview
    let _ = run_cli(
        &repo,
        &[
            "impact",
            "leaf",
            "--path",
            "lib.rs",
            "--summary",
            "--tests-minimal",
        ],
    );
    let _ = run_cli(
        &repo,
        &["diff-impact", "--commit", "HEAD", "--summary", "--topology"],
    );
    let _ = run_cli(&repo, &["overview", "--mode", "mdl", "--budget", "10"]);
    let _ = run_cli(&repo, &["overview", "--level", "files", "--signatures"]);

    // resolve / resolutions / unresolve
    let _ = run_cli(
        &repo,
        &[
            "resolve",
            "--from",
            "entry",
            "--target",
            "secret_sink",
            "--notes",
            "qa",
        ],
    );
    let res_list = run_cli(&repo, &["--json", "resolutions"]);
    assert!(res_list.contains("secret_sink"));
    let _ = run_cli(
        &repo,
        &["unresolve", "--from", "entry", "--target", "secret_sink"],
    );

    // verify / audit / scenario
    let _ = run_cli(
        &repo,
        &[
            "--json",
            "verify",
            "--from",
            "entry",
            "--target",
            "secret_sink",
        ],
    );
    let _ = run_cli(
        &repo,
        &[
            "verify", "--from", "entry", "--before", "helper", "--target", "leaf",
        ],
    );
    let _ = run_cli(&repo, &["--json", "audit", "--check-test-coverage"]);
    let _ = run_cli(
        &repo,
        &["scenario", "--mode", "what-if", "--target", "helper"],
    );

    // All 11 topology modes
    for mode in [
        "homology", "hodge", "sheaf", "fca", "mdl", "slice", "zset", "dowker", "egraph",
        "cochange", "dbsp",
    ] {
        let out = if mode == "mdl" || mode == "slice" {
            run_cli(
                &repo,
                &["topology", mode, "--target", "helper", "--limit", "16"],
            )
        } else {
            run_cli(&repo, &["topology", mode, "--limit", "16"])
        };
        assert!(
            !out.trim().is_empty(),
            "topology {mode} returned empty output"
        );
    }

    // evidence ingest (lcov) + summary
    let lcov_path = repo.join("cov.info");
    fs::write(
        &lcov_path,
        "SF:src/lib.rs\nDA:1,5\nDA:2,5\nDA:4,5\nDA:13,0\nend_of_record\n",
    )
    .expect("write lcov");
    let _ = run_cli(
        &repo,
        &[
            "evidence",
            "--action",
            "ingest",
            "--format",
            "lcov",
            "--path",
            lcov_path.to_str().expect("lcov str"),
        ],
    );
    let ev_sum = run_cli(&repo, &["--json", "evidence", "--action", "summary"]);
    assert!(ev_sum.contains("record_count"));

    // hook stdin handler
    let hook_payload = json!({
        "tool_input": { "file_path": repo.join("src/lib.rs") }
    })
    .to_string();
    let mut child = Command::new(bin())
        .args(["hook", "--lenient"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn hook");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(hook_payload.as_bytes())
        .expect("write hook stdin");
    let hook_out = child.wait_with_output().expect("hook output");
    assert!(hook_out.status.success());
    assert!(String::from_utf8_lossy(&hook_out.stdout).contains("{}"));
}

fn mcp_roundtrip(repo: &Path, preset: &str) -> (Vec<Value>, Value, Value, Value) {
    let mut child = Command::new(bin())
        .args([
            "--repo",
            repo.to_str().expect("repo str"),
            "mcp",
            "--preset",
            preset,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn mcp");

    let mut stdin = child.stdin.take().expect("mcp stdin");
    let stdout = child.stdout.take().expect("mcp stdout");
    let mut reader = BufReader::new(stdout);

    let mut send = |line: &str| -> Value {
        writeln!(stdin, "{line}").expect("write mcp line");
        stdin.flush().expect("flush mcp");
        let mut resp = String::new();
        reader.read_line(&mut resp).expect("read mcp line");
        serde_json::from_str(&resp).expect("parse mcp json")
    };

    let _init = send(
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05" }
        })
        .to_string(),
    );
    let list_resp = send(
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        })
        .to_string(),
    );
    let tools = list_resp["result"]["tools"]
        .as_array()
        .expect("tools array")
        .clone();

    let call_read = send(
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "codegraph_impact", "arguments": { "target": "leaf" } }
        })
        .to_string(),
    );
    let call_list = send(
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "codegraph_resolve", "arguments": { "action": "list" } }
        })
        .to_string(),
    );
    let bad_json = send("{not valid json");

    drop(stdin);
    let _ = child.wait().expect("wait mcp");
    (tools, call_read, call_list, bad_json)
}

#[test]
fn mcp_presets_honor_exact_tool_counts_and_schemas() {
    let repo = make_temp_repo();
    let _guard = TempGuard(repo.clone());
    let _ = run_cli(&repo, &["index"]);

    let (full_tools, full_read, full_list, full_bad) = mcp_roundtrip(&repo, "full");
    assert_eq!(
        full_tools.len(),
        20,
        "full preset must expose exactly 20 tools"
    );
    for tool in &full_tools {
        assert!(tool["name"].is_string());
        assert!(tool["description"].is_string());
        assert_eq!(tool["inputSchema"]["type"], "object");
    }
    assert!(full_read.get("result").is_some());
    assert!(full_list.get("result").is_some());
    assert_eq!(full_bad["error"]["code"], -32700);

    let (core_tools, core_read, core_list, core_bad) = mcp_roundtrip(&repo, "core");
    assert_eq!(
        core_tools.len(),
        6,
        "core preset must expose exactly 6 tools"
    );
    let names: Vec<&str> = core_tools
        .iter()
        .map(|t| t["name"].as_str().expect("name"))
        .collect();
    assert_eq!(
        names,
        vec![
            "codegraph_inspect",
            "codegraph_impact",
            "codegraph_flow",
            "codegraph_diff_impact",
            "codegraph_analyze",
            "codegraph_resolve",
        ]
    );
    for tool in &core_tools {
        assert_eq!(tool["inputSchema"]["type"], "object");
    }
    assert!(core_read.get("result").is_some());
    assert!(core_list.get("result").is_some());
    assert_eq!(core_bad["error"]["code"], -32700);
}

//! Integration tests for git worktree isolation, WAL-safe DB seeding,
//! MCP dynamic worktree routing, CLI root auto-discovery, and `codegraphen hook`.

use codegraphen::{
    sync_repository, AnalyzerRegistry, CodeGraphDb, CodeGraphQuery, EXTRACTOR_VERSION,
};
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
    let dir = std::env::temp_dir().join(format!("codegraphen_wt_{tag}_{nanos}"));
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

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        status.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&status.stderr)
    );
}

fn setup_repo_with_worktree(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let base = temp_dir(tag);
    let main = base.join("main");
    let wt = base.join("wt");
    fs::create_dir_all(&main).expect("create main");

    git(&main, &["init", "-b", "main"]);
    write(&main, "src/a.rs", "pub fn alpha() { beta(); }\n");
    write(&main, "src/b.rs", "pub fn beta() {}\n");
    write(&main, "src/c.rs", "pub fn gamma() {}\n");
    git(&main, &["add", "."]);
    git(
        &main,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "init",
        ],
    );
    git(
        &main,
        &["worktree", "add", "-b", "feat", wt.to_str().unwrap()],
    );
    (base, main, wt)
}

#[test]
fn worktree_seeds_from_live_main_wal_db_and_isolates_edits() {
    let (base, main, wt) = setup_repo_with_worktree("seed");
    let main_db = main.join(".codegraphen/index.db");
    let wt_db = wt.join(".codegraphen/index.db");
    let registry = AnalyzerRegistry::with_defaults();

    let first = sync_repository(&main, &main_db, &registry).expect("index main");
    assert_eq!(first.files_added, 3);
    assert!(!first.seeded_from_main);

    // Keep live WAL connections open on main while seeding the new worktree.
    let _live_db = CodeGraphDb::open(&main_db).expect("open live main db");
    let _live_q = CodeGraphQuery::open(&main_db).expect("open live main query");

    // Edit only 1 of 3 files in the worktree.
    write(
        &wt,
        "src/b.rs",
        "pub fn beta_v2() {}\npub fn beta_extra() {}\n",
    );

    let wt_report = sync_repository(&wt, &wt_db, &registry).expect("sync worktree");
    assert!(
        wt_report.seeded_from_main,
        "expected worktree DB to seed from main"
    );
    assert_eq!(wt_report.files_added, 0);
    assert_eq!(wt_report.files_modified, 1);
    assert_eq!(wt_report.files_unchanged, 2);
    assert!(wt.join(".codegraphen/.gitignore").exists());

    // main remains isolated with the original symbol.
    let main_q = CodeGraphQuery::open(&main_db).expect("query main");
    assert!(main_q.context("beta", false, false).is_ok());
    assert!(main_q.context("beta_v2", false, false).is_err());

    // worktree sees the updated symbol.
    let wt_q = CodeGraphQuery::open(&wt_db).expect("query wt");
    assert!(wt_q.context("beta_v2", false, false).is_ok());
    assert!(wt_q.context("beta_extra", false, false).is_ok());

    let _ = fs::remove_dir_all(base);
}

#[test]
fn mcp_routes_queries_dynamically_between_main_and_worktree() {
    let (base, main, wt) = setup_repo_with_worktree("mcp");
    write(&wt, "src/b.rs", "pub fn wt_only_fn() {}\n");

    let bin = env!("CARGO_BIN_EXE_codegraphen");
    let mut child = Command::new(bin)
        .args(["--repo"])
        .arg(&main)
        .args(["mcp", "--auto-sync", "--lenient"])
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

    // 1. Default query targets main.
    let main_search = call(1, "codegraph_search", json!({ "pattern": "beta" }));
    assert_eq!(main_search["result"]["isError"], false);
    assert!(main_search["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("beta"));

    // 2. Query targeting a subdirectory inside the worktree seeds & syncs wt/.codegraphen/index.db.
    let wt_search = call(
        2,
        "codegraph_search",
        json!({ "repo": wt.join("src"), "pattern": "wt_only_fn" }),
    );
    assert_eq!(wt_search["result"]["isError"], false);
    assert!(wt_search["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("wt_only_fn"));
    assert!(wt.join(".codegraphen/index.db").exists());

    // 3. Re-querying main still sees main's DB without contamination.
    let main_again = call(3, "codegraph_search", json!({ "pattern": "wt_only_fn" }));
    assert_eq!(main_again["result"]["isError"], false);
    assert_eq!(
        main_again["result"]["content"][0]["text"].as_str().unwrap(),
        "no matches"
    );

    drop(stdin);
    let _ = child.wait();
    let _ = fs::remove_dir_all(base);
}

#[test]
fn cli_auto_discovers_worktree_root_and_hook_syncs_edited_worktree() {
    let (base, main, wt) = setup_repo_with_worktree("cli_hook");
    let bin = env!("CARGO_BIN_EXE_codegraphen");

    // Seed main first.
    let idx_main = Command::new(bin)
        .args(["index"])
        .arg(&main)
        .output()
        .expect("index main");
    assert!(idx_main.status.success());

    // Edit a file inside wt and invoke `codegraphen hook --lenient` from main CWD.
    let new_file = wt.join("src/hook_added.rs");
    write(&wt, "src/hook_added.rs", "pub fn from_hook() {}\n");
    let payload = json!({
        "hookEventName": "PostToolUse",
        "cwd": main,
        "toolCall": {
            "id": "t1",
            "name": "write_file",
            "args": { "Path": new_file }
        }
    });
    let mut hook_child = Command::new(bin)
        .current_dir(&main)
        .args(["hook", "--lenient"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn hook");
    writeln!(hook_child.stdin.take().unwrap(), "{payload}").expect("write hook stdin");
    let hook_out = hook_child.wait_with_output().expect("wait hook");
    assert!(hook_out.status.success());
    assert_eq!(String::from_utf8_lossy(&hook_out.stdout).trim(), "{}");
    assert!(wt.join(".codegraphen/index.db").exists());

    // Main DB was not polluted.
    let main_q = CodeGraphQuery::open(&main.join(".codegraphen/index.db")).expect("open main");
    assert!(main_q.context("from_hook", false, false).is_err());

    // Running CLI from a nested subdirectory of wt auto-discovers wt/.codegraphen/index.db.
    let search_wt = Command::new(bin)
        .current_dir(wt.join("src"))
        .args(["search", "from_hook"])
        .output()
        .expect("search from wt/src");
    assert!(search_wt.status.success());
    assert!(String::from_utf8_lossy(&search_wt.stdout).contains("from_hook"));

    // SessionStart hook with cwd = wt succeeds and prints `{}`.
    let start_payload = json!({ "hookEventName": "SessionStart", "cwd": wt });
    let mut start_child = Command::new(bin)
        .current_dir(&main)
        .args(["hook", "--lenient"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn session start hook");
    writeln!(start_child.stdin.take().unwrap(), "{start_payload}").expect("write start stdin");
    let start_out = start_child.wait_with_output().expect("wait start");
    assert!(start_out.status.success());
    assert_eq!(String::from_utf8_lossy(&start_out.stdout).trim(), "{}");

    let _ = fs::remove_dir_all(base);
}

#[test]
fn global_mcp_and_hook_stay_lazy_and_safe_outside_git_repos() {
    let base = temp_dir("nongit_global");
    let outside = base.join("outside");
    let repo = base.join("repo");
    fs::create_dir_all(&outside).expect("create outside");
    fs::create_dir_all(&repo).expect("create repo");
    write(&repo, "src/lib.rs", "pub fn hello_global() {}\n");
    let outside_file = outside.join("notes.md");
    fs::write(&outside_file, "hello\n").expect("write outside file");

    let bin = env!("CARGO_BIN_EXE_codegraphen");

    // 1. Hook on a file outside any git repo is a silent no-op and creates no .codegraphen/.
    let hook_payload = json!({
        "hookEventName": "PostToolUse",
        "cwd": outside,
        "toolCall": { "id": "t1", "name": "write_file", "args": { "Path": outside_file } }
    });
    let mut hook_child = Command::new(bin)
        .current_dir(&outside)
        .args(["hook", "--lenient"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn hook");
    writeln!(hook_child.stdin.take().unwrap(), "{hook_payload}").expect("write hook stdin");
    let hook_out = hook_child.wait_with_output().expect("wait hook");
    assert!(hook_out.status.success());
    assert_eq!(String::from_utf8_lossy(&hook_out.stdout).trim(), "{}");
    assert!(!outside.join(".codegraphen").exists());

    // 2. Global MCP launched outside any git repo does not create .codegraphen/ on startup,
    //    asks for `repo` when omitted, and succeeds when `repo` is provided.
    let mut mcp_child = Command::new(bin)
        .current_dir(&outside)
        .args(["mcp", "--auto-sync", "--lenient"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn global mcp");
    let mut stdin = mcp_child.stdin.take().unwrap();
    let mut stdout = BufReader::new(mcp_child.stdout.take().unwrap());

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

    let missing_repo = call(1, "codegraph_stats", json!({}));
    assert_eq!(missing_repo["result"]["isError"], true);
    assert!(missing_repo["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("missing `repo`"));
    assert!(!outside.join(".codegraphen").exists());

    let with_repo = call(
        2,
        "codegraph_search",
        json!({ "repo": repo, "pattern": "hello_global" }),
    );
    assert_eq!(with_repo["result"]["isError"], false);
    assert!(with_repo["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("hello_global"));
    assert!(!outside.join(".codegraphen").exists());

    drop(stdin);
    let _ = mcp_child.wait();
    let _ = fs::remove_dir_all(base);
}

#[test]
fn worktree_skips_seeding_when_main_db_extractor_version_is_stale_or_missing() {
    let (base, main, wt) = setup_repo_with_worktree("stale_seed");
    let main_db = main.join(".codegraphen/index.db");
    let wt_db = wt.join(".codegraphen/index.db");
    let registry = AnalyzerRegistry::with_defaults();

    sync_repository(&main, &main_db, &registry).expect("index main");

    // Stale extractor_version on main DB -> skip seeding.
    {
        let conn = rusqlite::Connection::open(&main_db).expect("open main db raw");
        conn.execute(
            "UPDATE hg_meta SET value = '1' WHERE key = 'extractor_version'",
            [],
        )
        .expect("set stale version");
    }

    let report = sync_repository(&wt, &wt_db, &registry).expect("sync worktree");
    assert!(
        !report.seeded_from_main,
        "stale main DB should not be seeded into worktree"
    );
    assert_eq!(report.files_added, 3);
    assert_eq!(
        CodeGraphDb::open(&wt_db)
            .expect("open wt db")
            .load_extractor_version()
            .expect("load wt version"),
        Some(EXTRACTOR_VERSION.to_owned())
    );

    // Missing extractor_version on main DB -> skip seeding too.
    let wt2 = base.join("wt2");
    git(
        &main,
        &["worktree", "add", "-b", "feat2", wt2.to_str().unwrap()],
    );
    {
        let conn = rusqlite::Connection::open(&main_db).expect("open main db raw");
        conn.execute("DELETE FROM hg_meta WHERE key = 'extractor_version'", [])
            .expect("delete version");
    }
    let wt2_db = wt2.join(".codegraphen/index.db");
    let report2 = sync_repository(&wt2, &wt2_db, &registry).expect("sync worktree 2");
    assert!(
        !report2.seeded_from_main,
        "main DB without extractor_version should not be seeded into worktree"
    );
    assert_eq!(report2.files_added, 3);
    assert_eq!(
        CodeGraphDb::open(&wt2_db)
            .expect("open wt2 db")
            .load_extractor_version()
            .expect("load wt2 version"),
        Some(EXTRACTOR_VERSION.to_owned())
    );

    let _ = fs::remove_dir_all(base);
}

//! End-to-end integration tests for read-only sandbox/filesystem DB access,
//! SQLite `file:` URI support, fail-closed `-wal` checks, and write-command safety.

use codegraphen::{CodeGraphDb, CodeGraphQuery};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "codegraphen_ro_{tag}_{}_{nanos}_{seq}",
        std::process::id()
    ));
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

fn run_cg(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codegraphen"))
        .args(args)
        .output()
        .expect("spawn codegraphen")
}

fn run_cg_in_dir(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codegraphen"))
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("spawn codegraphen")
}

fn setup_sample_repo(root: &Path) {
    write_file(
        root,
        "Cargo.toml",
        "[package]\nname = \"ro_sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        root,
        "src/lib.rs",
        r#"pub mod service;
pub mod storage;

pub fn entrypoint(x: i32) -> i32 {
    service::process(x)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoke_entrypoint() {
        assert_eq!(entrypoint(1), 2);
    }
}
"#,
    );
    write_file(
        root,
        "src/service.rs",
        r#"use crate::storage;

pub fn process(x: i32) -> i32 {
    storage::persist(x + 1)
}
"#,
    );
    write_file(
        root,
        "src/storage.rs",
        r#"pub fn persist(val: i32) -> i32 {
    val
}
"#,
    );
}

#[cfg(unix)]
fn dir_denies_writes(dir: &Path) -> bool {
    let probe = dir.join(".ro_probe_check");
    match fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            false
        }
        Err(_) => true,
    }
}

#[cfg(unix)]
struct ReadOnlyGuard {
    root: PathBuf,
    locked_dirs: Vec<PathBuf>,
    locked_files: Vec<PathBuf>,
}

#[cfg(unix)]
impl ReadOnlyGuard {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            locked_dirs: Vec::new(),
            locked_files: Vec::new(),
        }
    }

    fn lock_file(&mut self, path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        if path.exists() {
            fs::set_permissions(path, fs::Permissions::from_mode(0o444)).expect("chmod 444 file");
            self.locked_files.push(path.to_path_buf());
        }
    }

    fn lock_dir(&mut self, path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        if path.exists() {
            fs::set_permissions(path, fs::Permissions::from_mode(0o555)).expect("chmod 555 dir");
            self.locked_dirs.push(path.to_path_buf());
        }
    }

    fn restore_permissions(&self) {
        use std::os::unix::fs::PermissionsExt;
        for dir in self.locked_dirs.iter().rev() {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
        }
        for file in self.locked_files.iter().rev() {
            let _ = fs::set_permissions(file, fs::Permissions::from_mode(0o644));
        }
    }
}

#[cfg(unix)]
impl Drop for ReadOnlyGuard {
    fn drop(&mut self) {
        self.restore_permissions();
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
#[test]
fn readonly_dir_and_db_allows_all_readonly_cli_and_mcp_commands() {
    let dir = temp_dir("all_ro_cmds");
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    let mut guard = ReadOnlyGuard::new(dir.clone());
    setup_sample_repo(&repo);

    let repo_str = repo.to_str().expect("utf8 repo");
    let sync_out = run_cg(&["sync", repo_str]);
    assert!(
        sync_out.status.success(),
        "initial sync failed: {}",
        String::from_utf8_lossy(&sync_out.stderr)
    );

    // Sync must leave the DB cleanly checkpointed (no non-empty -wal sidecar).
    let cg_dir = repo.join(".codegraphen");
    let db_file = cg_dir.join("index.db");
    let wal_file = cg_dir.join("index.db-wal");
    assert!(db_file.is_file(), "index.db must exist after sync");
    if let Ok(meta) = fs::metadata(&wal_file) {
        assert_eq!(meta.len(), 0, "sync must truncate -wal to 0 bytes");
    }

    // Lock `.codegraphen/index.db` (0444) and `.codegraphen/` (0555).
    guard.lock_file(&db_file);
    guard.lock_dir(&cg_dir);

    let cases: &[(&str, &[&str])] = &[
        ("stats", &["--repo", repo_str, "stats"]),
        ("overview", &["--repo", repo_str, "overview"]),
        ("search", &["--repo", repo_str, "search", "process"]),
        ("outline", &["--repo", repo_str, "outline", "src/lib.rs"]),
        ("context", &["--repo", repo_str, "context", "process"]),
        ("brief", &["--repo", repo_str, "brief", "process"]),
        ("callers", &["--repo", repo_str, "callers", "persist"]),
        ("callees", &["--repo", repo_str, "callees", "entrypoint"]),
        (
            "path",
            &["--repo", repo_str, "path", "entrypoint", "persist"],
        ),
        (
            "impact --summary",
            &["--repo", repo_str, "impact", "persist", "--summary"],
        ),
        ("cycles", &["--repo", repo_str, "cycles"]),
        ("audit", &["--repo", repo_str, "audit"]),
        (
            "topology curvature",
            &["--repo", repo_str, "topology", "curvature"],
        ),
        (
            "topology tropical",
            &["--repo", repo_str, "topology", "tropical"],
        ),
        (
            "verify",
            &[
                "--repo",
                repo_str,
                "verify",
                "--from",
                "entrypoint",
                "--target",
                "persist",
            ],
        ),
        ("cut", &["--repo", repo_str, "cut", "entrypoint", "persist"]),
        (
            "diff-impact",
            &["--repo", repo_str, "diff-impact", "--targets", "persist"],
        ),
        ("resolutions", &["--repo", repo_str, "resolutions"]),
        (
            "evidence summary",
            &["--repo", repo_str, "evidence", "--action", "summary"],
        ),
    ];

    for (label, args) in cases {
        let out = run_cg(args);
        assert!(
            out.status.success(),
            "read-only command `{label}` failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    // Verify library API read-only open and automatic read-only fallback.
    let ro_db = CodeGraphDb::open_read_only(&db_file).expect("CodeGraphDb::open_read_only");
    assert!(ro_db.is_read_only());
    let db = CodeGraphDb::open(&db_file).expect("CodeGraphDb::open auto fallback");
    let query = CodeGraphQuery::open(&db_file).expect("CodeGraphQuery::open auto fallback");
    if dir_denies_writes(&cg_dir) {
        assert!(db.is_read_only());
        assert!(query.is_read_only());
    }
    assert!(query.stats().expect("stats").files >= 3);

    // Verify MCP stdio read-only queries work transparently on the locked directory,
    // while write tools fail cleanly with `isError: true`.
    let mut child = Command::new(env!("CARGO_BIN_EXE_codegraphen"))
        .args(["--repo", repo_str, "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn mcp");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    let mut rpc = |req: Value| -> Value {
        writeln!(stdin, "{req}").expect("write rpc");
        stdin.flush().expect("flush rpc");
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read rpc");
        serde_json::from_str(&line).expect("parse rpc")
    };

    let init = rpc(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    assert_eq!(init["result"]["serverInfo"]["name"], "codegraphen");

    for (id, tool, args) in [
        (2, "codegraph_stats", json!({})),
        (3, "codegraph_callers", json!({"target": "persist"})),
        (4, "codegraph_cycles", json!({})),
        (
            5,
            "codegraph_verify",
            json!({"from": "entrypoint", "target": "persist"}),
        ),
        (6, "codegraph_audit", json!({})),
        (7, "codegraph_resolve", json!({"action": "list"})),
        (8, "codegraph_evidence", json!({"action": "summary"})),
    ] {
        let resp = rpc(json!({
            "jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":tool,"arguments":args}
        }));
        assert_eq!(
            resp["result"]["isError"], false,
            "MCP read-only tool `{tool}` failed: {resp}"
        );
    }

    if dir_denies_writes(&cg_dir) {
        let write_resp = rpc(json!({
            "jsonrpc":"2.0","id":9,"method":"tools/call",
            "params":{"name":"codegraph_resolve","arguments":{"action":"accept","from":"entrypoint","target":"persist"}}
        }));
        assert_eq!(
            write_resp["result"]["isError"], true,
            "MCP write tool must fail on read-only DB: {write_resp}"
        );
    }

    drop(stdin);
    let status = child.wait().expect("wait mcp");
    assert!(status.success());
}

#[test]
fn explicit_sqlite_file_uris_work_for_gate_and_query_commands() {
    let dir = temp_dir("file_uris");
    let _guard = TempDirGuard(dir.clone());
    // Include a space in the directory path to exercise percent-decoding/encoding.
    let repo = dir.join("my repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    setup_sample_repo(&repo);

    let repo_str = repo.to_str().expect("utf8 repo");
    let sync_out = run_cg(&["sync", repo_str]);
    assert!(
        sync_out.status.success(),
        "sync failed: {}",
        String::from_utf8_lossy(&sync_out.stderr)
    );

    let db_path = repo.join(".codegraphen/index.db");
    let encoded_abs = db_path.to_str().expect("utf8 db").replace(' ', "%20");
    let uri_mode_ro = format!("file:{encoded_abs}?mode=ro");
    let uri_immutable = format!("file:{encoded_abs}?immutable=1");
    let uri_triple_slash = format!("file://{encoded_abs}?mode=ro");

    for uri in [&uri_mode_ro, &uri_immutable, &uri_triple_slash] {
        for (label, args) in [
            ("cycles", vec!["--db", uri.as_str(), "cycles"]),
            ("audit", vec!["--db", uri.as_str(), "audit"]),
            (
                "verify",
                vec![
                    "--db",
                    uri.as_str(),
                    "verify",
                    "--from",
                    "entrypoint",
                    "--target",
                    "persist",
                ],
            ),
            ("callers", vec!["--db", uri.as_str(), "callers", "persist"]),
            (
                "impact",
                vec!["--db", uri.as_str(), "impact", "persist", "--summary"],
            ),
            ("stats", vec!["--db", uri.as_str(), "stats"]),
        ] {
            let out = run_cg_in_dir(&dir, &args);
            assert!(
                out.status.success(),
                "URI `{uri}` failed on `{label}`: stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    // Relative URI from inside `.codegraphen/` directory (`file:index.db?immutable=1`).
    let cg_dir = repo.join(".codegraphen");
    for cmd in [
        vec!["--db", "file:index.db?immutable=1", "cycles"],
        vec!["--db", "file:index.db?mode=ro", "audit"],
        vec![
            "--db",
            "file:index.db?immutable=1",
            "verify",
            "--from",
            "entrypoint",
            "--target",
            "persist",
        ],
    ] {
        let out = run_cg_in_dir(&cg_dir, &cmd);
        assert!(
            out.status.success(),
            "relative URI failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Ensure no bogus `file:` directory was ever created in working directories.
    assert!(
        !dir.join("file:").exists() && !cg_dir.join("file:").exists(),
        "must never create literal `file:` directory on disk"
    );

    // Non-existent URI and ephemeral in-memory DBs fail cleanly on CLI gate commands.
    for missing in [
        format!(
            "file:{}/does_not_exist.db?mode=ro",
            dir.to_str().expect("utf8 dir")
        ),
        ":memory:".to_owned(),
        "file::memory:".to_owned(),
    ] {
        let missing_out = run_cg(&["--db", &missing, "cycles"]);
        assert!(!missing_out.status.success());
        let missing_err = String::from_utf8_lossy(&missing_out.stderr);
        assert!(
            missing_err.contains("index database not found"),
            "expected missing DB error for `{missing}`, got: {missing_err}"
        );
    }
}

#[cfg(unix)]
#[test]
fn nonempty_wal_on_readonly_dir_fails_closed_without_serving_stale_data() {
    let dir = temp_dir("wal_fail_closed");
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    let mut guard = ReadOnlyGuard::new(dir.clone());
    setup_sample_repo(&repo);

    let repo_str = repo.to_str().expect("utf8 repo");
    let sync_out = run_cg(&["sync", repo_str]);
    assert!(sync_out.status.success());

    let cg_dir = repo.join(".codegraphen");
    let db_file = cg_dir.join("index.db");
    let wal_file = cg_dir.join("index.db-wal");
    let shm_file = cg_dir.join("index.db-shm");

    // Produce a genuine uncheckpointed WAL file by holding a reader snapshot while
    // committing a write with `wal_autocheckpoint = 0`, then copying db + wal into
    // a separate directory to freeze the exact uncheckpointed state on disk.
    let frozen_repo = dir.join("frozen_repo");
    let frozen_cg = frozen_repo.join(".codegraphen");
    fs::create_dir_all(&frozen_cg).expect("mkdir frozen_cg");
    {
        let reader = rusqlite::Connection::open(&db_file).expect("open reader");
        reader
            .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM hg_meta;")
            .expect("hold read txn");
        let writer = rusqlite::Connection::open(&db_file).expect("open writer");
        writer
            .execute_batch(
                "PRAGMA wal_autocheckpoint = 0;
                 INSERT OR REPLACE INTO hg_meta(key, value) VALUES ('wal_marker', 'fresh');",
            )
            .expect("write wal frame");

        // While the directory is still writable, read-only open MUST succeed and read live WAL.
        let live_db = CodeGraphDb::open_read_only(&db_file).expect("ro open on writable dir");
        assert_eq!(
            live_db
                .space_store()
                .get_meta("wal_marker")
                .expect("get_meta")
                .as_deref(),
            Some("fresh"),
            "writable dir must read live WAL frames instead of using immutable=1"
        );

        let wal_len = fs::metadata(&wal_file).expect("wal exists").len();
        assert!(wal_len > 0, "expected non-empty -wal file");
        fs::copy(&db_file, frozen_cg.join("index.db")).expect("copy db");
        fs::copy(&wal_file, frozen_cg.join("index.db-wal")).expect("copy wal");
        let _ = fs::remove_file(&shm_file);
        drop(writer);
        drop(reader);
    }

    let frozen_db = frozen_cg.join("index.db");
    let frozen_wal = frozen_cg.join("index.db-wal");
    assert!(fs::metadata(&frozen_wal).expect("frozen wal").len() > 0);

    // Also create a symlink pointing to the frozen DB in a separate directory so we verify
    // symlink resolution checks the real target's `-wal` sidecar too.
    let link_dir = dir.join("symlink_dir");
    fs::create_dir_all(&link_dir).expect("mkdir link_dir");
    let symlink_db = link_dir.join("linked.db");
    std::os::unix::fs::symlink(&frozen_db, &symlink_db).expect("symlink db");

    guard.lock_file(&frozen_db);
    guard.lock_file(&frozen_wal);
    guard.lock_dir(&frozen_cg);
    guard.lock_dir(&link_dir);

    let frozen_db_str = frozen_db.to_str().expect("utf8 frozen db");
    let frozen_imm_uri = format!("file:{frozen_db_str}?immutable=1");
    let frozen_dup_imm_uri = format!("file:{frozen_db_str}?immutable=1&immutable=0");
    let frozen_num_imm_uri = format!("file:{frozen_db_str}?immutable=2");
    let symlink_db_str = symlink_db.to_str().expect("utf8 symlink db");
    let symlink_imm_uri = format!("file:{symlink_db_str}?immutable=1");
    let mut cases = vec![
        vec!["--db", &frozen_imm_uri, "stats"],
        vec!["--db", &frozen_dup_imm_uri, "stats"],
        vec!["--db", &frozen_num_imm_uri, "stats"],
        vec!["--db", &symlink_imm_uri, "cycles"],
    ];
    if dir_denies_writes(&frozen_cg) {
        cases.extend([
            vec!["--db", frozen_db_str, "stats"],
            vec!["--db", frozen_db_str, "cycles"],
            vec!["--db", frozen_db_str, "callers", "persist"],
            vec!["--db", symlink_db_str, "stats"],
        ]);
    }
    for args in cases {
        let out = run_cg(&args);
        assert!(
            !out.status.success(),
            "expected fail-closed error for non-empty WAL ({args:?}), but succeeded: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
        assert!(
            stderr.contains("wal") && stderr.contains("checkpoint"),
            "expected actionable WAL checkpoint error for {args:?}, got: {stderr}"
        );
    }
}

#[test]
fn parses_plain_and_uri_db_paths_accurately() {
    use codegraphen::storage_open::parse_db_path;

    let plain = parse_db_path(Path::new("/tmp/repo/.codegraphen/index.db")).expect("plain");
    assert!(!plain.is_uri && !plain.is_memory);
    assert_eq!(
        plain.fs_path,
        PathBuf::from("/tmp/repo/.codegraphen/index.db")
    );

    let rel_uri = parse_db_path(Path::new("file:index.db?immutable=1")).expect("rel uri");
    assert!(rel_uri.is_uri && !rel_uri.is_memory);
    assert_eq!(rel_uri.fs_path, PathBuf::from("index.db"));
    assert!(rel_uri.has_immutable_enabled() && rel_uri.is_read_only_uri());

    let abs_uri =
        parse_db_path(Path::new("file:///tmp/my%20repo/index.db?mode=ro#frag")).expect("abs uri");
    assert!(abs_uri.is_uri && abs_uri.is_read_only_uri());
    assert_eq!(abs_uri.fs_path, PathBuf::from("/tmp/my repo/index.db"));
    assert_eq!(abs_uri.query_param("mode"), Some("ro"));

    let local_uri =
        parse_db_path(Path::new("file://localhost/tmp/a%2Fb.db?mode=ro")).expect("localhost");
    assert_eq!(local_uri.fs_path, PathBuf::from("/tmp/a/b.db"));

    let mem_uri = parse_db_path(Path::new("file::memory:?cache=shared")).expect("memory");
    assert!(mem_uri.is_memory);

    let rw_uri = parse_db_path(Path::new("file:/tmp/index.db?mode=rw")).expect("rw uri");
    assert!(!rw_uri.is_read_only_uri() && rw_uri.disallows_create());

    let mut ro_mem = CodeGraphDb::open_read_only(Path::new(":memory:")).expect("open ro memory");
    assert!(ro_mem.is_read_only());
    assert!(
        ro_mem
            .load_indexed_files()
            .expect("read sidecar table on ro memory")
            .is_empty(),
        "read-only in-memory DB must have sidecar tables initialized"
    );
    assert!(
        ro_mem.save_repo_root("/tmp/should-fail").is_err(),
        "read-only in-memory DB must reject writes via PRAGMA query_only"
    );

    assert!(parse_db_path(Path::new("file://example.com/tmp/index.db")).is_err());
    assert!(parse_db_path(Path::new("file:/tmp/index.db?mode=invalid")).is_err());
    assert!(parse_db_path(Path::new("file:/tmp/index.db?mode=memory&mode=rwc")).is_err());
}

#[test]
fn mcp_starts_cleanly_with_missing_explicit_db_without_auto_sync() {
    let dir = temp_dir("mcp_missing_explicit_db");
    let _guard = TempDirGuard(dir.clone());
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    setup_sample_repo(&repo);
    let missing_db = dir.join("custom.db");

    let mut child = Command::new(env!("CARGO_BIN_EXE_codegraphen"))
        .args([
            "--db",
            missing_db.to_str().expect("utf8 db"),
            "--repo",
            repo.to_str().expect("utf8 repo"),
            "mcp",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn mcp");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    let mut rpc = |req: Value| -> Value {
        writeln!(stdin, "{req}").expect("write rpc");
        stdin.flush().expect("flush rpc");
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read rpc");
        serde_json::from_str(&line).expect("parse rpc")
    };

    let init = rpc(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    assert_eq!(init["result"]["serverInfo"]["name"], "codegraphen");
    assert!(
        !missing_db.exists(),
        "MCP startup must not create an empty DB before sync"
    );

    // Ordinary read reports missing index cleanly without crashing the server.
    let pre_stats = rpc(json!({
        "jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"codegraph_stats","arguments":{}}
    }));
    assert_eq!(pre_stats["result"]["isError"], true);

    // Explicit `codegraph_sync` initializes the custom DB, and reads succeed afterwards.
    let synced = rpc(json!({
        "jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"codegraph_sync","arguments":{}}
    }));
    assert_eq!(synced["result"]["isError"], false);
    assert!(missing_db.is_file());

    let post_stats = rpc(json!({
        "jsonrpc":"2.0","id":4,"method":"tools/call",
        "params":{"name":"codegraph_stats","arguments":{}}
    }));
    assert_eq!(post_stats["result"]["isError"], false);
    assert!(post_stats["result"]["content"][0]["text"]
        .as_str()
        .expect("stats text")
        .contains("files: 3"));

    drop(stdin);
    let status = child.wait().expect("wait mcp");
    assert!(status.success());
}

#[test]
fn mcp_starts_and_upgrades_legacy_explicit_db_via_sync() {
    let dir = temp_dir("mcp_legacy_explicit_db");
    let _guard = TempDirGuard(dir.clone());
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    setup_sample_repo(&repo);

    // Seed a minimal legacy SQLite DB missing Schema v6 and sidecar tables.
    let legacy_db = dir.join("legacy.db");
    {
        let conn = rusqlite::Connection::open(&legacy_db).expect("create legacy db");
        conn.execute_batch("CREATE TABLE graph_cells (id TEXT PRIMARY KEY);")
            .expect("create legacy table");
    }

    let mut child = Command::new(env!("CARGO_BIN_EXE_codegraphen"))
        .args([
            "--db",
            legacy_db.to_str().expect("utf8 legacy db"),
            "--repo",
            repo.to_str().expect("utf8 repo"),
            "mcp",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn mcp");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    let mut rpc = |req: Value| -> Value {
        writeln!(stdin, "{req}").expect("write rpc");
        stdin.flush().expect("flush rpc");
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read rpc");
        serde_json::from_str(&line).expect("parse rpc")
    };

    let init = rpc(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    assert_eq!(init["result"]["serverInfo"]["name"], "codegraphen");

    let synced = rpc(json!({
        "jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"codegraph_sync","arguments":{}}
    }));
    assert_eq!(
        synced["result"]["isError"], false,
        "codegraph_sync must upgrade legacy DB: {synced}"
    );

    let stats = rpc(json!({
        "jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"codegraph_stats","arguments":{}}
    }));
    assert_eq!(stats["result"]["isError"], false);
    assert!(stats["result"]["content"][0]["text"]
        .as_str()
        .expect("stats text")
        .contains("files: 3"));

    drop(stdin);
    let status = child.wait().expect("wait mcp");
    assert!(status.success());
}

#[test]
fn mcp_reopens_immutable_connection_to_observe_external_sync() {
    let dir = temp_dir("mcp_immutable_refresh");
    let _guard = TempDirGuard(dir.clone());
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    setup_sample_repo(&repo);

    let repo_str = repo.to_str().expect("utf8 repo");
    assert!(run_cg(&["sync", repo_str]).status.success());

    let db_path = repo.join(".codegraphen/index.db");
    let imm_uri = format!("file:{}?immutable=1", db_path.to_str().expect("utf8 db"));

    let mut child = Command::new(env!("CARGO_BIN_EXE_codegraphen"))
        .args(["--db", &imm_uri, "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn mcp");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    let mut rpc = |req: Value| -> Value {
        writeln!(stdin, "{req}").expect("write rpc");
        stdin.flush().expect("flush rpc");
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read rpc");
        serde_json::from_str(&line).expect("parse rpc")
    };

    let init = rpc(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    assert_eq!(init["result"]["serverInfo"]["name"], "codegraphen");

    let before = rpc(json!({
        "jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"codegraph_stats","arguments":{}}
    }));
    assert_eq!(before["result"]["isError"], false);
    assert!(before["result"]["content"][0]["text"]
        .as_str()
        .expect("before")
        .contains("files: 3"));

    // External writable process adds a new file and syncs the DB.
    write_file(&repo, "src/added_ext.rs", "pub fn added_externally() {}\n");
    assert!(run_cg(&["sync", repo_str]).status.success());

    // Subsequent MCP request MUST reopen instead of returning stale immutable cache.
    let after = rpc(json!({
        "jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"codegraph_stats","arguments":{}}
    }));
    assert_eq!(after["result"]["isError"], false);
    assert!(
        after["result"]["content"][0]["text"]
            .as_str()
            .expect("after")
            .contains("files: 4"),
        "expected refreshed files: 4 after external sync, got: {after}"
    );

    drop(stdin);
    let status = child.wait().expect("wait mcp");
    assert!(status.success());
}

#[cfg(unix)]
#[test]
fn write_commands_on_readonly_dir_fail_cleanly_without_corrupting_db() {
    let dir = temp_dir("write_ro_fail");
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    let mut guard = ReadOnlyGuard::new(dir.clone());
    setup_sample_repo(&repo);

    let repo_str = repo.to_str().expect("utf8 repo");
    let sync_out = run_cg(&["sync", repo_str]);
    assert!(sync_out.status.success());

    let before_stats = run_cg(&["--repo", repo_str, "--json", "stats"]);
    assert!(before_stats.status.success());
    let before_json = String::from_utf8_lossy(&before_stats.stdout).into_owned();

    let cg_dir = repo.join(".codegraphen");
    let db_file = cg_dir.join("index.db");
    let lock_file = cg_dir.join("index.db.sync.lock");
    let _ = fs::remove_file(&lock_file);

    guard.lock_file(&db_file);
    guard.lock_dir(&cg_dir);

    // Explicit read-only URI must always fail even under privileged (CAP_DAC_OVERRIDE) users.
    let ro_uri = format!("file:{}?mode=ro", db_file.to_str().expect("utf8 db"));
    let uri_sync = run_cg(&["--db", &ro_uri, "sync", repo_str]);
    assert!(!uri_sync.status.success());
    assert!(!dir.join("file:").exists());

    if dir_denies_writes(&cg_dir) {
        // 1. `sync` on read-only dir (unchanged repo) fails cleanly.
        let ro_sync_unchanged = run_cg(&["sync", repo_str]);
        assert!(
            !ro_sync_unchanged.status.success(),
            "sync must fail on read-only DB dir"
        );

        // 2. `sync` on read-only dir after modifying a source file fails cleanly.
        write_file(&repo, "src/extra.rs", "pub fn extra() {}\n");
        let ro_sync_modified = run_cg(&["sync", repo_str]);
        assert!(
            !ro_sync_modified.status.success(),
            "mutating sync must fail on read-only DB dir"
        );

        // 3. `resolve` on read-only dir fails cleanly.
        let ro_resolve = run_cg(&[
            "--repo",
            repo_str,
            "resolve",
            "--from",
            "entrypoint",
            "--target",
            "persist",
        ]);
        assert!(
            !ro_resolve.status.success(),
            "resolve must fail on read-only DB dir"
        );

        // 4. `evidence --action ingest` on read-only dir fails cleanly.
        let witness_path = dir.join("witness.json");
        fs::write(&witness_path, "[]").expect("write witness");
        let ro_ingest = run_cg(&[
            "--repo",
            repo_str,
            "evidence",
            "--action",
            "ingest",
            "--format",
            "witness",
            "--path",
            witness_path.to_str().expect("utf8 witness"),
        ]);
        assert!(
            !ro_ingest.status.success(),
            "evidence ingest must fail on read-only DB dir"
        );
    }

    // 6. DB remains completely intact and readable with identical stats.
    let after_stats = run_cg(&["--repo", repo_str, "--json", "stats"]);
    assert!(
        after_stats.status.success(),
        "stats after failed writes failed: {}",
        String::from_utf8_lossy(&after_stats.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&after_stats.stdout),
        before_json,
        "DB must remain intact and uncorrupted"
    );
}

#[test]
fn mcp_upgrades_shared_cache_uri_from_readonly_to_readwrite() {
    let dir = temp_dir("mcp_shared_cache_upgrade");
    let _guard = TempDirGuard(dir.clone());
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    setup_sample_repo(&repo);

    let repo_str = repo.to_str().expect("utf8 repo");
    assert!(run_cg(&["sync", repo_str]).status.success());

    let db_path = repo.join(".codegraphen/index.db");
    let shared_uri = format!("file:{}?cache=shared", db_path.to_str().expect("utf8 db"));

    let mut child = Command::new(env!("CARGO_BIN_EXE_codegraphen"))
        .args(["--db", &shared_uri, "--repo", repo_str, "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn mcp");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    let mut rpc = |req: Value| -> Value {
        writeln!(stdin, "{req}").expect("write rpc");
        stdin.flush().expect("flush rpc");
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read rpc");
        serde_json::from_str(&line).expect("parse rpc")
    };

    let init = rpc(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    assert_eq!(init["result"]["serverInfo"]["name"], "codegraphen");

    let stats = rpc(json!({
        "jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"codegraph_stats","arguments":{}}
    }));
    assert_eq!(stats["result"]["isError"], false);

    // Upgrade from cached read-only shared-cache handle to sync must succeed.
    write_file(&repo, "src/shared_sync.rs", "pub fn synced_shared() {}\n");
    let synced = rpc(json!({
        "jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"codegraph_sync","arguments":{}}
    }));
    assert_eq!(
        synced["result"]["isError"], false,
        "shared-cache RO -> sync must succeed: {synced}"
    );

    // Upgrade from cached read-only shared-cache handle to read-write mutation must succeed.
    let accept = rpc(json!({
        "jsonrpc":"2.0","id":4,"method":"tools/call",
        "params":{"name":"codegraph_resolve","arguments":{"action":"accept","from":"entrypoint","target":"persist"}}
    }));
    assert_eq!(
        accept["result"]["isError"], false,
        "shared-cache RO -> RW upgrade must succeed: {accept}"
    );

    drop(stdin);
    let status = child.wait().expect("wait mcp");
    assert!(status.success());
}

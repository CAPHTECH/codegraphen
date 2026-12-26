//! End-to-end tests for CAPHTECH/codegraphen#22:
//! 1. Non-zero exit flags (`verify --fail-on-unsafe`, `cycles --fail-on-cycles`, `audit --fail-on-layer-violation`).
//! 2. Side-effect sink & `boundary:config:` / `boundary:db:` isolation via `verify` and `callees --include-unresolved`.
//! 3. CLI option consistency (`sync --repo`, `index --repo`, `--repo <dir> sync`, positional `sync <dir>`).

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const BIN: &str = env!("CARGO_BIN_EXE_codegraphen");

struct TempGuard(PathBuf);
impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "codegraphen_issue22_{tag}_{}_{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(p, content).expect("write file");
}

fn run_cg(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .output()
        .expect("run codegraphen")
}

#[test]
fn sync_and_index_accept_repo_flag_and_positional_consistently() {
    let dir = temp_dir("sync_repo_flag");
    let _guard = TempGuard(dir.clone());
    let dir_str = dir.to_str().expect("utf8 path");
    write_file(&dir, "src/lib.rs", "pub fn ping() -> i32 { 1 }\n");

    for args in [
        vec!["sync", "--repo", dir_str],
        vec!["--repo", dir_str, "sync"],
        vec!["sync", dir_str],
        vec!["index", "--repo", dir_str],
        vec!["--repo", dir_str, "index"],
        vec!["index", dir_str],
    ] {
        let out = run_cg(&args);
        assert!(
            out.status.success(),
            "expected exit 0 for {args:?}, got {:?}, stderr: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn verify_cycles_and_audit_fail_on_gate_flags_with_valid_stdout_json() {
    let dir = temp_dir("gate_flags");
    let _guard = TempGuard(dir.clone());
    let dir_str = dir.to_str().expect("utf8 path");

    // 1. Clean layered repo (acyclic, safe, guarded ordering satisfied).
    write_file(
        &dir,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\nresolver = \"2\"\n",
    );
    write_file(
        &dir,
        "crates/a/Cargo.toml",
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &dir,
        "crates/a/src/lib.rs",
        "pub fn sink() {}\npub fn leaf() {}\n",
    );
    write_file(
        &dir,
        "crates/b/Cargo.toml",
        "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\na = { path = \"../a\" }\n",
    );
    write_file(
        &dir,
        "crates/b/src/lib.rs",
        "pub fn guard() { a::sink(); }\npub fn entry_safe() { a::leaf(); }\npub fn entry_guarded() { guard(); }\n",
    );

    let sync_ok = run_cg(&["sync", "--repo", dir_str]);
    assert!(
        sync_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&sync_ok.stderr)
    );

    // verify safe -> exit 0
    let v_safe = run_cg(&[
        "verify",
        "--repo",
        dir_str,
        "--from",
        "entry_safe",
        "--target",
        "sink",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(v_safe.status.success());
    let j: Value = serde_json::from_slice(&v_safe.stdout).expect("json");
    assert_eq!(j["status"], "safe");

    // verify always_before satisfied -> exit 0
    let v_ok_ord = run_cg(&[
        "verify",
        "--repo",
        dir_str,
        "--from",
        "entry_guarded",
        "--before",
        "guard",
        "--target",
        "sink",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(v_ok_ord.status.success());
    let j: Value = serde_json::from_slice(&v_ok_ord.stdout).expect("json");
    assert_eq!(j["status"], "satisfied");

    // verify unsafe (without flag -> exit 0; with --fail-on-unsafe -> exit 1)
    let v_unsafe_noflag = run_cg(&[
        "verify",
        "--repo",
        dir_str,
        "--from",
        "entry_guarded",
        "--target",
        "sink",
        "--json",
    ]);
    assert!(v_unsafe_noflag.status.success());
    let v_unsafe = run_cg(&[
        "verify",
        "--repo",
        dir_str,
        "--from",
        "entry_guarded",
        "--target",
        "sink",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        !v_unsafe.status.success(),
        "expected non-zero exit for unsafe verify"
    );
    let j: Value = serde_json::from_slice(&v_unsafe.stdout).expect("valid stdout json on exit 1");
    assert_eq!(j["status"], "unsafe");
    assert!(!j["witness_nodes"].as_array().expect("witness").is_empty());

    // cycles clean -> exit 0
    let c_clean = run_cg(&["cycles", "--repo", dir_str, "--fail-on-cycles", "--json"]);
    assert!(c_clean.status.success());

    // audit clean -> exit 0
    let a_clean = run_cg(&[
        "audit",
        "--repo",
        dir_str,
        "--fail-on-layer-violation",
        "--json",
    ]);
    assert!(a_clean.status.success());

    // 2. Introduce cross-crate cycle (a <-> b) and violated always_before ordering.
    write_file(
        &dir,
        "crates/a/Cargo.toml",
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nb = { path = \"../b\" }\n",
    );
    write_file(
        &dir,
        "crates/a/src/lib.rs",
        "pub fn sink() { ping_b(); }\npub fn ping_b() { b::entry_bypass(); }\npub fn leaf() {}\n",
    );
    write_file(
        &dir,
        "crates/b/src/lib.rs",
        "pub fn guard() { a::sink(); }\npub fn entry_bypass() { a::sink(); }\npub fn entry_safe() { a::leaf(); }\n",
    );
    let sync2 = run_cg(&["sync", "--repo", dir_str]);
    assert!(
        sync2.status.success(),
        "{}",
        String::from_utf8_lossy(&sync2.stderr)
    );

    // verify always_before violated -> exit 1 with valid JSON
    let v_viol = run_cg(&[
        "verify",
        "--repo",
        dir_str,
        "--from",
        "entry_bypass",
        "--before",
        "guard",
        "--target",
        "sink",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        !v_viol.status.success(),
        "expected non-zero exit for violated always_before"
    );
    let j: Value = serde_json::from_slice(&v_viol.stdout).expect("valid stdout json");
    assert_eq!(j["status"], "violated");

    // cycles with cycle -> exit 1 with valid JSON
    let c_fail = run_cg(&["cycles", "--repo", dir_str, "--fail-on-cycles", "--json"]);
    assert!(
        !c_fail.status.success(),
        "expected non-zero exit when cycles detected"
    );
    let cj: Value = serde_json::from_slice(&c_fail.stdout).expect("cycles json");
    assert!(!cj.as_array().expect("cycles array").is_empty());

    // audit with cross-crate cycle -> exit 1 when layer_order_violations > 0
    let a_fail = run_cg(&[
        "audit",
        "--repo",
        dir_str,
        "--fail-on-layer-violation",
        "--json",
    ]);
    assert!(
        !a_fail.status.success(),
        "expected non-zero exit on layer violations, stdout: {}",
        String::from_utf8_lossy(&a_fail.stdout)
    );
    let aj: Value = serde_json::from_slice(&a_fail.stdout).expect("audit json");
    let violations = aj["math_summary"]["layer_order_violations"]
        .as_u64()
        .unwrap_or(0);
    assert!(
        violations > 0,
        "expected layer_order_violations > 0, got: {aj}"
    );
}

#[test]
fn verify_enforces_side_effect_sink_and_boundary_isolation() {
    let dir = temp_dir("sink_isolation");
    let _guard = TempGuard(dir.clone());
    let dir_str = dir.to_str().expect("utf8 path");

    write_file(
        &dir,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/pure_spec\", \"crates/leaky_spec\"]\nresolver = \"2\"\n",
    );
    write_file(
        &dir,
        "crates/pure_spec/Cargo.toml",
        "[package]\nname = \"pure_spec\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &dir,
        "crates/pure_spec/src/lib.rs",
        "pub fn pure_fn() -> Vec<String> {\n    let mut v = Vec::new();\n    v.push(String::new());\n    v\n}\n",
    );
    write_file(
        &dir,
        "crates/leaky_spec/Cargo.toml",
        "[package]\nname = \"leaky_spec\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &dir,
        "crates/leaky_spec/src/lib.rs",
        r#"use std::env;
use std::fs;
use std::process::Command;
use std::time::SystemTime;

pub fn leaky_entry() {
    let _now = SystemTime::now();
    let _key = env::var("API_KEY");
    let _ = fs::write("out.txt", "data");
    let _ = Command::new("ls");
}
"#,
    );

    let sync_ok = run_cg(&["sync", "--repo", dir_str]);
    assert!(
        sync_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&sync_ok.stderr)
    );

    // pure_spec stays completely clean for all forbidden sink & boundary checks.
    for target in [
        "std::time::SystemTime::now",
        "std::env::var",
        "std::fs::",
        "Command::new",
        "boundary:config:",
    ] {
        let out = run_cg(&[
            "verify",
            "--repo",
            dir_str,
            "--from",
            "crate:pure_spec",
            "--target",
            target,
            "--fail-on-unsafe",
            "--json",
        ]);
        assert!(
            out.status.success(),
            "pure_spec should pass target={target}, stdout={}, stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let j: Value = serde_json::from_slice(&out.stdout).expect("json");
        assert_eq!(j["status"], "safe");
    }

    // callees --include-unresolved surfaces side-effect sinks on leaky_entry.
    let callees = run_cg(&[
        "callees",
        "--repo",
        dir_str,
        "leaky_entry",
        "--include-unresolved",
    ]);
    let callees_txt = String::from_utf8_lossy(&callees.stdout);
    assert!(
        callees_txt.contains("SystemTime::now") && callees_txt.contains("env::var"),
        "expected SystemTime::now and env::var in callees --include-unresolved, got:\n{callees_txt}"
    );

    // leaky_spec fails every single sink and config-boundary gate.
    for target in [
        "std::time::SystemTime::now",
        "std::env::var",
        "boundary:config:",
        "std::fs::",
        "Command::new",
    ] {
        let out = run_cg(&[
            "verify",
            "--repo",
            dir_str,
            "--from",
            "crate:leaky_spec",
            "--target",
            target,
            "--fail-on-unsafe",
            "--json",
        ]);
        assert!(
            !out.status.success(),
            "leaky_spec must fail target={target}, stdout={}, stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let j: Value = serde_json::from_slice(&out.stdout).expect("json");
        assert_eq!(j["status"], "unsafe", "target={target} got {j}");
        assert!(
            !j["witness_nodes"].as_array().expect("witness").is_empty(),
            "target={target} missing witness"
        );
    }
}

#[test]
fn c1_import_alias_glob_openoptions_and_leading_colon_sinks_cannot_bypass_verify() {
    let dir = temp_dir("c1_aliases");
    let _guard = TempGuard(dir.clone());
    let dir_str = dir.to_str().expect("utf8 path");

    write_file(
        &dir,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/a1\", \"crates/a2\", \"crates/a3\", \"crates/a4\", \"crates/a5\", \"crates/a6\", \"crates/a7\"]\nresolver = \"2\"\n",
    );
    let cases = [
        ("a1", "use std::fs::write;\npub fn f() { let _ = write(\"x\", \"y\"); }\n", "std::fs::write"),
        ("a2", "use std::env::var;\npub fn f() { let _ = var(\"K\"); }\n", "std::env::var"),
        ("a3", "use std::fs::*;\npub fn f() { let _ = write(\"x\", \"y\"); }\n", "std::fs::"),
        ("a4", "use std::fs as fmod;\npub fn f() { let _ = fmod::write(\"x\", \"y\"); }\n", "std::fs::write"),
        ("a5", "use std::time::SystemTime as Clock;\npub fn f() { let _ = Clock::now(); }\n", "std::time::SystemTime::now"),
        ("a6", "use std::process::Command as Cmd;\npub fn f() { let _ = Cmd::new(\"ls\"); }\n", "std::process::Command::new"),
        ("a7", "use std::fs::OpenOptions;\npub fn f() { let _ = OpenOptions::new(); let _ = ::std::fs::read(\"x\"); }\n", "std::fs::"),
    ];
    for (name, src, target) in cases {
        write_file(
            &dir,
            &format!("crates/{name}/Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        );
        write_file(&dir, &format!("crates/{name}/src/lib.rs"), src);
        let _ = target;
    }

    let sync_ok = run_cg(&["sync", "--repo", dir_str]);
    assert!(
        sync_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&sync_ok.stderr)
    );

    for (name, _, target) in cases {
        let from = format!("crate:{name}");
        let out = run_cg(&[
            "verify",
            "--repo",
            dir_str,
            "--from",
            &from,
            "--target",
            target,
            "--fail-on-unsafe",
            "--json",
        ]);
        assert!(
            !out.status.success(),
            "C1 bypass: {from} -> {target} must fail, stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

#[test]
fn c2_and_m10_client_new_rebinds_incrementally_and_reqwest_not_suppressed() {
    let dir = temp_dir("c2_client_rebind");
    let _guard = TempGuard(dir.clone());
    let dir_str = dir.to_str().expect("utf8 path");
    write_file(
        &dir,
        "Cargo.toml",
        "[package]\nname = \"c2\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(&dir, "src/lib.rs", "pub struct Client;\npub fn go() { let _ = Client::new(); }\npub fn net() { let _ = reqwest::Client::new(); }\n");
    assert!(run_cg(&["sync", "--repo", dir_str]).status.success());

    // reqwest::Client::new must remain visible (M10).
    let net_v = run_cg(&[
        "verify",
        "--repo",
        dir_str,
        "--from",
        "net",
        "--target",
        "reqwest::Client::new",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        !net_v.status.success(),
        "M10: reqwest::Client::new must not be suppressed"
    );

    // Adding impl Client { fn new } incrementally must rebind go -> Client::new -> fs::write (C2).
    write_file(&dir, "src/lib.rs", "pub struct Client;\nimpl Client { pub fn new() { let _ = std::fs::write(\"x\", \"y\"); } }\npub fn go() { let _ = Client::new(); }\npub fn net() { let _ = reqwest::Client::new(); }\n");
    assert!(run_cg(&["sync", "--repo", dir_str]).status.success());

    let go_v = run_cg(&[
        "verify",
        "--repo",
        dir_str,
        "--from",
        "go",
        "--target",
        "std::fs::write",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        !go_v.status.success(),
        "C2: incremental sync must rebind go -> Client::new -> fs::write, stdout={}",
        String::from_utf8_lossy(&go_v.stdout)
    );
}

#[test]
fn h1_h2_h3_h4_h5_m8_m9_m11_l1_gate_soundness_regressions() {
    let dir = temp_dir("gate_soundness");
    let _guard = TempGuard(dir.clone());
    let dir_str = dir.to_str().expect("utf8 path");

    // M11: missing DB errors cleanly without creating an empty DB.
    let missing_audit = run_cg(&["audit", "--repo", dir_str, "--fail-on-layer-violation"]);
    assert!(!missing_audit.status.success());
    assert!(!dir.join(".codegraphen/index.db").exists());

    write_file(
        &dir,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/im\"]\nresolver = \"2\"\n",
    );
    write_file(
        &dir,
        "crates/im/Cargo.toml",
        "[package]\nname = \"im_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &dir,
        "crates/im/src/lib.rs",
        r#"use std::env;
use std::fs;
pub struct Command;
impl Command { pub fn new() {} }
pub fn use_user_cmd() { Command::new(); }
pub mod inner {
    pub fn q() { let _ = std::fs::write("a", "b"); }
}
pub static K: &str = "placeholder";
pub fn read_key() { let _ = env::var("API_KEY_ID"); }
pub fn read_x() { let _ = env::var("APIXKEY"); }
pub fn d_entry() { d_guard(); d_a(); }
pub fn d_guard() { d_x(); }
pub fn d_a() { d_b(); }
pub fn d_b() { d_x(); }
pub fn d_x() { d_sink(); }
pub fn d_sink() {}
pub fn init_static() { let _ = env::var("SECRET_CFG"); }
"#,
    );
    // M8: test-only I/O must NOT fail crate:im gate.
    write_file(
        &dir,
        "crates/im/tests/it.rs",
        "#[test]\nfn it_reads() { let _ = std::net::TcpStream::connect(\"127.0.0.1:80\"); }\n",
    );
    assert!(run_cg(&["sync", "--repo", dir_str]).status.success());

    // H1: unknown/typo selectors must return error (non-zero, NOT safe).
    for bad in [
        "std::fs::wriet",
        "std::fs",
        "std::fs::*",
        "boundary:cfg",
        "foo::",
    ] {
        let out = run_cg(&[
            "verify",
            "--repo",
            dir_str,
            "--from",
            "use_user_cmd",
            "--target",
            bad,
            "--json",
        ]);
        assert!(!out.status.success(), "H1: bad selector {bad:?} must error");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("error"),
            "H1: expected error message for {bad:?}, got stderr={stderr}"
        );
    }

    // L1: unknown cycles --relation must error.
    let bad_rel = run_cg(&["cycles", "--repo", dir_str, "--relation", "call"]);
    assert!(!bad_rel.status.success());

    // H2: user-defined Command::new must be detected as unsafe.
    let h2 = run_cg(&[
        "verify",
        "--repo",
        dir_str,
        "--from",
        "use_user_cmd",
        "--target",
        "Command::new",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(!h2.status.success());
    let h2j: Value = serde_json::from_slice(&h2.stdout).expect("h2 json");
    assert_eq!(h2j["status"], "unsafe");

    // H3: inline mod inner::q caught by crate:im (both dir and package name L4).
    let h3 = run_cg(&[
        "verify",
        "--repo",
        dir_str,
        "--from",
        "crate:im_pkg",
        "--target",
        "std::fs::write",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        !h3.status.success(),
        "H3/L4: inline mod q must fail crate:im_pkg"
    );

    // M8: test-only TcpStream::connect must NOT fail crate:im.
    let m8 = run_cg(&[
        "verify",
        "--repo",
        dir_str,
        "--from",
        "crate:im",
        "--target",
        "std::net::",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        m8.status.success(),
        "M8: test-only I/O must not fail crate:im, stdout={}",
        String::from_utf8_lossy(&m8.stdout)
    );

    // M9: boundary:config:API_KEY must NOT match API_KEY_ID or APIXKEY.
    let m9 = run_cg(&[
        "verify",
        "--repo",
        dir_str,
        "--from",
        "crate:im",
        "--target",
        "boundary:config:API_KEY",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        m9.status.success(),
        "M9: API_KEY must not wildcard-match API_KEY_ID/APIXKEY, stdout={}",
        String::from_utf8_lossy(&m9.stdout)
    );

    // H4: unknown (depth exhausted) exits 1 under --fail-on-unsafe.
    let h4 = run_cg(&[
        "verify",
        "--repo",
        dir_str,
        "--from",
        "d_entry",
        "--target",
        "d_sink",
        "--max-depth",
        "1",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        !h4.status.success(),
        "H4: unknown must fail under --fail-on-unsafe"
    );
    let h4j: Value = serde_json::from_slice(&h4.stdout).expect("h4 json");
    assert_eq!(h4j["status"], "unknown");

    // H5: diamond unguarded path (d_entry -> d_a -> d_b -> d_x -> d_sink) must return violated!
    let h5 = run_cg(&[
        "verify",
        "--repo",
        dir_str,
        "--from",
        "d_entry",
        "--before",
        "d_guard",
        "--target",
        "d_sink",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        !h5.status.success(),
        "H5: diamond bypass must fail always_before"
    );
    let h5j: Value = serde_json::from_slice(&h5.stdout).expect("h5 json");
    assert_eq!(h5j["status"], "violated");
}

#[test]
fn h6_sync_does_not_stall_with_active_sqlite_reader() {
    let dir = temp_dir("h6_reader_lock");
    let _guard = TempGuard(dir.clone());
    let dir_str = dir.to_str().expect("utf8 path");
    write_file(&dir, "src/lib.rs", "pub fn alpha() -> i32 { 1 }\n");
    assert!(run_cg(&["sync", "--repo", dir_str]).status.success());

    let db_path = dir.join(".codegraphen/index.db");
    let reader =
        rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open reader");
    reader.execute_batch("BEGIN;").expect("begin read tx");
    let _: i64 = reader
        .query_row("SELECT count(*) FROM hg_cells", [], |r| r.get(0))
        .expect("hold shared read lock");

    write_file(
        &dir,
        "src/lib.rs",
        "pub fn alpha() -> i32 { 2 }\npub fn beta() {}\n",
    );
    let t0 = std::time::Instant::now();
    let sync = run_cg(&["sync", "--repo", dir_str]);
    let elapsed = t0.elapsed();
    let _ = reader.execute_batch("ROLLBACK;");

    assert!(
        sync.status.success(),
        "{}",
        String::from_utf8_lossy(&sync.stderr)
    );
    assert!(
        elapsed.as_secs_f64() < 3.0,
        "H6: sync stalled for {:.2}s while reader held lock (must be non-blocking)",
        elapsed.as_secs_f64()
    );
}

#[test]
fn r1_r2_r3_r4_re_review_regressions() {
    // R1: Path::parse_it, Duration::zero_it, and Parser::expect must all rebind incrementally.
    let d1 = temp_dir("r1_rebind");
    let _g1 = TempGuard(d1.clone());
    let d1s = d1.to_str().expect("utf8");
    write_file(
        &d1,
        "Cargo.toml",
        "[package]\nname = \"r1\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &d1,
        "src/types.rs",
        "pub struct Path;\npub struct Duration;\npub struct Parser;\n",
    );
    write_file(
        &d1,
        "src/lib.rs",
        "mod types;\nuse crate::types::{Path, Duration, Parser};\npub fn f_path() { Path::parse_it(); }\npub fn f_dur() { Duration::zero_it(); }\npub fn f_exp(p: Parser) { p.expect(1); }\n",
    );
    assert!(run_cg(&["sync", "--repo", d1s]).status.success());
    write_file(
        &d1,
        "src/types.rs",
        "pub struct Path;\nimpl Path { pub fn parse_it() { let _ = std::fs::read(\"a\"); } }\npub struct Duration;\nimpl Duration { pub fn zero_it() { let _ = std::fs::read(\"b\"); } }\npub struct Parser;\nimpl Parser { pub fn expect(&self, _n: i32) { let _ = std::fs::read(\"c\"); } }\n",
    );
    assert!(run_cg(&["sync", "--repo", d1s]).status.success());
    for entry in ["f_path", "f_dur", "f_exp"] {
        let out = run_cg(&[
            "verify",
            "--repo",
            d1s,
            "--from",
            entry,
            "--target",
            "std::fs::read",
            "--fail-on-unsafe",
            "--json",
        ]);
        assert!(
            !out.status.success(),
            "R1: {entry} must fail after incremental impl add, stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // R2: Ambiguous Command::new across two crates must NOT return safe.
    let d2 = temp_dir("r2_ambig_cmd");
    let _g2 = TempGuard(d2.clone());
    let d2s = d2.to_str().expect("utf8");
    write_file(
        &d2,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/p\", \"crates/q\"]\nresolver = \"2\"\n",
    );
    write_file(
        &d2,
        "crates/p/Cargo.toml",
        "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(&d2, "crates/p/src/lib.rs", "pub struct Command;\nimpl Command { pub fn new() {} }\npub fn uses_p() { Command::new(); }\n");
    write_file(
        &d2,
        "crates/q/Cargo.toml",
        "[package]\nname = \"q\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &d2,
        "crates/q/src/lib.rs",
        "pub struct Command;\nimpl Command { pub fn new() {} }\n",
    );
    assert!(run_cg(&["sync", "--repo", d2s]).status.success());
    let r2 = run_cg(&[
        "verify",
        "--repo",
        d2s,
        "--from",
        "uses_p",
        "--target",
        "Command::new",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        !r2.status.success(),
        "R2: ambiguous Command::new must fail, stdout={}",
        String::from_utf8_lossy(&r2.stdout)
    );

    // R3 & R4: function-local `use` and `static` LazyLock closure sink.
    let d3 = temp_dir("r3_r4_local_static");
    let _g3 = TempGuard(d3.clone());
    let d3s = d3.to_str().expect("utf8");
    write_file(
        &d3,
        "Cargo.toml",
        "[package]\nname = \"st\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &d3,
        "src/lib.rs",
        "use std::sync::LazyLock;\npub fn local_rm() { use std::fs::remove_file; let _ = remove_file(\"x\"); }\npub fn local_alias() { use std::fs as disk; let _ = disk::write(\"x\", \"y\"); }\npub static T: LazyLock<()> = LazyLock::new(|| { let _ = std::fs::write(\"z\", \"1\"); });\n",
    );
    assert!(run_cg(&["sync", "--repo", d3s]).status.success());
    for from in ["local_rm", "local_alias", "crate:st"] {
        let out = run_cg(&[
            "verify",
            "--repo",
            d3s,
            "--from",
            from,
            "--target",
            "std::fs::",
            "--fail-on-unsafe",
            "--json",
        ]);
        assert!(
            !out.status.success(),
            "R3/R4: {from} -> std::fs:: must fail, stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
    let bad_u = run_cg(&[
        "verify",
        "--repo",
        d3s,
        "--from",
        "local_rm",
        "--target",
        "unresolved:fs",
        "--json",
    ]);
    assert!(!bad_u.status.success(), "unresolved:fs typo must error");
}

#[test]
fn b1_b2_local_use_scoping_and_ambiguous_guard_regressions() {
    // B1: function-local `use` must NOT leak into sibling functions or override file-level `use`.
    let d1 = temp_dir("b1_local_use_scope");
    let _g1 = TempGuard(d1.clone());
    let d1s = d1.to_str().expect("utf8");
    write_file(
        &d1,
        "Cargo.toml",
        "[package]\nname = \"b1\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(&d1, "src/x.rs", "pub fn run() {}\n");
    write_file(
        &d1,
        "src/y.rs",
        "pub fn run() { let _ = std::fs::read(\"secret\"); }\n",
    );
    write_file(
        &d1,
        "src/lib.rs",
        r#"mod x;
mod y;
use crate::y::run;

pub fn a_uses_file_alias() {
    run();
}

pub fn b_uses_local_x() {
    use crate::x::run;
    run();
}

pub fn write() {}

pub fn uses_custom_write() {
    write();
}

pub fn other_uses_fs_write() {
    use std::fs::write;
    let _ = write("a", "b");
}

pub fn two_locals_x() {
    use crate::x::run;
    run();
}

pub fn two_locals_y() {
    use crate::y::run;
    run();
}
"#,
    );
    assert!(run_cg(&["sync", "--repo", d1s]).status.success());

    // a_uses_file_alias -> y::run -> std::fs::read (MUST be unsafe)
    let a_out = run_cg(&[
        "verify",
        "--repo",
        d1s,
        "--from",
        "a_uses_file_alias",
        "--target",
        "std::fs::",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        !a_out.status.success(),
        "B1: a_uses_file_alias must reach y::run -> std::fs::read, got: {}",
        String::from_utf8_lossy(&a_out.stdout)
    );

    // b_uses_local_x -> x::run (safe)
    let b_out = run_cg(&[
        "verify",
        "--repo",
        d1s,
        "--from",
        "b_uses_local_x",
        "--target",
        "std::fs::",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        b_out.status.success(),
        "B1: b_uses_local_x must resolve to x::run (safe), got: {} {}",
        String::from_utf8_lossy(&b_out.stdout),
        String::from_utf8_lossy(&b_out.stderr)
    );

    // uses_custom_write -> local write() (safe), other_uses_fs_write -> std::fs::write (unsafe)
    let cw_out = run_cg(&[
        "verify",
        "--repo",
        d1s,
        "--from",
        "uses_custom_write",
        "--target",
        "std::fs::",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        cw_out.status.success(),
        "B1: uses_custom_write must NOT be polluted by sibling `use std::fs::write`, got: {}",
        String::from_utf8_lossy(&cw_out.stdout)
    );
    let fw_out = run_cg(&[
        "verify",
        "--repo",
        d1s,
        "--from",
        "other_uses_fs_write",
        "--target",
        "std::fs::",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        !fw_out.status.success(),
        "B1: other_uses_fs_write must still detect std::fs::write"
    );

    // Confirm uses_custom_write still has a direct `calls` edge to local `write` (not std::fs::write).
    let d1_conn = rusqlite::Connection::open(d1.join(".codegraphen/index.db")).expect("open d1");
    let cw_callees: Vec<String> = d1_conn
        .prepare(
            "SELECT t.cell_id FROM hg_incidences i
             JOIN hg_cells f ON f.cell_pk = i.from_pk
             JOIN hg_cells t ON t.cell_pk = i.to_pk
             WHERE i.relation_type = 'calls' AND f.label = 'uses_custom_write'
             ORDER BY t.cell_id",
        )
        .expect("prep")
        .query_map([], |r| r.get(0))
        .expect("query")
        .collect::<rusqlite::Result<_>>()
        .expect("collect");
    assert!(
        cw_callees.iter().any(|id| id.contains(":write")),
        "B1: uses_custom_write must call local write, got: {cw_callees:?}"
    );
    assert!(
        !cw_callees.iter().any(|id| id.contains("std::fs::write")),
        "B1: uses_custom_write must NOT call std::fs::write, got: {cw_callees:?}"
    );

    // two_locals_x -> x::run (safe), two_locals_y -> y::run (unsafe)
    let lx_out = run_cg(&[
        "verify",
        "--repo",
        d1s,
        "--from",
        "two_locals_x",
        "--target",
        "std::fs::",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        lx_out.status.success(),
        "B1: two_locals_x must resolve to x::run (safe), got: {}",
        String::from_utf8_lossy(&lx_out.stdout)
    );
    let ly_out = run_cg(&[
        "verify",
        "--repo",
        d1s,
        "--from",
        "two_locals_y",
        "--target",
        "std::fs::",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        !ly_out.status.success(),
        "B1: two_locals_y must resolve to y::run -> std::fs::read (unsafe)"
    );

    // B2: ambiguous `--before check` must error instead of silently accepting both auth::check and lint::check.
    let d2 = temp_dir("b2_ambig_guard");
    let _g2 = TempGuard(d2.clone());
    let d2s = d2.to_str().expect("utf8");
    write_file(
        &d2,
        "Cargo.toml",
        "[package]\nname = \"b2\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(&d2, "src/auth.rs", "pub fn check() {}\n");
    write_file(&d2, "src/lint.rs", "pub fn check() { crate::sink(); }\n");
    write_file(
        &d2,
        "src/lib.rs",
        "mod auth;\nmod lint;\npub fn sink() {}\npub fn entry() { lint::check(); }\n",
    );
    assert!(run_cg(&["sync", "--repo", d2s]).status.success());

    let ambig = run_cg(&[
        "verify",
        "--repo",
        d2s,
        "--from",
        "entry",
        "--before",
        "check",
        "--target",
        "sink",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        !ambig.status.success(),
        "B2: ambiguous `--before check` must fail, stdout={}",
        String::from_utf8_lossy(&ambig.stdout)
    );
    let ambig_err = String::from_utf8_lossy(&ambig.stderr);
    assert!(
        ambig_err.to_lowercase().contains("ambiguous"),
        "B2: expected ambiguous error in stderr, got: {ambig_err}"
    );

    let d2_conn = rusqlite::Connection::open(d2.join(".codegraphen/index.db")).expect("open d2");
    let auth_check_id: String = d2_conn
        .query_row(
            "SELECT cell_id FROM symbol_payloads WHERE rel_path = 'src/auth.rs' AND name = 'check'",
            [],
            |r| r.get(0),
        )
        .expect("auth check id");
    let lint_check_id: String = d2_conn
        .query_row(
            "SELECT cell_id FROM symbol_payloads WHERE rel_path = 'src/lint.rs' AND name = 'check'",
            [],
            |r| r.get(0),
        )
        .expect("lint check id");

    let auth_guard = run_cg(&[
        "verify",
        "--repo",
        d2s,
        "--from",
        "entry",
        "--before",
        &auth_check_id,
        "--target",
        "sink",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        !auth_guard.status.success(),
        "B2: entry bypasses auth::check, must fail"
    );
    let auth_json: Value = serde_json::from_slice(&auth_guard.stdout).expect("auth_guard json");
    assert_eq!(
        auth_json["status"], "violated",
        "B2: expected violated status for auth::check guard, got: {auth_json}"
    );

    let lint_guard = run_cg(&[
        "verify",
        "--repo",
        d2s,
        "--from",
        "entry",
        "--before",
        &lint_check_id,
        "--target",
        "sink",
        "--fail-on-unsafe",
        "--json",
    ]);
    assert!(
        lint_guard.status.success(),
        "B2: entry passes through lint::check, must satisfy, got: {} {}",
        String::from_utf8_lossy(&lint_guard.stdout),
        String::from_utf8_lossy(&lint_guard.stderr)
    );
    let lint_json: Value = serde_json::from_slice(&lint_guard.stdout).expect("lint_guard json");
    assert_eq!(
        lint_json["status"], "satisfied",
        "B2: expected satisfied status for lint::check guard, got: {lint_json}"
    );
}

//! End-to-end CLI and MCP integration tests for CAPHTECH/codegraphen#26:
//! path/slice scoping for `codegraphen cycles` and `codegraphen audit`.

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const BIN: &str = env!("CARGO_BIN_EXE_codegraphen");
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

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
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "codegraphen_issue26_{tag}_{}_{nanos}_{seq}",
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
fn verify_boundary_help_feature_detection_exposes_path_flag() {
    let cycles_help = run_cg(&["cycles", "--help"]);
    assert!(cycles_help.status.success());
    let cycles_txt = String::from_utf8_lossy(&cycles_help.stdout);
    assert!(
        cycles_txt.contains("--path") && cycles_txt.contains("--scope-mode"),
        "cycles --help must expose --path and --scope-mode:\n{cycles_txt}"
    );

    let audit_help = run_cg(&["audit", "--help"]);
    assert!(audit_help.status.success());
    let audit_txt = String::from_utf8_lossy(&audit_help.stdout);
    assert!(
        audit_txt.contains("--path") && audit_txt.contains("--scope-mode"),
        "audit --help must expose --path and --scope-mode:\n{audit_txt}"
    );
}

#[test]
fn scoped_cycles_avoids_legacy_max_cycles_false_negatives_and_honors_scope_modes() {
    let dir = temp_dir("cycles_stress");
    let _guard = TempGuard(dir.clone());
    let dir_str = dir.to_str().expect("utf8");

    write_file(
        &dir,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/aaa_legacy\", \"crates/clean_slice\", \"crates/zzz_slice\"]\nresolver = \"2\"\n",
    );

    // Legacy crate with 26 disjoint 2-cycles sorting lexicographically BEFORE `zzz_slice`.
    write_file(
        &dir,
        "crates/aaa_legacy/Cargo.toml",
        "[package]\nname = \"aaa_legacy\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nzzz_slice = { path = \"../zzz_slice\" }\n",
    );
    let mut legacy_src = String::new();
    for i in 0..26 {
        legacy_src.push_str(&format!(
            "pub fn leg_{i:02}_a() {{ leg_{i:02}_b(); }}\npub fn leg_{i:02}_b() {{ leg_{i:02}_a(); }}\n"
        ));
    }
    legacy_src.push_str("pub fn bridge_to_slice() { zzz_slice::cross_entry(); }\n");
    write_file(&dir, "crates/aaa_legacy/src/lib.rs", &legacy_src);

    // Clean slice crate (no cycles).
    write_file(
        &dir,
        "crates/clean_slice/Cargo.toml",
        "[package]\nname = \"clean_slice\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &dir,
        "crates/clean_slice/src/lib.rs",
        "pub fn clean_entry() { clean_leaf(); }\npub fn clean_leaf() {}\n",
    );

    // Target slice crate with 1 internal 2-cycle AND 1 cross-boundary cycle through `aaa_legacy`.
    write_file(
        &dir,
        "crates/zzz_slice/Cargo.toml",
        "[package]\nname = \"zzz_slice\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\naaa_legacy = { path = \"../aaa_legacy\" }\n",
    );
    write_file(
        &dir,
        "crates/zzz_slice/src/internal.rs",
        "pub fn slice_a() { slice_b(); }\npub fn slice_b() { slice_a(); }\n",
    );
    write_file(
        &dir,
        "crates/zzz_slice/src/cross.rs",
        "pub fn cross_entry() { aaa_legacy::bridge_to_slice(); }\n",
    );
    write_file(
        &dir,
        "crates/zzz_slice/src/lib.rs",
        "pub mod internal;\npub mod cross;\npub use cross::cross_entry;\n",
    );

    let sync = run_cg(&["sync", "--repo", dir_str]);
    assert!(
        sync.status.success(),
        "{}",
        String::from_utf8_lossy(&sync.stderr)
    );

    // 1. Unscoped `--max-cycles 20` is saturated by legacy cycles (reproducing Issue #26).
    let unscoped = run_cg(&["cycles", "--repo", dir_str, "--max-cycles", "20", "--json"]);
    assert!(unscoped.status.success());
    let unscoped_arr: Vec<Value> = serde_json::from_slice(&unscoped.stdout).expect("unscoped json");
    assert_eq!(unscoped_arr.len(), 20);

    // 2. Clean slice returns `[]` and exits 0 under `--fail-on-cycles`.
    let clean = run_cg(&[
        "cycles",
        "--repo",
        dir_str,
        "--path",
        "crates/clean_slice/",
        "--max-cycles",
        "20",
        "--fail-on-cycles",
        "--json",
    ]);
    assert!(
        clean.status.success(),
        "clean slice must exit 0, stdout={}, stderr={}",
        String::from_utf8_lossy(&clean.stdout),
        String::from_utf8_lossy(&clean.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&clean.stdout).trim(),
        "[]",
        "verify_boundary.sh requires empty JSON array []"
    );

    // 3. Scoped `crates/zzz_slice/src/internal.rs` finds its cycle even behind 26 legacy cycles.
    let slice_internal = run_cg(&[
        "cycles",
        "--repo",
        dir_str,
        "--path",
        "crates/zzz_slice/src/internal.rs",
        "--max-cycles",
        "20",
        "--fail-on-cycles",
        "--json",
    ]);
    assert!(
        !slice_internal.status.success(),
        "scoped internal cycle must fail under --fail-on-cycles"
    );
    let internal_arr: Vec<Value> =
        serde_json::from_slice(&slice_internal.stdout).expect("valid stdout json on exit 1");
    assert_eq!(internal_arr.len(), 1);
    let verts = internal_arr[0]["vertex_cell_ids"]
        .as_array()
        .expect("vertex_cell_ids");
    assert!(
        verts
            .iter()
            .any(|v| v.as_str().unwrap_or("").contains("slice_a")),
        "expected slice_a in cycle: {internal_arr:?}"
    );

    // 4. Cross-boundary cycle: caught by `intersecting` (default), excluded by `closed`.
    let cross_inter = run_cg(&[
        "cycles",
        "--repo",
        dir_str,
        "--path",
        "crates/zzz_slice/src/cross.rs",
        "--scope-mode",
        "intersecting",
        "--fail-on-cycles",
        "--json",
    ]);
    assert!(
        !cross_inter.status.success(),
        "intersecting mode must catch slice -> legacy -> slice cycle"
    );
    let cross_arr: Vec<Value> =
        serde_json::from_slice(&cross_inter.stdout).expect("cross intersecting json");
    assert_eq!(cross_arr.len(), 1);

    let cross_closed = run_cg(&[
        "cycles",
        "--repo",
        dir_str,
        "--path",
        "crates/zzz_slice/src/cross.rs",
        "--scope-mode",
        "closed",
        "--fail-on-cycles",
        "--json",
    ]);
    assert!(
        cross_closed.status.success(),
        "closed mode must exclude cross-boundary cycle, stdout={}",
        String::from_utf8_lossy(&cross_closed.stdout)
    );
    assert_eq!(String::from_utf8_lossy(&cross_closed.stdout).trim(), "[]");
}

#[test]
fn scoped_audit_multi_crate_and_fumizuki_single_bucket_layer_order_gates() {
    // Part A: Multi-crate Rust workspace with legacy crate cycle + clean slice -> then cyclic slice.
    let multi = temp_dir("audit_multi");
    let _g1 = TempGuard(multi.clone());
    let multi_str = multi.to_str().expect("utf8");

    write_file(
        &multi,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/legacy_a\", \"crates/legacy_b\", \"crates/slice_spec\", \"crates/slice_impl\"]\nresolver = \"2\"\n",
    );
    write_file(
        &multi,
        "crates/legacy_a/Cargo.toml",
        "[package]\nname = \"legacy_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nlegacy_b = { path = \"../legacy_b\" }\n",
    );
    write_file(
        &multi,
        "crates/legacy_a/src/lib.rs",
        "pub fn la() { legacy_b::lb(); }\n",
    );
    write_file(
        &multi,
        "crates/legacy_b/Cargo.toml",
        "[package]\nname = \"legacy_b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nlegacy_a = { path = \"../legacy_a\" }\n",
    );
    write_file(
        &multi,
        "crates/legacy_b/src/lib.rs",
        "pub fn lb() { legacy_a::la(); }\n",
    );
    write_file(
        &multi,
        "crates/slice_spec/Cargo.toml",
        "[package]\nname = \"slice_spec\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &multi,
        "crates/slice_spec/src/lib.rs",
        "pub fn spec_op() -> i32 { 42 }\n",
    );
    write_file(
        &multi,
        "crates/slice_impl/Cargo.toml",
        "[package]\nname = \"slice_impl\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nslice_spec = { path = \"../slice_spec\" }\n",
    );
    write_file(
        &multi,
        "crates/slice_impl/src/lib.rs",
        "pub fn impl_op() -> i32 { slice_spec::spec_op() }\n",
    );
    assert!(run_cg(&["sync", "--repo", multi_str]).status.success());

    // Unscoped audit fails on legacy_a <-> legacy_b, and omits `scope` in JSON.
    let unscoped = run_cg(&[
        "audit",
        "--repo",
        multi_str,
        "--fail-on-layer-violation",
        "--json",
    ]);
    assert!(!unscoped.status.success());
    let uj: Value = serde_json::from_slice(&unscoped.stdout).expect("unscoped audit json");
    assert!(uj["math_summary"]["layer_order_violations"].as_u64().unwrap_or(0) > 0);
    assert!(
        uj.get("scope").is_none(),
        "unscoped audit JSON must omit `scope`: {uj}"
    );

    // Scoped audit on clean slice passes with `layer_order_violations == 0` and populated `scope`.
    let scoped_clean = run_cg(&[
        "audit",
        "--repo",
        multi_str,
        "--path",
        "crates/slice_spec/",
        "--path",
        "crates/slice_impl/",
        "--fail-on-layer-violation",
        "--json",
    ]);
    assert!(
        scoped_clean.status.success(),
        "clean slice audit must pass, stdout={}, stderr={}",
        String::from_utf8_lossy(&scoped_clean.stdout),
        String::from_utf8_lossy(&scoped_clean.stderr)
    );
    let sj: Value = serde_json::from_slice(&scoped_clean.stdout).expect("scoped audit json");
    assert_eq!(sj["math_summary"]["layer_order_violations"], 0);
    assert_eq!(sj["scope"]["mode"], "intersecting");
    assert_eq!(sj["scope"]["matched_files"], 2);
    // Verify exact regex compatibility with `verify_boundary.sh`.
    let raw_json = String::from_utf8_lossy(&scoped_clean.stdout);
    assert_eq!(
        raw_json.matches("\"layer_order_violations\"").count(),
        1,
        "JSON must have exactly one layer_order_violations key"
    );

    // Introduce reverse slice dependency -> scoped audit fails with exit 1!
    write_file(
        &multi,
        "crates/slice_spec/Cargo.toml",
        "[package]\nname = \"slice_spec\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nslice_impl = { path = \"../slice_impl\" }\n",
    );
    write_file(
        &multi,
        "crates/slice_spec/src/lib.rs",
        "pub fn spec_op() -> i32 { slice_impl::impl_op() }\n",
    );
    assert!(run_cg(&["sync", "--repo", multi_str]).status.success());
    let scoped_dirty = run_cg(&[
        "audit",
        "--repo",
        multi_str,
        "--path",
        "crates/slice_spec/",
        "--path",
        "crates/slice_impl/",
        "--fail-on-layer-violation",
        "--json",
    ]);
    assert!(
        !scoped_dirty.status.success(),
        "cyclic slice must fail under --fail-on-layer-violation"
    );
    let dj: Value = serde_json::from_slice(&scoped_dirty.stdout).expect("dirty audit json");
    assert!(dj["math_summary"]["layer_order_violations"].as_u64().unwrap_or(0) > 0);

    // Part B: Fumizuki-style single-bucket Swift repo (`Sources/*` -> `crate:Sources`,
    // `App/*` -> `crate:App`), where clean slice files (`Sources/Dict/`, `App/DictWiring/`)
    // share top-level crate buckets with legacy files (`Sources/Legacy/`, `App/LegacyHost/`)
    // that form a `crate:Sources <-> crate:App` cycle.
    let fumi = temp_dir("audit_fumizuki");
    let _g2 = TempGuard(fumi.clone());
    let fumi_str = fumi.to_str().expect("utf8");

    write_file(
        &fumi,
        "Sources/Dict/Policy.swift",
        "public func evaluatePolicy() -> Int { return 1 }\n",
    );
    write_file(
        &fumi,
        "App/DictWiring/Wiring.swift",
        "public func wirePolicy() -> Int { return evaluatePolicy() }\n",
    );
    write_file(
        &fumi,
        "Sources/Legacy/OldController.swift",
        "public func legacyRun() { legacyHostBridge() }\n",
    );
    write_file(
        &fumi,
        "App/LegacyHost/HostBridge.swift",
        "public func legacyHostBridge() {}\n",
    );
    assert!(run_cg(&["sync", "--repo", fumi_str]).status.success());

    // Repo-wide audit fails because `crate:Sources <-> crate:App` cycle exists via Legacy.
    let fumi_repo = run_cg(&[
        "audit",
        "--repo",
        fumi_str,
        "--fail-on-layer-violation",
        "--json",
    ]);
    assert!(
        !fumi_repo.status.success(),
        "repo-wide Fumizuki audit must detect crate:Sources <-> crate:App"
    );

    // Scoped audit on `Sources/Dict/` + `App/DictWiring/` passes with 0 layer violations!
    let fumi_slice = run_cg(&[
        "audit",
        "--repo",
        fumi_str,
        "--path",
        "Sources/Dict/",
        "--path",
        "App/DictWiring/",
        "--fail-on-layer-violation",
        "--json",
    ]);
    assert!(
        fumi_slice.status.success(),
        "Fumizuki slice audit must pass despite legacy crate:Sources -> crate:App, stdout={}, stderr={}",
        String::from_utf8_lossy(&fumi_slice.stdout),
        String::from_utf8_lossy(&fumi_slice.stderr)
    );
    let fj: Value = serde_json::from_slice(&fumi_slice.stdout).expect("fumi slice json");
    assert_eq!(fj["math_summary"]["layer_order_violations"], 0);
}

#[test]
fn scoped_cycles_and_audit_fail_closed_on_zero_match_and_invalid_globs() {
    let dir = temp_dir("fail_closed");
    let _guard = TempGuard(dir.clone());
    let dir_str = dir.to_str().expect("utf8");

    write_file(&dir, "src/lib.rs", "pub fn ok() -> i32 { 1 }\n");
    assert!(run_cg(&["sync", "--repo", dir_str]).status.success());

    for cmd in ["cycles", "audit"] {
        for bad_pat in ["", "/", "./", "crtaes/typo/", "src/[unclosed/"] {
            let out = run_cg(&[cmd, "--repo", dir_str, "--path", bad_pat, "--json"]);
            assert!(
                !out.status.success(),
                "{cmd} --path {bad_pat:?} must fail closed, stdout={}",
                String::from_utf8_lossy(&out.stdout)
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("codegraphen error"),
                "expected error on stderr for {cmd} --path {bad_pat:?}, got: {stderr}"
            );
        }
    }
}

#[test]
fn mcp_full_and_core_presets_support_scoped_cycles_and_audit() {
    let dir = temp_dir("mcp_scoped");
    let _guard = TempGuard(dir.clone());
    let dir_str = dir.to_str().expect("utf8");

    write_file(
        &dir,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/legacy\", \"crates/clean\"]\nresolver = \"2\"\n",
    );
    write_file(
        &dir,
        "crates/legacy/Cargo.toml",
        "[package]\nname = \"legacy\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &dir,
        "crates/legacy/src/lib.rs",
        "pub fn leg_a() { leg_b(); }\npub fn leg_b() { leg_a(); }\n",
    );
    write_file(
        &dir,
        "crates/clean/Cargo.toml",
        "[package]\nname = \"clean\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &dir,
        "crates/clean/src/lib.rs",
        "pub fn clean_a() { clean_b(); }\npub fn clean_b() {}\n",
    );
    assert!(run_cg(&["sync", "--repo", dir_str]).status.success());

    for preset in ["full", "core"] {
        let mut child = Command::new(BIN)
            .args(["--repo", dir_str, "mcp", "--preset", preset])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn mcp");
        let mut stdin = child.stdin.take().expect("stdin");
        let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

        let mut send = |req: Value| -> Value {
            writeln!(stdin, "{req}").expect("write");
            stdin.flush().expect("flush");
            let mut line = String::new();
            reader.read_line(&mut line).expect("read");
            serde_json::from_str(&line).expect("json")
        };

        let _ = send(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05" }
        }));

        // Verify schemas expose `paths` and `scope_mode`.
        let list = send(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }));
        let tools = list["result"]["tools"].as_array().expect("tools");
        let (cycles_tool, audit_tool) = if preset == "full" {
            ("codegraph_cycles", "codegraph_audit")
        } else {
            ("codegraph_flow", "codegraph_analyze")
        };
        for expected_name in [cycles_tool, audit_tool] {
            let tool = tools
                .iter()
                .find(|t| t["name"] == expected_name)
                .unwrap_or_else(|| panic!("missing tool {expected_name} in preset {preset}"));
            let props = &tool["inputSchema"]["properties"];
            assert!(
                props.get("paths").is_some() && props.get("scope_mode").is_some(),
                "{expected_name} ({preset}) must expose paths & scope_mode: {props}"
            );
        }

        // Scoped cycles on clean slice -> "no cycles found".
        let mut cycles_args = json!({ "paths": ["crates/clean/"], "scope_mode": "intersecting" });
        if preset == "core" {
            cycles_args["mode"] = json!("cycles");
        }
        let c_clean = send(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": cycles_tool, "arguments": cycles_args }
        }));
        assert_eq!(c_clean["result"]["isError"], false);
        assert_eq!(c_clean["result"]["content"][0]["text"], "no cycles found");

        // Scoped cycles on legacy slice -> detects leg_a <-> leg_b.
        let mut leg_args = json!({ "paths": ["crates/legacy/"] });
        if preset == "core" {
            leg_args["mode"] = json!("cycles");
        }
        let c_leg = send(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": cycles_tool, "arguments": leg_args }
        }));
        assert_eq!(c_leg["result"]["isError"], false);
        assert!(c_leg["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("leg_a"));

        // Scoped audit on clean slice -> includes scope line and layer_violations=0.
        let mut audit_args = json!({ "paths": ["crates/clean/"], "scope_mode": "closed" });
        if preset == "core" {
            audit_args["mode"] = json!("audit");
        }
        let a_clean = send(json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": audit_tool, "arguments": audit_args }
        }));
        assert_eq!(a_clean["result"]["isError"], false);
        let audit_txt = a_clean["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(
            audit_txt.contains("scope: [crates/clean/] (mode=closed")
                && audit_txt.contains("layer_violations=0"),
            "unexpected scoped audit text ({preset}):\n{audit_txt}"
        );

        // Zero-match glob returns MCP isError=true.
        let mut bad_args = json!({ "paths": ["crates/does_not_exist/"] });
        if preset == "core" {
            bad_args["mode"] = json!("audit");
        }
        let bad = send(json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": audit_tool, "arguments": bad_args }
        }));
        assert_eq!(bad["result"]["isError"], true);

        drop(stdin);
        let status = child.wait().expect("wait mcp");
        assert!(status.success());
    }
}

#[test]
fn scoped_depends_on_cycles_derive_crate_edges_from_supporting_files() {
    let fumi = temp_dir("depends_on_fumizuki");
    let _guard = TempGuard(fumi.clone());
    let fumi_str = fumi.to_str().expect("utf8");

    // `Sources/Dict/` and `Sources/Legacy/` both map to `crate:Sources`.
    // `App/DictWiring/` and `App/LegacyHost/` both map to `crate:App`.
    // Only the legacy files create `crate:Sources -> crate:App`.
    write_file(
        &fumi,
        "Sources/Dict/Policy.swift",
        "public func evaluatePolicy() -> Int { return 1 }\n",
    );
    write_file(
        &fumi,
        "App/DictWiring/Wiring.swift",
        "public func wirePolicy() -> Int { return evaluatePolicy() }\n",
    );
    write_file(
        &fumi,
        "Sources/Legacy/OldController.swift",
        "public func legacyRun() { legacyHostBridge() }\n",
    );
    write_file(
        &fumi,
        "App/LegacyHost/HostBridge.swift",
        "public func legacyHostBridge() {}\n",
    );
    assert!(run_cg(&["sync", "--repo", fumi_str]).status.success());

    // Unscoped `cycles --relation depends_on` sees the repo-wide `crate:App <-> crate:Sources` cycle.
    let unscoped = run_cg(&[
        "cycles",
        "--repo",
        fumi_str,
        "--relation",
        "depends_on",
        "--fail-on-cycles",
        "--json",
    ]);
    assert!(
        !unscoped.status.success(),
        "unscoped depends_on cycles must detect crate:App <-> crate:Sources"
    );

    // Scoped `cycles --relation depends_on --path Sources/Dict/` MUST pass because
    // `Sources/Dict/Policy.swift` has no outgoing edge supporting `crate:Sources -> crate:App`.
    let scoped_clean = run_cg(&[
        "cycles",
        "--repo",
        fumi_str,
        "--relation",
        "depends_on",
        "--path",
        "Sources/Dict/",
        "--fail-on-cycles",
        "--json",
    ]);
    assert!(
        scoped_clean.status.success(),
        "clean slice must not inherit unrelated crate cycle, stdout={}, stderr={}",
        String::from_utf8_lossy(&scoped_clean.stdout),
        String::from_utf8_lossy(&scoped_clean.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&scoped_clean.stdout).trim(), "[]");

    // Once `Sources/Dict/Policy.swift` actually depends back on `App/DictWiring/Wiring.swift`,
    // `intersecting` catches the cycle while `closed` excludes the cross-boundary cycle.
    write_file(
        &fumi,
        "Sources/Dict/Policy.swift",
        "public func evaluatePolicy() -> Int { return wirePolicy() }\n",
    );
    assert!(run_cg(&["sync", "--repo", fumi_str]).status.success());

    let scoped_inter = run_cg(&[
        "cycles",
        "--repo",
        fumi_str,
        "--relation",
        "depends_on",
        "--path",
        "Sources/Dict/",
        "--scope-mode",
        "intersecting",
        "--fail-on-cycles",
        "--json",
    ]);
    assert!(
        !scoped_inter.status.success(),
        "intersecting depends_on must catch slice-supported cycle"
    );

    let scoped_closed = run_cg(&[
        "cycles",
        "--repo",
        fumi_str,
        "--relation",
        "depends_on",
        "--path",
        "Sources/Dict/",
        "--scope-mode",
        "closed",
        "--fail-on-cycles",
        "--json",
    ]);
    assert!(
        scoped_closed.status.success(),
        "closed depends_on must exclude cross-boundary cycle, stdout={}",
        String::from_utf8_lossy(&scoped_closed.stdout)
    );
    assert_eq!(String::from_utf8_lossy(&scoped_closed.stdout).trim(), "[]");

    // Part B: 3-crate intersecting cycle `crate_a -> crate_b -> crate_c -> crate_a` where
    // selected files in `crate_a` support `A -> B` and `C -> A`, while `B -> C` is supported
    // solely by unselected files. `intersecting` MUST detect the crate cycle; `closed` excludes it.
    let tri = temp_dir("depends_on_three_crate");
    let _tri_guard = TempGuard(tri.clone());
    let tri_str = tri.to_str().expect("utf8");

    write_file(
        &tri,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/crate_a\", \"crates/crate_b\", \"crates/crate_c\"]\nresolver = \"2\"\n",
    );
    write_file(
        &tri,
        "crates/crate_a/Cargo.toml",
        "[package]\nname = \"crate_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncrate_b = { path = \"../crate_b\" }\n",
    );
    write_file(
        &tri,
        "crates/crate_a/src/out.rs",
        "pub fn call_b() { crate_b::from_b(); }\n",
    );
    write_file(
        &tri,
        "crates/crate_a/src/in_entry.rs",
        "pub fn entry_from_c() {}\n",
    );
    write_file(
        &tri,
        "crates/crate_a/src/lib.rs",
        "pub mod out;\npub mod in_entry;\n",
    );
    write_file(
        &tri,
        "crates/crate_b/Cargo.toml",
        "[package]\nname = \"crate_b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncrate_c = { path = \"../crate_c\" }\n",
    );
    write_file(
        &tri,
        "crates/crate_b/src/lib.rs",
        "pub mod clean;\npub fn from_b() { crate_c::from_c(); }\n",
    );
    write_file(
        &tri,
        "crates/crate_b/src/clean.rs",
        "pub fn unrelated_clean_helper() -> i32 { 7 }\n",
    );
    write_file(
        &tri,
        "crates/crate_c/Cargo.toml",
        "[package]\nname = \"crate_c\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncrate_a = { path = \"../crate_a\" }\n",
    );
    write_file(
        &tri,
        "crates/crate_c/src/lib.rs",
        "pub fn from_c() { crate_a::in_entry::entry_from_c(); }\n",
    );
    assert!(run_cg(&["sync", "--repo", tri_str]).status.success());

    // Notice there is NO file-level cycle (out.rs -> crate_b -> crate_c -> in_entry.rs),
    // ONLY the 3-crate cycle `crate_a -> crate_b -> crate_c -> crate_a`!
    let tri_inter = run_cg(&[
        "cycles",
        "--repo",
        tri_str,
        "--relation",
        "depends_on",
        "--path",
        "crates/crate_a/src/out.rs",
        "--path",
        "crates/crate_a/src/in_entry.rs",
        "--scope-mode",
        "intersecting",
        "--fail-on-cycles",
        "--json",
    ]);
    assert!(
        !tri_inter.status.success(),
        "intersecting depends_on must detect 3-crate cycle A -> B -> C -> A via intermediate B -> C, stdout={}",
        String::from_utf8_lossy(&tri_inter.stdout)
    );
    let tri_cycles: Vec<Value> =
        serde_json::from_slice(&tri_inter.stdout).expect("tri cycles json");
    assert!(
        tri_cycles.iter().any(|c| {
            c["vertex_cell_ids"]
                .as_array()
                .is_some_and(|v| v.len() == 3 && v.iter().any(|x| x == "crate:crate_a"))
        }),
        "expected 3-crate cycle containing crate:crate_a, got: {tri_cycles:?}"
    );

    // Expanding the scope with an unrelated clean file in `crate_b` MUST preserve the
    // intersecting 3-crate cycle (monotonicity).
    let tri_expanded = run_cg(&[
        "cycles",
        "--repo",
        tri_str,
        "--relation",
        "depends_on",
        "--path",
        "crates/crate_a/src/out.rs",
        "--path",
        "crates/crate_a/src/in_entry.rs",
        "--path",
        "crates/crate_b/src/clean.rs",
        "--scope-mode",
        "intersecting",
        "--fail-on-cycles",
        "--json",
    ]);
    assert!(
        !tri_expanded.status.success(),
        "expanding scope with unrelated crate_b/src/clean.rs must still detect A -> B -> C -> A, stdout={}",
        String::from_utf8_lossy(&tri_expanded.stdout)
    );
    let tri_exp_cycles: Vec<Value> =
        serde_json::from_slice(&tri_expanded.stdout).expect("tri expanded cycles json");
    assert!(
        tri_exp_cycles.iter().any(|c| {
            c["vertex_cell_ids"]
                .as_array()
                .is_some_and(|v| v.len() == 3 && v.iter().any(|x| x == "crate:crate_a"))
        }),
        "expected 3-crate cycle after scope expansion, got: {tri_exp_cycles:?}"
    );

    let tri_closed = run_cg(&[
        "cycles",
        "--repo",
        tri_str,
        "--relation",
        "depends_on",
        "--path",
        "crates/crate_a/src/out.rs",
        "--path",
        "crates/crate_a/src/in_entry.rs",
        "--scope-mode",
        "closed",
        "--fail-on-cycles",
        "--json",
    ]);
    assert!(
        tri_closed.status.success(),
        "closed depends_on must exclude 3-crate cross-boundary cycle, stdout={}",
        String::from_utf8_lossy(&tri_closed.stdout)
    );
    assert_eq!(String::from_utf8_lossy(&tri_closed.stdout).trim(), "[]");
}

#[test]
fn scoped_audit_invariants_honor_dual_scopes_closed_mode_and_direct_witnesses() {
    let dir = temp_dir("scoped_invariants");
    let _guard = TempGuard(dir.clone());
    let dir_str = dir.to_str().expect("utf8");

    write_file(
        &dir,
        ".codegraphen.toml",
        r#"
[[invariants]]
id = "no-domain-cycles"
kind = "acyclic"
scope = "src/domain"
severity = "high"

[[invariants]]
id = "no-api-to-db"
kind = "forbidden"
from = "src/api"
to = "src/db"
severity = "high"
max_depth = 6

[[invariants]]
id = "must-auth-before-db"
kind = "always_before"
from = "src/api"
guard = "require_auth"
to = "src/db"
severity = "critical"
max_depth = 6
"#,
    );

    // 55 pure-legacy cycles inside `src/domain/aaa_legacy.rs` (exceeding any fixed 50-cycle cap)
    // plus one cross-scope cycle `src/domain/zzz_bridge.rs::dom_bridge <-> src/slice/cycle.rs::slice_cycle`
    // where DIFFERENT vertices satisfy `rule.scope = "src/domain"` vs `--path src/slice/`.
    let mut legacy_cycles = String::new();
    for i in 0..55 {
        legacy_cycles.push_str(&format!(
            "pub fn leg_{i:02}_a() {{ leg_{i:02}_b(); }}\npub fn leg_{i:02}_b() {{ leg_{i:02}_a(); }}\n"
        ));
    }
    write_file(&dir, "src/domain/aaa_legacy.rs", &legacy_cycles);
    write_file(
        &dir,
        "src/domain/zzz_bridge.rs",
        "pub fn dom_bridge() { crate::slice::cycle::slice_cycle(); }\n",
    );
    write_file(
        &dir,
        "src/slice/cycle.rs",
        "pub fn slice_cycle() { crate::domain::zzz_bridge::dom_bridge(); }\n",
    );

    // Legacy `forbidden` & `always_before` violation sorting lexicographically BEFORE slice,
    // plus an internal slice violation AND a cross-boundary slice violation through `src/mid/outside.rs`.
    write_file(
        &dir,
        "src/api/aaa_legacy.rs",
        "pub fn aaa_legacy_api() { crate::db::aaa_legacy::aaa_legacy_db(); }\n",
    );
    write_file(
        &dir,
        "src/db/aaa_legacy.rs",
        "pub fn aaa_legacy_db() {}\n",
    );
    write_file(
        &dir,
        "src/auth/guard.rs",
        "pub fn require_auth() {}\n",
    );
    write_file(
        &dir,
        "src/api/zzz_slice.rs",
        "pub fn zzz_slice_api() { crate::db::zzz_slice::zzz_slice_db(); }\n",
    );
    write_file(
        &dir,
        "src/db/zzz_slice.rs",
        "pub fn zzz_slice_db() {}\n",
    );
    write_file(
        &dir,
        "src/api/cross_slice.rs",
        "pub fn cross_api() { crate::mid::outside::relay(); }\n",
    );
    write_file(
        &dir,
        "src/mid/outside.rs",
        "pub fn relay() { crate::db::cross_slice::cross_db(); }\n",
    );
    write_file(
        &dir,
        "src/db/cross_slice.rs",
        "pub fn cross_db() {}\n",
    );

    assert!(run_cg(&["sync", "--repo", dir_str]).status.success());

    let violation_rule_ids = |v: &Value| -> Vec<String> {
        v.get("invariant_violations")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| item["rule_id"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };

    // 1. Dual-scope acyclic rule: `src/slice/` must detect `dom_bridge <-> slice_cycle`
    // in `intersecting` mode even behind 55 legacy cycles in `src/domain/`, and exclude it in `closed` mode.
    let slice_inter = run_cg(&[
        "audit",
        "--repo",
        dir_str,
        "--path",
        "src/slice/",
        "--scope-mode",
        "intersecting",
        "--json",
    ]);
    assert!(slice_inter.status.success());
    let sj_inter: Value = serde_json::from_slice(&slice_inter.stdout).expect("slice inter json");
    let inter_rules = violation_rule_ids(&sj_inter);
    assert!(
        inter_rules.iter().any(|r| r == "no-domain-cycles"),
        "intersecting audit must find dual-scope cycle past 55 legacy cycles: {inter_rules:?}"
    );

    let slice_closed = run_cg(&[
        "audit",
        "--repo",
        dir_str,
        "--path",
        "src/slice/",
        "--scope-mode",
        "closed",
        "--json",
    ]);
    assert!(slice_closed.status.success());
    let sj_closed: Value = serde_json::from_slice(&slice_closed.stdout).expect("slice closed json");
    let closed_rules = violation_rule_ids(&sj_closed);
    assert!(
        !closed_rules.iter().any(|r| r == "no-domain-cycles"),
        "closed audit must exclude cross-boundary cycle through src/domain: {closed_rules:?}"
    );

    // 2. Direct scoped witness search: `zzz_slice` must detect BOTH `forbidden` and `always_before`
    // violations despite the lexicographically earlier `aaa_legacy` violation.
    let zzz_audit = run_cg(&[
        "audit",
        "--repo",
        dir_str,
        "--path",
        "src/api/zzz_slice.rs",
        "--path",
        "src/db/zzz_slice.rs",
        "--scope-mode",
        "closed",
        "--json",
    ]);
    assert!(zzz_audit.status.success());
    let zj: Value = serde_json::from_slice(&zzz_audit.stdout).expect("zzz json");
    let z_rules = violation_rule_ids(&zj);
    assert!(
        z_rules.iter().any(|r| r == "no-api-to-db")
            && z_rules.iter().any(|r| r == "must-auth-before-db"),
        "direct scoped search must not be masked by legacy violation: {z_rules:?}"
    );

    // 3. Closed scope mode on `forbidden` / `always_before`: path `cross_api -> relay -> cross_db`
    // goes through out-of-scope `src/mid/outside.rs`, so `intersecting` catches it while `closed` excludes it.
    let cross_inter = run_cg(&[
        "audit",
        "--repo",
        dir_str,
        "--path",
        "src/api/cross_slice.rs",
        "--path",
        "src/db/cross_slice.rs",
        "--scope-mode",
        "intersecting",
        "--json",
    ]);
    assert!(cross_inter.status.success());
    let ci: Value = serde_json::from_slice(&cross_inter.stdout).expect("cross inter json");
    let ci_rules = violation_rule_ids(&ci);
    assert!(
        ci_rules.iter().any(|r| r == "no-api-to-db")
            && ci_rules.iter().any(|r| r == "must-auth-before-db"),
        "intersecting audit must detect cross-boundary forbidden/always_before: {ci_rules:?}"
    );

    let cross_closed = run_cg(&[
        "audit",
        "--repo",
        dir_str,
        "--path",
        "src/api/cross_slice.rs",
        "--path",
        "src/db/cross_slice.rs",
        "--scope-mode",
        "closed",
        "--json",
    ]);
    assert!(cross_closed.status.success());
    let cc: Value = serde_json::from_slice(&cross_closed.stdout).expect("cross closed json");
    let cc_rules = violation_rule_ids(&cc);
    assert!(
        !cc_rules.iter().any(|r| r == "no-api-to-db")
            && !cc_rules.iter().any(|r| r == "must-auth-before-db"),
        "closed audit must exclude path traversing out-of-scope src/mid/outside.rs: {cc_rules:?}"
    );
}

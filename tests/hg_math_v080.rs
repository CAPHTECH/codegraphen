//! Integration tests for `codegraphen v0.8.0` / HigherGraphen `v0.14.0`.

use codegraphen::scip::{decode_scip_index, scip_index_to_evidence};
use codegraphen::{sync_repository, AnalyzerRegistry, CodeGraphDb, CodeGraphQuery};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("codegraphen_v080_{name}_{nanos}"));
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

fn push_varint(out: &mut Vec<u8>, mut val: u64) {
    loop {
        let mut b = (val & 0x7f) as u8;
        val >>= 7;
        if val != 0 {
            b |= 0x80;
        }
        out.push(b);
        if val == 0 {
            break;
        }
    }
}

fn push_bytes_field(out: &mut Vec<u8>, field: u64, bytes: &[u8]) {
    push_varint(out, (field << 3) | 2);
    push_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn push_varint_field(out: &mut Vec<u8>, field: u64, val: u64) {
    push_varint(out, field << 3);
    push_varint(out, val);
}

fn encode_scip_occ(line0: u64, symbol: &str, roles: u64) -> Vec<u8> {
    let mut range = Vec::new();
    push_varint(&mut range, line0);
    push_varint(&mut range, 0);
    push_varint(&mut range, 4);
    let mut occ = Vec::new();
    push_bytes_field(&mut occ, 1, &range);
    push_bytes_field(&mut occ, 2, symbol.as_bytes());
    if roles != 0 {
        push_varint_field(&mut occ, 3, roles);
    }
    occ
}

fn encode_scip_rel(symbol: &str, is_impl: bool) -> Vec<u8> {
    let mut rel = Vec::new();
    push_bytes_field(&mut rel, 1, symbol.as_bytes());
    if is_impl {
        push_varint_field(&mut rel, 3, 1);
    }
    rel
}

fn encode_scip_sym(symbol: &str, rels: &[(&str, bool)]) -> Vec<u8> {
    let mut sym = Vec::new();
    push_bytes_field(&mut sym, 1, symbol.as_bytes());
    for (target, is_impl) in rels {
        let r = encode_scip_rel(target, *is_impl);
        push_bytes_field(&mut sym, 3, &r);
    }
    sym
}

fn encode_test_scip_index() -> Vec<u8> {
    let mut doc = Vec::new();
    push_bytes_field(&mut doc, 1, b"src/lib.rs");
    // line 1 (0-based 0): def callee, line 2 (0-based 1): def caller, line 3 (0-based 2): call callee
    push_bytes_field(&mut doc, 2, &encode_scip_occ(0, "rust crate/callee().", 1));
    push_bytes_field(&mut doc, 2, &encode_scip_occ(1, "rust crate/caller().", 1));
    push_bytes_field(&mut doc, 2, &encode_scip_occ(2, "rust crate/callee().", 0));
    push_bytes_field(
        &mut doc,
        3,
        &encode_scip_sym("rust crate/caller().", &[("rust crate/callee().", true)]),
    );
    let mut index = Vec::new();
    push_bytes_field(&mut index, 2, &doc);
    index
}

fn load_all_metrics(db: &CodeGraphDb) -> BTreeMap<String, (i64, i64, i64)> {
    let mut stmt = db
        .space_store()
        .connection()
        .prepare("SELECT cell_id, in_deg, out_deg, two_hop_in FROM symbol_metrics")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

#[test]
fn scip_binary_decoder_evidence_ingest_and_sync_auto_ingest() {
    let root = temp_dir("scip");
    let db_path = root.join(".codegraphen/index.db");
    write_file(
        &root,
        "src/lib.rs",
        "pub fn callee() -> i32 { 1 }\npub fn caller() -> i32 {\n    callee()\n}\n",
    );
    let scip_bytes = encode_test_scip_index();
    let decoded = decode_scip_index(&scip_bytes).unwrap();
    assert_eq!(decoded.documents.len(), 1);
    assert_eq!(decoded.documents[0].occurrences.len(), 3);
    assert_eq!(decoded.documents[0].symbols.len(), 1);

    let scip_path = root.join(".codegraphen/index.scip");
    std::fs::create_dir_all(scip_path.parent().unwrap()).unwrap();
    std::fs::write(&scip_path, &scip_bytes).unwrap();

    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(&root, &db_path, &reg).unwrap();
    let db = CodeGraphDb::open(&db_path).unwrap();
    let evs = scip_index_to_evidence(&db, &decoded, "index.scip", 100).unwrap();
    assert!(!evs.is_empty(), "expected mapped SCIP evidence records");
    assert!(db.count_evidence_records().unwrap() >= 1);

    let q = CodeGraphQuery::open(&db_path).unwrap();
    let rep = q
        .evidence("ingest", Some("scip"), Some(&scip_path), 10)
        .unwrap();
    assert_eq!(rep.action, "ingest");
    assert!(rep.record_count >= 1);
    assert!(rep.by_kind.contains_key("scip"));

    std::fs::remove_dir_all(root).ok();
}

#[test]
fn incremental_zset_symbol_metrics_matches_full_reindex() {
    let root = temp_dir("zset_parity");
    let db_inc = root.join(".codegraphen/inc.db");
    let db_full = root.join(".codegraphen/full.db");
    let reg = AnalyzerRegistry::with_defaults();

    write_file(&root, "src/a.rs", "pub fn leaf() -> i32 { 1 }\n");
    write_file(&root, "src/b.rs", "pub fn mid() -> i32 { leaf() }\n");
    write_file(&root, "src/c.rs", "pub fn top() -> i32 { mid() }\n");
    sync_repository(&root, &db_inc, &reg).unwrap();

    // Mutate incrementally: add d.rs calling mid(), modify a.rs, delete c.rs
    write_file(&root, "src/d.rs", "pub fn extra() -> i32 { mid() }\n");
    write_file(
        &root,
        "src/a.rs",
        "pub fn leaf() -> i32 { 2 }\npub fn leaf2() -> i32 { leaf() }\n",
    );
    std::fs::remove_file(root.join("src/c.rs")).unwrap();
    sync_repository(&root, &db_inc, &reg).unwrap();

    // Full fresh index
    sync_repository(&root, &db_full, &reg).unwrap();

    let inc_metrics = load_all_metrics(&CodeGraphDb::open(&db_inc).unwrap());
    let full_metrics = load_all_metrics(&CodeGraphDb::open(&db_full).unwrap());
    assert!(!full_metrics.is_empty());
    assert_eq!(
        inc_metrics, full_metrics,
        "incremental Z-set symbol_metrics diverged from full reindex"
    );

    std::fs::remove_dir_all(root).ok();
}

#[test]
fn indirect_capture_path_bottleneck_cut_and_soundness_certificate() {
    let root = temp_dir("indirect");
    let db_path = root.join(".codegraphen/index.db");
    let reg = AnalyzerRegistry::with_defaults();

    write_file(
        &root,
        "src/lib.rs",
        r#"
pub trait Runner { fn run(&self) -> i32; }
pub struct Alpha;
impl Runner for Alpha {
    fn run(&self) -> i32 { leaf() }
}
pub fn leaf() -> i32 { 42 }
pub fn mid(r: &impl Runner) -> i32 { r.run() }
pub fn top(raw: &str, r: &dyn Runner) -> i32 {
    let _ = raw.parse::<i32>();
    mid(r)
}
"#,
    );
    sync_repository(&root, &db_path, &reg).unwrap();
    let q = CodeGraphQuery::open(&db_path).unwrap();

    let p = q
        .path_with_options("top", "leaf", "calls", 8, true)
        .unwrap();
    assert!(
        p.reachable,
        "expected path top -> ... -> leaf with indirect edges"
    );
    assert!(
        p.bottleneck_summary.is_some(),
        "expected 1-line bottleneck_summary on multi-hop path"
    );

    let c = q.cut_with_options("top", "leaf", 8, true).unwrap();
    assert!(c.reachable);

    let imp = q.impact("leaf", 3).unwrap();
    assert!(imp.soundness_certificate.is_some());

    let p_direct = q
        .path_with_options("top", "Runner::run", "calls", 8, false)
        .unwrap();
    let p_ind = q
        .path_with_options("top", "Runner::run", "calls", 8, true)
        .unwrap();
    assert!(p_ind.reachable || !p_direct.reachable);

    std::fs::remove_dir_all(root).ok();
}

#[test]
fn diff_impact_contract_deltas_and_all_topology_modes_work() {
    let root = temp_dir("math_v080");
    let db_path = root.join(".codegraphen/index.db");
    let reg = AnalyzerRegistry::with_defaults();

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    write_file(
        &root,
        "src/storage.rs",
        "pub fn write_row(id: i32) -> i32 { std::fs::read_to_string(\"x\").unwrap().len() as i32 + id }\n",
    );
    write_file(
        &root,
        "src/main.rs",
        "mod storage;\npub fn handler(id: i32) -> i32 { storage::write_row(id) }\npub fn clone_a() -> i32 { storage::write_row(1) }\npub fn clone_b() -> i32 { storage::write_row(1) }\nfn main() { let _ = handler(1); }\n",
    );
    run_git(&["init"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);

    // Second commit modifies storage.rs + main.rs (creates co-change & contract delta).
    write_file(
        &root,
        "src/storage.rs",
        "pub fn write_row(id: i32, flag: bool) -> i32 { if flag { std::fs::read_to_string(\"x\").unwrap().len() as i32 } else { id } }\n",
    );
    write_file(
        &root,
        "src/main.rs",
        "mod storage;\npub fn handler(id: i32) -> i32 { storage::write_row(id, true) }\npub fn clone_a() -> i32 { storage::write_row(1, false) }\npub fn clone_b() -> i32 { storage::write_row(1, false) }\nfn main() { let _ = handler(1); }\n",
    );
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "add flag"]);

    // Third commit modifies both again so cochange count >= 2.
    write_file(
        &root,
        "src/storage.rs",
        "pub fn write_row(id: i32, flag: bool) -> i32 { if flag { std::fs::read_to_string(\"y\").unwrap().len() as i32 } else { id } }\n",
    );
    write_file(
        &root,
        "src/main.rs",
        "mod storage;\npub fn handler(id: i32) -> i32 { storage::write_row(id, false) }\npub fn clone_a() -> i32 { storage::write_row(1, false) }\npub fn clone_b() -> i32 { storage::write_row(1, false) }\nfn main() { let _ = handler(1); }\n",
    );
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "tweak"]);

    sync_repository(&root, &db_path, &reg).unwrap();
    let q = CodeGraphQuery::open(&db_path).unwrap();

    let diff = q
        .diff_impact(Some(&root), &[], Some("HEAD~2"), 3, None)
        .unwrap();
    assert!(
        !diff.contract_deltas.is_empty(),
        "expected inline contract_deltas from git diff"
    );
    assert!(
        diff.contract_deltas
            .iter()
            .any(|l| l.contains("pub fn write_row")),
        "expected write_row signature delta, got {:?}",
        diff.contract_deltas
    );

    for mode in ["sheaf", "dowker", "egraph", "cochange", "dbsp"] {
        let rep = q
            .topology(mode, Some("write_row"), None, &[], &[], &[], 20)
            .unwrap();
        assert_eq!(rep.analysis, mode);
        assert!(!rep.summary.is_empty(), "empty summary for mode {mode}");
        if mode == "cochange" {
            assert!(
                rep.summary.contains("association") || rep.summary.contains("Unreviewed"),
                "expected explicit association/unreviewed caveat in cochange summary: {}",
                rep.summary
            );
        }
        if mode == "dbsp" {
            assert!(
                rep.summary.contains("parity=true"),
                "expected dbsp parity=true, got {}",
                rep.summary
            );
        }
    }

    std::fs::remove_dir_all(root).ok();
}

#[test]
fn topology_target_uses_bounded_k_hop_subgraph_isolation() {
    let root = temp_dir("topology_khop_isolation");
    let db_path = root.join(".codegraphen/index.db");
    let reg = AnalyzerRegistry::with_defaults();

    write_file(
        &root,
        "src/cluster_a.rs",
        "pub fn a_leaf() -> usize { std::fs::read_to_string(\"a\").unwrap_or_default().len() }\npub fn a_entry() -> usize { a_leaf() }\n",
    );
    write_file(
        &root,
        "src/cluster_b.rs",
        "pub fn b_leaf() -> usize { 1 }\npub fn b_clone1() -> usize { b_leaf() }\npub fn b_clone2() -> usize { b_leaf() }\n",
    );
    write_file(
        &root,
        "src/lib.rs",
        "pub mod cluster_a;\npub mod cluster_b;\n",
    );
    sync_repository(&root, &db_path, &reg).unwrap();
    let q = CodeGraphQuery::open(&db_path).unwrap();

    let egraph = q
        .topology("egraph", Some("b_leaf"), None, &[], &[], &[], 20)
        .unwrap();
    assert!(
        egraph.summary.contains("(1 collapsed)") || egraph.summary.contains("3->"),
        "expected isolated cluster_b quotient, got {}",
        egraph.summary
    );
    assert!(
        !egraph.details.iter().any(|d| d.contains("a_")),
        "cluster_a leaked into target=b_leaf egraph: {:?}",
        egraph.details
    );

    let sheaf = q
        .topology("sheaf", Some("a_leaf"), None, &[], &[], &[], 20)
        .unwrap();
    assert!(
        !sheaf.details.iter().any(|d| d.contains("b_")),
        "cluster_b leaked into target=a_leaf sheaf: {:?}",
        sheaf.details
    );

    std::fs::remove_dir_all(root).ok();
}

#[test]
fn mcp_keeps_20_tools_and_exposes_v080_enums() {
    let bin = env!("CARGO_BIN_EXE_codegraphen");
    let root = temp_dir("mcp_v080");
    write_file(&root, "src/lib.rs", "pub fn ok() {}\n");

    let mut child = Command::new(bin)
        .args(["--repo"])
        .arg(&root)
        .args(["mcp", "--auto-sync"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}})
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let val: Value = serde_json::from_str(&line).unwrap();
    let tools = val["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 20, "MCP tool count must stay strictly at 20");

    let topo = tools
        .iter()
        .find(|t| t["name"] == "codegraph_topology")
        .unwrap();
    let topo_enum: Vec<&str> = topo["inputSchema"]["properties"]["analysis"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for required in ["dowker", "egraph", "cochange", "dbsp", "sheaf"] {
        assert!(
            topo_enum.contains(&required),
            "missing topology enum {required}"
        );
    }

    let ev = tools
        .iter()
        .find(|t| t["name"] == "codegraph_evidence")
        .unwrap();
    let ev_enum: Vec<&str> = ev["inputSchema"]["properties"]["format"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(ev_enum.contains(&"scip"), "missing evidence format scip");

    for tool_name in ["codegraph_path", "codegraph_cut"] {
        let t = tools.iter().find(|t| t["name"] == tool_name).unwrap();
        assert!(
            t["inputSchema"]["properties"]["include_indirect"].is_object(),
            "missing include_indirect on {tool_name}"
        );
    }

    drop(stdin);
    assert!(child.wait().unwrap().success());
    std::fs::remove_dir_all(root).ok();
}

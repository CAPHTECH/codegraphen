//! Integration tests for `codegraphen v0.7.0` / HigherGraphen `v0.13.0` mathematical workflows.

use codegraphen::{sync_repository, AnalyzerRegistry, CodeGraphDb, CodeGraphQuery};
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
    let dir = std::env::temp_dir().join(format!("codegraphen_v070_{name}_{nanos}"));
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

fn setup_repo(name: &str) -> (PathBuf, PathBuf) {
    let root = temp_dir(name);
    let db = root.join(".codegraphen/index.db");
    write_file(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\n",
    );
    write_file(
        &root,
        "crates/a/Cargo.toml",
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &root,
        "crates/b/Cargo.toml",
        "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\na = { path = \"../a\" }\n",
    );
    write_file(
        &root,
        "crates/a/src/lib.rs",
        r#"
pub fn core_leaf() -> i32 { 1 }

#[cfg(feature = "extra")]
pub fn extra_feat() -> i32 { core_leaf() }

pub fn mid_a() -> i32 { core_leaf() }
pub fn mid_b() -> i32 { core_leaf() }
pub fn helper_c() -> i32 { core_leaf() }
"#,
    );
    write_file(
        &root,
        "crates/b/src/lib.rs",
        r#"
pub fn entry_top() -> i32 {
    a::mid_a() + a::mid_b()
}

pub fn sink_low() -> i32 {
    a::mid_a()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_entry() {
        assert!(entry_top() > 0);
    }
}
"#,
    );
    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(&root, &db, &reg).unwrap();
    (root, db)
}

#[test]
fn higher_order_contexts_module_faces_and_symbol_metrics_are_persisted() {
    let (root, db_path) = setup_repo("contexts");
    let db = CodeGraphDb::open(&db_path).unwrap();
    let cfg_count: i64 = db
        .space_store()
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM hg_cell_contexts WHERE context_id = 'context:cfg:feature:extra'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(cfg_count >= 1, "expected cfg:feature:extra context");

    let face_count: i64 = db
        .space_store()
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM hg_cells WHERE cell_type = 'code.module_face' AND dimension = 2",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(face_count >= 2, "expected dimension-2 module faces");

    let metrics = db.load_top_symbol_metrics(10).unwrap();
    assert!(!metrics.is_empty(), "expected precomputed symbol_metrics");

    let q = CodeGraphQuery::open(&db_path).unwrap();
    let ov = q.overview_with_level(None, 2, 5, Some("symbols")).unwrap();
    assert!(!ov.entries.is_empty());
    assert!(ov.loss_metrics.information_loss[0].contains("symbol_metrics"));

    let mdl = q.overview_mdl(Some("core_leaf"), 16).unwrap();
    assert!(mdl.exact_reconstruction);
    assert!(mdl.cell_count >= 2);
    std::fs::remove_dir_all(root).ok();
}

#[test]
fn diff_impact_audit_scenario_topology_and_evidence_work_end_to_end() {
    let (root, db_path) = setup_repo("math");
    let q = CodeGraphQuery::open(&db_path).unwrap();

    // diff-impact with why_chains, pareto_note, and topology drift
    let diff = q
        .diff_impact_with_topology(Some(&root), &["core_leaf".to_owned()], None, 3, None, true)
        .unwrap();
    assert!(
        !diff.why_chains.is_empty(),
        "expected why-provenance chains"
    );
    assert!(diff.pareto_note.is_some(), "expected pareto test note");
    assert!(diff.topology_drift.is_some(), "expected topology drift");

    // audit math summary
    let audit = q.audit_with_repo(Some(&root), false).unwrap();
    assert!(audit.math_summary.is_some());

    // scenario what-if DPO dangling check
    let scen = q
        .scenario(Some(&root), "what-if", Some("core_leaf"), None, None)
        .unwrap();
    assert!(!scen.safe);
    assert!(!scen.findings.is_empty());

    // topology across all 7 modes
    for mode in ["homology", "hodge", "sheaf", "fca", "mdl", "slice", "zset"] {
        let rep = q
            .topology(mode, Some("core_leaf"), None, &[], &[], &[], 12)
            .unwrap();
        assert_eq!(rep.analysis, mode);
        assert!(!rep.summary.is_empty());
    }

    // noninterference slice check
    let ni = q
        .topology(
            "slice",
            None,
            None,
            &["entry_top".to_owned()],
            &["core_leaf".to_owned()],
            &[],
            12,
        )
        .unwrap();
    assert!(ni.summary.contains("Violated"));

    // evidence ingest (LCOV + witness JSON) and summary
    let lcov_path = root.join("lcov.info");
    std::fs::write(
        &lcov_path,
        "SF:crates/a/src/lib.rs\nFNDA:5,core_leaf\nend_of_record\n",
    )
    .unwrap();
    let ev1 = q
        .evidence("ingest", Some("lcov"), Some(&lcov_path), 10)
        .unwrap();
    assert_eq!(ev1.record_count, 1);

    let json_path = root.join("witness.json");
    std::fs::write(
        &json_path,
        r#"[{"subject":"mid_a","target":"core_leaf","confidence":0.95}]"#,
    )
    .unwrap();
    let ev2 = q
        .evidence("ingest", Some("lsp-calls"), Some(&json_path), 10)
        .unwrap();
    assert_eq!(ev2.record_count, 1);
    let summary = q.evidence("summary", None, None, 10).unwrap();
    assert_eq!(summary.record_count, 2);
    assert_eq!(summary.distinct_symbols, 2);

    std::fs::remove_dir_all(root).ok();
}

#[test]
fn mcp_exposes_20_tools_and_serves_scenario_topology_evidence() {
    let (root, db_path) = setup_repo("mcp20");
    let bin = env!("CARGO_BIN_EXE_codegraphen");
    let mut child = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    let mut rpc = |id: u64, method: &str, params: Value| -> Value {
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };

    let list = rpc(1, "tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 20);

    let scen = rpc(
        2,
        "tools/call",
        json!({ "name": "codegraph_scenario", "arguments": { "mode": "what-if", "target": "core_leaf" } }),
    );
    assert!(scen["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("unsafe"));

    let topo = rpc(
        3,
        "tools/call",
        json!({ "name": "codegraph_topology", "arguments": { "analysis": "hodge" } }),
    );
    assert!(topo["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("[topology:hodge]"));

    let ev = rpc(
        4,
        "tools/call",
        json!({ "name": "codegraph_evidence", "arguments": { "action": "summary" } }),
    );
    assert!(ev["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("[evidence:summary]"));

    drop(stdin);
    child.wait().unwrap();
    std::fs::remove_dir_all(root).ok();
}

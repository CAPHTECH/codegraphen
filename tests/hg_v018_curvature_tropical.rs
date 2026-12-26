//! End-to-end BoDD Phase C integration tests for `higher-graphen 0.18.0`
//! `topology curvature` and `topology tropical` across CLI, library, and MCP (`full` & `core`).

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

struct TempRepo(PathBuf);
impl TempRepo {
    fn new(tag: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "codegraphen_v018_{tag}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp repo");
        Self(dir)
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.0.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(p, content).expect("write file");
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_cli(repo: &Path, args: &[&str]) -> String {
    let out = Command::new(bin())
        .arg("--repo")
        .arg(repo)
        .args(args)
        .output()
        .expect("spawn codegraphen");
    assert!(
        out.status.success(),
        "codegraphen {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn write_crate(repo: &TempRepo, name: &str, deps: &[&str], lib_rs: &str) {
    let mut toml = format!(
        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\n"
    );
    for d in deps {
        toml.push_str(&format!("{d} = {{ path = \"../{d}\" }}\n"));
    }
    repo.write(&format!("crates/{name}/Cargo.toml"), &toml);
    repo.write(&format!("crates/{name}/src/lib.rs"), lib_rs);
}

#[test]
fn multi_crate_curvature_bridge_vs_triangles_and_hodge_non_regression() {
    let repo = TempRepo::new("curv_barbell");
    repo.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/a1\", \"crates/a2\", \"crates/a3\", \"crates/b1\", \"crates/b2\", \"crates/b3\"]\n",
    );
    // Cluster A: transitive triangle a1 -> a2 -> a3, a1 -> a3
    // Cluster B: transitive triangle b1 -> b2 -> b3, b1 -> b3
    // Bridge: a1 -> b1
    write_crate(&repo, "a3", &[], "pub fn fa3() -> i32 { 1 }\n");
    write_crate(
        &repo,
        "a2",
        &["a3"],
        "pub fn fa2() -> i32 { a3::fa3() + 1 }\n",
    );
    write_crate(&repo, "b3", &[], "pub fn fb3() -> i32 { 2 }\n");
    write_crate(
        &repo,
        "b2",
        &["b3"],
        "pub fn fb2() -> i32 { b3::fb3() + 1 }\n",
    );
    write_crate(
        &repo,
        "b1",
        &["b2", "b3"],
        "pub fn fb1() -> i32 { b2::fb2() + b3::fb3() }\n",
    );
    write_crate(
        &repo,
        "a1",
        &["a2", "a3", "b1"],
        "pub fn fa1() -> i32 { a2::fa2() + a3::fa3() + b1::fb1() }\n",
    );

    let _ = run_cli(repo.path(), &["index"]);

    // Default Forman-Ricci (--json + text)
    let json_text = run_cli(repo.path(), &["--json", "topology", "curvature"]);
    let val: Value = serde_json::from_str(&json_text).expect("valid curvature json");
    assert_eq!(val["analysis"], "curvature");
    assert!(val.get("tropical").is_none());
    let curv = &val["curvature"];
    assert_eq!(curv["method"], "forman");
    assert_eq!(curv["granularity"], "crates");
    assert_eq!(curv["vertex_count"], 6);
    assert_eq!(curv["edge_count"], 7);
    assert_eq!(curv["face_count"], 2);
    assert_eq!(curv["ollivier_computed"], false);
    assert_eq!(curv["negative_bottlenecks"][0]["from"], "crate:a1");
    assert_eq!(curv["negative_bottlenecks"][0]["to"], "crate:b1");
    assert_eq!(curv["negative_bottlenecks"][0]["triangles"], 0);
    assert!(
        !curv["positive_cores"].as_array().expect("cores").is_empty(),
        "expected positive triangle cores: {curv}"
    );

    // Human-readable text output
    let plain = run_cli(repo.path(), &["topology", "curvature", "--method", "both"]);
    assert!(plain.contains("[topology:curvature]"));
    assert!(plain.contains("bottleneck: crate:a1 <-> crate:b1"));
    assert!(plain.contains("core:"));
    assert!(plain.contains("OR="));

    // Truncated curvature summary preserves pre-truncation positive count
    let curv_lim: Value = serde_json::from_str(&run_cli(
        repo.path(),
        &["--json", "topology", "curvature", "--limit", "1"],
    ))
    .expect("valid limited curvature json");
    let pos_total = curv_lim["curvature"]["positive_edge_count"]
        .as_u64()
        .expect("pos_total");
    assert!(pos_total >= 2);
    assert_eq!(
        curv_lim["curvature"]["positive_cores"]
            .as_array()
            .expect("cores")
            .len(),
        1
    );
    assert!(curv_lim["summary"]
        .as_str()
        .expect("summary")
        .contains(&format!("pos={pos_total}")));

    // Bounded Ollivier-only JSON
    let or_json: Value = serde_json::from_str(&run_cli(
        repo.path(),
        &["--json", "topology", "curvature", "--method", "ollivier"],
    ))
    .expect("valid ollivier json");
    assert_eq!(or_json["curvature"]["ollivier_computed"], true);
    assert_eq!(or_json["curvature"]["ollivier_nodes"], 6);
    assert_eq!(or_json["curvature"]["ollivier_all_converged"], true);
    assert_eq!(
        or_json["curvature"]["negative_bottlenecks"][0]["from"],
        "crate:a1"
    );
    assert_eq!(
        or_json["curvature"]["negative_bottlenecks"][0]["to"],
        "crate:b1"
    );

    // Backwards-compatibility regression: legacy `hodge --json` must omit `curvature` and `tropical`.
    let hodge_json: Value =
        serde_json::from_str(&run_cli(repo.path(), &["--json", "topology", "hodge"]))
            .expect("valid hodge json");
    assert_eq!(hodge_json["analysis"], "hodge");
    assert!(hodge_json.get("curvature").is_none());
    assert!(hodge_json.get("tropical").is_none());
}

#[test]
fn single_crate_auto_falls_back_to_files_and_caps_ollivier_at_64() {
    let repo = TempRepo::new("curv_cap64");
    repo.write(
        "Cargo.toml",
        "[package]\nname = \"solo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    let mut lib_rs = String::new();
    for i in 0..70 {
        lib_rs.push_str(&format!("pub mod f_{i:02};\n"));
        let body = if i + 1 < 70 {
            format!(
                "pub fn fn_{i:02}() -> i32 {{ crate::f_{:02}::fn_{:02}() + 1 }}\n",
                i + 1,
                i + 1
            )
        } else {
            "pub fn fn_69() -> i32 { 1 }\n".to_owned()
        };
        repo.write(&format!("src/f_{i:02}.rs"), &body);
    }
    repo.write("src/lib.rs", &lib_rs);

    let _ = run_cli(repo.path(), &["index"]);

    let or_val: Value = serde_json::from_str(&run_cli(
        repo.path(),
        &["--json", "topology", "curvature", "--method", "ollivier"],
    ))
    .expect("valid ollivier json");
    let curv = &or_val["curvature"];
    assert_eq!(curv["granularity"], "files");
    assert_eq!(curv["ollivier_computed"], true);
    assert_eq!(curv["ollivier_max_nodes"], 64);
    assert!(curv["ollivier_nodes"].as_u64().expect("nodes") <= 64);
    assert_eq!(curv["truncated"], true);
    assert!(curv["ollivier_note"].is_string());

    // Target scoping via file basename or symbol resolves cleanly to 2-hop neighborhood.
    let scoped: Value = serde_json::from_str(&run_cli(
        repo.path(),
        &["--json", "topology", "curvature", "--target", "f_00.rs"],
    ))
    .expect("valid scoped json");
    assert_eq!(scoped["curvature"]["vertex_count"], 3);
    assert_eq!(scoped["curvature"]["edge_count"], 2);
}

#[test]
fn tropical_diamond_coupling_vs_unit_sole_bottlenecks_and_target_cone() {
    let repo = TempRepo::new("trop_diamond");
    repo.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/top\", \"crates/l1\", \"crates/l2\", \"crates/heavy\", \"crates/leaf\"]\n",
    );
    write_crate(
        &repo,
        "leaf",
        &[],
        "pub fn k1() -> i32 { 1 }\npub fn k2() -> i32 { 2 }\npub fn k3() -> i32 { 3 }\npub fn k4() -> i32 { 4 }\n",
    );
    write_crate(
        &repo,
        "l2",
        &["leaf"],
        "pub fn fl2() -> i32 { leaf::k1() }\n",
    );
    write_crate(&repo, "l1", &["l2"], "pub fn fl1() -> i32 { l2::fl2() }\n");
    write_crate(
        &repo,
        "heavy",
        &["leaf"],
        "pub fn h1() -> i32 { leaf::k1() }\npub fn h2() -> i32 { leaf::k2() }\npub fn h3() -> i32 { leaf::k3() }\npub fn h4() -> i32 { leaf::k4() }\n",
    );
    write_crate(
        &repo,
        "top",
        &["l1", "heavy"],
        "pub fn entry() -> i32 { l1::fl1() + heavy::h1() + heavy::h2() + heavy::h3() + heavy::h4() }\n",
    );

    let _ = run_cli(repo.path(), &["index"]);

    // Default coupling weights: top -> heavy (4) -> leaf (4) => makespan 8.
    let c_val: Value =
        serde_json::from_str(&run_cli(repo.path(), &["--json", "topology", "tropical"]))
            .expect("valid tropical coupling json");
    assert_eq!(c_val["analysis"], "tropical");
    assert!(c_val.get("curvature").is_none());
    let trop = &c_val["tropical"];
    assert_eq!(trop["granularity"], "crates");
    assert_eq!(trop["weight_mode"], "coupling");
    assert_eq!(trop["acyclic"], true);
    assert_eq!(trop["makespan"], 8);
    assert_eq!(
        trop["critical_path_vertices"],
        json!(["crate:top", "crate:heavy", "crate:leaf"])
    );
    assert_eq!(trop["sole_bottlenecks"].as_array().expect("sb").len(), 2);

    // Unit weights: top -> l1 -> l2 -> leaf => makespan 3.
    let u_val: Value = serde_json::from_str(&run_cli(
        repo.path(),
        &["--json", "topology", "tropical", "--weight", "unit"],
    ))
    .expect("valid tropical unit json");
    assert_eq!(u_val["tropical"]["weight_mode"], "unit");
    assert_eq!(u_val["tropical"]["makespan"], 3);
    assert_eq!(
        u_val["tropical"]["critical_path_vertices"],
        json!(["crate:top", "crate:l1", "crate:l2", "crate:leaf"])
    );

    // Target cone via short crate name `heavy`: includes top (ancestor) and leaf (descendant), excludes l1/l2.
    let cone: Value = serde_json::from_str(&run_cli(
        repo.path(),
        &["--json", "topology", "tropical", "--target", "heavy"],
    ))
    .expect("valid tropical cone json");
    assert_eq!(cone["tropical"]["vertex_count"], 3);
    assert_eq!(cone["tropical"]["edge_count"], 2);
    assert_eq!(cone["tropical"]["makespan"], 8);

    // Text output check
    let text = run_cli(repo.path(), &["topology", "tropical"]);
    assert!(text.contains("[topology:tropical]"));
    assert!(text.contains("makespan=8"));
    assert!(text.contains("sole_bottleneck:"));

    // Truncated acyclic summary preserves pre-truncation sole-bottleneck count
    let lim_val: Value = serde_json::from_str(&run_cli(
        repo.path(),
        &["--json", "topology", "tropical", "--limit", "1"],
    ))
    .expect("valid limited tropical json");
    assert_eq!(lim_val["tropical"]["sole_bottleneck_count"], 2);
    assert_eq!(
        lim_val["tropical"]["sole_bottlenecks"]
            .as_array()
            .expect("sb")
            .len(),
        1
    );
    assert!(lim_val["summary"]
        .as_str()
        .expect("summary")
        .contains("sole_bottlenecks=2"));
}

#[test]
fn tropical_cyclic_files_gracefully_fall_back_to_karp_max_cycle_mean() {
    let repo = TempRepo::new("trop_cyclic");
    repo.write(
        "Cargo.toml",
        "[package]\nname = \"cyc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    repo.write(
        "src/lib.rs",
        "pub mod c1;\npub mod c2;\npub mod d1;\npub mod d2;\npub mod d3;\n",
    );
    // SCC 1: c1 <-> c2 with 3 distinct calls each way => lambda_max = 3/1
    repo.write(
        "src/c1.rs",
        "pub fn a1() -> i32 { crate::c2::b1() }\npub fn a2() -> i32 { crate::c2::b2() }\npub fn a3() -> i32 { crate::c2::b3() }\n",
    );
    repo.write(
        "src/c2.rs",
        "pub fn b1() -> i32 { crate::c1::a1() }\npub fn b2() -> i32 { crate::c1::a2() }\npub fn b3() -> i32 { crate::c1::a3() }\n",
    );
    // SCC 2: d1 -> d2 -> d3 -> d1 with 1 call each => lambda_max = 1/1
    repo.write("src/d1.rs", "pub fn fd1() -> i32 { crate::d2::fd2() }\n");
    repo.write("src/d2.rs", "pub fn fd2() -> i32 { crate::d3::fd3() }\n");
    repo.write("src/d3.rs", "pub fn fd3() -> i32 { crate::d1::fd1() }\n");

    let _ = run_cli(repo.path(), &["index"]);

    let val: Value =
        serde_json::from_str(&run_cli(repo.path(), &["--json", "topology", "tropical"]))
            .expect("valid cyclic tropical json");
    let trop = &val["tropical"];
    assert_eq!(trop["granularity"], "files");
    assert_eq!(trop["acyclic"], false);
    assert!(trop.get("makespan").is_none());
    assert!(trop["cyclic_reason"]
        .as_str()
        .expect("reason")
        .contains("SCC"));
    assert_eq!(trop["lambda_max_numerator"], 3);
    assert_eq!(trop["lambda_max_denominator"], 1);
    let sccs = trop["scc_max_cycle_means"].as_array().expect("sccs");
    assert_eq!(sccs.len(), 2);
    assert_eq!(sccs[0]["numerator"], 3);
    assert_eq!(sccs[0]["denominator"], 1);
    assert_eq!(sccs[1]["numerator"], 1);
    assert_eq!(sccs[1]["denominator"], 1);

    let text = run_cli(repo.path(), &["topology", "tropical"]);
    assert!(text.contains("[topology:tropical]"));
    assert!(text.contains("cyclic"));
    assert!(text.contains("scc#1"));

    // Truncated cyclic summary preserves pre-truncation SCC count
    let lim_val: Value = serde_json::from_str(&run_cli(
        repo.path(),
        &["--json", "topology", "tropical", "--limit", "1"],
    ))
    .expect("valid limited cyclic tropical json");
    assert_eq!(lim_val["tropical"]["cyclic_scc_count"], 2);
    assert_eq!(
        lim_val["tropical"]["scc_max_cycle_means"]
            .as_array()
            .expect("sccs")
            .len(),
        1
    );
    assert!(lim_val["summary"]
        .as_str()
        .expect("summary")
        .contains("cyclic (2 SCCs)"));
}

#[test]
fn mcp_full_and_core_presets_preserve_tool_counts_and_serve_curvature_and_tropical() {
    let repo = TempRepo::new("mcp_v018");
    repo.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    repo.write("src/lib.rs", "pub mod a;\npub mod b;\n");
    repo.write("src/a.rs", "pub fn fa() -> i32 { crate::b::fb() }\n");
    repo.write("src/b.rs", "pub fn fb() -> i32 { 7 }\n");

    for (preset, expected_count) in [("full", 20usize), ("core", 6usize)] {
        let mut child = Command::new(bin())
            .args(["--repo"])
            .arg(repo.path())
            .args(["mcp", "--auto-sync", "--preset", preset])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn mcp");
        let mut stdin = child.stdin.take().expect("stdin");
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let mut rpc = |req: Value| -> Value {
            writeln!(stdin, "{req}").expect("write");
            stdin.flush().expect("flush");
            let mut line = String::new();
            stdout.read_line(&mut line).expect("read");
            serde_json::from_str(&line).expect("json")
        };

        let list = rpc(json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}));
        let tools = list["result"]["tools"].as_array().expect("tools");
        assert_eq!(tools.len(), expected_count, "preset={preset} tool count");

        if preset == "full" {
            let topo = tools
                .iter()
                .find(|t| t["name"] == "codegraph_topology")
                .expect("codegraph_topology");
            let vals: Vec<&str> = topo["inputSchema"]["properties"]["analysis"]["enum"]
                .as_array()
                .expect("enum")
                .iter()
                .filter_map(Value::as_str)
                .collect();
            assert!(vals.contains(&"curvature") && vals.contains(&"tropical"));
        } else {
            let schema_chars = serde_json::to_string(tools).expect("ser").len();
            assert!(
                schema_chars / 4 < 1000,
                "core schema must stay < 1000 tokens, got ~{}",
                schema_chars / 4
            );
        }

        let (tool_name, curv_args, trop_args) = if preset == "full" {
            (
                "codegraph_topology",
                json!({"analysis": "curvature", "method": "both"}),
                json!({"analysis": "tropical", "weight": "coupling"}),
            )
        } else {
            (
                "codegraph_analyze",
                json!({"mode": "topology", "analysis": "curvature", "method": "both"}),
                json!({"mode": "topology", "analysis": "tropical", "weight": "coupling"}),
            )
        };

        let r1 = rpc(json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name": tool_name, "arguments": curv_args}
        }));
        assert_eq!(r1["result"]["isError"], false, "curvature call: {r1}");
        assert!(r1["result"]["content"][0]["text"]
            .as_str()
            .expect("text")
            .contains("[topology:curvature]"));

        let r2 = rpc(json!({
            "jsonrpc":"2.0","id":3,"method":"tools/call",
            "params":{"name": tool_name, "arguments": trop_args}
        }));
        assert_eq!(r2["result"]["isError"], false, "tropical call: {r2}");
        assert!(r2["result"]["content"][0]["text"]
            .as_str()
            .expect("text")
            .contains("[topology:tropical]"));

        drop(stdin);
        assert!(child.wait().expect("wait").success());
    }
}

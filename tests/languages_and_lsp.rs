//! Integration tests for Java, C, C++, C# analyzers (13-language support)
//! and on-demand hybrid LSP disambiguation via a deterministic mock stdio LSP server.

use codegraphen::sync::{sync_repository, CODE_SPACE_ID};
use codegraphen::{AnalyzerRegistry, CodeGraphDb, CodeGraphQuery};
use higher_graphen_core::Id;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn make_temp_dir(prefix: &str) -> PathBuf {
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("codegraphen_lang_lsp_{prefix}_{pid}_{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

struct TempGuard(PathBuf);
impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_file(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(path, body).expect("write file");
}

#[test]
fn java_classes_interfaces_records_receiver_calls_and_junit_tests() {
    let dir = make_temp_dir("java");
    let _guard = TempGuard(dir.clone());
    write_file(
        &dir,
        "src/Greeter.java",
        "package demo;\npublic interface Greeter {\n    String greet(String name);\n}\n",
    );
    write_file(
        &dir,
        "src/Service.java",
        "package demo;\npublic record Msg(String text) {}\n\
         public class Service implements Greeter {\n\
             public String greet(String name) {\n\
                 return \"hi \" + name;\n\
             }\n\
             public String run(Service self) {\n\
                 Msg m = new Msg(\"ok\");\n\
                 return self.greet(m.text());\n\
             }\n\
         }\n",
    );
    write_file(
        &dir,
        "src/ServiceTest.java",
        "package demo;\npublic class ServiceTest {\n\
             @Test\n\
             public void greetsUser() {\n\
                 Service svc = new Service();\n\
                 svc.greet(\"world\");\n\
             }\n\
         }\n",
    );

    let db_path = dir.join(".codegraphen/index.db");
    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(&dir, &db_path, &reg).expect("sync java");

    let q = CodeGraphQuery::open(&db_path).expect("open query");
    let hits = q
        .search("Greeter", Some("interface"), None, false, 10)
        .expect("search interface");
    assert!(hits.iter().any(|h| h.label == "Greeter"));

    let test_hits = q
        .search("greetsUser", Some("method"), None, false, 10)
        .expect("search junit test");
    assert!(
        test_hits.iter().any(|h| h.label.ends_with("greetsUser")),
        "expected greetsUser in {test_hits:?}"
    );

    let callers = q
        .callers(
            "sym:src/Service.java:method:Service::greet",
            "calls",
            2,
            true,
        )
        .expect("java callers");
    assert!(
        callers
            .iter()
            .any(|h| h.label == "greetsUser" || h.label.ends_with("greetsUser")),
        "expected JUnit test greetsUser in callers: {callers:?}"
    );
}

#[test]
fn c_headers_definitions_and_tests_link_cleanly() {
    let dir = make_temp_dir("c");
    let _guard = TempGuard(dir.clone());
    write_file(
        &dir,
        "include/math_util.h",
        "#ifndef MATH_UTIL_H\n#define MATH_UTIL_H\n#define BASE 10\ntypedef struct Pair { int a; int b; } Pair;\nint add_pair(Pair p);\n#endif\n",
    );
    write_file(
        &dir,
        "src/math_util.c",
        "#include \"math_util.h\"\nint add_pair(Pair p) {\n    return p.a + p.b + BASE;\n}\nint helper(Pair p) {\n    return add_pair(p);\n}\n",
    );
    write_file(
        &dir,
        "tests/math_test.c",
        "#include \"math_util.h\"\nvoid test_add_pair(void) {\n    Pair p = {1, 2};\n    add_pair(p);\n}\n",
    );

    let db_path = dir.join(".codegraphen/index.db");
    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(&dir, &db_path, &reg).expect("sync c");

    let q = CodeGraphQuery::open(&db_path).expect("open");
    assert!(!q
        .search("Pair", Some("struct"), None, false, 10)
        .expect("struct")
        .is_empty());
    let db = CodeGraphDb::open(&db_path).expect("db");
    let tests = db.load_test_cell_ids().expect("test ids");
    assert!(tests.iter().any(|id| id.contains("test_add_pair")));
}

#[test]
fn cpp_namespaces_classes_c_header_interop_and_gtest() {
    let dir = make_temp_dir("cpp");
    let _guard = TempGuard(dir.clone());
    write_file(&dir, "include/c_api.h", "int c_compute(int x);\n");
    write_file(
        &dir,
        "include/engine.hpp",
        "#pragma once\nnamespace app {\nclass Base { public: virtual int run(int x); };\nclass Engine : public Base { public: int run(int x) override; };\n}\n",
    );
    write_file(
        &dir,
        "src/c_api.c",
        "#include \"c_api.h\"\nint c_compute(int x) { return x * 2; }\n",
    );
    write_file(
        &dir,
        "src/engine.cpp",
        "#include \"engine.hpp\"\n#include \"c_api.h\"\nnamespace app {\nint Engine::run(int x) {\n    return c_compute(x) + 1;\n}\n}\n",
    );
    write_file(
        &dir,
        "tests/engine_test.cpp",
        "#include \"engine.hpp\"\nTEST(EngineSuite, Computes) {\n    app::Engine e;\n    e.run(3);\n}\n",
    );

    let db_path = dir.join(".codegraphen/index.db");
    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(&dir, &db_path, &reg).expect("sync cpp");

    let q = CodeGraphQuery::open(&db_path).expect("open");
    assert!(!q
        .search("Engine", Some("class"), None, false, 10)
        .expect("class")
        .is_empty());
    let callers = q
        .callers("sym:src/c_api.c:function:c_compute", "calls", 2, true)
        .or_else(|_| q.callers("sym:include/c_api.h:function:c_compute", "calls", 2, true))
        .expect("c_cpp interop callers");
    let callers_hdr = q
        .callers("sym:include/c_api.h:function:c_compute", "calls", 2, true)
        .unwrap_or_default();
    let poss_c = q
        .callers(
            "sym:src/c_api.c:function:c_compute",
            "possible_calls",
            2,
            true,
        )
        .unwrap_or_default();
    let poss_h = q
        .callers(
            "sym:include/c_api.h:function:c_compute",
            "possible_calls",
            2,
            true,
        )
        .unwrap_or_default();
    let mut all_callers = callers;
    all_callers.extend(callers_hdr);
    all_callers.extend(poss_c);
    all_callers.extend(poss_h);
    assert!(
        all_callers.iter().any(|h| h.label.contains("run")),
        "expected C++ Engine::run calling C c_compute across shared c_cpp family: {all_callers:?}"
    );
    let db = CodeGraphDb::open(&db_path).expect("db");
    let tests = db.load_test_cell_ids().expect("test ids");
    assert!(
        tests.iter().any(|id| id.contains("EngineSuite")),
        "expected gtest TEST macro in test cells: {tests:?}"
    );
}

#[test]
fn csharp_namespaces_records_interfaces_calls_and_xunit() {
    let dir = make_temp_dir("csharp");
    let _guard = TempGuard(dir.clone());
    write_file(
        &dir,
        "src/Worker.cs",
        "namespace Demo;\npublic interface IWorker { int Compute(int x); }\n\
         public record Payload(int Value);\n\
         public class Worker : IWorker {\n\
             public int Compute(int x) { return x + 1; }\n\
             public int Execute(Worker w) { return w.Compute(5); }\n\
         }\n",
    );
    write_file(
        &dir,
        "tests/WorkerTests.cs",
        "using Demo;\npublic class WorkerTests {\n\
             [Fact]\n\
             public void Works() {\n\
                 Worker w = new Worker();\n\
                 w.Compute(2);\n\
             }\n\
         }\n",
    );

    let db_path = dir.join(".codegraphen/index.db");
    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(&dir, &db_path, &reg).expect("sync csharp");

    let q = CodeGraphQuery::open(&db_path).expect("open");
    assert!(!q
        .search("IWorker", Some("interface"), None, false, 10)
        .expect("interface")
        .is_empty());
    let db = CodeGraphDb::open(&db_path).expect("db");
    let tests = db.load_test_cell_ids().expect("test ids");
    assert!(
        tests.iter().any(|id| id.contains("Works")),
        "expected xUnit [Fact] method in test cells: {tests:?}"
    );
}

#[test]
fn new_languages_stay_isolated_from_rust_python() {
    let dir = make_temp_dir("polyglot_13");
    let _guard = TempGuard(dir.clone());
    write_file(&dir, "src/lib.rs", "pub fn shared_op() {}\n");
    write_file(&dir, "app.py", "def shared_op():\n    pass\n");
    write_file(
        &dir,
        "src/App.java",
        "public class App { public void go() { shared_op(); } }\n",
    );
    write_file(&dir, "src/app.c", "void c_go(void) { shared_op(); }\n");
    write_file(
        &dir,
        "src/App.cs",
        "public class CsApp { public void Go() { shared_op(); } }\n",
    );

    let db_path = dir.join(".codegraphen/index.db");
    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(&dir, &db_path, &reg).expect("sync polyglot");

    let q = CodeGraphQuery::open(&db_path).expect("open");
    let rs_callers = q
        .callers("sym:src/lib.rs:function:shared_op", "calls", 2, true)
        .expect("rs callers");
    assert!(
        rs_callers.is_empty(),
        "Java/C/C# must not cross-link into Rust: {rs_callers:?}"
    );
}

#[test]
fn hybrid_lsp_resolves_possible_calls_and_preserves_unreviewed_status() {
    let dir = make_temp_dir("hybrid_lsp");
    let _guard = TempGuard(dir.clone());
    write_file(
        &dir,
        "Cargo.toml",
        "[package]\nname = \"lsp_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &dir,
        "src/lib.rs",
        "pub struct A;\n\
         impl A {\n    pub fn run(&self) {}\n}\n\
         pub struct B;\n\
         impl B {\n    pub fn run(&self) {}\n}\n\
         pub fn dispatch(x: &A) {\n    x.run();\n}\n",
    );

    let db_path = dir.join(".codegraphen/index.db");
    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(&dir, &db_path, &reg).expect("sync lsp repo");

    let db = CodeGraphDb::open(&db_path).expect("open db");
    let caller_id = db.resolve_target_cell("dispatch").expect("dispatch");
    let run_hits = db
        .search_cells("run", Some("method"), None, false, 10)
        .expect("run hits");
    let a_run = run_hits
        .iter()
        .find(|h| h.label.contains("A::run") || h.id.contains("A::run"))
        .expect("A::run")
        .id
        .clone();
    let b_run = run_hits
        .iter()
        .find(|h| h.label.contains("B::run") || h.id.contains("B::run"))
        .expect("B::run")
        .id
        .clone();
    let a_line0 = db
        .load_payload(&a_run)
        .expect("payload")
        .expect("some")
        .start_line
        .saturating_sub(1);
    drop(db);

    // Ensure both A::run and B::run exist as ambiguous possible_calls edges.
    let conn = Connection::open(&db_path).expect("conn");
    conn.execute(
        "INSERT OR IGNORE INTO hg_incidences(inc_id, space_pk, from_pk, to_pk, relation_type, orientation, source_kind, confidence)
         SELECT 'inc:poss:a', s.space_pk, cf.cell_pk, ct.cell_pk, 'possible_calls', 'directed', 'code', 0.5
         FROM hg_spaces s, hg_cells cf, hg_cells ct
         WHERE cf.cell_id = ?1 AND ct.cell_id = ?2 LIMIT 1",
        rusqlite::params![caller_id, a_run],
    )
    .expect("insert poss a");
    conn.execute(
        "INSERT OR IGNORE INTO hg_incidences(inc_id, space_pk, from_pk, to_pk, relation_type, orientation, source_kind, confidence)
         SELECT 'inc:poss:b', s.space_pk, cf.cell_pk, ct.cell_pk, 'possible_calls', 'directed', 'code', 0.5
         FROM hg_spaces s, hg_cells cf, hg_cells ct
         WHERE cf.cell_id = ?1 AND ct.cell_id = ?2 LIMIT 1",
        rusqlite::params![caller_id, b_run],
    )
    .expect("insert poss b");
    drop(conn);

    // Write a minimal deterministic stdio JSON-RPC 2.0 mock LSP server in Python 3.
    let log_path = dir.join("mock_lsp_methods.log");
    let mock_path = dir.join("mock_lsp.py");
    let target_uri = format!(
        "file://{}",
        fs::canonicalize(dir.join("src/lib.rs"))
            .expect("canon")
            .to_string_lossy()
    );
    let mock_py = format!(
        r#"import json, sys
log = open({log:?}, "a", encoding="utf-8")
def read_msg():
    cl = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("utf-8").strip()
        if not s:
            break
        if s.lower().startswith("content-length:"):
            cl = int(s.split(":", 1)[1].strip())
    if cl is None:
        return None
    body = sys.stdin.buffer.read(cl)
    return json.loads(body.decode("utf-8"))
def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {{len(data)}}\r\n\r\n".encode("ascii") + data)
    sys.stdout.buffer.flush()
while True:
    msg = read_msg()
    if msg is None:
        break
    m = msg.get("method")
    log.write(str(m) + "\n")
    log.flush()
    if m == "initialize":
        init_opts = msg.get("params", {{}}).get("initializationOptions", {{}})
        log.write("init_opts:" + json.dumps(init_opts, sort_keys=True) + "\n")
        log.flush()
        send_msg({{"jsonrpc":"2.0","id":msg["id"],"result":{{"capabilities":{{"definitionProvider":True}}}}}})
    elif m == "initialized":
        send_msg({{"jsonrpc":"2.0","method":"$/progress","params":{{"token":"idx","value":{{"kind":"begin","title":"Indexing"}}}}}})
        send_msg({{"jsonrpc":"2.0","method":"$/progress","params":{{"token":"idx","value":{{"kind":"end"}}}}}})
        send_msg({{"jsonrpc":"2.0","method":"experimental/serverStatus","params":{{"quiescent":True}}}})
    elif m == "textDocument/definition":
        # Emit a server-to-client request first to confirm deadlock-free handling.
        send_msg({{"jsonrpc":"2.0","id":999,"method":"workspace/configuration","params":{{"items":[]}}}})
        send_msg({{"jsonrpc":"2.0","id":msg["id"],"result":{{"uri":{target_uri:?},"range":{{"start":{{"line":{a_line0},"character":4}},"end":{{"line":{a_line0},"character":7}}}}}}}})
    elif m == "shutdown":
        send_msg({{"jsonrpc":"2.0","id":msg["id"],"result":None}})
    elif m == "exit":
        break
"#,
        log = log_path.to_string_lossy().to_string(),
        target_uri = target_uri,
        a_line0 = a_line0,
    );
    fs::write(&mock_path, mock_py).expect("write mock lsp");

    let lsp_cmd = format!("python3 {}", mock_path.to_string_lossy());
    let mut query = CodeGraphQuery::open(&db_path).expect("open query");
    let report = query
        .lsp_disambiguate(&dir, None, Some(&lsp_cmd), 10)
        .expect("lsp disambiguate");
    assert_eq!(report.action, "lsp-resolve");
    assert_eq!(report.promoted_edges, 1);
    assert!(report.cleared_possible_edges >= 1);

    // Verify lifecycle methods received by mock LSP.
    let methods = fs::read_to_string(&log_path).expect("read log");
    for expected in [
        "initialize",
        "textDocument/didOpen",
        "textDocument/definition",
        "shutdown",
        "exit",
    ] {
        assert!(
            methods.contains(expected),
            "missing LSP method {expected}: {methods}"
        );
    }
    let init_line = methods
        .lines()
        .find_map(|l| l.strip_prefix("init_opts:"))
        .expect("init_opts logged");
    let init_opts: Value = serde_json::from_str(init_line).expect("parse init_opts");
    assert_eq!(init_opts["checkOnSave"], false);
    assert_eq!(init_opts["cargo"]["buildScripts"]["enable"], false);
    assert_eq!(init_opts["procMacro"]["enable"], false);

    // Verify DB invariants: custom:lsp, Unreviewed (NEVER Accepted), possible_calls cleared for A only.
    let conn = Connection::open(&db_path).expect("conn");
    let lsp_calls: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM hg_incidences WHERE relation_type = 'calls' AND source_kind = 'custom:lsp'",
            [],
            |r| r.get(0),
        )
        .expect("lsp calls");
    assert_eq!(lsp_calls, 1);
    let accepted: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM hg_incidences WHERE provenance_json LIKE '%\"accepted\"%'",
            [],
            |r| r.get(0),
        )
        .expect("accepted");
    assert_eq!(accepted, 0, "LSP must never forge ReviewStatus::Accepted");
    let poss_a: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM hg_incidences i
             JOIN hg_cells ct ON ct.cell_pk = i.to_pk
             WHERE i.relation_type = 'possible_calls' AND ct.cell_id = ?1",
            rusqlite::params![a_run],
            |r| r.get(0),
        )
        .expect("poss a");
    let poss_b: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM hg_incidences i
             JOIN hg_cells ct ON ct.cell_pk = i.to_pk
             WHERE i.relation_type = 'possible_calls' AND ct.cell_id = ?1",
            rusqlite::params![b_run],
            |r| r.get(0),
        )
        .expect("poss b");
    assert_eq!(poss_a, 0, "confirmed A::run possible_calls must be removed");
    assert!(
        poss_b >= 1,
        "unconfirmed B::run possible_calls must remain intact"
    );
    let ev_lsp: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM hg_evidence WHERE kind = 'lsp'",
            [],
            |r| r.get(0),
        )
        .expect("ev lsp");
    assert_eq!(ev_lsp, 1);
    drop(conn);

    // Optional real SQLite-observed JSONL trace for `xiryu trace check`.
    if let Ok(trace_out) = std::env::var("CODEGRAPHEN_LSP_TRACE_OUT") {
        let mut tq = CodeGraphQuery::open(&db_path).expect("open tq");
        let obs = |db_p: &Path, lsp_running: bool, lsp_confirmed: bool| -> Value {
            let c = Connection::open(db_p).expect("obs conn");
            let cnt = |sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).expect("cnt") };
            let has_calls_lsp = cnt(
                "SELECT COUNT(*) FROM hg_incidences WHERE relation_type = 'calls' AND source_kind = 'custom:lsp'",
            ) > 0;
            json!({
                "has_possible": cnt("SELECT COUNT(*) FROM hg_incidences WHERE relation_type = 'possible_calls' AND to_pk IN (SELECT cell_pk FROM hg_cells WHERE cell_id LIKE '%A::run%')") > 0,
                "lsp_running": lsp_running,
                "lsp_confirmed": lsp_confirmed,
                "has_calls_lsp": has_calls_lsp,
                "source_is_lsp": has_calls_lsp,
                "status_accepted": cnt("SELECT COUNT(*) FROM hg_incidences WHERE provenance_json LIKE '%\"accepted\"%'") > 0,
                "review_ledger_entry": cnt("SELECT COUNT(*) FROM hg_accepted_resolutions") > 0,
            })
        };
        let post_promote = obs(&db_path, true, true);
        let post_shutdown = obs(&db_path, false, false);
        let c = Connection::open(&db_path).expect("rm lsp conn");
        c.execute(
            "DELETE FROM hg_incidences WHERE source_kind = 'custom:lsp'",
            [],
        )
        .expect("delete lsp edge");
        drop(c);
        let post_remove = obs(&db_path, false, false);
        tq.accept_resolution(&caller_id, &a_run, "calls", Some("lsp qa trace"))
            .expect("accept resolution");
        let post_accept = obs(&db_path, false, false);
        let steps = vec![
            json!({ "action": null, "state": {
                "has_possible": false, "lsp_running": false, "lsp_confirmed": false,
                "has_calls_lsp": false, "source_is_lsp": false,
                "status_accepted": false, "review_ledger_entry": false
            }}),
            json!({ "action": "add_possible", "state": {
                "has_possible": true, "lsp_running": false, "lsp_confirmed": false,
                "has_calls_lsp": false, "source_is_lsp": false,
                "status_accepted": false, "review_ledger_entry": false
            }}),
            json!({ "action": "spawn_lsp", "state": {
                "has_possible": true, "lsp_running": true, "lsp_confirmed": false,
                "has_calls_lsp": false, "source_is_lsp": false,
                "status_accepted": false, "review_ledger_entry": false
            }}),
            json!({ "action": "lsp_confirm_def", "state": {
                "has_possible": true, "lsp_running": true, "lsp_confirmed": true,
                "has_calls_lsp": false, "source_is_lsp": false,
                "status_accepted": false, "review_ledger_entry": false
            }}),
            json!({ "action": "promote_lsp_call", "state": post_promote }),
            json!({ "action": "shutdown_lsp", "state": post_shutdown }),
            json!({ "action": "remove_lsp_call", "state": post_remove }),
            json!({ "action": "record_review_ledger", "state": {
                "has_possible": post_remove["has_possible"],
                "lsp_running": false, "lsp_confirmed": false,
                "has_calls_lsp": false, "source_is_lsp": false,
                "status_accepted": false, "review_ledger_entry": true
            }}),
            json!({ "action": "accept_from_ledger", "state": post_accept }),
        ];
        let mut buf = String::new();
        for s in &steps {
            buf.push_str(&serde_json::to_string(s).expect("json"));
            buf.push('\n');
        }
        fs::write(trace_out, buf).expect("write lsp trace");
    }

    // Nonexistent LSP binary fails gracefully without deleting remaining possible_calls.
    let miss = query
        .lsp_disambiguate(&dir, None, Some("nonexistent_codegraphen_lsp_bin"), 10)
        .expect("graceful failure");
    assert_eq!(miss.promoted_edges, 0);
    assert!(
        miss.hotspots.iter().any(|h| h.contains("lsp_spawn_failed")),
        "expected lsp_spawn_failed diagnostic: {:?}",
        miss.hotspots
    );
    let _ = Id::new(CODE_SPACE_ID).expect("valid space id");

    // Verify MCP core preset still exposes 6 tools and routes lsp-resolve cleanly.
    let mut child = Command::new(env!("CARGO_BIN_EXE_codegraphen"))
        .args([
            "--repo",
            dir.to_str().expect("dir"),
            "mcp",
            "--preset",
            "core",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn mcp");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));
    let mut send = |line: &str| -> Value {
        writeln!(stdin, "{line}").expect("write");
        stdin.flush().expect("flush");
        let mut resp = String::new();
        reader.read_line(&mut resp).expect("read");
        serde_json::from_str(&resp).expect("json")
    };
    let _ = send(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}).to_string());
    let list = send(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}).to_string());
    assert_eq!(list["result"]["tools"].as_array().expect("tools").len(), 6);
    let res = send(&json!({
        "jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"codegraph_analyze","arguments":{"mode":"evidence","action":"lsp-resolve","lsp_cmd":"nonexistent_codegraphen_lsp_bin"}}
    }).to_string());
    assert!(
        res.get("result").is_some(),
        "expected ok MCP lsp-resolve response: {res}"
    );
    drop(stdin);
    let _ = child.wait();
}

#[cfg(unix)]
#[test]
fn lsp_resolve_surfaces_stderr_install_hint_and_cli_exits_nonzero() {
    use std::os::unix::fs::PermissionsExt;

    let dir = make_temp_dir("lsp_missing_ra");
    let db_path = dir.join("index.db");
    write_file(
        &dir,
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &dir,
        "src/lib.rs",
        "pub trait Worker { fn run(&self); }\n\
         pub struct A;\n\
         impl Worker for A { fn run(&self) {} }\n\
         pub struct B;\n\
         impl Worker for B { fn run(&self) {} }\n\
         pub fn caller(w: &dyn Worker) { w.run(); }\n",
    );
    sync_repository(&dir, &db_path, &AnalyzerRegistry::with_defaults()).expect("sync");

    let script = dir.join("rust-analyzer");
    fs::write(
        &script,
        "#!/bin/sh\necho \"error: 'rust-analyzer' is not installed for the toolchain '1.99.0'\" >&2\nexit 1\n",
    )
    .expect("write script");
    let mut perms = fs::metadata(&script).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script, perms).expect("chmod");

    let lsp_cmd = script.to_string_lossy().to_string();
    let mut query = CodeGraphQuery::open(&db_path).expect("open query");
    let report = query
        .lsp_disambiguate(&dir, None, Some(&lsp_cmd), 10)
        .expect("graceful library result");
    assert_eq!(report.record_count, 0);
    let joined = report.hotspots.join("\n");
    assert!(
        joined.contains("lsp_init_failed:rust-analyzer"),
        "expected lsp_init_failed in hotspots: {joined}"
    );
    assert!(
        joined.contains("not installed for the toolchain"),
        "expected stderr details in hotspots: {joined}"
    );
    assert!(
        joined.contains("rustup component add rust-analyzer"),
        "expected install hint in hotspots: {joined}"
    );

    let out = Command::new(env!("CARGO_BIN_EXE_codegraphen"))
        .args([
            "--repo",
            dir.to_str().expect("dir"),
            "--db",
            db_path.to_str().expect("db"),
            "evidence",
            "--action",
            "lsp-resolve",
            "--lsp-cmd",
            &lsp_cmd,
        ])
        .output()
        .expect("run cli");
    assert!(
        !out.status.success(),
        "expected non-zero exit when LSP init fails, got {:?}",
        out.status
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("rustup component add rust-analyzer"),
        "expected install hint on stdout:\n{stdout}"
    );
}

#[test]
fn lsp_refutes_external_calls_without_false_pruning() {
    let dir = make_temp_dir("lsp_refute_external");
    let db_path = dir.join("index.db");
    write_file(
        &dir,
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    let src = "\
pub struct LocalErr;
impl LocalErr {
    pub fn code(&self) -> i32 {
        1
    }
}
pub fn only_stdlib() {
    let s = get_ext();
    let _ = s.code();
}
pub fn mixed_calls(e: &LocalErr) {
    let s = get_ext();
    let _ = s.code();
    let _ = e.code();
}
pub fn empty_lsp_answer() {
    let s = get_ext();
    let _ = s.code();
}
fn get_ext() -> std::process::ExitStatus {
    std::process::Command::new(\"true\").status().unwrap()
}
";
    write_file(&dir, "src/lib.rs", src);
    sync_repository(&dir, &db_path, &AnalyzerRegistry::with_defaults()).expect("sync");

    let conn = Connection::open(&db_path).expect("conn");
    let find_id = |needle: &str| -> String {
        conn.query_row(
            "SELECT cell_id FROM hg_cells WHERE cell_id LIKE ?1 LIMIT 1",
            rusqlite::params![format!("%{needle}%")],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| panic!("missing cell {needle}"))
    };
    let only_id = find_id("only_stdlib");
    let mixed_id = find_id("mixed_calls");
    let empty_id = find_id("empty_lsp_answer");
    let local_code_id = find_id("LocalErr::code");
    let count_poss = |from_id: &str| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM hg_incidences i
             JOIN hg_cells cf ON cf.cell_pk = i.from_pk
             JOIN hg_cells ct ON ct.cell_pk = i.to_pk
             WHERE i.relation_type = 'possible_calls' AND cf.cell_id = ?1 AND ct.cell_id = ?2",
            rusqlite::params![from_id, local_code_id],
            |r| r.get(0),
        )
        .expect("count poss")
    };
    assert!(count_poss(&only_id) >= 1);
    assert!(count_poss(&mixed_id) >= 1);
    assert!(count_poss(&empty_id) >= 1);
    drop(conn);

    let local_uri = format!(
        "file://{}",
        fs::canonicalize(dir.join("src/lib.rs"))
            .expect("canon")
            .to_string_lossy()
            .replace('\\', "/")
    );
    let mock_path = dir.join("mock_refute_lsp.py");
    let mock_py = format!(
        r#"import json, sys
LOCAL_URI = {local_uri:?}
def read_msg():
    cl = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("ascii").strip()
        if not s:
            break
        if s.lower().startswith("content-length:"):
            cl = int(s.split(":", 1)[1].strip())
    if cl is None:
        return None
    return json.loads(sys.stdin.buffer.read(cl).decode("utf-8"))
def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {{len(data)}}\r\n\r\n".encode("ascii") + data)
    sys.stdout.buffer.flush()
while True:
    msg = read_msg()
    if msg is None:
        break
    m = msg.get("method")
    if m == "initialize":
        send_msg({{"jsonrpc":"2.0","id":msg["id"],"result":{{"capabilities":{{"definitionProvider":True}}}}}})
    elif m == "textDocument/definition":
        ln = msg["params"]["position"]["line"]
        # line 8 (0-based): only_stdlib s.code() -> external stdlib URI
        # line 12: mixed_calls s.code() -> external stdlib URI
        # line 13: mixed_calls e.code() -> in-repo LocalErr::code (line 2)
        # line 17: empty_lsp_answer s.code() -> []
        if ln in (8, 12):
            res = [{{"uri":"file:///external/rust-stdlib/process.rs","range":{{"start":{{"line":10,"character":0}},"end":{{"line":10,"character":4}}}}}}]
        elif ln == 13:
            res = [{{"uri":LOCAL_URI,"range":{{"start":{{"line":2,"character":4}},"end":{{"line":2,"character":8}}}}}}]
        else:
            res = []
        send_msg({{"jsonrpc":"2.0","id":msg["id"],"result":res}})
    elif m == "shutdown":
        send_msg({{"jsonrpc":"2.0","id":msg["id"],"result":None}})
    elif m == "exit":
        break
"#,
        local_uri = local_uri
    );
    fs::write(&mock_path, mock_py).expect("write mock refute lsp");

    let lsp_cmd = format!("python3 {}", mock_path.to_string_lossy());
    let mut query = CodeGraphQuery::open(&db_path).expect("open query");
    let report = query
        .lsp_disambiguate(&dir, None, Some(&lsp_cmd), 20)
        .expect("lsp refute run");
    assert_eq!(report.promoted_edges, 1, "only mixed_calls should promote");
    assert!(
        report.cleared_possible_edges >= 2,
        "expected cleared edges for only_stdlib and mixed_calls: {report:?}"
    );
    assert!(
        report
            .hotspots
            .iter()
            .any(|h| h.contains("lsp_refuted_external_calls")),
        "expected refutation summary note: {:?}",
        report.hotspots
    );

    let conn = Connection::open(&db_path).expect("conn2");
    let count_poss = |from_id: &str| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM hg_incidences i
             JOIN hg_cells cf ON cf.cell_pk = i.from_pk
             JOIN hg_cells ct ON ct.cell_pk = i.to_pk
             WHERE i.relation_type = 'possible_calls' AND cf.cell_id = ?1 AND ct.cell_id = ?2",
            rusqlite::params![from_id, local_code_id],
            |r| r.get(0),
        )
        .expect("count poss")
    };
    let count_calls = |from_id: &str| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM hg_incidences i
             JOIN hg_cells cf ON cf.cell_pk = i.from_pk
             JOIN hg_cells ct ON ct.cell_pk = i.to_pk
             WHERE i.relation_type = 'calls' AND cf.cell_id = ?1 AND ct.cell_id = ?2",
            rusqlite::params![from_id, local_code_id],
            |r| r.get(0),
        )
        .expect("count calls")
    };
    assert_eq!(count_poss(&only_id), 0, "external-only call must be pruned");
    assert_eq!(
        count_calls(&only_id),
        0,
        "external-only call must not promote"
    );
    assert_eq!(count_poss(&mixed_id), 0, "mixed call promoted and cleared");
    assert!(
        count_calls(&mixed_id) >= 1,
        "mixed call must keep/promote LocalErr::code"
    );
    let lsp_calls: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM hg_incidences i
             JOIN hg_cells cf ON cf.cell_pk = i.from_pk
             JOIN hg_cells ct ON ct.cell_pk = i.to_pk
             WHERE i.relation_type = 'calls' AND i.source_kind = 'custom:lsp'
               AND cf.cell_id = ?1 AND ct.cell_id = ?2",
            rusqlite::params![mixed_id, local_code_id],
            |r| r.get(0),
        )
        .expect("count lsp calls");
    assert_eq!(lsp_calls, 1, "expected 1 custom:lsp edge for mixed_calls");
    assert!(
        count_poss(&empty_id) >= 1,
        "empty LSP answer must NOT falsely refute possible_calls"
    );
}

#[cfg(unix)]
#[test]
fn lsp_drop_terminates_grandchild_process_group() {
    let dir = make_temp_dir("lsp_pgid_kill");
    let db_path = dir.join("index.db");
    let pid_file = dir.join("grandchild.pid");
    write_file(
        &dir,
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &dir,
        "src/lib.rs",
        "pub trait Worker { fn run(&self); }\n\
         pub struct A;\n\
         impl Worker for A { fn run(&self) {} }\n\
         pub struct B;\n\
         impl Worker for B { fn run(&self) {} }\n\
         pub fn caller(w: &dyn Worker) { w.run(); }\n",
    );
    sync_repository(&dir, &db_path, &AnalyzerRegistry::with_defaults()).expect("sync");

    let mock_path = dir.join("mock_pgid_lsp.py");
    let mock_py = format!(
        r#"import json, subprocess, sys
PID_FILE = {pid_file:?}
grand = subprocess.Popen(["sleep", "60"], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
with open(PID_FILE, "w") as f:
    f.write(str(grand.pid))
def read_msg():
    cl = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("ascii").strip()
        if not s:
            break
        if s.lower().startswith("content-length:"):
            cl = int(s.split(":", 1)[1].strip())
    if cl is None:
        return None
    return json.loads(sys.stdin.buffer.read(cl).decode("utf-8"))
def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {{len(data)}}\r\n\r\n".encode("ascii") + data)
    sys.stdout.buffer.flush()
while True:
    msg = read_msg()
    if msg is None:
        break
    m = msg.get("method")
    if m == "initialize":
        send_msg({{"jsonrpc":"2.0","id":msg["id"],"result":{{"capabilities":{{"definitionProvider":True}}}}}})
    elif m == "textDocument/definition":
        send_msg({{"jsonrpc":"2.0","id":msg["id"],"result":[]}})
    elif m == "shutdown":
        send_msg({{"jsonrpc":"2.0","id":msg["id"],"result":None}})
    elif m == "exit":
        break
"#,
        pid_file = pid_file.to_string_lossy().to_string()
    );
    fs::write(&mock_path, mock_py).expect("write mock pgid lsp");

    let lsp_cmd = format!("python3 {}", mock_path.to_string_lossy());
    let mut query = CodeGraphQuery::open(&db_path).expect("open query");
    let _ = query
        .lsp_disambiguate(&dir, None, Some(&lsp_cmd), 10)
        .expect("lsp pgid run");

    let gc_pid = fs::read_to_string(&pid_file)
        .expect("read grandchild pid")
        .trim()
        .to_owned();
    let is_alive = |pid: &str| -> bool {
        let signaled = Command::new("kill")
            .args(["-0", pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !signaled {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
                return false;
            };
            if let Some((_, rest)) = stat.rsplit_once(')') {
                if matches!(rest.split_whitespace().next(), Some("Z" | "X")) {
                    return false;
                }
            }
        }
        true
    };
    let mut alive = true;
    for _ in 0..20 {
        if !is_alive(&gc_pid) {
            alive = false;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if alive {
        let _ = Command::new("kill").args(["-KILL", &gc_pid]).status();
    }
    assert!(
        !alive,
        "grandchild process {gc_pid} survived LspClient drop"
    );
}

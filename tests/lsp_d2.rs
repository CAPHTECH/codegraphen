//! Regression tests for D2 LSP disambiguation (`H7`).

use codegraphen::{sync_repository, AnalyzerRegistry, CodeGraphDb, CodeGraphQuery};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("codegraphen_lsp_d2_{tag}_{nanos}"));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_file(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(path, contents).expect("write file");
}

fn file_uri(path: &Path) -> String {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    format!("file://{}", canon.to_string_lossy().replace('\\', "/"))
}

fn write_mock_lsp(dir: &Path, target_uri: &str) -> PathBuf {
    let mock_path = dir.join("mock_lsp.py");
    let script = format!(
        r#"import json, sys
TARGET_URI = {target_uri:?}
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
        send_msg({{"jsonrpc":"2.0","id":msg["id"],"result":[{{"uri":TARGET_URI,"range":{{"start":{{"line":0,"character":4}},"end":{{"line":0,"character":11}}}}}}]}})
    elif m == "shutdown":
        send_msg({{"jsonrpc":"2.0","id":msg["id"],"result":None}})
    elif m == "exit":
        break
"#,
    );
    fs::write(&mock_path, script).expect("write mock lsp");
    mock_path
}

#[test]
fn h7_venv_definition_under_repo_root_does_not_refute_possible_calls() {
    let dir = make_temp_dir("h7_venv_keep");
    let db_path = dir.join("index.db");
    write_file(
        &dir,
        "pkg/mod.py",
        "class Alpha:\n    def process(self):\n        return 1\n\
         class Beta:\n    def process(self):\n        return 2\n\
         def caller(obj):\n    return obj.process()\n",
    );
    write_file(
        &dir,
        ".venv/lib/python3.11/site-packages/pkg/mod.py",
        "def process():\n    return 99\n",
    );
    sync_repository(&dir, &db_path, &AnalyzerRegistry::with_defaults()).expect("sync");

    let before_db = CodeGraphDb::open(&db_path).expect("open db before");
    let pairs_before = before_db
        .load_possible_call_pairs(None, 20)
        .expect("load possible calls before");
    assert!(
        !pairs_before.is_empty(),
        "expected ambiguous possible_calls edges before LSP run"
    );
    drop(before_db);

    let venv_file = dir.join(".venv/lib/python3.11/site-packages/pkg/mod.py");
    let mock_path = write_mock_lsp(&dir, &file_uri(&venv_file));
    let lsp_cmd = format!("python3 {}", mock_path.to_string_lossy());

    let mut query = CodeGraphQuery::open(&db_path).expect("open query");
    let report = query
        .lsp_disambiguate(&dir, None, Some(&lsp_cmd), 20)
        .expect("lsp_disambiguate");

    assert_eq!(
        report.record_count, 0,
        "expected no promoted lsp records: {report:?}"
    );
    assert_eq!(
        report.promoted_edges, 0,
        "expected no promoted edges: {report:?}"
    );
    assert_eq!(
        report.cleared_possible_edges, 0,
        "H7: .venv definition under repo_root must not refute in-repo possible_calls: {report:?}"
    );
    drop(query);

    let after_db = CodeGraphDb::open(&db_path).expect("open db after");
    let pairs_after = after_db
        .load_possible_call_pairs(None, 20)
        .expect("load possible calls after");
    assert_eq!(
        pairs_after, pairs_before,
        "H7: in-repo possible_calls candidates must remain intact"
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn external_definition_outside_repo_root_still_refutes_possible_calls() {
    let dir = make_temp_dir("ext_outside_repo");
    let ext_dir = make_temp_dir("ext_stdlib");
    let db_path = dir.join("index.db");
    write_file(
        &dir,
        "pkg/mod.py",
        "class Alpha:\n    def process(self):\n        return 1\n\
         class Beta:\n    def process(self):\n        return 2\n\
         def caller(obj):\n    return obj.process()\n",
    );
    let ext_file = ext_dir.join("external_mod.py");
    fs::write(&ext_file, "def process():\n    return 0\n").expect("write ext file");
    sync_repository(&dir, &db_path, &AnalyzerRegistry::with_defaults()).expect("sync");

    let mock_path = write_mock_lsp(&ext_dir, &file_uri(&ext_file));
    let lsp_cmd = format!("python3 {}", mock_path.to_string_lossy());

    let mut query = CodeGraphQuery::open(&db_path).expect("open query");
    let report = query
        .lsp_disambiguate(&dir, None, Some(&lsp_cmd), 20)
        .expect("lsp_disambiguate");

    assert!(
        report.cleared_possible_edges >= 1,
        "definition genuinely outside repo_root should refute possible_calls: {report:?}"
    );
    drop(query);

    let after_db = CodeGraphDb::open(&db_path).expect("open db after");
    let pairs_after = after_db
        .load_possible_call_pairs(None, 20)
        .expect("load possible calls after");
    assert!(
        pairs_after.is_empty(),
        "expected refuted possible_calls to be removed: {pairs_after:?}"
    );

    let _ = fs::remove_dir_all(dir);
    let _ = fs::remove_dir_all(ext_dir);
}

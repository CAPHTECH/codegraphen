//! End-to-end tests for the `codegraphen mcp` stdio JSON-RPC 2.0 server.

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
    let dir = std::env::temp_dir().join(format!("codegraphen_mcp_{tag}_{nanos}"));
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

#[test]
fn mcp_stdio_server_handles_init_sync_auto_sync_outline_and_errors() {
    let dir = temp_dir("stdio");
    let repo = dir.join("repo");
    write(&repo, "src/a.rs", "pub fn alpha() { beta(); }\n");
    write(&repo, "src/b.rs", "pub fn beta() { gamma(); }\n");
    write(&repo, "src/c.rs", "pub fn gamma() {}\n");

    let bin = env!("CARGO_BIN_EXE_codegraphen");
    let mut child = Command::new(bin)
        .args(["--repo"])
        .arg(&repo)
        .args(["mcp", "--auto-sync"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn mcp server");

    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    let mut send = |raw: &str, expects_reply: bool| -> Option<Value> {
        writeln!(stdin, "{raw}").expect("write request");
        stdin.flush().expect("flush");
        if !expects_reply {
            return None;
        }
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read response");
        Some(serde_json::from_str(&line).expect("parse json response"))
    };

    // Negotiate modern protocol version.
    let init = send(
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}})
            .to_string(),
        true,
    )
    .unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "codegraphen");
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");

    assert!(send(
        &json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string(),
        false
    )
    .is_none());

    let tools = send(
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}).to_string(),
        true,
    )
    .unwrap();
    let list = tools["result"]["tools"].as_array().expect("tools array");
    assert_eq!(list.len(), 15);

    // Ensure .codegraphen/index.db and .gitignore were created automatically.
    let stats = send(
        &json!({
            "jsonrpc":"2.0","id":3,"method":"tools/call",
            "params":{"name":"codegraph_stats","arguments":{}}
        })
        .to_string(),
        true,
    )
    .unwrap();
    assert!(stats["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("files: 3"));
    assert!(repo.join(".codegraphen/index.db").exists());
    assert!(repo.join(".codegraphen/.gitignore").exists());

    // Modify working tree externally -> --auto-sync picks it up automatically on read!
    write(&repo, "src/d.rs", "pub fn newly_added() {}\n");
    let outline = send(
        &json!({
            "jsonrpc":"2.0","id":4,"method":"tools/call",
            "params":{"name":"codegraph_outline","arguments":{"path":"d.rs","signatures_only":true}}
        })
        .to_string(),
        true,
    )
    .unwrap();
    assert_eq!(outline["result"]["isError"], false);
    assert!(outline["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("pub fn newly_added()"));

    let brief = send(
        &json!({
            "jsonrpc":"2.0","id":5,"method":"tools/call",
            "params":{"name":"codegraph_brief","arguments":{"target":"gamma","depth":2,"signatures_only":true}}
        })
        .to_string(),
        true,
    )
    .unwrap();
    let brief_text = brief["result"]["content"][0]["text"].as_str().unwrap();
    assert!(brief_text.contains("gamma [function]"));
    assert!(brief_text.contains("alpha"));

    let path = send(
        &json!({
            "jsonrpc":"2.0","id":6,"method":"tools/call",
            "params":{"name":"codegraph_path","arguments":{"from":"alpha","to":"gamma"}}
        })
        .to_string(),
        true,
    )
    .unwrap();
    assert!(path["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("alpha (src/a.rs:1) -> beta (src/b.rs:1) -> gamma (src/c.rs:1)"));

    let ctx = send(
        &json!({
            "jsonrpc":"2.0","id":7,"method":"tools/call",
            "params":{"name":"codegraph_context","arguments":{"targets":["alpha","gamma"],"signatures_only":true}}
        })
        .to_string(),
        true,
    )
    .unwrap();
    let ctx_text = ctx["result"]["content"][0]["text"].as_str().unwrap();
    assert!(ctx_text.contains("alpha [function]"));
    assert!(ctx_text.contains("---"));
    assert!(ctx_text.contains("gamma [function]"));

    // Error paths stay alive and report proper error flags / JSON-RPC codes.
    let missing = send(
        &json!({
            "jsonrpc":"2.0","id":8,"method":"tools/call",
            "params":{"name":"codegraph_context","arguments":{"targets":["does_not_exist"]}}
        })
        .to_string(),
        true,
    )
    .unwrap();
    assert_eq!(missing["result"]["isError"], true);

    let unknown_method = send(
        &json!({"jsonrpc":"2.0","id":9,"method":"unknown/op"}).to_string(),
        true,
    )
    .unwrap();
    assert_eq!(unknown_method["error"]["code"], -32601);

    let bad_json = send("{not valid json", true).unwrap();
    assert_eq!(bad_json["error"]["code"], -32700);

    drop(stdin);
    let status = child.wait().expect("wait mcp exit");
    assert!(status.success());

    let _ = fs::remove_dir_all(dir);
}

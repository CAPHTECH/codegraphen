//! Unit and end-to-end integration tests for system boundary extraction
//! (`boundary:db:*`, `boundary:api:*`, `boundary:config:*`).

use codegraphen::boundary::{collect_declared_tables, extract_file_boundaries, BoundaryKind};
use codegraphen::format::{
    format_context, format_diff_impact, format_diff_impact_compact, format_impact,
};
use codegraphen::model::{ExtractedFile, ExtractedSymbol, SymbolKind};
use codegraphen::{sync_repository, AnalyzerRegistry, CodeGraphDb, CodeGraphQuery, CODE_SPACE_ID};
use higher_graphen_core::Id;
use higher_graphen_structure::space::SpaceReader;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("codegraphen_boundary_{tag}_{nanos}"));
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

fn make_single_fn_file(rel_path: &str, language: &str, end_line: usize) -> ExtractedFile {
    ExtractedFile {
        rel_path: rel_path.to_owned(),
        language: language.to_owned(),
        symbols: vec![
            ExtractedSymbol {
                id: format!("file:{rel_path}"),
                kind: SymbolKind::File,
                name: rel_path.to_owned(),
                qualified_name: rel_path.to_owned(),
                start_line: 1,
                end_line,
                signature: String::new(),
                snippet: String::new(),
                is_test: false,
                cfg_contexts: Vec::new(),
            },
            ExtractedSymbol {
                id: format!("sym:{rel_path}:run"),
                kind: SymbolKind::Function,
                name: "run".to_owned(),
                qualified_name: "run".to_owned(),
                start_line: 1,
                end_line,
                signature: "fn run()".to_owned(),
                snippet: String::new(),
                is_test: false,
                cfg_contexts: Vec::new(),
            },
        ],
        relations: Vec::new(),
        import_aliases: Default::default(),
    }
}

#[test]
fn sql_extraction_handles_reads_writes_ctes_and_rejects_prose_and_comments() {
    let src = r##"
pub fn run<'a>(s: &'a str) {
    let ddl = "CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY);
               ALTER TABLE users ADD COLUMN email TEXT;
               DROP TABLE IF EXISTS old_users;";
    let q = r#"
        WITH recent_users AS (SELECT id FROM users WHERE active = 1)
        INSERT INTO audit_log (user_id)
        SELECT r.id FROM recent_users r
        JOIN /* fake_comment_tbl */ user_roles ON user_roles.user_id = r.id
        -- FROM commented_out_tbl
    "#;
    let upd = "UPDATE users SET email = ? WHERE id = ?";
    let del = "DELETE FROM sessions WHERE expired = 1";
    // SELECT * FROM comment_only_table WHERE id = 1
    /* INSERT INTO block_comment_table VALUES (1) */
    let prose1 = "unclosed '(' in CREATE TABLE definition";
    let prose2 = "unsupported ALTER TABLE action starting with foo";
    let prose3 = "ALTER TABLE has no column or constraint actions";
    let prose4 = "delete from cache";
    let prose5 = "read from users";
    let prose6 = "select from list";
    let _ = (s, ddl, q, upd, del, prose1, prose2, prose3, prose4, prose5, prose6);
}
"##;
    let file = make_single_fn_file("src/db.rs", "rust", 40);
    let declared = collect_declared_tables(src, "rust");
    assert!(declared.contains("users"));
    assert!(!declared.contains("definition"));

    let hits = extract_file_boundaries(&file, src, &declared);
    let pairs: BTreeSet<(&str, &str)> = hits
        .iter()
        .map(|h| (h.relation_type, h.key.as_str()))
        .collect();
    assert!(pairs.contains(&("writes_table", "users")), "{pairs:?}");
    assert!(pairs.contains(&("writes_table", "old_users")), "{pairs:?}");
    assert!(pairs.contains(&("writes_table", "audit_log")), "{pairs:?}");
    assert!(pairs.contains(&("writes_table", "sessions")), "{pairs:?}");
    assert!(pairs.contains(&("reads_table", "users")), "{pairs:?}");
    assert!(pairs.contains(&("reads_table", "user_roles")), "{pairs:?}");

    for rejected in [
        "recent_users",
        "fake_comment_tbl",
        "commented_out_tbl",
        "comment_only_table",
        "block_comment_table",
        "definition",
        "action",
        "has",
        "cache",
        "list",
    ] {
        assert!(
            !hits.iter().any(|h| h.key == rejected),
            "unexpected false positive table {rejected:?} in {hits:?}"
        );
    }
}

#[test]
fn env_key_extraction_handles_multi_lang_and_rejects_dynamic_concat_and_cargo_builtins() {
    let rust_src = r#"
pub fn cfg() {
    let _ = std::env::var("DATABASE_URL");
    let _ = env::var_os("API_KEY");
    let _ = option_env!("APP_MODE");
    let _ = env!("CARGO_PKG_VERSION");
    let _ = env!("OUT_DIR");
    let _ = std::env::var("lowercase_key");
    // std::env::var("COMMENTED_KEY")
}
"#;
    let rust_hits = extract_file_boundaries(
        &make_single_fn_file("src/cfg.rs", "rust", 20),
        rust_src,
        &BTreeSet::new(),
    );
    let rust_keys: BTreeSet<&str> = rust_hits.iter().map(|h| h.key.as_str()).collect();
    assert_eq!(
        rust_keys,
        BTreeSet::from(["API_KEY", "APP_MODE", "DATABASE_URL"])
    );

    let py_src = r#"
import os
def cfg():
    a = os.environ["SECRET_KEY"]
    b = os.environ.get("PORT", "8080")
    c = os.getenv("LOG_LEVEL")
    d = os.environ["SELF_" + "MODE"]
    # os.getenv("COMMENT_PY")
    return (a, b, c, d)
"#;
    let py_hits = extract_file_boundaries(
        &make_single_fn_file("app/cfg.py", "python", 20),
        py_src,
        &BTreeSet::new(),
    );
    let py_keys: BTreeSet<&str> = py_hits.iter().map(|h| h.key.as_str()).collect();
    assert_eq!(py_keys, BTreeSet::from(["LOG_LEVEL", "PORT", "SECRET_KEY"]));

    let ts_src = r#"
export function cfg() {
  return [process.env.NEXT_PUBLIC_API, process.env["STRIPE_KEY"], import.meta.env.VITE_URL];
}
"#;
    let ts_hits = extract_file_boundaries(
        &make_single_fn_file("web/cfg.ts", "typescript", 10),
        ts_src,
        &BTreeSet::new(),
    );
    let ts_keys: BTreeSet<&str> = ts_hits.iter().map(|h| h.key.as_str()).collect();
    assert_eq!(
        ts_keys,
        BTreeSet::from(["NEXT_PUBLIC_API", "STRIPE_KEY", "VITE_URL"])
    );

    let go_src = r#"
package main
func cfg() {
    _ = os.Getenv("REDIS_ADDR")
    _, _ = os.LookupEnv("TIMEOUT_MS")
}
"#;
    let go_hits = extract_file_boundaries(
        &make_single_fn_file("cmd/cfg.go", "go", 10),
        go_src,
        &BTreeSet::new(),
    );
    let go_keys: BTreeSet<&str> = go_hits.iter().map(|h| h.key.as_str()).collect();
    assert_eq!(go_keys, BTreeSet::from(["REDIS_ADDR", "TIMEOUT_MS"]));
}

#[test]
fn api_route_extraction_handles_explicit_routes_and_skips_generic_noise() {
    let rust_src = r#"
#[post("/orders")]
pub fn mount() {
    let _ = Router::new().route("/api/users", get(list_users));
    let _ = self.route(starts, end);
}
"#;
    let rust_hits = extract_file_boundaries(
        &make_single_fn_file("src/api.rs", "rust", 20),
        rust_src,
        &BTreeSet::new(),
    );
    let rust_routes: BTreeSet<(&str, &str)> = rust_hits
        .iter()
        .filter(|h| h.kind == BoundaryKind::Api)
        .map(|h| (h.relation_type, h.key.as_str()))
        .collect();
    assert_eq!(
        rust_routes,
        BTreeSet::from([
            ("serves_endpoint", "/api/users"),
            ("serves_endpoint", "/orders"),
        ])
    );

    let py_src = r#"
@app.get("/health")
def health():
    requests.get("https://api.example.com/v1/rates?currency=USD")
    return {"ok": True}
"#;
    let py_hits = extract_file_boundaries(
        &make_single_fn_file("app/api.py", "python", 15),
        py_src,
        &BTreeSet::new(),
    );
    let py_routes: BTreeSet<(&str, &str)> = py_hits
        .iter()
        .map(|h| (h.relation_type, h.key.as_str()))
        .collect();
    assert_eq!(
        py_routes,
        BTreeSet::from([
            ("serves_endpoint", "/health"),
            ("calls_endpoint", "https://api.example.com/v1/rates"),
        ])
    );

    let ts_src = r#"
export function setup(app: any) {
  app.get("/login", handler);
  fetch("/api/profile");
  fetch("/tmp/secret");
}
"#;
    let ts_hits = extract_file_boundaries(
        &make_single_fn_file("web/api.ts", "typescript", 15),
        ts_src,
        &BTreeSet::new(),
    );
    let ts_routes: BTreeSet<(&str, &str)> = ts_hits
        .iter()
        .map(|h| (h.relation_type, h.key.as_str()))
        .collect();
    assert_eq!(
        ts_routes,
        BTreeSet::from([
            ("serves_endpoint", "/login"),
            ("calls_endpoint", "/api/profile"),
        ])
    );
}

#[test]
fn sync_surfaces_boundaries_prunes_orphans_and_skips_output_when_absent() {
    let dir = temp_dir("e2e");
    let repo = dir.join("repo");
    let db_path = dir.join("index.db");
    write(
        &repo,
        "src/db.rs",
        r#"
pub fn init_schema() -> &'static str {
    "CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY)"
}
pub fn load_user() -> &'static str {
    let _url = std::env::var("DATABASE_URL");
    "SELECT id FROM users WHERE id = ?"
}
pub fn mount() {
    let _ = Router::new().route("/api/users", get(load_user));
}
"#,
    );
    write(
        &repo,
        "src/plain.rs",
        "pub fn pure_math(x: i32) -> i32 { x + 1 }\n",
    );

    let registry = AnalyzerRegistry::default();
    sync_repository(&repo, &db_path, &registry).expect("sync 1");

    let db = CodeGraphDb::open(&db_path).expect("open db");
    let space_id = Id::new(CODE_SPACE_ID).expect("space id");
    let users_cell = db
        .space_store()
        .get_cell(&Id::new("boundary:db:users").expect("id"))
        .expect("get")
        .expect("users boundary exists");
    assert!(users_cell
        .context_ids
        .iter()
        .any(|c| c.as_str() == "context:db"));
    let cfg_cell = db
        .space_store()
        .get_cell(&Id::new("boundary:config:DATABASE_URL").expect("id"))
        .expect("get")
        .expect("config boundary exists");
    assert!(cfg_cell
        .context_ids
        .iter()
        .any(|c| c.as_str() == "context:config"));
    let api_cell = db
        .space_store()
        .get_cell(&Id::new("boundary:api:/api/users").expect("id"))
        .expect("get")
        .expect("api boundary exists");
    assert!(api_cell
        .context_ids
        .iter()
        .any(|c| c.as_str() == "context:api"));

    let q = CodeGraphQuery::open(&db_path).expect("query");
    let ctx = q.context("load_user", false, false).expect("context");
    let ctx_text = format_context(&ctx, true);
    assert!(ctx_text.contains("boundary:db:users"), "{ctx_text}");
    assert!(
        ctx_text.contains("boundary:config:DATABASE_URL"),
        "{ctx_text}"
    );
    assert!(!ctx_text.contains("(unresolved)"), "{ctx_text}");

    let imp = q.impact("load_user", 2).expect("impact");
    assert!(!imp.boundary_contracts.is_empty());
    let imp_text = format_impact(&imp);
    assert!(imp_text.contains("boundaries ("), "{imp_text}");

    let diff = q
        .diff_impact(Some(&repo), &["load_user".to_owned()], None, 2, None)
        .expect("diff impact");
    assert!(!diff.boundary_contracts.is_empty());
    assert!(format_diff_impact(&diff).contains("boundaries ("));
    assert!(format_diff_impact_compact(&diff).contains("boundaries ("));

    // Zero-bloat gate on pure symbol with zero boundary hits.
    let plain_imp = q.impact("pure_math", 2).expect("plain impact");
    assert!(plain_imp.boundary_contracts.is_empty());
    assert!(!format_impact(&plain_imp).contains("boundaries ("));
    let plain_json = serde_json::to_string(&plain_imp).expect("json");
    assert!(!plain_json.contains("boundary_contracts"));

    // Incremental removal prunes orphaned boundary cell cleanly.
    write(
        &repo,
        "src/db.rs",
        "pub fn load_user() -> &'static str { \"ok\" }\n",
    );
    sync_repository(&repo, &db_path, &registry).expect("sync 2");
    let db2 = CodeGraphDb::open(&db_path).expect("open db 2");
    assert!(db2
        .space_store()
        .get_cell(&Id::new("boundary:db:users").expect("id"))
        .expect("get")
        .is_none());
    assert!(db2
        .space_store()
        .get_cell(&Id::new("boundary:config:DATABASE_URL").expect("id"))
        .expect("get")
        .is_none());
    assert!(db2
        .space_store()
        .get_cell(&Id::new("boundary:api:/api/users").expect("id"))
        .expect("get")
        .is_none());
    let _ = space_id;
    let _ = fs::remove_dir_all(&dir);
}

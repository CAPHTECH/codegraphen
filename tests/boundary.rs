//! Unit and end-to-end integration tests for heuristic system boundary extraction
//! (`boundary:db:*`, `boundary:config:*`) and verifying `boundary:api:*` is absent.

use codegraphen::boundary::{collect_declared_tables, extract_file_boundaries, BoundaryKind};
use codegraphen::format::{
    format_context, format_diff_impact, format_diff_impact_compact, format_impact,
};
use codegraphen::model::{ExtractedFile, ExtractedSymbol, SymbolKind};
use codegraphen::{sync_repository, AnalyzerRegistry, CodeGraphDb, CodeGraphQuery, CODE_SPACE_ID};
use higher_graphen_core::Id;
use higher_graphen_structure::space::{CellQuery, IncidenceQuery, SpaceReader};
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

fn sym(
    rel_path: &str,
    name: &str,
    start_line: usize,
    end_line: usize,
    is_test: bool,
) -> ExtractedSymbol {
    ExtractedSymbol {
        id: format!("sym:{rel_path}:{name}"),
        kind: SymbolKind::Function,
        name: name.to_owned(),
        qualified_name: name.to_owned(),
        start_line,
        end_line,
        signature: format!("fn {name}()"),
        snippet: String::new(),
        is_test,
        cfg_contexts: Vec::new(),
    }
}

fn make_multi_fn_file(
    rel_path: &str,
    language: &str,
    end_line: usize,
    fns: &[(&str, usize, usize, bool)],
) -> ExtractedFile {
    let mut symbols = vec![ExtractedSymbol {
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
    }];
    for &(name, s, e, is_test) in fns {
        symbols.push(sym(rel_path, name, s, e, is_test));
    }
    ExtractedFile {
        rel_path: rel_path.to_owned(),
        language: language.to_owned(),
        symbols,
        relations: Vec::new(),
        import_aliases: Default::default(),
    }
}

fn snapshot_db_boundaries(
    db_path: &Path,
) -> (BTreeSet<String>, BTreeSet<(String, String, String)>) {
    let db = CodeGraphDb::open(db_path).expect("open db");
    let space_id = Id::new(CODE_SPACE_ID).expect("space id");
    let store = db.space_store();
    let cells: BTreeSet<String> = store
        .query_cells_view(
            &CellQuery::new()
                .in_space(space_id.clone())
                .with_source_uri("codegraphen://boundary"),
        )
        .expect("query boundary cells")
        .into_iter()
        .map(|c| c.id.to_string())
        .collect();
    let edges: BTreeSet<(String, String, String)> = store
        .query_incidences_view(&IncidenceQuery::new().in_space(space_id))
        .expect("query incidences")
        .into_iter()
        .filter(|i| i.to_cell_id.as_str().starts_with("boundary:"))
        .map(|i| {
            (
                i.from_cell_id.to_string(),
                i.relation_type,
                i.to_cell_id.to_string(),
            )
        })
        .collect();
    (cells, edges)
}

#[test]
fn sql_extraction_multi_fn_handles_ctes_ddl_subqueries_and_rejects_english_strings() {
    let src = r##"
pub fn init_schema() -> &'static str {
    "CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY);
     ALTER TABLE users ADD COLUMN email TEXT;
     DROP TABLE IF EXISTS old_users;"
}

pub fn backfill_audit() -> &'static str {
    r#"
        WITH recent_users AS (SELECT id, email FROM users WHERE active = 1),
             active_orders(order_id) AS (SELECT id FROM orders WHERE state = 'open')
        INSERT INTO audit_log (user_id)
        SELECT r.id FROM recent_users r
        JOIN active_orders ao ON ao.order_id = r.id
        JOIN /* fake_comment_tbl */ user_roles ON user_roles.user_id = r.id
        -- FROM commented_out_tbl
    "#
}

pub fn mutate_and_clean() -> (&'static str, &'static str) {
    let upd = "UPDATE users SET email = ? WHERE id = ?";
    let del = "DELETE FROM sessions WHERE expired = 1";
    (upd, del)
}

pub fn error_messages() -> Vec<&'static str> {
    vec![
        "Failed to select user from user_cache",
        "cannot delete from read_only_set",
        "unable to update user_profile set active = 0",
        "error: failed to insert into error_log values (1)",
        "treated as select item from menu_items",
        "unclosed '(' in CREATE TABLE definition",
        "unsupported ALTER TABLE action starting with foo",
        "ALTER TABLE has no column or constraint actions",
        "delete from cache",
        "read from users",
        "select from list",
        "SELECT id FROM users; cannot delete from read_only_set",
        // SELECT * FROM comment_only_table WHERE id = 1
        /* INSERT INTO block_comment_table VALUES (1) */
    ]
}

#[test]
fn helper_test_ignored() {
    let _ = "DELETE FROM test_only_tbl WHERE id = 1";
}
"##;
    let file = make_multi_fn_file(
        "src/db.rs",
        "rust",
        50,
        &[
            ("init_schema", 2, 6, false),
            ("backfill_audit", 8, 17, false),
            ("mutate_and_clean", 19, 23, false),
            ("error_messages", 25, 42, false),
            ("helper_test_ignored", 44, 47, true),
        ],
    );
    let mut declared = collect_declared_tables(src, "rust");
    assert!(declared.contains("users"));
    assert!(!declared.contains("definition"));
    declared.insert("orders".to_owned());

    let hits = extract_file_boundaries(&file, src, &declared);
    let triples: BTreeSet<(&str, &str, &str)> = hits
        .iter()
        .map(|h| (h.from_id.as_str(), h.relation_type, h.key.as_str()))
        .collect();

    assert!(triples.contains(&("sym:src/db.rs:init_schema", "writes_table", "users")));
    assert!(triples.contains(&("sym:src/db.rs:init_schema", "writes_table", "old_users")));
    assert!(triples.contains(&("sym:src/db.rs:backfill_audit", "writes_table", "audit_log")));
    assert!(triples.contains(&("sym:src/db.rs:backfill_audit", "reads_table", "users")));
    assert!(triples.contains(&("sym:src/db.rs:backfill_audit", "reads_table", "orders")));
    assert!(triples.contains(&("sym:src/db.rs:backfill_audit", "reads_table", "user_roles")));
    assert!(triples.contains(&("sym:src/db.rs:mutate_and_clean", "writes_table", "users")));
    assert!(triples.contains(&("sym:src/db.rs:mutate_and_clean", "writes_table", "sessions")));
    // Valid SQL before `;` in error_messages still matches `users`, while `cannot delete` does not.
    assert!(triples.contains(&("sym:src/db.rs:error_messages", "reads_table", "users")));

    for rejected in [
        "recent_users",
        "active_orders",
        "fake_comment_tbl",
        "commented_out_tbl",
        "comment_only_table",
        "block_comment_table",
        "user_cache",
        "read_only_set",
        "user_profile",
        "error_log",
        "menu_items",
        "definition",
        "action",
        "has",
        "cache",
        "list",
        "test_only_tbl",
    ] {
        assert!(
            !hits.iter().any(|h| h.key == rejected),
            "unexpected false positive table {rejected:?} in {hits:?}"
        );
    }
}

#[test]
fn h8_rust_char_and_byte_quote_literals_do_not_swallow_following_sql() {
    let src = r#"
pub fn quote_helpers(c: char, b: u8) -> bool {
    c == '"' || c == '\'' || b == b'"' || b == b'\'' || c == 'x' || c == '\n'
}

pub fn load_accounts() -> &'static str {
    let _sep = '"';
    let _esc = '\'';
    let _b = b'"';
    "SELECT id, name FROM accounts WHERE active = 1"
}

pub fn delete_tokens() -> &'static str {
    // comment with '"' inside
    let _ = '\x22';
    let _ = '\u{0022}';
    "DELETE FROM auth_tokens WHERE revoked = 1"
}
"#;
    let file = make_multi_fn_file(
        "src/lexer.rs",
        "rust",
        20,
        &[
            ("quote_helpers", 2, 4, false),
            ("load_accounts", 6, 11, false),
            ("delete_tokens", 13, 18, false),
        ],
    );
    let known = BTreeSet::from(["accounts".to_owned(), "auth_tokens".to_owned()]);
    let hits = extract_file_boundaries(&file, src, &known);
    let triples: BTreeSet<(&str, &str, &str)> = hits
        .iter()
        .map(|h| (h.from_id.as_str(), h.relation_type, h.key.as_str()))
        .collect();
    assert_eq!(
        triples,
        BTreeSet::from([
            ("sym:src/lexer.rs:load_accounts", "reads_table", "accounts"),
            (
                "sym:src/lexer.rs:delete_tokens",
                "writes_table",
                "auth_tokens"
            ),
        ])
    );
}

#[test]
fn env_key_extraction_multi_lang_and_ignores_python_write_only_assignment() {
    let rust_src = r#"
pub fn db_cfg() {
    let _ = std::env::var("DATABASE_URL");
    let _ = env::var_os("API_KEY");
}
pub fn meta_cfg() {
    let _ = option_env!("APP_MODE");
    let _ = env!("CARGO_PKG_VERSION");
    let _ = env!("OUT_DIR");
    let _ = std::env::var("lowercase_key");
    // std::env::var("COMMENTED_KEY")
}
"#;
    let rust_hits = extract_file_boundaries(
        &make_multi_fn_file(
            "src/cfg.rs",
            "rust",
            15,
            &[("db_cfg", 2, 5, false), ("meta_cfg", 6, 12, false)],
        ),
        rust_src,
        &BTreeSet::new(),
    );
    let rust_keys: BTreeSet<(&str, &str)> = rust_hits
        .iter()
        .map(|h| (h.from_id.as_str(), h.key.as_str()))
        .collect();
    assert_eq!(
        rust_keys,
        BTreeSet::from([
            ("sym:src/cfg.rs:db_cfg", "API_KEY"),
            ("sym:src/cfg.rs:db_cfg", "DATABASE_URL"),
            ("sym:src/cfg.rs:meta_cfg", "APP_MODE"),
        ])
    );

    let py_src = r#"
import os
def read_cfg():
    a = os.environ["SECRET_KEY"]
    b = os.environ.get("PORT", "8080")
    c = os.getenv("LOG_LEVEL")
    d = os.environ["SELF_" + "MODE"]
    return (a, b, c, d)

def write_and_cmp():
    os.environ["WRITE_ONLY_KEY"] = "1"
    is_prod = os.environ["CMP_READ_KEY"] == "1"
    os.environ["TARGET_ENV"] = os.environ["SOURCE_ENV"]
    # os.getenv("COMMENT_PY")
    return is_prod
"#;
    let py_hits = extract_file_boundaries(
        &make_multi_fn_file(
            "app/cfg.py",
            "python",
            18,
            &[("read_cfg", 3, 8, false), ("write_and_cmp", 10, 15, false)],
        ),
        py_src,
        &BTreeSet::new(),
    );
    let py_keys: BTreeSet<&str> = py_hits.iter().map(|h| h.key.as_str()).collect();
    assert_eq!(
        py_keys,
        BTreeSet::from([
            "CMP_READ_KEY",
            "LOG_LEVEL",
            "PORT",
            "SECRET_KEY",
            "SOURCE_ENV",
        ])
    );
    assert!(!py_keys.contains("WRITE_ONLY_KEY"));
    assert!(!py_keys.contains("TARGET_ENV"));

    let ts_src = r#"
export function apiUrl() {
  return process.env.NEXT_PUBLIC_API;
}
export function billing() {
  return [process.env["STRIPE_KEY"], import.meta.env.VITE_URL];
}
"#;
    let ts_hits = extract_file_boundaries(
        &make_multi_fn_file(
            "web/cfg.ts",
            "typescript",
            10,
            &[("apiUrl", 2, 4, false), ("billing", 5, 7, false)],
        ),
        ts_src,
        &BTreeSet::new(),
    );
    assert_eq!(
        ts_hits
            .iter()
            .map(|h| h.key.as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["NEXT_PUBLIC_API", "STRIPE_KEY", "VITE_URL"])
    );

    let go_src = r#"
package main
func redisCfg() string {
    return os.Getenv("REDIS_ADDR")
}
func timeoutCfg() (string, bool) {
    return os.LookupEnv("TIMEOUT_MS")
}
"#;
    let go_hits = extract_file_boundaries(
        &make_multi_fn_file(
            "cmd/cfg.go",
            "go",
            10,
            &[("redisCfg", 3, 5, false), ("timeoutCfg", 6, 8, false)],
        ),
        go_src,
        &BTreeSet::new(),
    );
    assert_eq!(
        go_hits
            .iter()
            .map(|h| h.key.as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["REDIS_ADDR", "TIMEOUT_MS"])
    );
    assert!(go_hits.iter().all(|h| h.kind == BoundaryKind::Config));
}

#[test]
fn h9_incremental_create_table_add_and_remove_matches_full_rebuild() {
    let dir = temp_dir("h9_parity");
    let repo = dir.join("repo");
    let inc_db = dir.join("inc.db");
    let registry = AnalyzerRegistry::default();

    // Sync 1: reader queries `users` (no underscore, no WHERE) before `CREATE TABLE users` exists.
    // Also has an env config edge to confirm DB re-extraction preserves config edges.
    write(
        &repo,
        "src/reader.rs",
        r#"
pub fn load_users() -> &'static str {
    let _url = std::env::var("DATABASE_URL");
    "SELECT id FROM users"
}
pub fn write_user() -> &'static str {
    "INSERT INTO users VALUES (1)"
}
"#,
    );
    write(
        &repo,
        "src/plain.rs",
        "pub fn pure_add(a: i32, b: i32) -> i32 { a + b }\n",
    );
    sync_repository(&repo, &inc_db, &registry).expect("sync 1");
    let full1 = dir.join("full1.db");
    sync_repository(&repo, &full1, &registry).expect("full 1");
    assert_eq!(
        snapshot_db_boundaries(&inc_db),
        snapshot_db_boundaries(&full1)
    );

    // Sync 2: add `schema.rs` declaring `CREATE TABLE users` — `src/reader.rs` is UNCHANGED!
    // Even though `boundary:db:users` already existed from `INSERT INTO`, `load_users` MUST now
    // get `reads_table boundary:db:users` just like a full rebuild.
    write(
        &repo,
        "src/schema.rs",
        r#"
pub fn init_schema() -> &'static str {
    "CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY)"
}
pub fn also_inserts() -> &'static str {
    "INSERT INTO users VALUES (2)"
}
"#,
    );
    sync_repository(&repo, &inc_db, &registry).expect("sync 2 (add schema)");
    let full2 = dir.join("full2.db");
    sync_repository(&repo, &full2, &registry).expect("full 2");
    let (cells2, edges2) = snapshot_db_boundaries(&inc_db);
    assert_eq!(
        (cells2.clone(), edges2.clone()),
        snapshot_db_boundaries(&full2)
    );
    assert!(
        edges2.contains(&(
            "sym:src/reader.rs:function:load_users".to_owned(),
            "reads_table".to_owned(),
            "boundary:db:users".to_owned()
        )),
        "expected unchanged reader to gain reads_table edge: {edges2:?}"
    );
    assert!(
        edges2.contains(&(
            "sym:src/reader.rs:function:load_users".to_owned(),
            "reads_config".to_owned(),
            "boundary:config:DATABASE_URL".to_owned()
        )),
        "expected config edge preserved: {edges2:?}"
    );

    // Sync 3: remove `CREATE TABLE users` from `src/schema.rs` while keeping `INSERT INTO users`.
    // `src/reader.rs` is still UNCHANGED — `load_users`'s stale `reads_table` edge MUST disappear!
    write(
        &repo,
        "src/schema.rs",
        r#"
pub fn init_schema() -> &'static str {
    "ok"
}
pub fn also_inserts() -> &'static str {
    "INSERT INTO users VALUES (2)"
}
"#,
    );
    sync_repository(&repo, &inc_db, &registry).expect("sync 3 (remove CREATE TABLE)");
    let full3 = dir.join("full3.db");
    sync_repository(&repo, &full3, &registry).expect("full 3");
    let (cells3, edges3) = snapshot_db_boundaries(&inc_db);
    assert_eq!((cells3, edges3.clone()), snapshot_db_boundaries(&full3));
    assert!(
        !edges3.contains(&(
            "sym:src/reader.rs:function:load_users".to_owned(),
            "reads_table".to_owned(),
            "boundary:db:users".to_owned()
        )),
        "stale reads_table edge lingered after CREATE TABLE removal: {edges3:?}"
    );

    // Sync 4: add `CREATE TABLE accounts`, verify unchanged reader picks it up, then DELETE schema file.
    write(
        &repo,
        "src/accounts_reader.rs",
        "pub fn count_accounts() -> &'static str { \"SELECT id FROM accounts\" }\n",
    );
    write(
        &repo,
        "src/accounts_schema.rs",
        "pub fn create_accounts() -> &'static str { \"CREATE TABLE accounts (id INT)\" }\n",
    );
    sync_repository(&repo, &inc_db, &registry).expect("sync 4 (add accounts)");
    fs::remove_file(repo.join("src/accounts_schema.rs")).expect("remove accounts schema");
    sync_repository(&repo, &inc_db, &registry).expect("sync 5 (delete accounts schema)");
    let full5 = dir.join("full5.db");
    sync_repository(&repo, &full5, &registry).expect("full 5");
    let (cells5, edges5) = snapshot_db_boundaries(&inc_db);
    assert_eq!((cells5.clone(), edges5), snapshot_db_boundaries(&full5));
    assert!(!cells5.contains("boundary:db:accounts"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sync_surfaces_db_and_config_excludes_api_and_prunes_orphans() {
    let dir = temp_dir("e2e");
    let repo = dir.join("repo");
    let db_path = dir.join("index.db");
    write(
        &repo,
        "src/service.rs",
        r#"
pub fn init_schema() -> &'static str {
    "CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY)"
}
pub fn load_user() -> &'static str {
    let _url = std::env::var("DATABASE_URL");
    "SELECT id FROM users WHERE id = ?"
}
pub fn mount_routes() {
    let _ = Router::new().route("/api/users", get(load_user));
    let _ = std::env::var("PORT");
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
    let store = db.space_store();
    let users_cell = store
        .get_cell(&Id::new("boundary:db:users").expect("id"))
        .expect("get")
        .expect("users boundary exists");
    assert!(users_cell
        .context_ids
        .iter()
        .any(|c| c.as_str() == "context:db"));
    let cfg_cell = store
        .get_cell(&Id::new("boundary:config:DATABASE_URL").expect("id"))
        .expect("get")
        .expect("config boundary exists");
    assert!(cfg_cell
        .context_ids
        .iter()
        .any(|c| c.as_str() == "context:config"));

    // Confirm B-API is completely reverted: no `boundary:api:*` or `context:api` cells/edges.
    let all_boundary_cells = store
        .query_cells_view(
            &CellQuery::new()
                .in_space(space_id.clone())
                .with_source_uri("codegraphen://boundary"),
        )
        .expect("query boundaries");
    assert!(
        all_boundary_cells
            .iter()
            .all(|c| !c.id.as_str().starts_with("boundary:api:")
                && !c
                    .context_ids
                    .iter()
                    .any(|ctx| ctx.as_str() == "context:api")),
        "unexpected API boundary cell: {all_boundary_cells:?}"
    );
    let all_incs = store
        .query_incidences_view(&IncidenceQuery::new().in_space(space_id))
        .expect("query incs");
    assert!(all_incs
        .iter()
        .all(|i| i.relation_type != "serves_endpoint" && i.relation_type != "calls_endpoint"));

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
    assert!(format_impact(&imp).contains("boundaries ("));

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
    assert!(!serde_json::to_string(&plain_imp)
        .expect("json")
        .contains("boundary_contracts"));

    // Incremental removal prunes orphaned boundary cells cleanly.
    write(
        &repo,
        "src/service.rs",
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
        .get_cell(&Id::new("boundary:config:PORT").expect("id"))
        .expect("get")
        .is_none());
    let _ = fs::remove_dir_all(&dir);
}

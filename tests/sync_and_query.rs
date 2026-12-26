//! Integration tests for incremental sync, prioritized symbol resolution, and graph queries.

use codegraphen::{
    sync_repository, AnalyzerRegistry, CodeGraphDb, CodeGraphQuery, EXTRACTOR_VERSION,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("codegraphen_{tag}_{nanos}"));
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
fn indexes_queries_paths_cycles_and_syncs_incrementally() {
    let dir = temp_dir("inc");
    let repo = dir.join("repo");
    let db = dir.join("code.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/a.rs",
        "pub fn alpha() {\n    beta();\n}\n\npub fn cycle_x() {\n    cycle_y();\n}\n",
    );
    write(
        &repo,
        "src/b.rs",
        "pub fn beta() {\n    gamma();\n}\n\npub fn cycle_y() {\n    cycle_x();\n}\n",
    );
    write(&repo, "src/c.rs", "pub fn gamma() {}\n");

    let first = sync_repository(&repo, &db, &registry).expect("initial sync");
    assert_eq!(first.files_added, 3);
    assert_eq!(first.files_unchanged, 0);
    assert_eq!(first.unresolved_cells, 0);

    // Immediate re-sync is an idempotent fast-path no-op.
    let noop = sync_repository(&repo, &db, &registry).expect("noop sync");
    assert_eq!(noop.files_added, 0);
    assert_eq!(noop.files_modified, 0);
    assert_eq!(noop.files_deleted, 0);
    assert_eq!(noop.files_unchanged, 3);
    assert_eq!(noop.cells_added, 0);
    assert_eq!(noop.cells_updated, 0);
    assert_eq!(noop.cells_removed, 0);

    let q = CodeGraphQuery::open(&db).expect("open query");
    // Short names work directly in path, context, callers, and callees.
    let path = q.path("alpha", "gamma", "calls", 8).expect("path");
    assert!(path.reachable);
    assert_eq!(
        path.cell_ids,
        vec![
            "sym:src/a.rs:function:alpha",
            "sym:src/b.rs:function:beta",
            "sym:src/c.rs:function:gamma",
        ]
    );

    let callees = q.callees("alpha", "calls", 3, false).expect("callees");
    assert_eq!(callees.len(), 2);
    assert_eq!(callees[0].label, "beta");
    assert_eq!(callees[0].depth, 1);
    assert_eq!(callees[1].label, "gamma");
    assert_eq!(callees[1].depth, 2);

    let callers = q.callers("gamma", "calls", 3, false).expect("callers");
    assert_eq!(callers.len(), 2);
    assert_eq!(callers[0].label, "beta");
    assert_eq!(callers[0].depth, 1);
    assert_eq!(callers[1].label, "alpha");
    assert_eq!(callers[1].depth, 2);

    let cycles = q.cycles("calls", 10).expect("cycles");
    assert!(!cycles.is_empty());

    let ctx = q.context("beta", false, false).expect("context");
    assert!(ctx
        .payload
        .as_ref()
        .is_some_and(|p| p.snippet.contains("gamma()")));
    assert!(ctx
        .incoming
        .iter()
        .any(|e| e.peer_id == "sym:src/a.rs:function:alpha"));
    assert!(ctx
        .outgoing
        .iter()
        .any(|e| e.peer_id == "sym:src/c.rs:function:gamma"));

    // Modify one file and add one file -> only changed files re-parsed.
    write(&repo, "src/d.rs", "pub fn delta() { alpha(); }\n");
    write(&repo, "src/c.rs", "pub fn gamma() { delta(); }\n");
    let second = sync_repository(&repo, &db, &registry).expect("second sync");
    assert_eq!(second.files_added, 1);
    assert_eq!(second.files_modified, 1);
    assert_eq!(second.files_unchanged, 2);
    assert_eq!(second.unresolved_cells, 0);

    let db_check = CodeGraphDb::open(&db).expect("open db");
    let stats = CodeGraphQuery::open(&db)
        .expect("query")
        .stats()
        .expect("stats");
    assert_eq!(stats.defined_cells, stats.payloads);
    assert_eq!(stats.payloads, db_check.count_payloads().expect("count"));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn handles_cross_file_delete_via_unresolved_stub_and_rebinds_on_restore() {
    let dir = temp_dir("stub");
    let repo = dir.join("repo");
    let db = dir.join("code.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(&repo, "src/callee.rs", "pub fn target_fn() {}\n");
    write(&repo, "src/caller.rs", "pub fn entry() { target_fn(); }\n");

    let r1 = sync_repository(&repo, &db, &registry).expect("sync 1");
    assert_eq!(r1.unresolved_cells, 0);

    // Delete target_fn while caller.rs still calls it.
    fs::remove_file(repo.join("src/callee.rs")).expect("remove callee");
    let r2 = sync_repository(&repo, &db, &registry).expect("sync 2");
    assert_eq!(r2.files_deleted, 1);
    assert_eq!(r2.unresolved_cells, 1);

    let q2 = CodeGraphQuery::open(&db).expect("query 2");
    let ctx2_filtered = q2.context("entry", false, false).expect("ctx 2 filtered");
    assert_eq!(ctx2_filtered.unresolved_omitted, 1);
    let ctx2 = q2.context("entry", true, false).expect("ctx 2 full");
    assert!(ctx2
        .outgoing
        .iter()
        .any(|e| e.relation_type == "calls" && e.peer_unresolved));

    // Restore callee.rs -> edge rebinds to real cell and stub is GC'd.
    write(&repo, "src/callee.rs", "pub fn target_fn() {}\n");
    let r3 = sync_repository(&repo, &db, &registry).expect("sync 3");
    assert_eq!(r3.files_added, 1);
    assert_eq!(r3.unresolved_cells, 0);

    let q3 = CodeGraphQuery::open(&db).expect("query 3");
    let ctx3 = q3.context("entry", false, false).expect("ctx 3");
    assert_eq!(ctx3.unresolved_omitted, 0);
    assert!(ctx3.outgoing.iter().any(|e| {
        e.relation_type == "calls"
            && !e.peer_unresolved
            && e.peer_id == "sym:src/callee.rs:function:target_fn"
    }));
    let s3 = q3.stats().expect("stats 3");
    assert_eq!(s3.unresolved_cells, 0);
    assert_eq!(s3.defined_cells, s3.payloads);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn parse_error_aborts_without_advancing_watermarks_or_corrupting_graph() {
    let dir = temp_dir("err");
    let repo = dir.join("repo");
    let db = dir.join("code.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(&repo, "src/ok.rs", "pub fn good() {}\n");
    sync_repository(&repo, &db, &registry).expect("initial sync");
    let before = CodeGraphQuery::open(&db)
        .expect("q")
        .stats()
        .expect("stats");

    write(&repo, "src/ok.rs", "pub fn good( { BROKEN");
    let err = sync_repository(&repo, &db, &registry).expect_err("should fail parse");
    assert!(err.to_string().contains("parse error"));

    let after = CodeGraphQuery::open(&db)
        .expect("q2")
        .stats()
        .expect("stats2");
    assert_eq!(after, before);

    write(&repo, "src/ok.rs", "pub fn good() {}\n");
    let ok = sync_repository(&repo, &db, &registry).expect("recovered sync");
    assert_eq!(ok.files_modified, 0);
    assert_eq!(ok.files_unchanged, 1);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn accepts_valid_rust_borrowing_variable_named_raw() {
    let dir = temp_dir("raw");
    let repo = dir.join("repo");
    let db = dir.join("code.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        "pub fn take(_s: &str) {}\n\npub fn caller() {\n    let raw = String::new();\n    take(&raw);\n}\n",
    );

    let report = sync_repository(&repo, &db, &registry).expect("sync valid &raw code");
    assert_eq!(report.files_added, 1);
    assert_eq!(report.unresolved_cells, 0); // String::new stdlib stub is suppressed

    let q = CodeGraphQuery::open(&db).expect("open query");
    let ctx = q.context("caller", false, false).expect("caller context");
    assert!(ctx.outgoing.iter().any(|edge| {
        edge.relation_type == "calls" && edge.peer_id == "sym:src/lib.rs:function:take"
    }));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn disambiguates_multiple_trait_impls_with_same_method_name() {
    let dir = temp_dir("impls");
    let repo = dir.join("repo");
    let db = dir.join("code.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        "pub struct Wrapper(pub u64);\n\
         impl From<u32> for Wrapper { fn from(v: u32) -> Self { Self(v as u64) } }\n\
         impl From<u64> for Wrapper { fn from(v: u64) -> Self { Self(v) } }\n",
    );

    let first = sync_repository(&repo, &db, &registry).expect("initial sync");
    assert_eq!(first.files_added, 1);

    let q = CodeGraphQuery::open(&db).expect("open query");
    let stats = q.stats().expect("stats");
    assert_eq!(stats.defined_cells, stats.payloads);
    let hits = q
        .search("Wrapper[From]::from", None, None, false, 10)
        .expect("search");
    assert_eq!(hits.len(), 2);

    let noop = sync_repository(&repo, &db, &registry).expect("noop sync");
    assert_eq!(noop.files_unchanged, 1);
    assert_eq!(noop.cells_added, 0);
    assert_eq!(noop.cells_updated, 0);
    assert_eq!(noop.cells_removed, 0);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn prioritizes_self_and_receiver_methods_and_never_binds_calls_to_modules() {
    let dir = temp_dir("prec");
    let repo = dir.join("repo");
    let db = dir.join("code.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "crates/alpha/src/lib.rs",
        "pub mod space;\n\
         pub struct Store;\n\
         impl Store {\n\
             pub fn new() -> Self { Store }\n\
             pub fn cell_in_space(&self) {}\n\
             pub fn validate(&self) { self.cell_in_space(); }\n\
             pub fn insert_cell(&mut self) {}\n\
             pub fn space(&self) {}\n\
             pub fn save(&self) {}\n\
         }\n",
    );
    write(
        &repo,
        "crates/beta/src/other.rs",
        "pub fn cell_in_space() {}\n\
         pub struct Store2;\n\
         impl Store2 { pub fn save(&self) {} }\n\
         pub fn run_flow() {\n\
             let mut store = Store::new();\n\
             store.insert_cell();\n\
             store.space();\n\
         }\n",
    );
    write(
        &repo,
        "crates/alpha/src/tests.rs",
        "pub fn insert_cell() {}\n",
    );

    sync_repository(&repo, &db, &registry).expect("sync precedence repo");
    let q = CodeGraphQuery::open(&db).expect("open query");

    let validate_ctx = q
        .context("Store::validate", true, true)
        .expect("validate ctx");
    assert!(validate_ctx.outgoing.iter().any(|e| {
        e.relation_type == "calls"
            && e.peer_id
                .contains("crates/alpha/src/lib.rs:method:Store::cell_in_space")
    }));
    assert!(!validate_ctx
        .outgoing
        .iter()
        .any(|e| e.peer_id.contains("crates/beta/src/other.rs")));

    let flow_ctx = q.context("run_flow", true, true).expect("flow ctx");
    assert!(flow_ctx.outgoing.iter().any(|e| {
        e.relation_type == "calls"
            && e.peer_id
                .contains("crates/alpha/src/lib.rs:method:Store::insert_cell")
    }));
    assert!(flow_ctx.outgoing.iter().any(|e| {
        e.relation_type == "calls"
            && e.peer_id
                .contains("crates/alpha/src/lib.rs:method:Store::space")
    }));
    assert!(!flow_ctx
        .outgoing
        .iter()
        .any(|e| e.peer_id.contains(":module:space")));

    // Exact label beats suffix match, while ambiguous suffix matches report candidates.
    let exact = q
        .context("cell_in_space", false, false)
        .expect("exact label match");
    assert_eq!(
        exact.id,
        "sym:crates/beta/src/other.rs:function:cell_in_space"
    );
    let amb = q
        .context("save", false, false)
        .expect_err("should be ambiguous");
    assert!(amb.to_string().contains("ambiguous symbol"));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn filters_inline_cfg_test_modules_and_serves_brief() {
    let dir = temp_dir("brief");
    let repo = dir.join("repo");
    let db = dir.join("code.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        "pub fn leaf() {}\n\
         pub fn mid() { leaf(); }\n\
         pub fn top() { mid(); }\n\
         #[cfg(test)]\n\
         mod tests {\n\
             #[test]\n\
             fn checks_leaf() { super::leaf(); }\n\
         }\n",
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("open query");

    let prod_callers = q.callers("leaf", "calls", 3, false).expect("prod callers");
    assert_eq!(prod_callers.len(), 2);
    assert!(!prod_callers.iter().any(|n| n.label.contains("checks_leaf")));

    let all_callers = q.callers("leaf", "calls", 3, true).expect("all callers");
    assert!(all_callers.iter().any(|n| n.label.contains("checks_leaf")));

    let ctx_clean = q.context("leaf", false, false).expect("ctx clean");
    assert_eq!(ctx_clean.tests_omitted, 1);
    assert!(!ctx_clean
        .incoming
        .iter()
        .any(|e| e.relation_type == "contains"));

    let brief = q.brief("leaf", 2, false).expect("brief");
    assert_eq!(brief.context.incoming.len(), 1);
    assert!(brief
        .callers
        .iter()
        .any(|n| n.label == "top" && n.depth == 2));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn bidirectional_sqlite_path_matches_higher_graphen_reachable() {
    let dir = temp_dir("bfs_diff");
    let repo = dir.join("repo");
    let db = dir.join("code.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(&repo, "src/a.rs", "pub fn n0() { n1(); n2(); }\n");
    write(
        &repo,
        "src/b.rs",
        "pub fn n1() { n3(); }\npub fn n2() { n3(); }\n",
    );
    write(&repo, "src/c.rs", "pub fn n3() { n4(); }\n");
    write(&repo, "src/d.rs", "pub fn n4() {}\npub fn iso() {}\n");

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("open query");
    let fast = q.path("n0", "n4", "calls", 8).expect("fast path");
    assert!(fast.reachable);
    assert_eq!(fast.cell_ids.len(), 4);

    let hg_db = CodeGraphDb::open(&db).expect("open db");
    let space_id = higher_graphen_core::Id::new(codegraphen::CODE_SPACE_ID).expect("id");
    let hg_res = hg_db
        .space_store()
        .reachable(
            &higher_graphen_structure::space::ReachabilityQuery::new(
                space_id,
                higher_graphen_core::Id::new("sym:src/a.rs:function:n0").expect("id"),
                higher_graphen_core::Id::new("sym:src/d.rs:function:n4").expect("id"),
            )
            .with_options(
                higher_graphen_structure::space::TraversalOptions::new()
                    .in_direction(higher_graphen_structure::space::TraversalDirection::Outgoing)
                    .with_relation_type("calls")
                    .with_max_depth(8),
            ),
        )
        .expect("reachable");
    assert!(hg_res.reachable);
    assert_eq!(
        fast.cell_ids.len(),
        hg_res.shortest_path.expect("path").cell_ids().len()
    );

    assert!(
        !q.path("n0", "iso", "calls", 8)
            .expect("unreachable")
            .reachable
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn incremental_sqlite_diff_stays_in_sync_with_store_across_edits() {
    let dir = temp_dir("inc_diff");
    let repo = dir.join("repo");
    let db = dir.join("code.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(&repo, "src/one.rs", "pub fn a() { b(); }\n");
    write(&repo, "src/two.rs", "pub fn b() {}\n");
    sync_repository(&repo, &db, &registry).expect("sync 1");

    // Edit one, add three, delete two.
    write(&repo, "src/one.rs", "pub fn a() { c(); }\n");
    write(&repo, "src/three.rs", "pub fn c() {}\n");
    fs::remove_file(repo.join("src/two.rs")).expect("remove two");
    sync_repository(&repo, &db, &registry).expect("sync 2");

    use higher_graphen_structure::space::SpaceReader;
    let hg_db = CodeGraphDb::open(&db).expect("open db");
    let space_id = higher_graphen_core::Id::new(codegraphen::CODE_SPACE_ID).expect("id");
    let stats = CodeGraphQuery::open(&db)
        .expect("open q")
        .stats()
        .expect("stats");
    assert_eq!(
        stats.defined_cells + stats.unresolved_cells,
        hg_db
            .space_store()
            .list_cells_in_space(&space_id)
            .expect("cells")
            .into_iter()
            .filter(|c| c.cell_type != "code.crate")
            .count()
    );
    assert_eq!(
        stats.incidences,
        hg_db
            .space_store()
            .list_incidences_in_space(&space_id)
            .expect("incs")
            .len()
    );
    assert_eq!(stats.defined_cells, stats.payloads);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn toggling_test_attribute_updates_graph_cells_is_test_and_callers() {
    let dir = temp_dir("is_test_toggle");
    let repo = dir.join("repo");
    let db = dir.join("code.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        "pub fn target() {}\npub fn helper() { target(); }\n",
    );
    sync_repository(&repo, &db, &registry).expect("sync 1");
    let q1 = CodeGraphQuery::open(&db).expect("q1");
    assert_eq!(
        q1.callers("target", "calls", 2, false).expect("c1").len(),
        1
    );

    // Add #[test] to helper -> cell ID stays identical, is_test flips to true.
    write(
        &repo,
        "src/lib.rs",
        "pub fn target() {}\n#[test]\npub fn helper() { target(); }\n",
    );
    sync_repository(&repo, &db, &registry).expect("sync 2");
    let q2 = CodeGraphQuery::open(&db).expect("q2");
    assert!(q2
        .callers("target", "calls", 2, false)
        .expect("c2")
        .is_empty());
    assert_eq!(
        q2.callers("target", "calls", 2, true).expect("c2t").len(),
        1
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn unresolved_stub_id_matches_between_initial_missing_and_later_delete() {
    let dir = temp_dir("stub_id");
    let repo_missing = dir.join("missing");
    let db_missing = dir.join("missing.db");
    let repo_deleted = dir.join("deleted");
    let db_deleted = dir.join("deleted.db");
    let registry = AnalyzerRegistry::with_defaults();

    let caller_src = "pub fn run() { let s = MyStore::new(); s.save_it(); }\n";
    write(&repo_missing, "src/caller.rs", caller_src);
    sync_repository(&repo_missing, &db_missing, &registry).expect("sync missing");

    write(
        &repo_deleted,
        "src/store.rs",
        "pub struct MyStore;\nimpl MyStore { pub fn new() -> Self { MyStore } pub fn save_it(&self) {} }\n",
    );
    write(&repo_deleted, "src/caller.rs", caller_src);
    sync_repository(&repo_deleted, &db_deleted, &registry).expect("sync initial");
    fs::remove_file(repo_deleted.join("src/store.rs")).expect("remove store");
    sync_repository(&repo_deleted, &db_deleted, &registry).expect("sync after delete");

    let q_missing = CodeGraphQuery::open(&db_missing).expect("qm");
    let q_deleted = CodeGraphQuery::open(&db_deleted).expect("qd");
    let miss_ctx = q_missing.context("run", true, false).expect("miss ctx");
    let del_ctx = q_deleted.context("run", true, false).expect("del ctx");
    let miss_stub = miss_ctx
        .outgoing
        .iter()
        .find(|e| e.peer_id.contains("save_it"))
        .expect("miss stub");
    let del_stub = del_ctx
        .outgoing
        .iter()
        .find(|e| e.peer_id.contains("save_it"))
        .expect("del stub");
    assert_eq!(miss_stub.peer_id, del_stub.peer_id);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn parallel_parse_path_handles_many_files_and_aborts_cleanly_on_error() {
    let dir = temp_dir("parallel");
    let repo = dir.join("repo");
    let db = repo.join(".codegraphen").join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    for i in 0..12 {
        write(
            &repo,
            &format!("src/m{i}.rs"),
            &format!("pub fn f{i}() {{}}\n"),
        );
    }
    let first = sync_repository(&repo, &db, &registry).expect("parallel index");
    assert_eq!(first.files_added, 12);
    assert!(repo.join(".codegraphen/.gitignore").exists());

    // Outline returns symbols in line order for a suffix path.
    let q = CodeGraphQuery::open(&db).expect("q");
    let (resolved, items) = q.outline("m3.rs").expect("outline");
    assert_eq!(resolved, "src/m3.rs");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "f3");

    // Introduce syntax error in one file out of 12 -> abort before touching watermarks.
    write(&repo, "src/m5.rs", "pub fn f5( { BROKEN");
    write(&repo, "src/m6.rs", "pub fn f6_new() {}\n");
    assert!(sync_repository(&repo, &db, &registry).is_err());

    let stats = CodeGraphQuery::open(&db)
        .expect("q2")
        .stats()
        .expect("stats");
    assert_eq!(stats.files, 12);
    assert!(q
        .search("f6_new", None, None, false, 5)
        .expect("search")
        .is_empty());

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn auto_reindexes_when_extractor_version_missing_or_stale() {
    let dir = temp_dir("extractor_ver");
    let repo = dir.join("repo");
    let db = dir.join("code.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(&repo, "src/a.rs", "pub fn alpha() { beta(); }\n");
    write(&repo, "src/b.rs", "pub fn beta() {}\n");

    let first = sync_repository(&repo, &db, &registry).expect("initial sync");
    assert!(!first.reindexed);
    assert_eq!(first.files_added, 2);
    assert_eq!(
        CodeGraphDb::open(&db)
            .expect("open db")
            .load_extractor_version()
            .expect("load version"),
        Some(EXTRACTOR_VERSION.to_owned())
    );

    // Case 1: missing extractor_version (simulates older DB) + stale dummy row.
    {
        let conn = rusqlite::Connection::open(&db).expect("open raw sqlite");
        conn.execute("DELETE FROM hg_meta WHERE key = 'extractor_version'", [])
            .expect("delete version");
        conn.execute(
            "INSERT INTO hg_cells (cell_id, space_pk, dimension, cell_type, label, boundary_json, coboundary_json, contexts_json)
             VALUES ('sym:stale.rs:function:ghost', (SELECT space_pk FROM hg_spaces WHERE space_id = 'space:codegraphen'), 0, 'code.function', 'ghost', '[]', '[]', '[\"context:code\"]')",
            [],
        )
        .expect("insert stale cell");
    }

    let rebuilt = sync_repository(&repo, &db, &registry).expect("reindex missing version");
    assert!(rebuilt.reindexed);
    assert_eq!(rebuilt.files_added, 2);
    assert_eq!(rebuilt.files_unchanged, 0);
    assert_eq!(
        CodeGraphDb::open(&db)
            .expect("open db")
            .load_extractor_version()
            .expect("load version"),
        Some(EXTRACTOR_VERSION.to_owned())
    );
    let q = CodeGraphQuery::open(&db).expect("query");
    assert!(q
        .search("ghost", None, None, false, 5)
        .expect("search ghost")
        .is_empty());
    assert!(q.context("alpha", false, false).is_ok());

    // Subsequent sync is a fast no-op.
    let noop = sync_repository(&repo, &db, &registry).expect("noop after rebuild");
    assert!(!noop.reindexed);
    assert_eq!(noop.files_added, 0);
    assert_eq!(noop.files_modified, 0);
    assert_eq!(noop.files_unchanged, 2);

    // Case 2: stale extractor_version value ("1") triggers rebuild too.
    {
        let conn = rusqlite::Connection::open(&db).expect("open raw sqlite");
        conn.execute(
            "UPDATE hg_meta SET value = '1' WHERE key = 'extractor_version'",
            [],
        )
        .expect("set stale version");
    }
    let rebuilt2 = sync_repository(&repo, &db, &registry).expect("reindex stale version");
    assert!(rebuilt2.reindexed);
    assert_eq!(rebuilt2.files_added, 2);
    assert_eq!(rebuilt2.files_unchanged, 0);
    assert_eq!(
        CodeGraphDb::open(&db)
            .expect("open db")
            .load_extractor_version()
            .expect("load version"),
        Some(EXTRACTOR_VERSION.to_owned())
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn strict_parse_error_preserves_old_index_on_extractor_upgrade() {
    let dir = temp_dir("extractor_parse_fail");
    let repo = dir.join("repo");
    let db = dir.join("code.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(&repo, "src/a.rs", "pub fn alpha() {}\n");
    write(&repo, "src/b.rs", "pub fn beta() {}\n");
    sync_repository(&repo, &db, &registry).expect("initial sync");

    {
        let conn = rusqlite::Connection::open(&db).expect("open raw sqlite");
        conn.execute(
            "UPDATE hg_meta SET value = '1' WHERE key = 'extractor_version'",
            [],
        )
        .expect("set stale version");
    }
    write(&repo, "src/b.rs", "pub fn beta( { BROKEN");

    assert!(sync_repository(&repo, &db, &registry).is_err());
    assert_eq!(
        CodeGraphDb::open(&db)
            .expect("open db")
            .load_extractor_version()
            .expect("load version"),
        Some("1".to_owned())
    );
    let q = CodeGraphQuery::open(&db).expect("query");
    assert!(q.context("alpha", false, false).is_ok());
    assert!(q.context("beta", false, false).is_ok());

    // Fix syntax error and sync again -> rebuilds cleanly and updates version.
    write(&repo, "src/b.rs", "pub fn beta_fixed() {}\n");
    let ok = sync_repository(&repo, &db, &registry).expect("rebuild after fix");
    assert!(ok.reindexed);
    assert_eq!(
        CodeGraphDb::open(&db)
            .expect("open db")
            .load_extractor_version()
            .expect("load version"),
        Some(EXTRACTOR_VERSION.to_owned())
    );
    assert!(q.context("beta_fixed", false, false).is_ok());
    assert!(q.context("beta", false, false).is_err());

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn migrates_legacy_v02_database_to_hg_sqlite_tables() {
    let dir = temp_dir("legacy_v02");
    let repo = dir.join("repo");
    let db = dir.join("code.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(&repo, "src/a.rs", "pub fn alpha() { beta(); }\n");
    write(&repo, "src/b.rs", "pub fn beta() {}\n");

    // Seed a legacy v0.2 schema database.
    {
        let conn = rusqlite::Connection::open(&db).expect("open legacy sqlite");
        conn.execute_batch(
            "
            CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            CREATE TABLE indexed_files (rel_path TEXT PRIMARY KEY, sha256 TEXT NOT NULL, language TEXT NOT NULL);
            CREATE TABLE symbol_payloads (cell_id TEXT PRIMARY KEY, rel_path TEXT NOT NULL, language TEXT NOT NULL, kind TEXT NOT NULL, name TEXT NOT NULL, qualified_name TEXT NOT NULL, start_line INTEGER NOT NULL, end_line INTEGER NOT NULL, signature TEXT NOT NULL, snippet TEXT NOT NULL, is_test INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE graph_cells (cell_id TEXT PRIMARY KEY, cell_type TEXT NOT NULL, label TEXT NOT NULL, source_uri TEXT NOT NULL, source_local_id TEXT NOT NULL DEFAULT '', is_unresolved INTEGER NOT NULL, is_test INTEGER NOT NULL DEFAULT 0, context_id TEXT NOT NULL DEFAULT 'context:code');
            CREATE TABLE graph_incidences (inc_id TEXT PRIMARY KEY, from_cell_id TEXT NOT NULL, to_cell_id TEXT NOT NULL, relation_type TEXT NOT NULL, source_uri TEXT NOT NULL, source_local_id TEXT NOT NULL DEFAULT '', confidence REAL NOT NULL DEFAULT 1.0);
            INSERT INTO meta (key, value) VALUES ('initialized', '1'), ('extractor_version', '2');
            INSERT INTO graph_cells (cell_id, cell_type, label, source_uri, is_unresolved) VALUES ('sym:old:fn:ghost', 'code.function', 'ghost', 'old.rs', 0);
            ",
        )
        .expect("seed legacy db");
    }

    let report = sync_repository(&repo, &db, &registry).expect("migrate legacy db");
    assert!(report.reindexed);
    assert_eq!(report.files_added, 2);
    assert_eq!(
        CodeGraphDb::open(&db)
            .expect("open db")
            .load_extractor_version()
            .expect("version"),
        Some(EXTRACTOR_VERSION.to_owned())
    );

    // Legacy v0.2 tables are dropped cleanly after migration.
    {
        let conn = rusqlite::Connection::open(&db).expect("open migrated sqlite");
        let legacy_tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN ('graph_cells', 'graph_incidences', 'meta')",
                [],
                |r| r.get(0),
            )
            .expect("count legacy tables");
        assert_eq!(legacy_tables, 0);
    }

    let q = CodeGraphQuery::open(&db).expect("query migrated");
    assert!(q.context("alpha", false, false).is_ok());
    assert!(q.context("beta", false, false).is_ok());
    assert!(q.context("ghost", false, false).is_err());

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn upgrades_extractor_v3_database_to_v4_with_sqlite_v2_compression() {
    let dir = temp_dir("upgrade_v3_to_v4");
    let repo = dir.join("repo");
    let db = dir.join("code.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(&repo, "src/a.rs", "pub fn alpha() { beta(); }\n");
    write(&repo, "src/b.rs", "pub fn beta() {}\n");

    let first = sync_repository(&repo, &db, &registry).expect("initial v6 sync");
    assert!(!first.reindexed);
    assert_eq!(EXTRACTOR_VERSION, "17");

    // Simulate a v0.3.0 database with extractor_version = "3" and populated provenance_json.
    {
        let conn = rusqlite::Connection::open(&db).expect("open raw sqlite");
        conn.execute(
            "UPDATE hg_meta SET value = '3' WHERE key = 'extractor_version'",
            [],
        )
        .expect("downgrade version to 3");
        conn.execute(
            "UPDATE hg_cells SET provenance_json = '{\"source\":{\"kind\":\"code\",\"uri\":\"src/a.rs\",\"source_local_id\":\"alpha\"},\"confidence\":1.0,\"review_status\":\"unreviewed\"}' WHERE label = 'alpha'",
            [],
        )
        .expect("populate legacy provenance_json");
    }

    let upgraded = sync_repository(&repo, &db, &registry).expect("upgrade v3 -> v4");
    assert!(upgraded.reindexed);
    assert_eq!(upgraded.files_added, 2);
    assert_eq!(
        CodeGraphDb::open(&db)
            .expect("open db")
            .load_extractor_version()
            .expect("version"),
        Some("17".to_owned())
    );

    // Verify schema v2 compression: standard cells have provenance_json = NULL and has_undirected = 0.
    {
        let conn = rusqlite::Connection::open(&db).expect("open upgraded sqlite");
        let schema_ver: String = conn
            .query_row(
                "SELECT value FROM hg_meta WHERE key = 'hg_sqlite_schema_version'",
                [],
                |r| r.get(0),
            )
            .expect("schema version");
        assert_eq!(
            schema_ver,
            higher_graphen_store_sqlite::SQLITE_SCHEMA_VERSION
        );

        let non_null_prov: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM hg_cells WHERE provenance_json IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .expect("count non-null provenance_json");
        assert_eq!(non_null_prov, 0);

        let has_undirected: i64 = conn
            .query_row(
                "SELECT has_undirected FROM hg_spaces WHERE space_id = 'space:codegraphen'",
                [],
                |r| r.get(0),
            )
            .expect("has_undirected");
        assert_eq!(has_undirected, 0);
    }

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn skips_hidden_dot_directories_and_gitignore_ignored_files() {
    let dir = temp_dir("gitignore_dotdirs");
    let repo = dir.join("repo");
    let db = dir.join("code.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        ".gitignore",
        "generated/\n*.gen.rs\nignored_file.rs\n",
    );
    write(&repo, "src/lib.rs", "pub fn live_fn() {}\n");
    write(&repo, ".codex/tmp/scratch.rs", "pub fn codex_tmp_fn() {}\n");
    write(
        &repo,
        ".claude/scratch/helper.rs",
        "pub fn claude_tmp_fn() {}\n",
    );
    write(&repo, "generated/auto.rs", "pub fn gen_dir_fn() {}\n");
    write(&repo, "src/schema.gen.rs", "pub fn gen_ext_fn() {}\n");
    write(&repo, "ignored_file.rs", "pub fn ignored_root_fn() {}\n");

    let first = sync_repository(&repo, &db, &registry).expect("initial sync");
    assert_eq!(first.files_added, 1);

    let q = CodeGraphQuery::open(&db).expect("open query");
    assert!(q.context("live_fn", false, false).is_ok());
    for ghost in [
        "codex_tmp_fn",
        "claude_tmp_fn",
        "gen_dir_fn",
        "gen_ext_fn",
        "ignored_root_fn",
    ] {
        assert!(
            q.search(ghost, None, None, false, 5)
                .expect("search ghost")
                .is_empty(),
            "expected {ghost} to be excluded from index"
        );
    }

    // Adding more ignored/dotdir files should be a clean incremental no-op sync.
    write(&repo, ".codex/tmp/more.rs", "pub fn codex_more() {}\n");
    write(&repo, "generated/more.rs", "pub fn gen_more() {}\n");
    let second = sync_repository(&repo, &db, &registry).expect("second sync");
    assert_eq!(second.files_added, 0);
    assert_eq!(second.files_unchanged, 1);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn emits_hierarchical_file_and_crate_cells_with_depends_on_and_overview_levels() {
    let dir = temp_dir("hierarchy_levels");
    let repo = dir.join("repo");
    let db = dir.join("index.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "crates/core-lib/Cargo.toml",
        "[package]\nname = \"core-lib\"\nversion = \"0.1.0\"\n",
    );
    write(
        &repo,
        "crates/core-lib/src/lib.rs",
        "pub fn base_op() -> i32 { 42 }\n",
    );
    write(
        &repo,
        "crates/app-bin/Cargo.toml",
        "[package]\nname = \"app-bin\"\nversion = \"0.1.0\"\n[dependencies]\ncore-lib = { path = \"../core-lib\" }\n",
    );
    write(
        &repo,
        "crates/app-bin/src/main.rs",
        "fn main() { let _ = core_lib::base_op(); }\n",
    );

    sync_repository(&repo, &db, &registry).expect("sync");
    let q = CodeGraphQuery::open(&db).expect("query");

    let crates_ov = q
        .overview_with_level(None, 2, 10, Some("crates"))
        .expect("crates overview");
    assert_eq!(crates_ov.level, "crates");
    assert_eq!(crates_ov.entries.len(), 2);
    assert!(crates_ov.entries.iter().all(|e| e.dimension == 2));
    assert!(crates_ov.entries.iter().any(|e| e.label == "core-lib"));
    assert!(crates_ov.entries.iter().any(|e| e.label == "app-bin"));

    let files_ov = q
        .overview_with_level(None, 2, 10, Some("files"))
        .expect("files overview");
    assert_eq!(files_ov.level, "files");
    assert_eq!(files_ov.entries.len(), 2);
    assert!(files_ov.entries.iter().all(|e| e.dimension == 1));

    let syms_ov = q
        .overview_with_level(None, 2, 10, Some("symbols"))
        .expect("symbols overview");
    assert_eq!(syms_ov.level, "symbols");
    assert!(syms_ov.entries.iter().all(|e| e.dimension == 0));

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn stores_empty_snippets_and_compact_inc_ids_while_hydrating_from_disk() {
    let dir = temp_dir("compact_snippets");
    let repo = dir.join("repo");
    let db = dir.join("code.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(
        &repo,
        "src/lib.rs",
        "pub fn greet() -> i32 {\n    42\n}\n\npub fn caller() -> i32 {\n    greet()\n}\n",
    );

    sync_repository(&repo, &db, &registry).expect("sync");

    {
        let g = CodeGraphDb::open(&db).expect("open db");
        let conn = g.space_store().connection();
        let non_empty_snippets: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM symbol_payloads WHERE snippet != ''",
                [],
                |r| r.get(0),
            )
            .expect("count non-empty snippets");
        assert_eq!(non_empty_snippets, 0);

        let max_inc_len: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(LENGTH(inc_id)), 0) FROM hg_incidences",
                [],
                |r| r.get(0),
            )
            .expect("max inc_id len");
        assert!(
            max_inc_len > 0 && max_inc_len <= 24,
            "max_inc_len={max_inc_len}"
        );
    }

    let q = CodeGraphQuery::open(&db).expect("query");
    let ctx = q.context("greet", false, false).expect("context greet");
    let payload = ctx.payload.expect("payload");
    assert!(
        payload.snippet.contains("42"),
        "expected live disk snippet containing 42, got: {:?}",
        payload.snippet
    );

    // Removing the source file on disk falls back gracefully to signature without error.
    fs::remove_file(repo.join("src/lib.rs")).expect("remove source");
    let fallback_ctx = q
        .context("greet", false, false)
        .expect("fallback context greet");
    let fallback_payload = fallback_ctx.payload.expect("fallback payload");
    assert!(
        fallback_payload.snippet.contains("fn greet"),
        "expected signature fallback, got: {:?}",
        fallback_payload.snippet
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn orphan_stub_query_uses_indexed_not_exists_without_table_scan() {
    let dir = temp_dir("orphan_eqp");
    let repo = dir.join("repo");
    let db = dir.join("code.db");
    let registry = AnalyzerRegistry::with_defaults();

    write(&repo, "src/lib.rs", "pub fn a() { missing_fn(); }\n");
    sync_repository(&repo, &db, &registry).expect("sync");

    let g = CodeGraphDb::open(&db).expect("open db");
    let conn = g.space_store().connection();
    let assert_indexed = |label: &str, sql: &str, params: &[&dyn rusqlite::ToSql]| {
        let eqp_sql = format!("EXPLAIN QUERY PLAN {sql}");
        let mut stmt = conn.prepare(&eqp_sql).expect("prepare eqp");
        let rows = stmt
            .query_map(params, |r| r.get::<_, String>(3))
            .expect("query eqp");
        let details: Vec<String> = rows.map(|r| r.expect("row")).collect();
        let joined = details.join("\n");
        assert!(
            !joined.contains("SCAN i") && !joined.contains("SCAN hg_incidences"),
            "{label}: expected indexed SEARCH for hg_incidences, got:\n{joined}"
        );
        assert!(
            joined.contains("SEARCH i"),
            "{label}: expected SEARCH i in query plan, got:\n{joined}"
        );
    };

    let sp = codegraphen::CODE_SPACE_ID;
    let unresolved = codegraphen::UNRESOLVED_SOURCE_URI;
    let sp_pk: i64 = conn
        .query_row(
            "SELECT space_pk FROM hg_spaces WHERE space_id = ?1",
            [sp],
            |r| r.get(0),
        )
        .expect("space_pk");
    let cell_id = "sym:src/lib.rs:function:a";
    let cell_pk: i64 = conn
        .query_row(
            "SELECT cell_pk FROM hg_cells WHERE cell_id = ?1",
            [cell_id],
            |r| r.get(0),
        )
        .expect("cell_pk");

    // 1. find_orphan_stubs
    assert_indexed(
        "find_orphan_stubs",
        "SELECT c.cell_id FROM hg_cells c
         JOIN hg_spaces s ON s.space_pk = c.space_pk
         JOIN hg_uris u ON u.uri_pk = c.uri_pk
         WHERE s.space_id = ?1 AND u.uri = ?2
           AND NOT EXISTS (
               SELECT 1 FROM hg_incidences i
               WHERE i.space_pk = c.space_pk AND i.from_pk = c.cell_pk
           )
           AND NOT EXISTS (
               SELECT 1 FROM hg_incidences i
               WHERE i.space_pk = c.space_pk AND i.to_pk = c.cell_pk
           )",
        &[&sp, &unresolved],
    );

    // 2. load_possible_calls_between
    assert_indexed(
        "load_possible_calls_between",
        "SELECT i.inc_id
         FROM hg_incidences i
         JOIN hg_spaces s ON s.space_pk = i.space_pk
         JOIN hg_cells cf ON cf.cell_pk = i.from_pk
         JOIN hg_cells ct ON ct.cell_pk = i.to_pk
         WHERE s.space_id = ?1 AND cf.cell_id = ?2 AND ct.cell_id = ?3 AND i.relation_type = 'possible_calls'
         ORDER BY i.inc_id",
        &[&sp, &cell_id, &cell_id],
    );

    // 3. load_typed_incoming
    assert_indexed(
        "load_typed_incoming",
        "SELECT c.cell_id
         FROM hg_incidences i
         JOIN hg_cells c ON c.cell_pk = i.from_pk
         WHERE i.space_pk = ?1 AND i.to_pk = ?2 AND i.relation_type IN ('calls')",
        &[&sp_pk, &cell_pk],
    );

    // 4. load_unresolved_incoming_incidences
    assert_indexed(
        "load_unresolved_incoming_incidences",
        "SELECT i.inc_id
         FROM hg_incidences i
         JOIN hg_spaces s ON s.space_pk = i.space_pk
         JOIN hg_cells cf ON cf.cell_pk = i.from_pk
         JOIN hg_cells ct ON ct.cell_pk = i.to_pk
         JOIN hg_uris ut ON ut.uri_pk = ct.uri_pk
         LEFT JOIN hg_uris ui ON ui.uri_pk = i.uri_pk
         WHERE i.space_pk = ?1 AND ut.uri = ?2
         ORDER BY i.inc_id",
        &[&sp_pk, &unresolved],
    );

    let _ = fs::remove_dir_all(dir);
}

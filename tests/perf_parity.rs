//! Parity and regression tests verifying that fast query optimizations
//! (`subgraph_fast`, `storage_fast`, scoped SQL pre-filtering, and batched
//! `git cat-file --batch` structural diffs) preserve exact semantics.

use codegraphen::scope_impl::{DefaultScopePathMatcher, DefaultScopedAuditFilter};
use codegraphen::scope_spec::{
    CycleScopeMode, ScopePathMatcher, ScopedAuditFilter, ScopedAuditFilterInput,
};
use codegraphen::{sync_repository, AnalyzerRegistry, CodeGraphDb, CodeGraphQuery, CODE_SPACE_ID};
use higher_graphen_core::Id;
use higher_graphen_structure::space::{
    analyze_subgraph_in, SubgraphAnalyticsInput, TraversalDirection,
};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

struct TestTempDir(PathBuf);

impl TestTempDir {
    fn new(tag: &str) -> Self {
        static CTR: AtomicU64 = AtomicU64::new(0);
        let id = CTR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "codegraphen_perf_parity_{tag}_{}_{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create tempdir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git command should run");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn build_multi_crate_repo(tag: &str) -> (TestTempDir, PathBuf) {
    let dir = TestTempDir::new(tag);
    let root = dir.path();

    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/core_a\", \"crates/svc_b\", \"crates/app_c\"]\n",
    )
    .unwrap();

    for (name, deps) in [
        ("core_a", ""),
        ("svc_b", "core_a = { path = \"../core_a\" }\n"),
        ("app_c", "svc_b = { path = \"../svc_b\" }\n"),
    ] {
        let cdir = root.join("crates").join(name);
        std::fs::create_dir_all(cdir.join("src")).unwrap();
        std::fs::write(
            cdir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\n{deps}"),
        )
        .unwrap();
    }

    std::fs::write(
        root.join("crates/core_a/src/lib.rs"),
        r#"pub struct Store;
impl Store {
    pub fn open_db() -> i32 { 1 }
    pub fn leaf() -> i32 { Self::open_db() + 1 }
}
pub fn core_helper() -> i32 { Store::open_db() }
pub fn cycle_x() -> i32 { cycle_y() + Store::open_db() }
pub fn cycle_y() -> i32 { cycle_x() }

#[cfg(test)]
mod tests {
    use super::*;
    fn helper_setup() -> i32 { Store::open_db() }
    #[test]
    fn test_core_open() { assert_eq!(helper_setup(), 1); }
}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("crates/svc_b/src/lib.rs"),
        r#"pub fn svc_entry() -> i32 { core_a::core_helper() + svc_mid() }
pub fn svc_mid() -> i32 { core_a::Store::leaf() }
pub fn svc_unres() -> i32 { external_pkg::open_db() }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_svc_entry() { assert!(svc_entry() > 0); }
}
"#,
    )
    .unwrap();

    std::fs::write(
        root.join("crates/app_c/src/lib.rs"),
        r#"pub fn app_main() -> i32 { svc_b::svc_entry() }
pub fn app_alt() -> i32 { svc_b::svc_entry() + 1 }
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_app_main() { assert!(app_main() > 0); }
}
"#,
    )
    .unwrap();

    let db_path = root.join(".codegraphen/index.db");
    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(root, &db_path, &reg).expect("sync");
    (dir, db_path)
}

#[test]
fn impact_and_diff_subgraph_match_reference_analyze_subgraph_in() {
    let (_dir, db_path) = build_multi_crate_repo("subgraph");
    let db = CodeGraphDb::open(&db_path).unwrap();
    let query = CodeGraphQuery::open(&db_path).unwrap();
    let space_id = Id::new(CODE_SPACE_ID).unwrap();

    let target_id = db.resolve_target_cell("Store::open_db").unwrap();
    let report = query
        .impact_with_options("Store::open_db", 4, Some(30), true)
        .unwrap();

    let ref_input = SubgraphAnalyticsInput::new(space_id.clone())
        .with_seed_cell_ids([Id::new(target_id.clone()).unwrap()])
        .with_relation_type("calls")
        .unwrap()
        .in_direction(TraversalDirection::Incoming)
        .with_excluded_cell_type("code.unresolved")
        .unwrap()
        .with_preferred_context_id(Id::new("context:code").unwrap())
        .with_max_depth(4)
        .with_max_cells(160)
        .with_summary_limit(15);
    let ref_sub = analyze_subgraph_in(db.space_store(), &ref_input).unwrap();

    let ref_dom_ids: BTreeSet<String> = ref_sub
        .dominator_candidates
        .iter()
        .take(15)
        .map(|d| d.dominator_cell_id.as_str().to_owned())
        .collect();
    let fast_dom_ids: BTreeSet<String> = report
        .dominator_summary
        .iter()
        .map(|n| n.id.clone())
        .collect();
    assert_eq!(
        fast_dom_ids, ref_dom_ids,
        "dominator summary must match reference analyze_subgraph_in"
    );

    // Also verify diff-impact articulation points & bridge_count parity on multi-seed subgraph.
    let diff = query
        .diff_impact(None, &["Store::open_db".to_owned()], None, 4, None)
        .unwrap();
    let ref_art: BTreeSet<String> = ref_sub
        .articulation_cell_ids
        .iter()
        .map(|id| id.as_str().to_owned())
        .filter(|id| id != &target_id)
        .collect();
    let fast_art: BTreeSet<String> = diff
        .articulation_points
        .iter()
        .map(|n| n.id.clone())
        .collect();
    assert_eq!(
        fast_art, ref_art,
        "articulation points must match reference analyze_subgraph_in"
    );
    assert_eq!(
        diff.bridge_count,
        ref_sub.bridge_incidence_ids.len(),
        "bridge count must match reference analyze_subgraph_in"
    );
}

#[test]
fn scoped_audit_sql_prefilter_matches_full_snapshot_filter() {
    let (_dir, db_path) = build_multi_crate_repo("audit");
    let db = CodeGraphDb::open(&db_path).unwrap();
    let query = CodeGraphQuery::open(&db_path).unwrap();
    let paths = vec!["crates/svc_b/src/**".to_owned()];

    for mode in [CycleScopeMode::Intersecting, CycleScopeMode::ClosedSubgraph] {
        let report = query.audit_scoped(None, false, &paths, mode).unwrap();
        let matcher = DefaultScopePathMatcher::compile(&paths).unwrap();
        let indexed_paths: Vec<String> = db.load_indexed_files().unwrap().into_keys().collect();
        let in_scope_files = matcher.filter_paths(&indexed_paths).unwrap();
        let (all_cells, all_edges) = db.load_audit_snapshot_with_paths().unwrap();
        let ref_filtered = DefaultScopedAuditFilter.filter_audit_slice(
            &matcher,
            &ScopedAuditFilterInput {
                cells: all_cells,
                edges: all_edges,
                skipped_files: db.load_skipped_files().unwrap(),
                in_scope_files,
                mode,
            },
        );

        let ref_non_possible_edges = ref_filtered
            .edges
            .iter()
            .filter(|e| e.relation_type != "possible_calls")
            .count();
        assert_eq!(report.checked_cells, ref_filtered.cells.len());
        assert_eq!(report.checked_incidences, ref_non_possible_edges);
        let scope = report.scope.as_ref().expect("scope metadata present");
        assert_eq!(scope.matched_cells, ref_filtered.in_scope_cell_ids.len());
        assert_eq!(scope.mode, mode);
    }
}

#[test]
fn resolve_target_cell_fast_handles_exact_suffix_short_and_missing() {
    let (_dir, db_path) = build_multi_crate_repo("resolve");
    let db = CodeGraphDb::open(&db_path).unwrap();

    let by_exact = db.resolve_target_cell("Store::open_db").unwrap();
    let by_id = db.resolve_target_cell(&by_exact).unwrap();
    let by_short = db.resolve_target_cell("open_db").unwrap();
    assert_eq!(by_exact, by_id);
    assert_eq!(by_exact, by_short);

    let by_fn = db.resolve_target_cell("svc_entry").unwrap();
    assert!(by_fn.contains("svc_entry"));

    assert!(db.resolve_target_cell("nonexistent_symbol_xyz").is_err());

    // Verify load_payload_meta works without reading disk.
    let meta = db
        .load_payload_meta(&by_exact)
        .unwrap()
        .expect("payload meta exists");
    assert_eq!(meta.rel_path, "crates/core_a/src/lib.rs");
    assert!(meta.snippet.is_empty());

    // Verify CROSS JOIN load_unresolved_same_name_callers still catches `external_pkg::open_db()`.
    let space_id = Id::new(CODE_SPACE_ID).unwrap();
    let unres = db
        .load_unresolved_same_name_callers(&space_id, &by_exact, "Store::open_db", "rust")
        .unwrap();
    assert!(
        unres.iter().any(|(_, label, ..)| label == "svc_unres"),
        "expected svc_unres to be flagged as unresolved same-name caller, got {unres:?}"
    );
}

#[test]
fn diff_impact_commit_batch_git_handles_add_modify_rename_delete() {
    let dir = TestTempDir::new("diff_git");
    let root = dir.path();

    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["config", "user.name", "Test"]);

    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/a.rs"),
        "pub fn alpha(x: i32) -> i32 {\n    x + 1\n}\npub fn caller() -> i32 {\n    alpha(2)\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/old_mod.rs"),
        "pub fn old_fn() -> i32 { 1 }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/to_delete.rs"),
        "pub fn doomed() -> i32 { 9 }\n",
    )
    .unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "initial"]);

    // Commit 2: modify a.rs (sig + body), add added.rs, rename old_mod.rs -> renamed.rs, delete to_delete.rs.
    std::fs::write(
        root.join("src/a.rs"),
        "pub fn alpha(x: i32, y: i32) -> i32 {\n    x + y\n}\npub fn caller() -> i32 {\n    alpha(2, 3)\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/added.rs"),
        "pub fn brand_new() -> i32 { 42 }\n",
    )
    .unwrap();
    std::fs::remove_file(root.join("src/to_delete.rs")).unwrap();
    git(root, &["mv", "src/old_mod.rs", "src/renamed.rs"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "feat: batch git diff"]);
    let head = git(root, &["rev-parse", "HEAD"]).trim().to_owned();

    let db_path = root.join(".codegraphen/index.db");
    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(root, &db_path, &reg).expect("sync");

    let query = CodeGraphQuery::open(&db_path).unwrap();
    let rep = query
        .diff_impact_full(Some(root), &[], None, Some(&head), 3, None, false, &[])
        .unwrap();

    assert!(
        rep.file_summaries
            .iter()
            .any(|s| s.starts_with("a.rs:") && s.contains("~sig:1")),
        "expected a.rs sig change summary, got {:?}",
        rep.file_summaries
    );
    assert!(
        rep.file_summaries
            .iter()
            .any(|s| s.starts_with("added.rs:") && s.contains("+1")),
        "expected added.rs +1 summary, got {:?}",
        rep.file_summaries
    );
    assert!(
        rep.file_summaries
            .iter()
            .any(|s| s.starts_with("to_delete.rs:") && s.contains("-1")),
        "expected to_delete.rs -1 summary, got {:?}",
        rep.file_summaries
    );
    assert!(
        rep.contract_deltas
            .iter()
            .any(|d| d.contains("pub fn alpha")),
        "expected contract delta for alpha, got {:?}",
        rep.contract_deltas
    );
    assert!(
        rep.commit_summary
            .as_deref()
            .is_some_and(|s| s.contains("feat: batch git diff")),
        "expected commit summary, got {:?}",
        rep.commit_summary
    );
}

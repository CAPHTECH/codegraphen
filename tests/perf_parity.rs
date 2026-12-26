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
    git(root, &["config", "diff.renames", "true"]);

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

#[test]
fn bounded_reverse_graph_excludes_sibling_trait_impls_from_budget() {
    let dir = TestTempDir::new("trait_siblings");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();

    // Generate >240 sibling trait implementations that sort alphabetically before
    // the genuine callers (`zzz_direct_caller` -> `zzz_upstream_caller`).
    let mut src = String::from(
        "pub trait Worker {\n    fn do_work(&self) -> usize;\n}\n\n\
         pub struct TargetImpl;\nimpl Worker for TargetImpl {\n    fn do_work(&self) -> usize { 1 }\n}\n\n",
    );
    for i in 0..260 {
        src.push_str(&format!(
            "pub struct AaaSibling{i:03};\nimpl Worker for AaaSibling{i:03} {{\n    fn do_work(&self) -> usize {{ {i} }}\n}}\n"
        ));
    }
    src.push_str(
        "\npub fn zzz_direct_caller(w: &dyn Worker) -> usize {\n    Worker::do_work(w)\n}\n\
         pub fn zzz_upstream_caller(w: &dyn Worker) -> usize {\n    zzz_direct_caller(w) + 1\n}\n",
    );
    std::fs::write(root.join("src/lib.rs"), src).unwrap();

    let db_path = root.join(".codegraphen/index.db");
    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(root, &db_path, &reg).expect("sync");

    let query = CodeGraphQuery::open(&db_path).unwrap();
    let imp = query
        .impact_full("TargetImpl[Worker]::do_work", 4, None, false, false)
        .unwrap();

    assert!(
        imp.propagated_possible_callers
            .iter()
            .any(|c| c.label == "zzz_direct_caller"),
        "expected zzz_direct_caller in propagated_possible_callers, got {:?}",
        imp.propagated_possible_callers
            .iter()
            .map(|c| &c.label)
            .collect::<Vec<_>>()
    );
    assert!(
        imp.propagated_possible_callers
            .iter()
            .any(|c| c.label == "zzz_upstream_caller"),
        "expected zzz_upstream_caller in propagated_possible_callers (not evicted by sibling impls), got {:?}",
        imp.propagated_possible_callers
            .iter()
            .map(|c| &c.label)
            .collect::<Vec<_>>()
    );
}

#[test]
fn diff_impact_rename_changing_extension_preserves_old_analyzer() {
    let dir = TestTempDir::new("diff_rename_ext");
    let root = dir.path();

    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "diff.renames", "copies"]);

    std::fs::create_dir_all(root.join("src")).unwrap();
    // Large enough shared content so git detects renames/copies cleanly with default similarity.
    let shared_doc = "\
// shared documentation block line 01
// shared documentation block line 02
// shared documentation block line 03
// shared documentation block line 04
// shared documentation block line 05
// shared documentation block line 06
";
    std::fs::write(
        root.join("src/legacy.rs"),
        format!("{shared_doc}pub fn rust_removed() -> i32 {{ 1 }}\n"),
    )
    .unwrap();
    std::fs::write(
        root.join("src/doc_only.rs"),
        "pub fn moved_to_txt() -> i32 {\n    let x = 10;\n    let y = 20;\n    x + y\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/kept.rs"),
        "pub fn still_here() -> i32 {\n    let p = 3;\n    let q = 4;\n    p + q\n}\n",
    )
    .unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "initial"]);

    // Rename .rs -> .txt (unsupported dest), rename .rs -> .ts (different language analyzer),
    // and copy .rs -> .txt while modifying src/kept.rs so git reports a real C-status copy.
    git(root, &["mv", "src/doc_only.rs", "src/doc_only.txt"]);
    std::fs::copy(root.join("src/kept.rs"), root.join("src/kept_copy.txt")).unwrap();
    std::fs::write(
        root.join("src/kept.rs"),
        "pub fn still_here() -> i32 {\n    let p = 3;\n    let q = 4;\n    p + q + 1\n}\n",
    )
    .unwrap();
    std::fs::remove_file(root.join("src/legacy.rs")).unwrap();
    std::fs::write(
        root.join("src/migrated.ts"),
        format!("{shared_doc}export function ts_added(): number {{ return 1; }}\n"),
    )
    .unwrap();
    git(root, &["add", "-A"]);
    git(
        root,
        &["commit", "-q", "-m", "refactor: rename across extensions"],
    );
    let head = git(root, &["rev-parse", "HEAD"]).trim().to_owned();
    let name_status = git(root, &["diff", "--name-status", "HEAD~1", "HEAD"]);
    assert!(
        name_status
            .lines()
            .any(|l| l.starts_with('C') && l.contains("src/kept_copy.txt")),
        "fixture must emit a real git C-status copy, got:\n{name_status}"
    );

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
            .any(|s| s.starts_with("doc_only.txt:") && s.contains("-1")),
        "expected removed Rust symbol reported for doc_only.rs -> doc_only.txt rename, got {:?}",
        rep.file_summaries
    );
    assert!(
        rep.file_summaries
            .iter()
            .any(|s| s.starts_with("migrated.ts:") && s.contains("+1") && s.contains("-1")),
        "expected both added TS and removed Rust symbols for legacy.rs -> migrated.ts, got {:?}",
        rep.file_summaries
    );
    assert!(
        !rep.file_summaries
            .iter()
            .any(|s| s.starts_with("kept_copy.txt:")),
        "copying kept.rs -> kept_copy.txt must not report false removals, got {:?}",
        rep.file_summaries
    );
}

#[test]
fn diff_impact_explicit_targets_succeeds_when_git_unavailable() {
    let dir = TestTempDir::new("diff_explicit_nogit");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn leaf(x: i32) -> i32 { x + 1 }\npub fn caller() -> i32 { leaf(2) }\n",
    )
    .unwrap();

    let db_path = root.join(".codegraphen/index.db");
    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(root, &db_path, &reg).expect("sync");

    let bin = env!("CARGO_BIN_EXE_codegraphen");
    let explicit_out = Command::new(bin)
        .env("PATH", "")
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--repo",
            root.to_str().unwrap(),
            "--json",
            "diff-impact",
            "--targets",
            "leaf",
        ])
        .output()
        .expect("spawn codegraphen");
    assert!(
        explicit_out.status.success(),
        "explicit diff-impact should survive missing git, stderr: {}",
        String::from_utf8_lossy(&explicit_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&explicit_out.stdout);
    assert!(
        stdout.contains("\"source\": \"explicit\"") && stdout.contains("caller"),
        "expected explicit diff-impact JSON with caller, got: {stdout}"
    );

    // Confirm git spawn genuinely failed in this isolated PATH="" environment when targets are omitted.
    let git_required_out = Command::new(bin)
        .env("PATH", "")
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--repo",
            root.to_str().unwrap(),
            "--json",
            "diff-impact",
        ])
        .output()
        .expect("spawn codegraphen");
    assert!(
        !git_required_out.status.success(),
        "non-explicit diff-impact must propagate git spawn failure when PATH is empty"
    );
}

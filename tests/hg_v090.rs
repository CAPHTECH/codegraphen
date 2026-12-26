//! Integration tests for `codegraphen v0.9.0` (trace fixes, DBSP test-reach cache,
//! SCIP primary promotion, E-Graph transitive trait lifting, structural commit diff,
//! and cross-repo federation `Morphism`).

use codegraphen::{format, sync_repository, AnalyzerRegistry, CodeGraphDb, CodeGraphQuery};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("codegraphen_v090_{name}_{nanos}"));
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

fn load_dbsp_reach(db: &CodeGraphDb) -> BTreeMap<(String, String), (i64, i64)> {
    let mut stmt = db
        .space_store()
        .connection()
        .prepare(
            "SELECT c.cell_id, ct.cell_id, r.min_hops, r.has_priority
             FROM hg_mat_reach r
             JOIN hg_cells c ON c.cell_pk = r.target_pk
             JOIN hg_cells ct ON ct.cell_pk = r.source_pk
             WHERE r.view_id = 'codegraphen:test_reach'",
        )
        .unwrap();
    stmt.query_map([], |r| Ok(((r.get(0)?, r.get(1)?), (r.get(2)?, r.get(3)?))))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

#[test]
fn path_never_elides_basename_and_cut_emits_condensed_dag_and_indirect_summary() {
    let root = temp_dir("path_cut_dag");
    let db_path = root.join(".codegraphen/index.db");
    write_file(
        &root,
        "src/arch.rs",
        r#"
pub fn entry() -> i32 { mid() }
pub fn mid() -> i32 { id() }
pub fn id() -> i32 { 7 }
"#,
    );
    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(&root, &db_path, &reg).unwrap();
    let q = CodeGraphQuery::open(&db_path).unwrap();

    let p = q
        .path_with_options("entry", "id", "calls", 8, false)
        .unwrap();
    let rendered_path = format::format_path(&p);
    assert!(p.reachable);
    assert!(
        !rendered_path.contains("(:"),
        "format_path must never emit bare (:line): {rendered_path}"
    );
    assert!(
        rendered_path.contains("arch.rs:"),
        "expected basename-qualified same-file location: {rendered_path}"
    );
    assert!(
        rendered_path.contains("indirect_in_cone:"),
        "expected indirect_in_cone in bottleneck_summary: {rendered_path}"
    );

    let c = q.cut_with_options("entry", "id", 8, false).unwrap();
    assert!(!c.condensed_dag.is_empty(), "expected condensed_dag");
    assert!(c.indirect_cone_summary.is_some());
    let rendered_cut = format::format_cut(&c);
    assert!(rendered_cut.contains("condensed dag"));
    assert!(rendered_cut.contains("indirect_in_cone:"));

    std::fs::remove_dir_all(root).ok();
}

#[test]
fn egraph_transitive_trait_lifting_flips_private_helper_to_open_with_test_cmd() {
    let root = temp_dir("equiv_trait");
    let db_path = root.join(".codegraphen/index.db");
    write_file(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/store\"]\n",
    );
    write_file(
        &root,
        "crates/store/Cargo.toml",
        "[package]\nname = \"store\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &root,
        "crates/store/src/lib.rs",
        r#"
pub trait SpaceWriter {
    fn apply_space_patch(&mut self) -> i32;
}
pub struct SqliteStore;
impl SpaceWriter for SqliteStore {
    fn apply_space_patch(&mut self) -> i32 {
        apply_patch_conn()
    }
}
fn apply_patch_conn() -> i32 { 42 }

pub fn dispatch_generic<W: SpaceWriter>(w: &mut W) -> i32 {
    w.apply_space_patch()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_patch_conn() {
        let mut s = SqliteStore;
        assert_eq!(dispatch_generic(&mut s), 42);
    }
}
"#,
    );
    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(&root, &db_path, &reg).unwrap();
    let q = CodeGraphQuery::open(&db_path).unwrap();

    let imp = q
        .impact_full("apply_patch_conn", 3, Some(30), true, true)
        .unwrap();
    assert!(
        !imp.behavioral_equiv_members.is_empty(),
        "expected E-Graph behavioral equivalence class members"
    );
    assert_eq!(
        imp.coverage_status, "open_with_obstructions",
        "expected transitive trait dispatch to prevent false closed"
    );
    assert!(
        imp.candidate_callers
            .iter()
            .any(|c| c.relation_type == "transitive_trait_dispatch"),
        "expected transitive_trait_dispatch candidate, got {:?}",
        imp.candidate_callers
    );
    if let Some(ref plan) = imp.minimal_test_plan {
        if !plan.selected_tests.is_empty() {
            assert!(
                plan.suggested_test_commands
                    .iter()
                    .any(|cmd| cmd.contains("cargo test")),
                "expected runnable cargo test command"
            );
        }
    }

    std::fs::remove_dir_all(root).ok();
}

#[test]
fn structural_commit_diff_works_after_subsequent_line_shifts() {
    let root = temp_dir("struct_commit");
    let db_path = root.join(".codegraphen/index.db");
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

    write_file(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/core\", \"crates/app\"]\n",
    );
    write_file(
        &root,
        "crates/core/Cargo.toml",
        "[package]\nname = \"core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &root,
        "crates/app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ncore = { path = \"../core\" }\n",
    );
    write_file(
        &root,
        "crates/core/src/lib.rs",
        "pub fn compute(x: i32) -> i32 { x + 1 }\n",
    );
    write_file(
        &root,
        "crates/app/src/lib.rs",
        "pub fn run(x: i32) -> i32 { core::compute(x) }\n#[test]\nfn test_run() { assert_eq!(run(1), 2); }\n",
    );
    run_git(&["init"]);
    run_git(&["config", "user.email", "t@example.com"]);
    run_git(&["config", "user.name", "T"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "c1"]);

    write_file(
        &root,
        "crates/core/src/lib.rs",
        "pub fn compute(x: i32, y: i32) -> i32 { x + y }\npub fn added_helper() -> i32 { 0 }\n",
    );
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "c2"]);
    let target_sha = run_git(&["rev-parse", "HEAD"]);

    // Third commit shifts lines in core/src/lib.rs.
    write_file(
        &root,
        "crates/core/src/lib.rs",
        "// header 1\n// header 2\n// header 3\n// header 4\npub fn compute(x: i32, y: i32) -> i32 { x + y }\npub fn added_helper() -> i32 { 0 }\n",
    );
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "c3"]);

    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(&root, &db_path, &reg).unwrap();
    let q = CodeGraphQuery::open(&db_path).unwrap();

    let rep = q
        .diff_impact_full(
            Some(&root),
            &[],
            None,
            Some(&target_sha),
            3,
            None,
            false,
            &[],
        )
        .unwrap();
    assert!(rep.source.starts_with("commit:"));
    assert!(
        rep.file_summaries
            .iter()
            .any(|s| s.contains("lib.rs:") && s.contains("~sig:1") && s.contains("+1")),
        "expected structural file summary, got {:?}",
        rep.file_summaries
    );
    assert!(
        rep.impacted_crates.contains(&"core".to_owned()),
        "expected impacted crate core, got {:?}",
        rep.impacted_crates
    );
    assert!(
        rep.impacted_crates.contains(&"app".to_owned()),
        "expected reverse dependent crate app, got {:?}",
        rep.impacted_crates
    );
    assert!(!rep.contract_deltas.is_empty());

    std::fs::remove_dir_all(root).ok();
}

#[test]
fn dbsp_test_reach_cache_matches_full_rebuild_after_incremental_edits() {
    let root = temp_dir("dbsp_cache");
    let db_inc = root.join(".codegraphen/inc.db");
    let db_full = root.join(".codegraphen/full.db");
    let reg = AnalyzerRegistry::with_defaults();

    write_file(&root, "src/core.rs", "pub fn leaf() -> i32 { 1 }\n");
    write_file(&root, "src/mid.rs", "pub fn mid() -> i32 { leaf() }\n");
    write_file(
        &root,
        "tests/t1.rs",
        "#[test]\nfn test_mid() { assert_eq!(mid(), 1); }\n",
    );
    sync_repository(&root, &db_inc, &reg).unwrap();

    // Incremental update: add wrapper + second test, remove mid call from t1.
    write_file(
        &root,
        "src/core.rs",
        "pub fn leaf() -> i32 { 2 }\npub fn leaf2() -> i32 { leaf() }\n",
    );
    write_file(&root, "src/mid.rs", "pub fn mid() -> i32 { leaf2() }\n");
    write_file(
        &root,
        "tests/t2.rs",
        "#[test]\nfn test_leaf2() { assert_eq!(leaf2(), 2); }\n",
    );
    sync_repository(&root, &db_inc, &reg).unwrap();
    sync_repository(&root, &db_full, &reg).unwrap();

    let inc_reach = load_dbsp_reach(&CodeGraphDb::open(&db_inc).unwrap());
    let full_reach = load_dbsp_reach(&CodeGraphDb::open(&db_full).unwrap());
    assert!(!full_reach.is_empty(), "expected non-empty dbsp_test_reach");
    assert_eq!(inc_reach, full_reach);

    std::fs::remove_dir_all(root).ok();
}

fn push_varint(out: &mut Vec<u8>, mut val: u64) {
    loop {
        let mut b = (val & 0x7f) as u8;
        val >>= 7;
        if val != 0 {
            b |= 0x80;
        }
        out.push(b);
        if val == 0 {
            break;
        }
    }
}

fn push_bytes_field(out: &mut Vec<u8>, field: u64, bytes: &[u8]) {
    push_varint(out, (field << 3) | 2);
    push_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn encode_scip_occ(line0: u64, symbol: &str, roles: u64) -> Vec<u8> {
    let mut range = Vec::new();
    push_varint(&mut range, line0);
    let mut occ = Vec::new();
    push_bytes_field(&mut occ, 1, &range);
    push_bytes_field(&mut occ, 2, symbol.as_bytes());
    if roles != 0 {
        push_varint(&mut occ, 3 << 3);
        push_varint(&mut occ, roles);
    }
    occ
}

#[test]
fn scip_promotion_upgrades_possible_calls_and_preserves_unreviewed() {
    let root = temp_dir("scip_promote");
    let db_path = root.join(".codegraphen/index.db");
    write_file(
        &root,
        "src/lib.rs",
        "pub fn hidden_target() -> i32 { 1 }\npub fn caller_fn(x: &str) -> i32 {\n    let _ = x;\n    0\n}\n",
    );
    let reg = AnalyzerRegistry::with_defaults();
    sync_repository(&root, &db_path, &reg).unwrap();

    // Write a binary SCIP file declaring caller_fn (line 2) calls hidden_target (line 1).
    let mut doc = Vec::new();
    push_bytes_field(&mut doc, 1, b"src/lib.rs");
    push_bytes_field(
        &mut doc,
        2,
        &encode_scip_occ(0, "rust c/hidden_target().", 1),
    );
    push_bytes_field(&mut doc, 2, &encode_scip_occ(1, "rust c/caller_fn().", 1));
    push_bytes_field(
        &mut doc,
        2,
        &encode_scip_occ(2, "rust c/hidden_target().", 0),
    );
    let mut index = Vec::new();
    push_bytes_field(&mut index, 2, &doc);
    let scip_path = root.join(".codegraphen/index.scip");
    std::fs::write(&scip_path, &index).unwrap();

    let mut q = CodeGraphQuery::open(&db_path).unwrap();
    let rep = q
        .evidence_mut("ingest", Some("scip"), Some(&scip_path), 10)
        .unwrap();
    assert!(rep.promoted_edges >= 1, "expected promoted SCIP edge");

    let db = CodeGraphDb::open(&db_path).unwrap();
    let review_status: String = db
        .space_store()
        .connection()
        .query_row(
            "SELECT COALESCE(provenance_json, '') FROM hg_incidences i
             JOIN hg_uris u ON u.uri_pk = i.uri_pk
             WHERE u.uri = 'codegraphen://scip' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        review_status.contains("unreviewed") || !review_status.contains("accepted"),
        "SCIP promotion must never forge accepted review status: {review_status}"
    );

    std::fs::remove_dir_all(root).ok();
}

#[test]
fn federation_morphism_discovers_downstream_linked_repo_callers() {
    let dir = temp_dir("federation");
    let upstream = dir.join("upstream");
    let downstream = dir.join("downstream");
    let reg = AnalyzerRegistry::with_defaults();

    write_file(
        &upstream,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/mycore\"]\n",
    );
    write_file(
        &upstream,
        "crates/mycore/Cargo.toml",
        "[package]\nname = \"mycore\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &upstream,
        "crates/mycore/src/lib.rs",
        "pub fn special_patch_api() -> i32 { 1 }\n",
    );
    write_file(
        &upstream,
        ".codegraphen.toml",
        "[federation]\nlinked_repos = [\"../downstream\"]\n",
    );

    write_file(
        &downstream,
        "src/main.rs",
        "use mycore::special_patch_api;\npub fn consumer() -> i32 { special_patch_api() }\n",
    );

    sync_repository(&upstream, &upstream.join(".codegraphen/index.db"), &reg).unwrap();
    sync_repository(&downstream, &downstream.join(".codegraphen/index.db"), &reg).unwrap();

    let q = CodeGraphQuery::open(&upstream.join(".codegraphen/index.db")).unwrap();
    let imp = q.impact("special_patch_api", 2).unwrap();
    assert!(
        !imp.federated_callers.is_empty(),
        "expected downstream federated caller from linked repo"
    );
    assert_eq!(imp.federated_callers[0].repo_name, "downstream");

    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn federation_persists_hg_morphisms_and_detects_functorial_drift_in_diff_impact() {
    use higher_graphen_core::{Id, ReviewStatus};
    use higher_graphen_reasoning::obstruction::ObstructionType;

    let dir = temp_dir("federation_drift");
    let upstream = dir.join("upstream");
    let downstream = dir.join("downstream");
    let reg = AnalyzerRegistry::with_defaults();

    write_file(
        &upstream,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/mycore\"]\n",
    );
    write_file(
        &upstream,
        "crates/mycore/Cargo.toml",
        "[package]\nname = \"mycore\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &upstream,
        "crates/mycore/src/lib.rs",
        "pub struct Wrap;\nimpl Wrap { pub fn is_empty(&self) -> bool { true } }\nimpl std::str::FromStr for Wrap { type Err = (); fn from_str(_: &str) -> Result<Self, ()> { Ok(Wrap) } }\npub fn special_patch_api() -> i32 { 1 }\n",
    );
    write_file(
        &upstream,
        ".codegraphen.toml",
        "[federation]\nlinked_repos = [\"../downstream\"]\n",
    );
    write_file(
        &downstream,
        "src/main.rs",
        "use mycore::special_patch_api;\nstruct D;\nimpl D { fn is_empty(&self) -> bool { false } fn from_str(_: &str) {} }\npub fn consumer() -> i32 { let d = D; let _ = d.is_empty(); D::from_str(\"\"); special_patch_api() }\n",
    );

    // Sync downstream first so upstream sync persists `morph:fed:downstream`.
    sync_repository(&downstream, &downstream.join(".codegraphen/index.db"), &reg).unwrap();
    let up_db_path = upstream.join(".codegraphen/index.db");
    sync_repository(&upstream, &up_db_path, &reg).unwrap();

    let sp = Id::new(codegraphen::sync::CODE_SPACE_ID).unwrap();
    let up_db = CodeGraphDb::open(&up_db_path).unwrap();
    let stored = up_db.space_store().list_morphisms(Some(&sp), None).unwrap();
    let fed = stored
        .iter()
        .find(|m| m.id.as_str() == "morph:fed:downstream")
        .expect("expected persisted morph:fed:downstream");
    assert_eq!(fed.provenance.review_status, ReviewStatus::Unreviewed);
    assert!(
        fed.cell_mapping
            .keys()
            .any(|k| k.as_str().contains("special_patch_api")),
        "expected upstream cell mapping, got {:?}",
        fed.cell_mapping
    );
    assert!(
        fed.cell_mapping
            .keys()
            .all(|k| !k.as_str().contains("is_empty") && !k.as_str().contains("from_str")),
        "generic/trait methods must not be falsely mapped: {:?}",
        fed.cell_mapping
    );
    let fp = up_db
        .space_store()
        .get_meta("fed_sync_fingerprint")
        .unwrap()
        .expect("expected fed_sync_fingerprint meta");
    assert!(!fp.is_empty());
    // Re-sync with no changes keeps fingerprint intact.
    sync_repository(&upstream, &up_db_path, &reg).unwrap();
    assert_eq!(
        CodeGraphDb::open(&up_db_path)
            .unwrap()
            .space_store()
            .get_meta("fed_sync_fingerprint")
            .unwrap()
            .as_deref(),
        Some(fp.as_str())
    );

    let q = CodeGraphQuery::open(&up_db_path).unwrap();
    let diff = q
        .diff_impact_full(
            Some(&upstream),
            &["special_patch_api".to_owned()],
            None,
            None,
            2,
            None,
            false,
            &[],
        )
        .unwrap();
    assert!(
        diff.obstructions.iter().any(|o| {
            o.obstruction_type == ObstructionType::Custom("functorial_asymmetric_drift".to_owned())
                && o.id.as_str().contains(":source_only:")
                && o.provenance.review_status == ReviewStatus::Unreviewed
        }),
        "expected unreviewed functorial_asymmetric_drift obstruction, got {:?}",
        diff.obstructions
    );
    assert!(
        diff.completion_candidates.iter().any(|c| {
            c.suggested_structure.structure_type == "federated_downstream_update"
                && c.review_status == ReviewStatus::Unreviewed
        }),
        "expected unreviewed federated_downstream_update candidate, got {:?}",
        diff.completion_candidates
    );

    // Removing `[federation]` and re-syncing cleans up stale `morph:fed:downstream`.
    write_file(&upstream, ".codegraphen.toml", "");
    sync_repository(&upstream, &up_db_path, &reg).unwrap();
    let up_db2 = CodeGraphDb::open(&up_db_path).unwrap();
    assert!(
        up_db2
            .space_store()
            .list_morphisms(Some(&sp), None)
            .unwrap()
            .iter()
            .all(|m| m.id.as_str() != "morph:fed:downstream"),
        "expected stale federated morphism removed"
    );

    // Ad-hoc `--link-repo` still emits drift obstruction read-only without mutating `hg_morphisms`.
    let q2 = CodeGraphQuery::open(&up_db_path).unwrap();
    let diff2 = q2
        .diff_impact_full(
            Some(&upstream),
            &["special_patch_api".to_owned()],
            None,
            None,
            2,
            None,
            false,
            &["../downstream".to_owned()],
        )
        .unwrap();
    assert!(diff2.obstructions.iter().any(|o| {
        o.obstruction_type == ObstructionType::Custom("functorial_asymmetric_drift".to_owned())
            && o.id.as_str().contains(":source_only:")
            && o.provenance.review_status == ReviewStatus::Unreviewed
    }));
    assert!(
        up_db2
            .space_store()
            .list_morphisms(Some(&sp), None)
            .unwrap()
            .is_empty(),
        "read-only diff-impact must not mutate hg_morphisms"
    );

    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn noop_sync_registers_test_reach_view_on_upgraded_db() {
    use higher_graphen_core::Id;

    let root = temp_dir("ensure_test_reach");
    let db_path = root.join(".codegraphen/index.db");
    let reg = AnalyzerRegistry::with_defaults();
    write_file(
        &root,
        "src/lib.rs",
        "pub fn leaf() -> i32 { 1 }\n#[test]\nfn t_leaf() { assert_eq!(leaf(), 1); }\n",
    );
    sync_repository(&root, &db_path, &reg).unwrap();

    let sp = Id::new(codegraphen::sync::CODE_SPACE_ID).unwrap();
    {
        let mut db = CodeGraphDb::open(&db_path).unwrap();
        assert!(db.has_test_reach_view(&sp));
        db.space_store_mut()
            .remove_materialized_reach_view(&sp, codegraphen::storage::TEST_REACH_VIEW_ID)
            .unwrap();
        assert!(!db.has_test_reach_view(&sp));
    }

    // No-op sync with 0 changed files must re-register `codegraphen:test_reach`.
    sync_repository(&root, &db_path, &reg).unwrap();
    let db = CodeGraphDb::open(&db_path).unwrap();
    assert!(db.has_test_reach_view(&sp));
    assert!(
        !db.space_store()
            .list_materialized_reach_targets(&sp, codegraphen::storage::TEST_REACH_VIEW_ID)
            .unwrap()
            .is_empty(),
        "expected populated hg_mat_reach after upgrade no-op sync"
    );

    std::fs::remove_dir_all(root).ok();
}

#[test]
fn federation_manifest_dependency_gate_blocks_undeclared_crates() {
    use higher_graphen_core::Id;

    let dir = temp_dir("federation_manifest_gate");
    let upstream = dir.join("upstream");
    let downstream = dir.join("downstream");
    let reg = AnalyzerRegistry::with_defaults();

    write_file(
        &upstream,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/mycore\", \"crates/mycli\"]\n",
    );
    write_file(
        &upstream,
        "crates/mycore/Cargo.toml",
        "[package]\nname = \"mycore\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &upstream,
        "crates/mycore/src/lib.rs",
        "pub fn declared_api() -> i32 { 1 }\n",
    );
    write_file(
        &upstream,
        "crates/mycli/Cargo.toml",
        "[package]\nname = \"mycli\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &upstream,
        "crates/mycli/src/lib.rs",
        "pub fn undeclared_cli_helper() -> i32 { 2 }\n",
    );
    write_file(
        &upstream,
        ".codegraphen.toml",
        "[federation]\nlinked_repos = [\"../downstream\"]\n",
    );

    write_file(
        &downstream,
        "Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nmycore = { path = \"../upstream/crates/mycore\" }\n",
    );
    write_file(
        &downstream,
        "src/main.rs",
        "use mycore::declared_api;\nfn undeclared_cli_helper() -> i32 { 9 }\npub fn run() -> i32 { declared_api() + undeclared_cli_helper() }\n",
    );

    sync_repository(&downstream, &downstream.join(".codegraphen/index.db"), &reg).unwrap();
    let up_db_path = upstream.join(".codegraphen/index.db");
    sync_repository(&upstream, &up_db_path, &reg).unwrap();

    let sp = Id::new(codegraphen::sync::CODE_SPACE_ID).unwrap();
    let up_db = CodeGraphDb::open(&up_db_path).unwrap();
    let stored = up_db.space_store().list_morphisms(Some(&sp), None).unwrap();
    let fed = stored
        .iter()
        .find(|m| m.id.as_str() == "morph:fed:downstream")
        .expect("expected morph:fed:downstream");
    assert!(
        fed.cell_mapping
            .keys()
            .any(|k| k.as_str().contains("declared_api")),
        "expected declared mycore symbol mapped: {:?}",
        fed.cell_mapping
    );
    assert!(
        fed.cell_mapping
            .keys()
            .all(|k| !k.as_str().contains("undeclared_cli_helper")),
        "undeclared mycli symbol must be gated out by Cargo.toml deps: {:?}",
        fed.cell_mapping
    );

    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn mcp_keeps_20_tools_and_exposes_v090_fields() {
    let bin = env!("CARGO_BIN_EXE_codegraphen");
    let root = temp_dir("mcp_v090");
    write_file(&root, "src/lib.rs", "pub fn ok() {}\n");

    let mut child = Command::new(bin)
        .args(["--repo"])
        .arg(&root)
        .args(["mcp", "--auto-sync"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}})
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let val: Value = serde_json::from_str(&line).unwrap();
    let tools = val["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 20, "MCP tool count must stay strictly at 20");

    let diff_tool = tools
        .iter()
        .find(|t| t["name"] == "codegraph_diff_impact")
        .unwrap();
    assert!(diff_tool["inputSchema"]["properties"]["commit"].is_object());
    assert!(diff_tool["inputSchema"]["properties"]["linked_repos"].is_object());

    let imp_tool = tools
        .iter()
        .find(|t| t["name"] == "codegraph_impact")
        .unwrap();
    assert!(imp_tool["inputSchema"]["properties"]["linked_repos"].is_object());

    drop(stdin);
    assert!(child.wait().unwrap().success());
    std::fs::remove_dir_all(root).ok();
}

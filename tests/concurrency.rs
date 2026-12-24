//! Multi-agent concurrency integration tests for `codegraphen`.

use codegraphen::analyzer::AnalyzerRegistry;
use codegraphen::query::CodeGraphQuery;
use codegraphen::storage::CodeGraphDb;
use codegraphen::sync::{sync_repository, CODE_SPACE_ID};
use higher_graphen_core::Id;
use rusqlite::Connection;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_repo(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("codegraphen-conc-{label}-{pid}-{nanos}"));
    fs::create_dir_all(dir.join("src")).expect("create repo src");
    fs::write(
        dir.join("src/lib.rs"),
        "pub fn alpha() -> i32 { beta() }\npub fn beta() -> i32 { gamma() }\npub fn gamma() -> i32 { 1 }\n",
    )
    .expect("write lib.rs");
    fs::write(
        dir.join("src/extra.rs"),
        "use crate::alpha;\npub fn entry() -> i32 { alpha() }\n",
    )
    .expect("write extra.rs");
    dir
}

fn cleanup(path: &Path) {
    let _ = fs::remove_dir_all(path);
}

#[test]
fn concurrent_cold_index_and_sync_from_eight_threads() {
    let repo = temp_repo("cold");
    let db_path = repo.join(".codegraphen/index.db");
    let single_repo = temp_repo("single");
    let single_db = single_repo.join(".codegraphen/index.db");

    let registry = AnalyzerRegistry::with_defaults();
    sync_repository(&single_repo, &single_db, &registry).expect("single index");
    let expected = CodeGraphQuery::open(&single_db)
        .expect("open single")
        .stats()
        .expect("single stats");

    let threads = 8usize;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::with_capacity(threads);
    for _ in 0..threads {
        let r = repo.clone();
        let d = db_path.clone();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> codegraphen::error::Result<()> {
            let reg = AnalyzerRegistry::with_defaults();
            b.wait();
            sync_repository(&r, &d, &reg)?;
            Ok(())
        }));
    }

    for h in handles {
        h.join()
            .expect("thread panicked")
            .expect("concurrent cold sync must succeed");
    }

    let actual = CodeGraphQuery::open(&db_path)
        .expect("open concurrent")
        .stats()
        .expect("concurrent stats");
    assert_eq!(actual.files, expected.files);
    assert_eq!(actual.defined_cells, expected.defined_cells);
    assert_eq!(actual.unresolved_cells, expected.unresolved_cells);
    assert_eq!(actual.incidences, expected.incidences);

    cleanup(&repo);
    cleanup(&single_repo);
}

#[test]
fn concurrent_readers_auto_sync_and_writers_never_lock_fail() {
    let repo = temp_repo("rw");
    let db_path = repo.join(".codegraphen/index.db");
    let registry = AnalyzerRegistry::with_defaults();
    sync_repository(&repo, &db_path, &registry).expect("initial index");

    let barrier = Arc::new(Barrier::new(6));
    let mut handles = Vec::new();

    for _ in 0..4 {
        let r = repo.clone();
        let d = db_path.clone();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> codegraphen::error::Result<()> {
            let reg = AnalyzerRegistry::with_defaults();
            b.wait();
            for _ in 0..10 {
                sync_repository(&r, &d, &reg)?;
                let q = CodeGraphQuery::open(&d)?;
                let _ = q.overview(None, 2, 10)?;
                let _ = q.impact("beta", 2)?;
                let _ = q.verify("entry", None, "gamma", 6, false)?;
            }
            Ok(())
        }));
    }

    {
        let r = repo.clone();
        let d = db_path.clone();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> codegraphen::error::Result<()> {
            let reg = AnalyzerRegistry::with_defaults();
            b.wait();
            for i in 0..5 {
                let dynamic = format!("pub fn helper_{i}() -> i32 {{ {i} }}\n");
                let tmp = r.join("src/dynamic.tmp");
                let dst = r.join("src/dynamic.rs");
                fs::write(&tmp, dynamic)?;
                fs::rename(&tmp, &dst)?;
                sync_repository(&r, &d, &reg)?;
            }
            Ok(())
        }));
    }

    {
        let d = db_path.clone();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> codegraphen::error::Result<()> {
            let space_id = Id::new(CODE_SPACE_ID)?;
            b.wait();
            for _ in 0..5 {
                let mut db = CodeGraphDb::open(&d)?;
                db.accept_resolution(
                    &space_id,
                    "entry",
                    "gamma",
                    "calls",
                    Some("concurrency test"),
                )?;
                db.remove_resolution(&space_id, Some("entry"), Some("gamma"), "calls", None)?;
            }
            Ok(())
        }));
    }

    for h in handles {
        h.join()
            .expect("thread panicked")
            .expect("concurrent read/write must succeed without SQLITE_BUSY");
    }

    cleanup(&repo);
}

#[test]
fn noop_sync_and_open_succeed_while_external_writer_holds_immediate_lock() {
    let repo = temp_repo("extlock");
    let db_path = repo.join(".codegraphen/index.db");
    let registry = AnalyzerRegistry::with_defaults();
    sync_repository(&repo, &db_path, &registry).expect("initial index");

    let writer = Connection::open(&db_path).expect("open external writer");
    writer
        .execute_batch("BEGIN IMMEDIATE;")
        .expect("hold immediate write lock");

    let report = sync_repository(&repo, &db_path, &registry)
        .expect("no-op sync must bypass write locks completely");
    assert_eq!(report.files_added, 0);
    assert_eq!(report.files_modified, 0);
    assert_eq!(report.files_deleted, 0);

    let q = CodeGraphQuery::open(&db_path).expect("open must succeed under writer lock");
    let hits = q
        .search("beta", None, None, false, 5)
        .expect("search must succeed under writer lock");
    assert!(!hits.is_empty());

    writer.execute_batch("ROLLBACK;").expect("release lock");
    drop(q);
    drop(writer);
    cleanup(&repo);
}

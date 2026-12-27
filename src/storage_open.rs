//! Read-only and read-write SQLite database openers with fail-closed WAL checks
//! and automatic fallback for read-only sandboxes and filesystems.

use crate::error::{CodeGraphenError, Result};
use crate::query::CodeGraphQuery;
use crate::storage::{
    ensure_column, ensure_self_gitignore, migrate_legacy_evidence_records, sidecar_schema_ready,
    to_storage_err, CodeGraphDb, SIDECAR_SCHEMA_SQL,
};
use crate::storage_uri::{encode_sqlite_uri_for_store, UriOpenMode};
use crate::sync::CODE_SPACE_ID;
use higher_graphen_core::{CoreError, Id};
use higher_graphen_store_sqlite::SqliteSpaceStore;
use rusqlite::{Connection, DatabaseName, OpenFlags};
use std::path::{Path, PathBuf};

pub use crate::storage_uri::{db_file_exists, ensure_db_exists, parse_db_path, ParsedDbPath};

/// Opens a [`CodeGraphDb`] strictly in read-only mode without creating directories,
/// `.gitignore`, or writing DDL. Falls back to `immutable=1` ONLY when the parent
/// directory is unwritable and no non-empty `-wal` or `-journal` sidecar exists.
pub(crate) fn open_codegraph_db_read_only(path: &Path) -> Result<CodeGraphDb> {
    let parsed = parse_db_path(path)?;
    if parsed.is_memory {
        let mut store = if parsed.is_uri {
            let uri = encode_sqlite_uri_for_store(&parsed, UriOpenMode::Preserve)?;
            SqliteSpaceStore::open(Path::new(&uri))?
        } else {
            SqliteSpaceStore::open_in_memory()?
        };
        ensure_sidecar_schema(&mut store)?;
        store
            .connection()
            .execute_batch("PRAGMA query_only = ON;")?;
        return Ok(CodeGraphDb {
            store,
            read_only: true,
            immutable: false,
        });
    }

    if !parsed.fs_path.is_file() {
        return Err(CodeGraphenError::InvalidInput(format!(
            "index database not found at {}; run `codegraphen sync` first",
            path.display()
        )));
    }

    if parsed.has_immutable_enabled() {
        check_no_uncheckpointed_sidecars(&parsed.fs_path)?;
        let uri = encode_sqlite_uri_for_store(&parsed, UriOpenMode::ReadOnlyImmutable)?;
        let store = open_store_readonly_checked(Path::new(&uri), path)?;
        return finalize_read_only_db(store, path, true);
    }

    let ro_uri = encode_sqlite_uri_for_store(&parsed, UriOpenMode::ReadOnly)?;
    match SqliteSpaceStore::open(Path::new(&ro_uri)) {
        Ok(store) => finalize_read_only_db(store, path, false),
        Err(err) => {
            if is_schema_migration_needed_error(&err) {
                return Err(CodeGraphenError::InvalidInput(format!(
                    "index database at {} requires schema migration; run `codegraphen sync` in a writable environment",
                    path.display()
                )));
            }
            if !parsed.has_immutable_disabled()
                && is_readonly_fallback_error(&err)
                && is_parent_dir_unwritable(&parsed.fs_path)
            {
                check_no_uncheckpointed_sidecars(&parsed.fs_path)?;
                let imm_uri = encode_sqlite_uri_for_store(&parsed, UriOpenMode::ReadOnlyImmutable)?;
                let store = open_store_readonly_checked(Path::new(&imm_uri), path)?;
                return finalize_read_only_db(store, path, true);
            }
            Err(err.into())
        }
    }
}

/// Opens a [`CodeGraphDb`] in read-write mode, rejecting read-only URIs or read-only files.
pub(crate) fn open_codegraph_db_read_write(path: &Path) -> Result<CodeGraphDb> {
    let parsed = parse_db_path(path)?;
    if parsed.is_read_only_uri() {
        return Err(CodeGraphenError::InvalidInput(format!(
            "cannot open read-only database URI for writing: {}",
            path.display()
        )));
    }

    if !parsed.is_memory {
        if let Some(parent) = parsed.fs_path.parent() {
            if !parent.as_os_str().is_empty() {
                if !parent.exists() {
                    std::fs::create_dir_all(parent)?;
                }
                if !parent.join(".gitignore").exists() {
                    ensure_self_gitignore(parent)?;
                }
            }
        }
    }

    let mut store = if parsed.is_uri {
        let uri = encode_sqlite_uri_for_store(&parsed, UriOpenMode::Preserve)?;
        SqliteSpaceStore::open(Path::new(&uri))?
    } else if parsed.is_memory {
        SqliteSpaceStore::open_in_memory()?
    } else {
        SqliteSpaceStore::open(&parsed.fs_path)?
    };

    if !parsed.is_memory && store.connection().is_readonly(DatabaseName::Main)? {
        return Err(CodeGraphenError::InvalidInput(format!(
            "database at {} is read-only and cannot be opened for writing",
            path.display()
        )));
    }

    ensure_sidecar_schema(&mut store)?;
    Ok(CodeGraphDb {
        store,
        read_only: false,
        immutable: false,
    })
}

fn ensure_sidecar_schema(store: &mut SqliteSpaceStore) -> Result<()> {
    if sidecar_schema_ready(store.connection())? {
        return Ok(());
    }
    store.with_transaction(|tx| {
        if sidecar_schema_ready(tx.connection()).map_err(to_storage_err)? {
            return Ok(());
        }
        tx.connection()
            .execute_batch(SIDECAR_SCHEMA_SQL)
            .map_err(|err| CoreError::storage_failure("sidecar_schema", err.to_string()))?;
        ensure_column(
            tx.connection(),
            "symbol_payloads",
            "is_test",
            "INTEGER NOT NULL DEFAULT 0",
        )
        .map_err(to_storage_err)?;
        migrate_legacy_evidence_records(tx.connection()).map_err(to_storage_err)?;
        Ok(())
    })?;
    Ok(())
}

/// Opens a [`CodeGraphDb`] read-write when possible, transparently falling back to
/// read-only mode when given a read-only URI or an existing DB in an unwritable directory.
pub(crate) fn open_codegraph_db_auto(path: &Path) -> Result<CodeGraphDb> {
    let parsed = parse_db_path(path)?;
    if parsed.is_read_only_uri() {
        return open_codegraph_db_read_only(path);
    }
    match open_codegraph_db_read_write(path) {
        Ok(db) => Ok(db),
        Err(err) => {
            if !parsed.is_memory
                && parsed.fs_path.is_file()
                && is_auto_readonly_fallback_error(&err)
            {
                return open_codegraph_db_read_only(path);
            }
            Err(err)
        }
    }
}

/// Opens a raw read-only `rusqlite::Connection` for probing initialized databases in
/// potentially read-only directories (with fail-closed `-wal` checks before `immutable=1`).
pub(crate) fn open_raw_ro_connection(path: &Path) -> Result<Connection> {
    let parsed = parse_db_path(path)?;
    if !parsed.is_memory && !parsed.fs_path.is_file() {
        return Err(CodeGraphenError::InvalidInput(format!(
            "database not found at {}",
            path.display()
        )));
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if !parsed.is_memory && parsed.has_immutable_enabled() {
        check_no_uncheckpointed_sidecars(&parsed.fs_path)?;
        let imm_uri = encode_sqlite_uri_for_store(&parsed, UriOpenMode::ReadOnlyImmutable)?;
        return Ok(Connection::open_with_flags(&imm_uri, flags)?);
    }
    let ro_uri = encode_sqlite_uri_for_store(&parsed, UriOpenMode::ReadOnly)?;
    let probe_res = Connection::open_with_flags(&ro_uri, flags).and_then(|conn| {
        conn.query_row("SELECT 1 FROM sqlite_master LIMIT 1", [], |_| Ok(()))?;
        Ok(conn)
    });
    match probe_res {
        Ok(conn) => Ok(conn),
        Err(err)
            if !parsed.is_memory
                && !parsed.has_immutable_disabled()
                && is_readonly_error_msg(&err.to_string())
                && is_parent_dir_unwritable(&parsed.fs_path) =>
        {
            check_no_uncheckpointed_sidecars(&parsed.fs_path)?;
            let imm_uri = encode_sqlite_uri_for_store(&parsed, UriOpenMode::ReadOnlyImmutable)?;
            Ok(Connection::open_with_flags(&imm_uri, flags)?)
        }
        Err(err) => Err(err.into()),
    }
}

impl CodeGraphDb {
    /// Opens an existing SQLite database strictly in read-only mode, safely falling back
    /// to `immutable=1` on unwritable directories only when no non-empty `-wal` or `-journal` exists.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        open_codegraph_db_read_only(path)
    }

    /// Opens or creates the SQLite database strictly in read-write mode.
    pub fn open_read_write(path: &Path) -> Result<Self> {
        open_codegraph_db_read_write(path)
    }

    /// Returns true when this database handle was opened in read-only mode.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Returns true when this database handle was opened with SQLite `immutable=1`.
    #[must_use]
    pub fn is_immutable(&self) -> bool {
        self.immutable
    }
}

impl CodeGraphQuery {
    /// Opens an existing database at `db_path` strictly in read-only mode.
    pub fn open_read_only(db_path: &Path) -> Result<Self> {
        Ok(Self {
            db: CodeGraphDb::open_read_only(db_path)?,
            space_id: Id::new(CODE_SPACE_ID)?,
        })
    }

    /// Opens or creates the database at `db_path` strictly in read-write mode.
    pub fn open_read_write(db_path: &Path) -> Result<Self> {
        Ok(Self {
            db: CodeGraphDb::open_read_write(db_path)?,
            space_id: Id::new(CODE_SPACE_ID)?,
        })
    }

    /// Returns true when the underlying database handle was opened in read-only mode.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.db.is_read_only()
    }

    /// Returns true when the underlying database handle used SQLite `immutable=1`.
    #[must_use]
    pub fn is_immutable(&self) -> bool {
        self.db.is_immutable()
    }
}

fn open_store_readonly_checked(uri_path: &Path, display_path: &Path) -> Result<SqliteSpaceStore> {
    SqliteSpaceStore::open(uri_path).map_err(|err| {
        if is_schema_migration_needed_error(&err) {
            CodeGraphenError::InvalidInput(format!(
                "index database at {} requires schema migration; run `codegraphen sync` in a writable environment",
                display_path.display()
            ))
        } else {
            err.into()
        }
    })
}

fn finalize_read_only_db(
    store: SqliteSpaceStore,
    display_path: &Path,
    immutable: bool,
) -> Result<CodeGraphDb> {
    if !sidecar_schema_ready(store.connection())? {
        return Err(CodeGraphenError::InvalidInput(format!(
            "index database at {} is missing required codegraphen tables; run `codegraphen sync` in a writable environment",
            display_path.display()
        )));
    }
    Ok(CodeGraphDb {
        store,
        read_only: true,
        immutable,
    })
}

/// Returns true when `db_path` has a non-empty `-wal` sidecar on disk.
pub(crate) fn has_nonempty_wal_sidecar(db_path: &Path) -> bool {
    let Ok(parsed) = parse_db_path(db_path) else {
        return false;
    };
    if parsed.is_memory {
        return false;
    }
    let target = std::fs::canonicalize(&parsed.fs_path).unwrap_or(parsed.fs_path);
    std::fs::metadata(sidecar_path(&target, "-wal")).is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn check_no_uncheckpointed_sidecars(fs_path: &Path) -> Result<()> {
    let canonical = std::fs::canonicalize(fs_path).map_err(|err| {
        CodeGraphenError::InvalidInput(format!(
            "cannot resolve database path {} before immutable read-only open ({err}); \
             refusing immutable mode to avoid serving stale data",
            fs_path.display()
        ))
    })?;
    let mut bases = vec![canonical];
    if bases[0] != fs_path {
        bases.push(fs_path.to_path_buf());
    }
    for base in &bases {
        for (suffix, label) in [("-wal", "WAL"), ("-journal", "rollback journal")] {
            let sidecar = sidecar_path(base, suffix);
            match std::fs::metadata(&sidecar) {
                Ok(meta) if !meta.is_file() || meta.len() > 0 => {
                    return Err(CodeGraphenError::InvalidInput(format!(
                        "cannot open {} in immutable read-only mode because a non-empty {label} sidecar exists ({}, {} bytes); \
                         checkpoint the database from a writable environment first (e.g. `codegraphen sync` or `sqlite3 {} \"PRAGMA wal_checkpoint(TRUNCATE);\"`)",
                        fs_path.display(),
                        sidecar.display(),
                        meta.len(),
                        base.display(),
                    )));
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(CodeGraphenError::InvalidInput(format!(
                        "cannot verify {label} sidecar {} before immutable read-only open ({err}); \
                         refusing immutable mode to avoid serving stale data",
                        sidecar.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

fn is_parent_dir_unwritable(fs_path: &Path) -> bool {
    let target = std::fs::canonicalize(fs_path).unwrap_or_else(|_| fs_path.to_path_buf());
    let Some(parent) = target.parent() else {
        return false;
    };
    if parent.as_os_str().is_empty() {
        return false;
    }
    if std::fs::metadata(parent).is_ok_and(|m| m.permissions().readonly()) {
        return true;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let probe = parent.join(format!(
        ".codegraphen_ro_probe_{}_{nanos}",
        std::process::id()
    ));
    match std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            false
        }
        Err(err) => matches!(
            err.kind(),
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
        ),
    }
}

fn sidecar_path(fs_path: &Path, suffix: &str) -> PathBuf {
    let mut os = fs_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn is_schema_migration_needed_error(err: &CoreError) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("set_journal_mode_wal")
        || msg.contains("initialize_schema.begin")
        || msg.contains("query_journal_mode")
}

fn is_readonly_error_msg(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("unable to open database file")
        || lower.contains("readonly database")
        || lower.contains("read-only")
        || lower.contains("permission denied")
        || lower.contains("disk i/o error")
        || lower.contains("access permission denied")
}

fn is_readonly_fallback_error(err: &CoreError) -> bool {
    is_readonly_error_msg(&err.to_string())
}

fn is_auto_readonly_fallback_error(err: &CodeGraphenError) -> bool {
    match err {
        CodeGraphenError::Core(e) => is_readonly_fallback_error(e),
        CodeGraphenError::Io(e) => matches!(
            e.kind(),
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
        ),
        CodeGraphenError::InvalidInput(msg) => {
            let lower = msg.to_ascii_lowercase();
            lower.contains("read-only") || lower.contains("readonly")
        }
        CodeGraphenError::Sqlite(e) => is_readonly_error_msg(&e.to_string()),
        _ => false,
    }
}

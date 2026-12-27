//! Git worktree discovery and WAL-safe SQLite index seeding helpers.

use crate::storage::ensure_self_gitignore;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Walks ancestors from `start` to locate the enclosing git working tree root
/// (supporting both `.git/` directories and linked worktree `.git` files).
#[must_use]
pub fn find_repo_root(start: &Path) -> Option<PathBuf> {
    let abs = if start.is_absolute() {
        start.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(start)
    };
    let cursor = if abs.is_file() || !abs.exists() {
        abs.parent().unwrap_or(&abs)
    } else {
        &abs
    };
    for dir in cursor.ancestors() {
        if is_valid_git_marker(&dir.join(".git")) {
            return Some(dir.to_path_buf());
        }
    }
    None
}

fn is_valid_git_marker(dot_git: &Path) -> bool {
    if dot_git.is_dir() {
        return dot_git.join("HEAD").is_file();
    }
    if dot_git.is_file() {
        return fs::read_to_string(dot_git)
            .is_ok_and(|text| text.lines().any(|line| line.trim().starts_with("gitdir:")));
    }
    false
}

/// Returns the enclosing git repository or worktree root for `path`, falling back
/// to `path` (or its parent when `path` is a file) if no `.git` marker is found.
#[must_use]
pub fn resolve_repo_root(path: &Path) -> PathBuf {
    if let Some(root) = find_repo_root(path) {
        return root;
    }
    if path.is_file() {
        path.parent().unwrap_or(path).to_path_buf()
    } else {
        path.to_path_buf()
    }
}

/// Returns the main worktree root directory when `worktree_root` is a linked git worktree.
#[must_use]
pub fn find_main_worktree_root(worktree_root: &Path) -> Option<PathBuf> {
    let dot_git = worktree_root.join(".git");
    if !dot_git.is_file() {
        return None;
    }
    let text = fs::read_to_string(&dot_git).ok()?;
    let gitdir_raw = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))?
        .trim();
    if gitdir_raw.is_empty() {
        return None;
    }
    let gitdir_path = Path::new(gitdir_raw);
    let gitdir = if gitdir_path.is_absolute() {
        gitdir_path.to_path_buf()
    } else {
        worktree_root.join(gitdir_path)
    };

    let commondir_file = gitdir.join("commondir");
    let raw_common = if commondir_file.is_file() {
        let rel = fs::read_to_string(&commondir_file).ok()?;
        let rel_trimmed = rel.trim();
        let rel_path = Path::new(rel_trimmed);
        if rel_path.is_absolute() {
            rel_path.to_path_buf()
        } else {
            gitdir.join(rel_path)
        }
    } else if gitdir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        == Some("worktrees")
    {
        gitdir.parent()?.parent()?.to_path_buf()
    } else {
        return None;
    };

    let common_git_dir = fs::canonicalize(&raw_common).unwrap_or(raw_common);
    if common_git_dir.file_name().and_then(|n| n.to_str()) != Some(".git") {
        return None;
    }
    let main_root = common_git_dir.parent()?.to_path_buf();
    if !main_root.is_dir() || same_path(&main_root, worktree_root) {
        return None;
    }
    Some(main_root)
}

/// Seeds `target_db_path` from the main git worktree's `.codegraphen/index.db` when
/// `target_db_path` does not yet exist. Uses SQLite `VACUUM INTO` to a sibling temp
/// file followed by atomic rename so live WAL frames are captured consistently.
///
/// Fails open (returns `false`) on any I/O, locking, or SQLite error so `sync`
/// falls back cleanly to a fresh index build.
pub fn seed_worktree_db_if_needed(repo_root: &Path, target_db_path: &Path) -> bool {
    let Ok(parsed) = crate::storage_open::parse_db_path(target_db_path) else {
        return false;
    };
    if parsed.is_memory || parsed.disallows_create() {
        return false;
    }
    let target_db_path = parsed.fs_path.as_path();
    if target_db_path.exists() {
        return false;
    }
    let Some(main_root) = find_main_worktree_root(repo_root) else {
        return false;
    };
    let main_db = main_root.join(".codegraphen").join("index.db");
    if !main_db.is_file() {
        return false;
    }
    let Some(parent) = target_db_path.parent() else {
        return false;
    };
    if !parent.as_os_str().is_empty() {
        if fs::create_dir_all(parent).is_err() {
            return false;
        }
        if ensure_self_gitignore(parent).is_err() {
            return false;
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let file_name = target_db_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("index.db");
    let tmp_path = parent.join(format!("{file_name}.seed.{pid}.{nanos}.tmp"));
    let Some(tmp_str) = tmp_path.to_str() else {
        return false;
    };

    let result = (|| -> rusqlite::Result<bool> {
        let conn = Connection::open_with_flags(
            &main_db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_millis(15000))?;
        let stored_version: Option<String> = conn
            .query_row(
                "SELECT value FROM hg_meta WHERE key = 'extractor_version'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if stored_version.as_deref() != Some(crate::sync::EXTRACTOR_VERSION) {
            return Ok(false);
        }
        conn.execute("VACUUM INTO ?1", params![tmp_str])?;
        Ok(true)
    })();

    if !matches!(result, Ok(true)) || !tmp_path.is_file() {
        let _ = fs::remove_file(&tmp_path);
        return false;
    }
    if target_db_path.exists() {
        let _ = fs::remove_file(&tmp_path);
        return false;
    }
    if fs::rename(&tmp_path, target_db_path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        return false;
    }
    true
}

/// Compares two paths using best-effort canonicalization.
#[must_use]
pub fn same_path(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

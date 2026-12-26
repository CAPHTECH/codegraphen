//! Zero-config sibling & `Cargo.toml` path-dependency repository discovery
//! with git-worktree exclusion (M4), read-only DB probing (M5), and glob expansion (M6).

use crate::federation_manifest::{
    discover_downstream_deps, discover_upstream_crate_map, extract_quoted_strings, is_ident_byte,
    norm_crate_ident, parse_workspace_members,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Expands workspace member entries including trailing `/*` globs (e.g. `"crates/*"`).
pub(crate) fn expand_workspace_member_dirs(repo_root: &Path, root_toml: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    for member in parse_workspace_members(root_toml) {
        let m_norm = member.trim_matches('/');
        if m_norm.is_empty() {
            continue;
        }
        if let Some(prefix) = m_norm.strip_suffix("/*") {
            let base = repo_root.join(prefix);
            if let Ok(entries) = std::fs::read_dir(base) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() && p.join("Cargo.toml").is_file() {
                        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                            out.insert(format!("{prefix}/{name}"));
                        }
                    }
                }
            }
        } else if !m_norm.contains('*') {
            out.insert(m_norm.to_owned());
        }
    }
    out.into_iter().collect()
}

/// Returns the canonical git common dir for `repo_root` without spawning `git`.
/// Two linked worktrees of the same repository share the exact same common dir.
pub(crate) fn git_common_dir(repo_root: &Path) -> Option<PathBuf> {
    let dot_git = repo_root.join(".git");
    if dot_git.is_dir() {
        return dot_git.canonicalize().ok();
    }
    let content = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir_raw = content.lines().find_map(|l| {
        l.trim()
            .strip_prefix("gitdir:")
            .map(|rest| rest.trim().to_owned())
    })?;
    let gitdir = {
        let p = PathBuf::from(&gitdir_raw);
        if p.is_absolute() {
            p
        } else {
            repo_root.join(p)
        }
    };
    let commondir_file = gitdir.join("commondir");
    if let Ok(rel) = std::fs::read_to_string(&commondir_file) {
        let rel_t = rel.trim();
        let common = PathBuf::from(rel_t);
        let full = if common.is_absolute() {
            common
        } else {
            gitdir.join(common)
        };
        return full.canonicalize().ok();
    }
    gitdir.canonicalize().ok()
}

/// Result of a read-only probe against a linked repository's SQLite index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LinkedDbProbe {
    /// Database exists and contains the required core `codegraphen` tables.
    Ready,
    /// Database is absent or confirmed to lack the required `codegraphen` tables.
    Uninitialized,
    /// Database file exists but could not be opened read-only (e.g. locked or non-empty WAL on RO FS).
    Inaccessible,
}

/// Probes read-only whether `db_path` is an initialized `codegraphen` SQLite DB,
/// distinguishing confirmed uninitialized files from transient open failures.
pub(crate) fn probe_codegraphen_db_ro(db_path: &Path) -> LinkedDbProbe {
    if !db_path.is_file() {
        return LinkedDbProbe::Uninitialized;
    }
    let Ok(conn) = crate::storage_open::open_raw_ro_connection(db_path) else {
        return LinkedDbProbe::Inaccessible;
    };
    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master
             WHERE type = 'table'
               AND name IN ('hg_cells', 'hg_spaces', 'hg_incidences', 'symbol_payloads')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if count == 4 {
        LinkedDbProbe::Ready
    } else {
        LinkedDbProbe::Uninitialized
    }
}

/// Opens a linked repository's index strictly read-only, distinguishing confirmed
/// uninitialized databases (`Ok(None)`) from transient open failures (`Err(())`).
pub(crate) fn open_linked_db_ro(
    db_path: &Path,
) -> std::result::Result<Option<crate::storage::CodeGraphDb>, ()> {
    match probe_codegraphen_db_ro(db_path) {
        LinkedDbProbe::Uninitialized => Ok(None),
        LinkedDbProbe::Inaccessible => Err(()),
        LinkedDbProbe::Ready => crate::storage::CodeGraphDb::open_read_only(db_path)
            .map(Some)
            .map_err(|_| ()),
    }
}

/// Checks read-only whether `db_path` is an already-initialized `codegraphen` SQLite DB,
/// without creating schemas, WAL files, or `.gitignore` in foreign repositories (M5).
pub(crate) fn is_initialized_codegraphen_db_ro(db_path: &Path) -> bool {
    probe_codegraphen_db_ro(db_path) == LinkedDbProbe::Ready
}

/// Discovers external sibling and `Cargo.toml` path-dependency repositories that
/// already contain an initialized `.codegraphen/index.db` (zero-config federation).
pub(crate) fn discover_auto_linked_repos(repo_root: &Path) -> Vec<String> {
    let Ok(root_canon) = repo_root.canonicalize() else {
        return Vec::new();
    };
    let own_git_common = git_common_dir(&root_canon);
    let mut found: BTreeMap<PathBuf, String> = BTreeMap::new();

    // 1. External `path = "..."` dependencies declared in Cargo.toml / workspace members.
    let mut manifests = vec![repo_root.join("Cargo.toml")];
    if let Ok(root_toml) = std::fs::read_to_string(&manifests[0]) {
        for m_norm in expand_workspace_member_dirs(repo_root, &root_toml) {
            manifests.push(repo_root.join(m_norm).join("Cargo.toml"));
        }
    }
    for manifest in &manifests {
        let Ok(content) = std::fs::read_to_string(manifest) else {
            continue;
        };
        let Some(base_dir) = manifest.parent() else {
            continue;
        };
        for raw_dep in extract_dep_paths_from_toml(&content) {
            let dep_dir = base_dir.join(raw_dep);
            let db_path = dep_dir.join(".codegraphen/index.db");
            if !is_initialized_codegraphen_db_ro(&db_path) {
                continue;
            }
            if let Ok(dep_canon) = dep_dir.canonicalize() {
                if dep_canon.starts_with(&root_canon) {
                    continue;
                }
                if own_git_common.is_some() && git_common_dir(&dep_canon) == own_git_common {
                    continue;
                }
                found
                    .entry(dep_canon.clone())
                    .or_insert_with(|| dep_canon.to_string_lossy().into_owned());
            }
        }
    }

    // 2. Sibling repositories under the same parent directory whose Cargo.toml depends on ours.
    let upstream_crates: BTreeSet<String> = discover_upstream_crate_map(repo_root)
        .into_values()
        .map(|c| norm_crate_ident(&c))
        .filter(|c| !c.is_empty())
        .collect();
    let tmp_canon = std::env::temp_dir()
        .canonicalize()
        .unwrap_or_else(|_| std::env::temp_dir());
    if !upstream_crates.is_empty() {
        if let Some(parent) = root_canon.parent() {
            if parent != tmp_canon && root_canon != tmp_canon {
                if let Ok(entries) = std::fs::read_dir(parent) {
                    // Filter to initialized codegraphen sibling repos BEFORE applying take(64) (M6).
                    let mut candidates: Vec<PathBuf> = entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| {
                            p.is_dir()
                                && p.join("Cargo.toml").is_file()
                                && is_initialized_codegraphen_db_ro(
                                    &p.join(".codegraphen/index.db"),
                                )
                        })
                        .collect();
                    candidates.sort();
                    for sib in candidates.into_iter().take(64) {
                        let Ok(sib_canon) = sib.canonicalize() else {
                            continue;
                        };
                        if sib_canon == root_canon {
                            continue;
                        }
                        if own_git_common.is_some() && git_common_dir(&sib_canon) == own_git_common
                        {
                            continue;
                        }
                        let Some(deps) = discover_downstream_deps(&sib_canon) else {
                            continue;
                        };
                        if deps.iter().any(|d| upstream_crates.contains(d)) {
                            found
                                .entry(sib_canon.clone())
                                .or_insert_with(|| sib_canon.to_string_lossy().into_owned());
                        }
                    }
                }
            }
        }
    }

    found.into_values().collect()
}

fn extract_dep_paths_from_toml(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_deps = false;
    for line in content.lines() {
        let t = line.split('#').next().unwrap_or("").trim();
        if t.starts_with('[') && t.ends_with(']') {
            let sec = t.trim_matches(|c| c == '[' || c == ']').trim();
            in_deps = matches!(
                sec,
                "dependencies"
                    | "dev-dependencies"
                    | "build-dependencies"
                    | "workspace.dependencies"
            ) || sec.ends_with(".dependencies")
                || sec.ends_with(".dev-dependencies")
                || sec.contains(".dependencies.")
                || sec.contains(".dev-dependencies.");
            continue;
        }
        if !in_deps || t.is_empty() {
            continue;
        }
        let Some(pos) = t.find("path") else {
            continue;
        };
        if pos > 0 && is_ident_byte(t.as_bytes()[pos - 1]) {
            continue;
        }
        let after = t[pos + 4..].trim_start();
        let Some(eq) = after.strip_prefix('=') else {
            continue;
        };
        let mut quoted = Vec::new();
        extract_quoted_strings(eq, &mut quoted);
        if let Some(p) = quoted.first() {
            out.push(p.clone());
        }
    }
    out
}

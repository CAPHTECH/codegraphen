//! Agent lifecycle hook handler: reads hook JSON from stdin, resolves the edited
//! file's git worktree root, incrementally syncs its index, and prints `{}`.

use crate::analyzer::AnalyzerRegistry;
use crate::sync::{sync_repository_with_options, SyncOptions};
use crate::worktree;
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Runs the agent lifecycle hook handler reading JSON from stdin and printing `{}`.
pub fn run_hook(
    explicit_db: Option<&Path>,
    fallback_repo: Option<&Path>,
    lenient: bool,
    registry: &AnalyzerRegistry,
) {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let target_path = extract_hook_target_path(&input)
        .or_else(|| fallback_repo.map(Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok());

    if let Some(path) = target_path {
        let maybe_repo_root = if fallback_repo.is_some() || explicit_db.is_some() {
            Some(worktree::resolve_repo_root(&path))
        } else {
            worktree::find_repo_root(&path)
        };
        if let Some(repo_root) = maybe_repo_root {
            let db_path = explicit_db
                .map(Path::to_path_buf)
                .unwrap_or_else(|| repo_root.join(".codegraphen").join("index.db"));
            if let Err(err) = sync_repository_with_options(
                &repo_root,
                &db_path,
                registry,
                SyncOptions {
                    lenient,
                    spec_extensions: Vec::new(),
                },
            ) {
                eprintln!("codegraphen hook warning: {err}");
            }
        }
    }
    println!("{{}}");
}

fn extract_hook_target_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let candidates = [
        val.pointer("/toolCall/args/Path"),
        val.pointer("/toolCall/args/path"),
        val.pointer("/toolCall/args/file_path"),
        val.pointer("/toolCall/args/TargetFile"),
        val.pointer("/tool_input/file_path"),
        val.pointer("/tool_input/path"),
        val.get("cwd"),
        val.pointer("/workspacePaths/0"),
    ];
    let found = candidates
        .into_iter()
        .flatten()
        .find_map(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    found
}

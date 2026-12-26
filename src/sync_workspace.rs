//! Workspace crate discovery, Cargo manifest parsing, and module/path matching.

use crate::sync::should_descend;
use crate::sync_resolve::{SymbolEntry, SymbolIndex};
use crate::sync_rules::is_generic_method_name;
use ignore::WalkBuilder;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub(crate) fn rel_path_matches_module(rel_path: &str, mod_prefix: &str) -> bool {
    let mod_path = mod_prefix.replace("::", "/");
    let stem = rel_path
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(rel_path);
    stem == mod_path
        || stem.ends_with(&format!("/{mod_path}"))
        || stem == format!("{mod_path}/mod")
        || stem.ends_with(&format!("/{mod_path}/mod"))
        || stem == format!("{mod_path}/lib")
        || stem.ends_with(&format!("/{mod_path}/lib"))
        || stem == format!("{mod_path}/index")
        || stem.ends_with(&format!("/{mod_path}/index"))
}

pub(crate) fn rel_path_matches_module_subtree(rel_path: &str, mod_prefix: &str) -> bool {
    let mod_path = mod_prefix.replace("::", "/");
    let stem = rel_path
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(rel_path);
    stem.starts_with(&format!("{mod_path}/")) || stem.contains(&format!("/{mod_path}/"))
}

pub(crate) fn match_module_or_subtree<'a>(
    cands: &[&'a SymbolEntry],
    target_mod: &str,
) -> Vec<&'a SymbolEntry> {
    let exact: Vec<&SymbolEntry> = cands
        .iter()
        .copied()
        .filter(|e| rel_path_matches_module(&e.rel_path, target_mod))
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    cands
        .iter()
        .copied()
        .filter(|e| rel_path_matches_module_subtree(&e.rel_path, target_mod))
        .collect()
}

pub(crate) fn match_inline_qualified_name<'a>(
    cands: &[&'a SymbolEntry],
    path: &str,
) -> Vec<&'a SymbolEntry> {
    if !path.contains("::") {
        return Vec::new();
    }
    let suffix = format!("::{path}");
    cands
        .iter()
        .copied()
        .filter(|e| e.qualified_name == path || e.qualified_name.ends_with(&suffix))
        .collect()
}

pub(crate) fn match_file_and_inline_split<'a>(
    cands: &[&'a SymbolEntry],
    roots: &[&str],
    rest: &str,
) -> Vec<&'a SymbolEntry> {
    let mut pos = 0usize;
    while let Some(rel_idx) = rest[pos..].find("::") {
        let split = pos + rel_idx;
        let file_mod = &rest[..split];
        let inline_qual = &rest[split + 2..];
        if inline_qual.contains("::") {
            let hits: Vec<&SymbolEntry> = cands
                .iter()
                .copied()
                .filter(|e| {
                    let qual_ok = e.qualified_name == inline_qual
                        || e.qualified_name.ends_with(&format!("::{inline_qual}"));
                    qual_ok
                        && roots.iter().any(|root| {
                            rel_path_within_crate(&e.rel_path, root)
                                .is_some_and(|rel| rel_path_matches_module(rel, file_mod))
                        })
                })
                .collect();
            if !hits.is_empty() {
                return hits;
            }
        }
        pos = split + 2;
    }
    Vec::new()
}

pub(crate) fn match_within_crate_roots<'a>(
    crate_cands: &[&'a SymbolEntry],
    roots: &[&str],
    rest: &str,
    short: &str,
    prefer_lib_root: bool,
) -> Vec<&'a SymbolEntry> {
    if crate_cands.is_empty() {
        return Vec::new();
    }
    if let Some((mod_prefix, _)) = rest.rsplit_once("::") {
        let last_seg = mod_prefix.rsplit("::").next().unwrap_or(mod_prefix);
        if last_seg
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_uppercase())
        {
            return crate_cands
                .iter()
                .copied()
                .filter(|e| {
                    e.matches_type_method(last_seg, short)
                        || e.qualified_name == rest
                        || e.qualified_name.ends_with(&format!("::{rest}"))
                })
                .collect();
        }
        let inline_hits = match_inline_qualified_name(crate_cands, rest);
        if !inline_hits.is_empty() {
            return inline_hits;
        }
        let mixed_hits = match_file_and_inline_split(crate_cands, roots, rest);
        if !mixed_hits.is_empty() {
            return mixed_hits;
        }
        let exact: Vec<&SymbolEntry> = crate_cands
            .iter()
            .copied()
            .filter(|e| {
                roots.iter().any(|root| {
                    rel_path_within_crate(&e.rel_path, root)
                        .is_some_and(|rel| rel_path_matches_module(rel, mod_prefix))
                })
            })
            .collect();
        if !exact.is_empty() {
            return exact;
        }
        let subtree: Vec<&SymbolEntry> = crate_cands
            .iter()
            .copied()
            .filter(|e| {
                roots.iter().any(|root| {
                    rel_path_within_crate(&e.rel_path, root)
                        .is_some_and(|rel| rel_path_matches_module_subtree(rel, mod_prefix))
                })
            })
            .collect();
        if !subtree.is_empty() {
            return subtree;
        }
        // Handle `pub use` re-exports inside this workspace crate (except generic method names).
        if !is_generic_method_name(short) {
            return crate_cands.to_vec();
        }
        return Vec::new();
    }

    // Single segment (`crate::foo` or `core_lib::foo`): prefer `lib.rs` / `main.rs`,
    // then fall back to crate-wide re-export candidates inside this crate.
    let root_files: Vec<&SymbolEntry> = crate_cands
        .iter()
        .copied()
        .filter(|e| {
            roots.iter().any(|root| {
                rel_path_within_crate(&e.rel_path, root)
                    .is_some_and(|rel| rel == "lib.rs" || (!prefer_lib_root && rel == "main.rs"))
            })
        })
        .collect();
    if !root_files.is_empty() {
        return root_files;
    }
    crate_cands.to_vec()
}

pub(crate) fn rel_path_within_crate<'a>(rel_path: &'a str, crate_root: &str) -> Option<&'a str> {
    let stripped = if crate_root.is_empty() {
        rel_path
    } else if rel_path.starts_with(crate_root)
        && rel_path.as_bytes().get(crate_root.len()) == Some(&b'/')
    {
        &rel_path[crate_root.len() + 1..]
    } else {
        return None;
    };
    Some(stripped.strip_prefix("src/").unwrap_or(stripped))
}

pub(crate) fn is_mod_root_file(rel_path: &str) -> bool {
    let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    matches!(name, "mod.rs" | "lib.rs" | "main.rs")
}

pub(crate) fn infer_crate_root_from_path(rel_path: &str) -> Option<&str> {
    for marker in ["/src/", "/tests/", "/examples/", "/benches/"] {
        if let Some((prefix, _)) = rel_path.split_once(marker) {
            if !prefix.is_empty() {
                return Some(prefix);
            }
        }
    }
    if let Some(prefix) = rel_path.strip_suffix("/lib.rs") {
        if !prefix.is_empty() && prefix != "src" && !prefix.ends_with("/src") {
            return Some(prefix);
        }
    }
    None
}

#[derive(Default)]
pub(crate) struct WorkspaceCrateGraph {
    pub(crate) crate_roots: BTreeMap<String, Vec<String>>,
    crate_deps: BTreeMap<String, BTreeSet<String>>,
    crate_dev_deps: BTreeMap<String, BTreeSet<String>>,
    pub(crate) manifest_dirs: BTreeSet<String>,
}

pub(crate) fn discover_workspace_crates(repo_root: &Path) -> WorkspaceCrateGraph {
    let mut graph = WorkspaceCrateGraph::default();
    let mut walker = WalkBuilder::new(repo_root);
    walker
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .ignore(false)
        .parents(false)
        .require_git(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(should_descend);
    for entry in walker.build().flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        if entry.file_name() != "Cargo.toml" {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let Some(parent) = entry.path().parent() else {
            continue;
        };
        let rel_dir = parent
            .strip_prefix(repo_root)
            .ok()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let (names, deps, dev_deps, has_package) = parse_cargo_manifest(&content);
        if has_package {
            graph.manifest_dirs.insert(rel_dir.clone());
        }
        for crate_name in names {
            let norm = crate_name.replace('-', "_");
            if !norm.is_empty() {
                let roots = graph.crate_roots.entry(norm).or_default();
                if !roots.iter().any(|r| r == &rel_dir) {
                    roots.push(rel_dir.clone());
                }
            }
        }
        if !deps.is_empty() {
            graph
                .crate_deps
                .entry(rel_dir.clone())
                .or_default()
                .extend(deps);
        }
        if !dev_deps.is_empty() {
            graph
                .crate_dev_deps
                .entry(rel_dir)
                .or_default()
                .extend(dev_deps);
        }
    }
    graph
}

fn parse_cargo_manifest(content: &str) -> (Vec<String>, BTreeSet<String>, BTreeSet<String>, bool) {
    let mut section = "";
    let mut names = Vec::new();
    let mut deps = BTreeSet::new();
    let mut dev_deps = BTreeSet::new();
    let mut has_package = false;
    for raw_line in content.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim();
            if section == "package" {
                has_package = true;
            }
            if let Some(dep_name) = section_dotted_dep_name(section, false) {
                deps.insert(dep_name.replace('-', "_"));
            } else if let Some(dep_name) = section_dotted_dep_name(section, true) {
                dev_deps.insert(dep_name.replace('-', "_"));
            }
            continue;
        }
        if matches!(section, "package" | "lib") {
            if let Some((key, val)) = line.split_once('=') {
                if key.trim() == "name" {
                    let cleaned = val.trim().trim_matches('"').trim_matches('\'').trim();
                    if !cleaned.is_empty() && !names.iter().any(|n| n == cleaned) {
                        names.push(cleaned.to_owned());
                    }
                }
            }
            continue;
        }
        let is_prod_dep = section == "dependencies"
            || section == "build-dependencies"
            || (section.starts_with("target.")
                && (section.ends_with(".dependencies")
                    || section.ends_with(".build-dependencies")));
        let is_dev_dep = section == "dev-dependencies"
            || (section.starts_with("target.") && section.ends_with(".dev-dependencies"));
        if is_prod_dep || is_dev_dep {
            if let Some((key, val)) = line.split_once('=') {
                let target_set = if is_dev_dep { &mut dev_deps } else { &mut deps };
                let dep_key = key.trim().trim_matches('"').trim_matches('\'');
                if !dep_key.is_empty() {
                    target_set.insert(dep_key.replace('-', "_"));
                }
                if let Some(pkg) = extract_inline_package_name(val) {
                    target_set.insert(pkg.replace('-', "_"));
                }
            }
        }
    }
    (names, deps, dev_deps, has_package)
}

fn section_dotted_dep_name(section: &str, dev: bool) -> Option<&str> {
    let prefixes: &[&str] = if dev {
        &["dev-dependencies."]
    } else {
        &["dependencies.", "build-dependencies."]
    };
    for prefix in prefixes {
        if let Some(rest) = section.strip_prefix(prefix) {
            let name = rest.split('.').next().unwrap_or(rest).trim();
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    None
}

fn extract_inline_package_name(val: &str) -> Option<&str> {
    let idx = val.find("package")?;
    let after = val[idx + "package".len()..].trim_start();
    let after_eq = after.strip_prefix('=')?.trim_start();
    let quote = after_eq.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let rest = &after_eq[1..];
    let end = rest.find(quote)?;
    let name = rest[..end].trim();
    (!name.is_empty()).then_some(name)
}

pub(crate) fn compute_reachable_crates(
    graph: &WorkspaceCrateGraph,
    include_dev: bool,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut out = BTreeMap::new();
    for start in &graph.manifest_dirs {
        let mut visited = BTreeSet::new();
        visited.insert(start.clone());
        let mut stack = vec![start.clone()];
        while let Some(dir) = stack.pop() {
            let allow_dev = include_dev && dir == *start;
            let iter_prod = graph
                .crate_deps
                .get(&dir)
                .into_iter()
                .flat_map(|s| s.iter());
            let iter_dev = allow_dev
                .then(|| graph.crate_dev_deps.get(&dir))
                .flatten()
                .into_iter()
                .flat_map(|s| s.iter());
            for dep_ident in iter_prod.chain(iter_dev) {
                if let Some(roots) = graph.crate_roots.get(dep_ident) {
                    for root in roots {
                        if visited.insert(root.clone()) {
                            stack.push(root.clone());
                        }
                    }
                }
            }
        }
        out.insert(start.clone(), visited);
    }
    out
}

pub(crate) fn parent_dir(rel_path: &str) -> &str {
    rel_path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
}

pub(crate) fn match_in_path_mod_target<'a>(
    cands: &[&'a SymbolEntry],
    target_file: &str,
    rest: &str,
    short: &str,
) -> Vec<&'a SymbolEntry> {
    let target_dir = parent_dir(target_file);
    let in_target: Vec<&SymbolEntry> = cands
        .iter()
        .copied()
        .filter(|e| e.rel_path == target_file)
        .collect();
    if !rest.contains("::") {
        if !in_target.is_empty() {
            return in_target;
        }
        return if target_dir.is_empty() {
            Vec::new()
        } else {
            cands
                .iter()
                .copied()
                .filter(|e| e.rel_path.starts_with(&format!("{target_dir}/")))
                .collect()
        };
    }
    let (prefix, _) = rest.rsplit_once("::").unwrap_or((rest, short));
    let last_seg = prefix.rsplit("::").next().unwrap_or(prefix);
    if last_seg
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_uppercase())
    {
        return in_target
            .into_iter()
            .filter(|e| {
                e.matches_type_method(last_seg, short)
                    || e.qualified_name == rest
                    || e.qualified_name.ends_with(&format!("::{rest}"))
            })
            .collect();
    }
    let inline = match_inline_qualified_name(&in_target, rest);
    if !inline.is_empty() {
        return inline;
    }
    if !target_dir.is_empty() {
        let sub_path = format!("{target_dir}/{}", prefix.replace("::", "/"));
        let sub_hits = match_module_or_subtree(cands, &sub_path);
        if !sub_hits.is_empty() {
            return sub_hits;
        }
    }
    in_target
}

pub(crate) fn crate_group_for_file(index: &SymbolIndex, rel_path: &str) -> String {
    if let Some(root) = index.crate_root_for_file(rel_path) {
        if !root.is_empty() {
            return root.rsplit('/').next().unwrap_or(root).to_owned();
        }
    }
    let first = rel_path.split('/').next().unwrap_or("root");
    if rel_path.contains('/') {
        first.to_owned()
    } else {
        "root".to_owned()
    }
}

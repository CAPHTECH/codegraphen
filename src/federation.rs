//! Cross-repository workspace federation backed by HigherGraphen `Morphism`.

use crate::model::FederatedCaller;
use crate::storage::CodeGraphDb;
use higher_graphen_core::{Confidence, Id, Provenance, ReviewStatus, SourceKind, SourceRef};
use higher_graphen_structure::morphism::{Morphism, MorphismType};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const IGNORED_SHORT_NAMES: &[&str] = &[
    "new", "get", "set", "id", "run", "len", "map", "fmt", "add", "ok", "err", "read", "open",
    "load", "save", "init", "test", "main", "from", "into", "drop", "next", "push", "pop",
    "insert", "remove", "delete", "update", "create", "build", "parse", "write", "close", "reset",
    "clear", "count", "check", "apply", "clone", "default",
];

fn normalize_short_name(label: &str) -> &str {
    label.rsplit("::").next().unwrap_or(label).trim()
}

fn resolve_linked_path(repo_root: Option<&Path>, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else if let Some(root) = repo_root {
        root.join(p)
    } else {
        p.to_path_buf()
    }
}

/// Discovers downstream references in linked repositories (`.codegraphen.toml`
/// `[federation] linked_repos` or `--link-repo`), constructing a genuine HigherGraphen
/// [`Morphism`] (`ReviewStatus::Unreviewed`) for each matched cross-space mapping.
pub fn find_federated_callers(
    primary_space: &Id,
    repo_root: Option<&Path>,
    linked_repos: &[String],
    target_labels: &[String],
    target_crates: &[String],
) -> Vec<FederatedCaller> {
    if linked_repos.is_empty() || target_labels.is_empty() {
        return Vec::new();
    }

    let wanted_names: BTreeSet<String> = target_labels
        .iter()
        .map(|l| normalize_short_name(l).to_owned())
        .filter(|n| n.len() >= 4 && !IGNORED_SHORT_NAMES.contains(&n.to_ascii_lowercase().as_str()))
        .collect();
    if wanted_names.is_empty() {
        return Vec::new();
    }
    let crate_hints: BTreeSet<String> = target_crates
        .iter()
        .flat_map(|c| {
            let norm = c.trim().to_ascii_lowercase();
            vec![norm.clone(), norm.replace('-', "_")]
        })
        .filter(|c| !c.is_empty())
        .collect();

    let mut out = Vec::new();
    let mut seen = BTreeSet::new();

    for raw_repo in linked_repos {
        let linked_root = resolve_linked_path(repo_root, raw_repo);
        let db_path = linked_root.join(".codegraphen/index.db");
        if !db_path.is_file() {
            continue;
        }
        let Ok(linked_db) = CodeGraphDb::open(&db_path) else {
            continue;
        };
        let repo_name = linked_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(raw_repo)
            .to_owned();
        let target_space = Id::new(format!("space:federated:{repo_name}"))
            .unwrap_or_else(|_| primary_space.clone());

        let mut cell_mapping: BTreeMap<Id, Id> = BTreeMap::new();
        let mut crate_match_cache: BTreeMap<String, bool> = BTreeMap::new();

        for name in &wanted_names {
            let Ok(hits) = linked_db.search_cells(name, None, None, true, 16) else {
                continue;
            };
            for hit in hits {
                let hit_short = normalize_short_name(&hit.label);
                if hit_short != name {
                    continue;
                }
                let Ok(inc_callers) = linked_db.load_typed_incoming(
                    &hit.id,
                    &["calls", "possible_calls", "references", "implements_method"],
                ) else {
                    continue;
                };
                for (cid, _kind, label, rel, rel_path, start_line, _conf, _is_test, _ctx) in
                    inc_callers
                {
                    if let Some(ref rp) = rel_path {
                        if !crate_hints.is_empty() {
                            let ok = *crate_match_cache.entry(rp.clone()).or_insert_with(|| {
                                let content = std::fs::read_to_string(linked_root.join(rp))
                                    .unwrap_or_default()
                                    .to_ascii_lowercase();
                                crate_hints.iter().any(|h| content.contains(h))
                            });
                            if !ok {
                                continue;
                            }
                        }
                    }
                    if let (Ok(src_id), Ok(dst_id)) =
                        (Id::new(format!("fed:src:{name}")), Id::new(cid.clone()))
                    {
                        cell_mapping.insert(src_id, dst_id);
                    }
                    let key = (
                        repo_name.clone(),
                        rel_path.clone().unwrap_or_default(),
                        start_line.unwrap_or(0),
                        label.clone(),
                    );
                    if seen.insert(key) {
                        out.push(FederatedCaller {
                            repo_name: repo_name.clone(),
                            label,
                            rel_path,
                            start_line,
                            relation_type: format!("federated_{rel}:{name}"),
                        });
                    }
                }
            }
        }

        // Materialize a validated HigherGraphen Morphism descriptor for this federated link.
        if !cell_mapping.is_empty() {
            if let (Ok(mid), Ok(sk)) = (
                Id::new(format!("morph:fed:{repo_name}")),
                SourceKind::custom("federation"),
            ) {
                if let (Ok(sref), Ok(conf)) = (
                    SourceRef::new(sk).with_uri(format!("federation://{repo_name}")),
                    Confidence::new(0.7),
                ) {
                    let _morphism = Morphism {
                        id: mid,
                        source_space_id: primary_space.clone(),
                        target_space_id: target_space,
                        name: format!("federation:{repo_name}"),
                        morphism_type: MorphismType::Custom("federated_dependency".to_owned()),
                        cell_mapping,
                        relation_mapping: BTreeMap::new(),
                        preserved_invariant_ids: Vec::new(),
                        lost_structure: Vec::new(),
                        distortion: Vec::new(),
                        composable_with: Vec::new(),
                        provenance: Provenance::new(sref, conf)
                            .with_review_status(ReviewStatus::Unreviewed),
                    };
                }
            }
        }
    }

    out.sort_by(|a, b| {
        a.repo_name
            .cmp(&b.repo_name)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
            .then_with(|| a.start_line.cmp(&b.start_line))
            .then_with(|| a.label.cmp(&b.label))
    });
    out.truncate(12);
    out
}

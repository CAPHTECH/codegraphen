//! Cross-repository workspace federation backed by HigherGraphen `Morphism`.

use crate::error::Result;
use crate::model::FederatedCaller;
use crate::storage::CodeGraphDb;
use higher_graphen_core::{Confidence, Id, Provenance, ReviewStatus, SourceKind, SourceRef};
use higher_graphen_reasoning::completion::{CompletionCandidate, MissingType, SuggestedStructure};
use higher_graphen_reasoning::correspondence::detect_functorial_drift;
use higher_graphen_reasoning::obstruction::Obstruction;
use higher_graphen_structure::morphism::{Morphism, MorphismType};
use higher_graphen_structure::space::{Space, SpaceReader, SpaceWriter};
use rusqlite::params;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const FED_MORPH_PREFIX: &str = "morph:fed:";

const IGNORED_SHORT_NAMES: &[&str] = &[
    "new", "get", "set", "id", "run", "len", "map", "fmt", "add", "ok", "err", "read", "open",
    "load", "save", "init", "test", "main", "from", "into", "drop", "next", "push", "pop",
    "insert", "remove", "delete", "update", "create", "build", "parse", "write", "close", "reset",
    "clear", "count", "check", "apply", "clone", "default",
];

fn normalize_short_name(label: &str) -> &str {
    label.rsplit("::").next().unwrap_or(label).trim()
}

fn sanitize_id_slug(raw: &str) -> String {
    let slug: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if slug.is_empty() {
        "repo".to_owned()
    } else {
        slug
    }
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

fn build_crate_hints(target_crates: &[String]) -> BTreeSet<String> {
    target_crates
        .iter()
        .flat_map(|c| {
            let norm = c.trim().to_ascii_lowercase();
            vec![norm.clone(), norm.replace('-', "_")]
        })
        .filter(|c| !c.is_empty())
        .collect()
}

fn repo_name_from_path(linked_root: &Path, raw_repo: &str) -> String {
    linked_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(raw_repo)
        .to_owned()
}

fn build_federated_morphism(
    primary_space: &Id,
    repo_name: &str,
    cell_mapping: BTreeMap<Id, Id>,
) -> Option<Morphism> {
    let slug = sanitize_id_slug(repo_name);
    let mid = Id::new(format!("{FED_MORPH_PREFIX}{slug}")).ok()?;
    let target_space_id = Id::new(format!("space:federated:{slug}")).ok()?;
    let sk = SourceKind::custom("federation").ok()?;
    let sref = SourceRef::new(sk)
        .with_uri(format!("federation://{repo_name}"))
        .ok()?;
    let conf = Confidence::new(0.7).ok()?;
    Some(Morphism {
        id: mid,
        source_space_id: primary_space.clone(),
        target_space_id,
        name: format!("federation:{repo_name}"),
        morphism_type: MorphismType::Custom("federated_dependency".to_owned()),
        cell_mapping,
        relation_mapping: BTreeMap::new(),
        preserved_invariant_ids: Vec::new(),
        lost_structure: Vec::new(),
        distortion: Vec::new(),
        composable_with: Vec::new(),
        provenance: Provenance::new(sref, conf).with_review_status(ReviewStatus::Unreviewed),
    })
}

fn file_mentions_crate(
    linked_root: &Path,
    rel_path: &str,
    crate_hints: &BTreeSet<String>,
    cache: &mut BTreeMap<String, bool>,
) -> bool {
    if crate_hints.is_empty() {
        return true;
    }
    *cache.entry(rel_path.to_owned()).or_insert_with(|| {
        let content = std::fs::read_to_string(linked_root.join(rel_path))
            .unwrap_or_default()
            .to_ascii_lowercase();
        crate_hints.iter().any(|h| content.contains(h))
    })
}

fn load_upstream_export_symbols(
    db: &CodeGraphDb,
    space_id: &Id,
) -> Result<Vec<(String, String, Option<String>)>> {
    let mut stmt = db.space_store().connection().prepare(
        "SELECT c.cell_id, COALESCE(c.label, c.cell_id), COALESCE(p.rel_path, '')
         FROM hg_cells c
         LEFT JOIN hg_uris u ON u.uri_pk = c.uri_pk
         LEFT JOIN symbol_payloads p ON p.cell_id = c.cell_id
         WHERE c.space_pk = (SELECT space_pk FROM hg_spaces WHERE space_id = ?1)
           AND c.cell_type IN ('code.function', 'code.method', 'code.type', 'code.trait')
           AND COALESCE(u.uri, '') != 'codegraphen://unresolved'
           AND COALESCE(p.is_test, 0) = 0
           AND NOT EXISTS (
               SELECT 1 FROM hg_cell_contexts cc
               WHERE cc.cell_pk = c.cell_pk AND cc.context_id IN ('context:test', 'context:spec')
           )
         ORDER BY c.cell_id",
    )?;
    let rows = stmt.query_map(params![space_id.as_str()], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (cell_id, label, rel_path) = row?;
        let short = normalize_short_name(&label).to_owned();
        if short.len() < 4 || IGNORED_SHORT_NAMES.contains(&short.to_ascii_lowercase().as_str()) {
            continue;
        }
        let crate_hint = rel_path
            .strip_prefix("crates/")
            .and_then(|r| r.split('/').next())
            .map(str::to_owned);
        out.push((cell_id, short, crate_hint));
    }
    Ok(out)
}

fn match_symbol_mapping(
    linked_db: &CodeGraphDb,
    linked_root: &Path,
    src_cell_id: &str,
    short_name: &str,
    crate_hints: &BTreeSet<String>,
    cache: &mut BTreeMap<String, bool>,
    mapping: &mut BTreeMap<Id, Id>,
) {
    let Ok(src_id) = Id::new(src_cell_id.to_owned()) else {
        return;
    };
    if mapping.contains_key(&src_id) {
        return;
    }
    let Ok(hits) = linked_db.search_cells(short_name, None, None, true, 16) else {
        return;
    };
    for hit in hits {
        if normalize_short_name(&hit.label) != short_name {
            continue;
        }
        let Ok(inc_callers) = linked_db.load_typed_incoming(
            &hit.id,
            &["calls", "possible_calls", "references", "implements_method"],
        ) else {
            continue;
        };
        for (cid, _kind, _label, _rel, rel_path, _line, _conf, _is_test, _ctx) in inc_callers {
            if let Some(ref rp) = rel_path {
                if !file_mentions_crate(linked_root, rp, crate_hints, cache) {
                    continue;
                }
            }
            if let Ok(dst_id) = Id::new(cid) {
                mapping.entry(src_id).or_insert(dst_id);
                return;
            }
        }
    }
}

/// Returns true when at least one `morph:fed:*` row exists in `hg_morphisms` for `space_id`.
pub(crate) fn has_federated_morphisms(db: &CodeGraphDb, space_id: &Id) -> bool {
    db.space_store()
        .list_morphisms(Some(space_id), None)
        .is_ok_and(|ms| {
            ms.iter()
                .any(|m| m.id.as_str().starts_with(FED_MORPH_PREFIX))
        })
}

/// Synchronizes persistent `morph:fed:*` [`Morphism`] rows in `hg_morphisms` for all
/// configured `linked_repos`, removing stale federated morphisms when links are removed.
pub fn sync_federated_morphisms(
    db: &mut CodeGraphDb,
    space_id: &Id,
    repo_root: &Path,
    linked_repos: &[String],
) -> Result<usize> {
    let existing: Vec<Id> = db
        .space_store()
        .list_morphisms(Some(space_id), None)?
        .into_iter()
        .filter(|m| m.id.as_str().starts_with(FED_MORPH_PREFIX))
        .map(|m| m.id)
        .collect();
    if linked_repos.is_empty() {
        for mid in existing {
            let _ = db.space_store_mut().remove_morphism(&mid)?;
        }
        return Ok(0);
    }

    let upstream = load_upstream_export_symbols(db, space_id)?;
    let mut active_ids = BTreeSet::new();
    let mut upserted = 0usize;
    for raw_repo in linked_repos {
        let linked_root = resolve_linked_path(Some(repo_root), raw_repo);
        let db_path = linked_root.join(".codegraphen/index.db");
        if !db_path.is_file() {
            continue;
        }
        let Ok(linked_db) = CodeGraphDb::open(&db_path) else {
            continue;
        };
        let repo_name = repo_name_from_path(&linked_root, raw_repo);
        let mut mapping: BTreeMap<Id, Id> = BTreeMap::new();
        let mut cache: BTreeMap<String, bool> = BTreeMap::new();
        for (cell_id, short, crate_hint) in &upstream {
            let hints = crate_hint
                .as_ref()
                .map(|c| build_crate_hints(std::slice::from_ref(c)))
                .unwrap_or_default();
            match_symbol_mapping(
                &linked_db,
                &linked_root,
                cell_id,
                short,
                &hints,
                &mut cache,
                &mut mapping,
            );
        }
        if mapping.is_empty() {
            continue;
        }
        let Some(morphism) = build_federated_morphism(space_id, &repo_name, mapping) else {
            continue;
        };
        if db
            .space_store()
            .get_space(&morphism.target_space_id)?
            .is_none()
        {
            db.space_store_mut().create_space(Space::new(
                morphism.target_space_id.clone(),
                format!("Federated:{repo_name}"),
            ))?;
        }
        db.space_store_mut().upsert_morphism(&morphism)?;
        active_ids.insert(morphism.id);
        upserted += 1;
    }

    for mid in existing {
        if !active_ids.contains(&mid) {
            let _ = db.space_store_mut().remove_morphism(&mid)?;
        }
    }
    Ok(upserted)
}

/// Runs read-only [`detect_functorial_drift`] over persisted `hg_morphisms` (and any
/// ad-hoc `linked_repos` not yet persisted), returning `ReviewStatus::Unreviewed`
/// obstructions and completion candidates for changed upstream cells.
#[allow(clippy::too_many_arguments)]
pub fn detect_federated_drift_obstructions(
    db: &CodeGraphDb,
    space_id: &Id,
    target_ids: &[String],
    target_labels: &[String],
    repo_root: Option<&Path>,
    linked_repos: &[String],
    target_crates: &[String],
) -> Result<(Vec<Obstruction>, Vec<CompletionCandidate>)> {
    if target_ids.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let changed_source: BTreeSet<Id> = target_ids
        .iter()
        .filter_map(|s| Id::new(s.clone()).ok())
        .collect();
    if changed_source.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let mut morphisms: Vec<Morphism> = db
        .space_store()
        .list_morphisms(Some(space_id), None)?
        .into_iter()
        .filter(|m| m.id.as_str().starts_with(FED_MORPH_PREFIX))
        .collect();
    let seen_mids: BTreeSet<String> = morphisms.iter().map(|m| m.id.as_str().to_owned()).collect();

    let crate_hints = build_crate_hints(target_crates);
    for raw_repo in linked_repos {
        let linked_root = resolve_linked_path(repo_root, raw_repo);
        let repo_name = repo_name_from_path(&linked_root, raw_repo);
        let mid_str = format!("{FED_MORPH_PREFIX}{}", sanitize_id_slug(&repo_name));
        if seen_mids.contains(&mid_str) {
            continue;
        }
        let db_path = linked_root.join(".codegraphen/index.db");
        if !db_path.is_file() {
            continue;
        }
        let Ok(linked_db) = CodeGraphDb::open(&db_path) else {
            continue;
        };
        let mut mapping: BTreeMap<Id, Id> = BTreeMap::new();
        let mut cache: BTreeMap<String, bool> = BTreeMap::new();
        for (tid, lbl) in target_ids.iter().zip(target_labels.iter()) {
            let short = normalize_short_name(lbl);
            if short.len() < 4 || IGNORED_SHORT_NAMES.contains(&short.to_ascii_lowercase().as_str())
            {
                continue;
            }
            match_symbol_mapping(
                &linked_db,
                &linked_root,
                tid,
                short,
                &crate_hints,
                &mut cache,
                &mut mapping,
            );
        }
        if !mapping.is_empty() {
            if let Some(m) = build_federated_morphism(space_id, &repo_name, mapping) {
                morphisms.push(m);
            }
        }
    }

    if morphisms.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let sk = SourceKind::custom("federation")?;
    let sref = SourceRef::new(sk).with_uri("codegraphen://federation/drift")?;
    let prov =
        Provenance::new(sref, Confidence::new(0.7)?).with_review_status(ReviewStatus::Unreviewed);

    let mut obs_out = Vec::new();
    let mut cand_out = Vec::new();
    let mut seen_obs = BTreeSet::new();
    let empty_target = BTreeSet::new();
    for morphism in &morphisms {
        let rep = detect_functorial_drift(morphism, &changed_source, &empty_target, &prov)?;
        for obs in rep.obstructions {
            if !seen_obs.insert(obs.id.as_str().to_owned()) {
                continue;
            }
            let suggested = SuggestedStructure::new(
                "federated_downstream_update",
                format!(
                    "Inspect and align downstream repository: {}",
                    obs.explanation.summary
                ),
            )?
            .with_structure_id(Id::new(format!("suggested:{}", obs.id))?);
            let cand = CompletionCandidate::new(
                Id::new(format!("candidate:{}", obs.id))?,
                space_id.clone(),
                MissingType::Morphism,
                suggested,
                vec![obs.id.clone()],
                obs.explanation.summary.clone(),
                obs.provenance.confidence,
            )?;
            obs_out.push(obs);
            cand_out.push(cand);
        }
    }
    Ok((obs_out, cand_out))
}

/// Discovers downstream references in linked repositories (`.codegraphen.toml`
/// `[federation] linked_repos` or `--link-repo`).
pub fn find_federated_callers(
    primary_space: &Id,
    repo_root: Option<&Path>,
    linked_repos: &[String],
    target_labels: &[String],
    target_crates: &[String],
) -> Vec<FederatedCaller> {
    let _ = primary_space;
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
    let crate_hints = build_crate_hints(target_crates);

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
        let repo_name = repo_name_from_path(&linked_root, raw_repo);
        let mut crate_match_cache: BTreeMap<String, bool> = BTreeMap::new();

        for name in &wanted_names {
            let Ok(hits) = linked_db.search_cells(name, None, None, true, 16) else {
                continue;
            };
            for hit in hits {
                if normalize_short_name(&hit.label) != name {
                    continue;
                }
                let Ok(inc_callers) = linked_db.load_typed_incoming(
                    &hit.id,
                    &["calls", "possible_calls", "references", "implements_method"],
                ) else {
                    continue;
                };
                for (_cid, _kind, label, rel, rel_path, start_line, _conf, _is_test, _ctx) in
                    inc_callers
                {
                    if let Some(ref rp) = rel_path {
                        if !file_mentions_crate(
                            &linked_root,
                            rp,
                            &crate_hints,
                            &mut crate_match_cache,
                        ) {
                            continue;
                        }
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

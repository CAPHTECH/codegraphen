//! Cross-repository workspace federation backed by HigherGraphen `Morphism`.

use crate::error::Result;
use crate::federation_manifest::{
    crate_for_rel_path, discover_downstream_deps, discover_upstream_crate_map,
    manifest_fingerprint_part, norm_crate_ident, FileImportIndex,
};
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
const FED_FINGERPRINT_META_KEY: &str = "fed_sync_fingerprint";

const IGNORED_SHORT_NAMES: &str = "new default clone fmt from into drop eq cmp hash from_str";

fn is_ignored_short_name(name: &str) -> bool {
    name.len() < 4
        || IGNORED_SHORT_NAMES
            .split_ascii_whitespace()
            .any(|w| w.eq_ignore_ascii_case(name))
}

fn receiver_type_from_label(label: &str) -> Option<&str> {
    let (recv, _) = label.rsplit_once("::")?;
    let recv = recv.trim();
    if recv.is_empty() || recv.contains('[') {
        None
    } else {
        Some(recv.rsplit("::").next().unwrap_or(recv).trim())
    }
}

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

fn file_imports_symbol(
    linked_root: &Path,
    rel_path: &str,
    crate_hints: &BTreeSet<String>,
    short_name: &str,
    receiver_type: Option<&str>,
    cache: &mut BTreeMap<String, FileImportIndex>,
) -> bool {
    if crate_hints.is_empty() {
        return true;
    }
    let idx = cache
        .entry(rel_path.to_owned())
        .or_insert_with(|| FileImportIndex::from_file(&linked_root.join(rel_path)));
    idx.matches_symbol(crate_hints, short_name, receiver_type)
}

type UpstreamExport = (String, String, Option<String>, Option<String>);

fn load_upstream_export_symbols(
    db: &CodeGraphDb,
    space_id: &Id,
    repo_root: &Path,
) -> Result<Vec<UpstreamExport>> {
    let crate_map = discover_upstream_crate_map(repo_root);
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
        if label.contains('[') {
            continue;
        }
        let short = normalize_short_name(&label).to_owned();
        if is_ignored_short_name(&short) {
            continue;
        }
        let recv = receiver_type_from_label(&label).map(str::to_owned);
        let crate_name = crate_for_rel_path(&crate_map, &rel_path);
        out.push((cell_id, short, recv, crate_name));
    }
    Ok(out)
}

fn file_stamp(path: &Path) -> (u64, u128) {
    let Ok(meta) = std::fs::metadata(path) else {
        return (0, 0);
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    (meta.len(), mtime)
}

fn compute_fed_fingerprint(repo_root: &Path, linked_repos: &[String]) -> String {
    let mut parts = Vec::with_capacity(linked_repos.len() + 1);
    parts.push(format!("up:{}", manifest_fingerprint_part(repo_root)));
    for raw in linked_repos {
        let root = resolve_linked_path(Some(repo_root), raw);
        let db = file_stamp(&root.join(".codegraphen/index.db"));
        let wal = file_stamp(&root.join(".codegraphen/index.db-wal"));
        let mf = manifest_fingerprint_part(&root);
        parts.push(format!("{raw}:{}:{}:{}:{}:{mf}", db.0, db.1, wal.0, wal.1));
    }
    parts.join("|")
}

fn load_linked_short_name_index(linked_db: &CodeGraphDb) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let Ok(mut stmt) = linked_db.space_store().connection().prepare(
        "SELECT c.cell_id, COALESCE(c.label, c.cell_id)
         FROM hg_cells c
         JOIN hg_spaces s ON s.space_pk = c.space_pk
         WHERE s.space_id = 'space:codegraphen'
         ORDER BY c.cell_id",
    ) else {
        return out;
    };
    let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
    else {
        return out;
    };
    for (cell_id, label) in rows.flatten() {
        let short = normalize_short_name(&label).to_owned();
        if is_ignored_short_name(&short) {
            continue;
        }
        out.entry(short).or_default().push(cell_id);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn match_symbol_mapping(
    linked_db: &CodeGraphDb,
    linked_root: &Path,
    src_cell_id: &str,
    short_name: &str,
    receiver_type: Option<&str>,
    crate_hints: &BTreeSet<String>,
    cache: &mut BTreeMap<String, FileImportIndex>,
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
                if !file_imports_symbol(
                    linked_root,
                    rp,
                    crate_hints,
                    short_name,
                    receiver_type,
                    cache,
                ) {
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
fn has_federated_morphisms(db: &CodeGraphDb, space_id: &Id) -> bool {
    db.space_store()
        .list_morphisms(Some(space_id), None)
        .is_ok_and(|ms| {
            ms.iter()
                .any(|m| m.id.as_str().starts_with(FED_MORPH_PREFIX))
        })
}

/// Read-only check verifying persisted federated morphisms match current `linked_repos`
/// and linked database file timestamps/sizes.
pub(crate) fn federation_in_sync(
    db: &CodeGraphDb,
    space_id: &Id,
    repo_root: &Path,
    linked_repos: &[String],
) -> bool {
    if linked_repos.is_empty() {
        return !has_federated_morphisms(db, space_id);
    }
    let expected = compute_fed_fingerprint(repo_root, linked_repos);
    db.space_store()
        .get_meta(FED_FINGERPRINT_META_KEY)
        .ok()
        .flatten()
        .as_deref()
        == Some(expected.as_str())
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
        let had_fp = db
            .space_store()
            .get_meta(FED_FINGERPRINT_META_KEY)?
            .is_some_and(|v| !v.is_empty());
        for mid in existing {
            let _ = db.space_store_mut().remove_morphism(&mid)?;
        }
        if had_fp {
            db.space_store_mut()
                .set_meta(FED_FINGERPRINT_META_KEY, "")?;
        }
        return Ok(0);
    }

    let upstream = load_upstream_export_symbols(db, space_id, repo_root)?;
    let mut active_ids = BTreeSet::new();
    let mut upserted = 0usize;
    let mut incomplete_refresh = false;
    for raw_repo in linked_repos {
        let linked_root = resolve_linked_path(Some(repo_root), raw_repo);
        let db_path = linked_root.join(".codegraphen/index.db");
        let repo_name = repo_name_from_path(&linked_root, raw_repo);
        let linked_db = match crate::federation_discover::open_linked_db_ro(&db_path) {
            Ok(Some(db)) => db,
            Ok(None) => continue,
            Err(()) => {
                let slug = sanitize_id_slug(&repo_name);
                active_ids.extend(Id::new(format!("{FED_MORPH_PREFIX}{slug}")).ok());
                incomplete_refresh = true;
                continue;
            }
        };
        let downstream_deps = discover_downstream_deps(&linked_root);
        let short_idx = load_linked_short_name_index(&linked_db);
        let mut incoming_cache: BTreeMap<String, Vec<(String, Option<String>)>> = BTreeMap::new();
        let mut mapping: BTreeMap<Id, Id> = BTreeMap::new();
        let mut cache: BTreeMap<String, FileImportIndex> = BTreeMap::new();
        for (cell_id, short, recv, crate_name) in &upstream {
            if let (Some(ref deps), Some(ref cname)) = (&downstream_deps, crate_name) {
                let norm = norm_crate_ident(cname);
                if !deps.contains(&norm) && !deps.contains(&cname.to_ascii_lowercase()) {
                    continue;
                }
            }
            let Some(hits) = short_idx.get(short) else {
                continue;
            };
            let Ok(src_id) = Id::new(cell_id.clone()) else {
                continue;
            };
            let hints = crate_name
                .as_ref()
                .map(|c| build_crate_hints(std::slice::from_ref(c)))
                .unwrap_or_default();
            'hits: for hit_id in hits {
                let callers = incoming_cache.entry(hit_id.clone()).or_insert_with(|| {
                    linked_db
                        .load_typed_incoming(
                            hit_id,
                            &["calls", "possible_calls", "references", "implements_method"],
                        )
                        .unwrap_or_default()
                        .into_iter()
                        .map(|(cid, _, _, _, rp, _, _, _, _)| (cid, rp))
                        .collect()
                });
                for (cid, rel_path) in callers {
                    if let Some(ref rp) = rel_path {
                        if !file_imports_symbol(
                            &linked_root,
                            rp,
                            &hints,
                            short,
                            recv.as_deref(),
                            &mut cache,
                        ) {
                            continue;
                        }
                    }
                    if let Ok(dst_id) = Id::new(cid.clone()) {
                        mapping.entry(src_id).or_insert(dst_id);
                        break 'hits;
                    }
                }
            }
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
    let fp = if incomplete_refresh {
        String::new()
    } else {
        compute_fed_fingerprint(repo_root, linked_repos)
    };
    db.space_store_mut()
        .set_meta(FED_FINGERPRINT_META_KEY, &fp)?;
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
        if !crate::federation_discover::is_initialized_codegraphen_db_ro(&db_path) {
            continue;
        }
        let Ok(linked_db) = CodeGraphDb::open_read_only(&db_path) else {
            continue;
        };
        let mut mapping: BTreeMap<Id, Id> = BTreeMap::new();
        let mut cache: BTreeMap<String, FileImportIndex> = BTreeMap::new();
        for (tid, lbl) in target_ids.iter().zip(target_labels.iter()) {
            if lbl.contains('[') {
                continue;
            }
            let short = normalize_short_name(lbl);
            if is_ignored_short_name(short) {
                continue;
            }
            match_symbol_mapping(
                &linked_db,
                &linked_root,
                tid,
                short,
                receiver_type_from_label(lbl),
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
        .filter(|n| !is_ignored_short_name(n))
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
        if !crate::federation_discover::is_initialized_codegraphen_db_ro(&db_path) {
            continue;
        }
        let Ok(linked_db) = CodeGraphDb::open_read_only(&db_path) else {
            continue;
        };
        let repo_name = repo_name_from_path(&linked_root, raw_repo);
        let mut crate_match_cache: BTreeMap<String, FileImportIndex> = BTreeMap::new();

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
                let recv = receiver_type_from_label(&hit.label);
                for (_cid, _kind, label, rel, rel_path, start_line, _conf, _is_test, _ctx) in
                    inc_callers
                {
                    if let Some(ref rp) = rel_path {
                        if !file_imports_symbol(
                            &linked_root,
                            rp,
                            &crate_hints,
                            name,
                            recv,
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

/// Deduplicates configured `linked_repos` with zero-config auto-discovered sibling /
/// `Cargo.toml` path-dep repositories by canonical path (configured entries take precedence).
pub(crate) fn resolve_effective_linked_repos(
    repo_root: &Path,
    configured: &[String],
    auto_discover: bool,
) -> Vec<String> {
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut out = Vec::new();
    let mut push_unique = |raw: String| {
        let resolved = resolve_linked_path(Some(repo_root), &raw);
        let key = resolved.canonicalize().unwrap_or(resolved);
        if seen.insert(key) {
            out.push(raw);
        }
    };
    for raw in configured {
        push_unique(raw.clone());
    }
    if auto_discover {
        for raw in crate::federation_discover::discover_auto_linked_repos(repo_root) {
            push_unique(raw);
        }
    }
    out
}

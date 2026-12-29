//! Incremental repository synchronization using parallel parsing,
//! a single atomic HigherGraphen `SpacePatch`, and row-level SQLite diffs.

use crate::analyzer::AnalyzerRegistry;
use crate::config::RepoConfig;
use crate::error::{CodeGraphenError, Result};
use crate::model::{ExtractedFile, ParseWarning, SyncReport};
use crate::storage::{ensure_self_gitignore, CodeGraphDb, IndexedFileRecord, SyncCommit};
use higher_graphen_core::{Confidence, Id, Provenance, SourceKind, SourceRef};
use higher_graphen_structure::space::{Cell, CellQuery, Incidence, IncidenceQuery, SpaceReader};
use ignore::{DirEntry, WalkBuilder};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::path::Path;

struct SyncLockGuard {
    _file: Option<File>,
}

fn acquire_sync_lock(db_path: &Path) -> Result<SyncLockGuard> {
    let parsed = crate::storage_open::parse_db_path(db_path)?;
    if parsed.is_read_only_uri() {
        return Err(CodeGraphenError::InvalidInput(format!(
            "cannot sync into read-only database URI: {}",
            db_path.display()
        )));
    }
    if parsed.disallows_create() && !parsed.fs_path.is_file() {
        return Err(CodeGraphenError::InvalidInput(format!(
            "index database not found at {} (URI mode forbids creating a new database)",
            db_path.display()
        )));
    }
    if parsed.is_memory {
        return Ok(SyncLockGuard { _file: None });
    }
    let fs_path = &parsed.fs_path;
    if let Some(parent) = fs_path.parent() {
        if !parent.as_os_str().is_empty() {
            if !parent.exists() {
                std::fs::create_dir_all(parent)?;
            }
            if !parent.join(".gitignore").exists() {
                ensure_self_gitignore(parent)?;
            }
        }
    }
    let mut lock_os: OsString = fs_path.as_os_str().to_os_string();
    lock_os.push(".sync.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_os)?;
    file.lock()?;
    Ok(SyncLockGuard { _file: Some(file) })
}

/// Stable HigherGraphen `Space` identifier used by `codegraphen`.
pub const CODE_SPACE_ID: &str = "space:codegraphen";

/// Synthetic `SourceRef.uri` assigned to unresolved placeholder symbol cells.
pub const UNRESOLVED_SOURCE_URI: &str = "codegraphen://unresolved";
/// Synthetic `SourceRef.uri` assigned to aggregated `Dimension(2)` crate container cells.
pub(crate) const CRATES_SOURCE_URI: &str = "codegraphen://crates";
/// Synthetic `SourceRef.uri` assigned to aggregated file/crate `depends_on` edges.
pub(crate) const DEPENDS_SOURCE_URI: &str = "codegraphen://depends";
/// Monotonic index/extractor format version persisted in SQLite `hg_meta`.
/// Bump whenever AST extraction, symbol IDs, edge semantics, context mapping, or
/// storage schema change so existing `.codegraphen/index.db` files rebuild cleanly
/// on the next sync.
pub const EXTRACTOR_VERSION: &str = "19";

pub(crate) struct DiskFile {
    pub(crate) rel_path: String,
    pub(crate) language: String,
    pub(crate) sha256: String,
    pub(crate) bytes: Vec<u8>,
}

/// Options controlling incremental repository synchronization.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SyncOptions {
    /// Skip files with syntax/UTF-8 errors (preserving their existing indexed state
    /// and watermark) and report them in `SyncReport::parse_warnings`.
    pub lenient: bool,
    /// Additional specification/DSL extensions (without leading dot) to index in `context:spec`.
    pub spec_extensions: Vec<String>,
}

/// Incrementally indexes or synchronizes `repo_root` into the SQLite database at `db_path`
/// using strict parse-error handling.
pub fn sync_repository(
    repo_root: &Path,
    db_path: &Path,
    registry: &AnalyzerRegistry,
) -> Result<SyncReport> {
    sync_repository_with_options(repo_root, db_path, registry, SyncOptions::default())
}

/// Incrementally indexes or synchronizes `repo_root` into the SQLite database at `db_path`
/// with explicit [`SyncOptions`].
pub fn sync_repository_with_options(
    repo_root: &Path,
    db_path: &Path,
    registry: &AnalyzerRegistry,
    options: SyncOptions,
) -> Result<SyncReport> {
    if !repo_root.is_dir() {
        return Err(CodeGraphenError::InvalidInput(format!(
            "repository path is not a directory: {}",
            repo_root.display()
        )));
    }

    let repo_config = if options.lenient {
        RepoConfig::load(repo_root, &options.spec_extensions)
    } else {
        RepoConfig::load_strict(repo_root, &options.spec_extensions)?
    };
    let config_warnings = repo_config.parse_warnings();
    let effective_linked = crate::federation::resolve_effective_linked_repos(
        repo_root,
        &repo_config.linked_repos,
        repo_config.auto_discover_federation,
    );
    let owned_registry;
    let effective_registry = if has_missing_spec_ext(registry, &repo_config.spec_extensions) {
        owned_registry = AnalyzerRegistry::with_spec_extensions(&repo_config.spec_extensions);
        &owned_registry
    } else {
        registry
    };

    let canonical_root = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf());
    let repo_root_str = canonical_root.to_string_lossy().into_owned();

    // Lock-free read-only fast path: skip advisory lock and SQLite writes completely
    // when an initialized writable DB is already up to date with disk and metadata.
    if crate::storage_open::db_file_exists(db_path) {
        let (scanned_initial, unindexed_initial) = scan_files(repo_root, effective_registry)?;
        let db = CodeGraphDb::open_read_write(db_path)?;
        let had_snapshot = db.has_snapshot()?;
        let stored_version = db.load_extractor_version()?;
        if had_snapshot && stored_version.as_deref() == Some(EXTRACTOR_VERSION) {
            let existing_files = db.load_indexed_files()?;
            let (added, modified, deleted, unchanged) =
                classify_changes(&existing_files, &scanned_initial);
            if added.is_empty()
                && modified.is_empty()
                && deleted.is_empty()
                && Id::new(CODE_SPACE_ID).is_ok_and(|sp| {
                    db.has_test_reach_view(&sp)
                        && crate::federation::federation_in_sync(
                            &db,
                            &sp,
                            repo_root,
                            &effective_linked,
                        )
                        && crate::sync_auto::auto_evidence_in_sync(
                            &db,
                            repo_root,
                            repo_config.auto_discover_evidence,
                        )
                })
                && db.sync_metadata_matches(&unindexed_initial, &[])?
                && db.load_repo_root()?.as_deref() == Some(repo_root_str.as_str())
            {
                if crate::storage_open::has_nonempty_wal_sidecar(db_path) {
                    crate::storage_sync::try_nonblocking_wal_checkpoint(
                        db.space_store().connection(),
                    );
                }
                let (_, unresolved_cells) = db.count_cells()?;
                return Ok(SyncReport {
                    files_unchanged: unchanged,
                    parse_warnings: config_warnings,
                    unresolved_cells,
                    ..SyncReport::default()
                });
            }
        }
    }

    // Serialize mutating syncs and cold/upgrade rebuilds across concurrent agents.
    let _sync_lock = acquire_sync_lock(db_path)?;
    let seeded_from_main = crate::worktree::seed_worktree_db_if_needed(repo_root, db_path);
    let mut db = CodeGraphDb::open_read_write(db_path)?;
    let had_snapshot = db.has_snapshot()?;
    let stored_version = db.load_extractor_version()?;
    let version_mismatch = stored_version.as_deref() != Some(EXTRACTOR_VERSION);
    let needs_full_reindex = version_mismatch && had_snapshot;
    let is_fresh_build = !had_snapshot || needs_full_reindex;
    let existing_files = if is_fresh_build {
        BTreeMap::new()
    } else {
        db.load_indexed_files()?
    };
    let (scanned, unindexed_extensions) = scan_files(repo_root, effective_registry)?;
    let (added, modified, deleted, unchanged) = classify_changes(&existing_files, &scanned);

    // Double-checked no-op fast path after acquiring the advisory lock.
    if !version_mismatch
        && added.is_empty()
        && modified.is_empty()
        && deleted.is_empty()
        && had_snapshot
    {
        db.save_sync_metadata(&unindexed_extensions, &[])?;
        db.save_repo_root(&repo_root_str)?;
        if let Ok(space_id) = Id::new(CODE_SPACE_ID) {
            let _ = db.ensure_test_reach_view(&space_id);
            let _ = crate::sync_auto::sync_auto_evidence(
                &mut db,
                &space_id,
                repo_root,
                repo_config.auto_discover_evidence,
            );
            let _ = crate::federation::sync_federated_morphisms(
                &mut db,
                &space_id,
                repo_root,
                &effective_linked,
            );
        }
        crate::storage_sync::try_nonblocking_wal_checkpoint(db.space_store().connection());
        let (_, unresolved_cells) = db.count_cells()?;
        return Ok(SyncReport {
            files_unchanged: unchanged,
            seeded_from_main,
            parse_warnings: config_warnings,
            unresolved_cells,
            ..SyncReport::default()
        });
    }

    let added_paths: BTreeSet<&str> = added.iter().map(|f| f.rel_path.as_str()).collect();
    let to_parse: Vec<&DiskFile> = added.iter().chain(modified.iter()).copied().collect();
    // Parse all added/modified files in parallel BEFORE mutating the graph or SQLite.
    let (parsed_files, mut parse_warnings) =
        parse_files_parallel(&to_parse, effective_registry, options.lenient)?;
    parse_warnings.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    let skipped_paths: BTreeSet<&str> =
        parse_warnings.iter().map(|w| w.rel_path.as_str()).collect();
    let skipped_files: Vec<String> = parse_warnings.iter().map(|w| w.rel_path.clone()).collect();
    let files_skipped = parse_warnings.len();

    // If only skipped files changed (lenient mode), leave SQLite graph untouched.
    // On an extractor upgrade with zero healthy files, keep the old index and version intact.
    if parsed_files.is_empty()
        && deleted.is_empty()
        && had_snapshot
        && (!needs_full_reindex || !scanned.is_empty())
    {
        db.save_sync_metadata(&unindexed_extensions, &skipped_files)?;
        db.save_repo_root(&repo_root_str)?;
        if let Ok(space_id) = Id::new(CODE_SPACE_ID) {
            let _ = crate::sync_auto::sync_auto_evidence(
                &mut db,
                &space_id,
                repo_root,
                repo_config.auto_discover_evidence,
            );
            let _ = crate::federation::sync_federated_morphisms(
                &mut db,
                &space_id,
                repo_root,
                &effective_linked,
            );
        }
        crate::storage_sync::try_nonblocking_wal_checkpoint(db.space_store().connection());
        let (_, unresolved_cells) = db.count_cells()?;
        parse_warnings.extend(config_warnings);
        return Ok(SyncReport {
            files_unchanged: unchanged,
            files_skipped,
            seeded_from_main,
            parse_warnings,
            unresolved_cells,
            ..SyncReport::default()
        });
    }

    let succeeded_files: Vec<&DiskFile> = to_parse
        .iter()
        .copied()
        .filter(|file| !skipped_paths.contains(file.rel_path.as_str()))
        .collect();
    let files_added = succeeded_files
        .iter()
        .filter(|file| added_paths.contains(file.rel_path.as_str()))
        .count();
    let files_modified = succeeded_files.len() - files_added;

    let space_id = Id::new(CODE_SPACE_ID)?;
    let deleted_set: BTreeSet<&str> = deleted.iter().map(String::as_str).collect();
    let replaced_uris: BTreeSet<&str> = parsed_files.iter().map(|f| f.rel_path.as_str()).collect();
    let workspace_crates = discover_workspace_crates(repo_root);
    let existing_mod_aliases = if is_fresh_build {
        Vec::new()
    } else {
        db.load_mod_path_aliases()?
    };
    let mut new_mod_path_aliases: Vec<(String, String, String)> = Vec::new();
    let mut new_rust_path_aliases: Vec<(String, String, String)> = Vec::new();
    let mut new_elixir_min_arities: BTreeMap<String, usize> = BTreeMap::new();
    let mut new_elixir_macros: BTreeSet<String> = BTreeSet::new();
    let mut new_elixir_privates: BTreeSet<String> = BTreeSet::new();
    for extracted in &parsed_files {
        for (mod_name, val) in &extracted.import_aliases {
            if let Some(target_rel) = val.strip_prefix("__path__:") {
                let entry = (
                    extracted.rel_path.clone(),
                    mod_name.clone(),
                    target_rel.to_owned(),
                );
                new_rust_path_aliases.push(entry.clone());
                new_mod_path_aliases.push(entry);
            } else if let Some((sym_id, min_arity)) =
                crate::analyzer::elixir_spec::decode_elixir_min_arity_entry(mod_name, val)
            {
                new_elixir_min_arities.insert(sym_id.to_owned(), min_arity);
                new_mod_path_aliases.push((
                    extracted.rel_path.clone(),
                    mod_name.clone(),
                    val.clone(),
                ));
            } else if let Some(sym_id) =
                crate::analyzer::elixir_spec::decode_elixir_macro_entry(mod_name, val)
            {
                new_elixir_macros.insert(sym_id.to_owned());
                new_mod_path_aliases.push((
                    extracted.rel_path.clone(),
                    mod_name.clone(),
                    val.clone(),
                ));
            } else if let Some(sym_id) =
                crate::analyzer::elixir_spec::decode_elixir_private_entry(mod_name, val)
            {
                new_elixir_privates.insert(sym_id.to_owned());
                new_mod_path_aliases.push((
                    extracted.rel_path.clone(),
                    mod_name.clone(),
                    val.clone(),
                ));
            } else if crate::analyzer::elixir_spec::decode_elixir_ref_hint_entry(mod_name, val)
                .is_some()
            {
                new_mod_path_aliases.push((
                    extracted.rel_path.clone(),
                    mod_name.clone(),
                    val.clone(),
                ));
            }
        }
    }
    let existing_mod_alias_set: BTreeSet<&(String, String, String)> =
        existing_mod_aliases.iter().collect();
    let has_new_mod_path_alias = new_rust_path_aliases
        .iter()
        .any(|a| !existing_mod_alias_set.contains(a));
    let mut changed_meta_cell_ids: BTreeSet<Id> = BTreeSet::new();
    let mut old_elixir_min_arities: BTreeMap<String, usize> = BTreeMap::new();
    let mut old_elixir_macros: BTreeSet<String> = BTreeSet::new();
    let mut old_elixir_privates: BTreeSet<String> = BTreeSet::new();
    for (decl, key, val) in &existing_mod_aliases {
        if !replaced_uris.contains(decl.as_str()) {
            continue;
        }
        if let Some((sym_id, old_min)) =
            crate::analyzer::elixir_spec::decode_elixir_min_arity_entry(key, val)
        {
            old_elixir_min_arities.insert(sym_id.to_owned(), old_min);
            let narrowed_or_removed = match new_elixir_min_arities.get(sym_id) {
                None => true,
                Some(&new_min) => new_min > old_min,
            };
            if narrowed_or_removed {
                if let Ok(id) = Id::new(sym_id) {
                    changed_meta_cell_ids.insert(id);
                }
            }
        } else if let Some(sym_id) =
            crate::analyzer::elixir_spec::decode_elixir_macro_entry(key, val)
        {
            old_elixir_macros.insert(sym_id.to_owned());
        } else if let Some(sym_id) =
            crate::analyzer::elixir_spec::decode_elixir_private_entry(key, val)
        {
            old_elixir_privates.insert(sym_id.to_owned());
        }
    }
    let mut widened_elixir_arity_names: BTreeSet<String> = BTreeSet::new();
    let sym_name_by_id: BTreeMap<&str, &str> = parsed_files
        .iter()
        .flat_map(|f| f.symbols.iter().map(|s| (s.id.as_str(), s.name.as_str())))
        .collect();
    for sym_id in old_elixir_macros
        .symmetric_difference(&new_elixir_macros)
        .chain(old_elixir_privates.symmetric_difference(&new_elixir_privates))
    {
        if let Ok(id) = Id::new(sym_id) {
            changed_meta_cell_ids.insert(id);
        }
        if let Some(def_short) = sym_name_by_id.get(sym_id.as_str()) {
            widened_elixir_arity_names.insert((*def_short).to_owned());
            if let Some((base, max_arity)) =
                crate::analyzer::elixir_spec::split_elixir_arity_name(def_short)
            {
                let min_a = match (
                    old_elixir_min_arities.get(sym_id),
                    new_elixir_min_arities.get(sym_id),
                ) {
                    (Some(&o), Some(&n)) => o.min(n),
                    (Some(&o), None) => o,
                    (None, Some(&n)) => n,
                    (None, None) => max_arity,
                };
                for arity in min_a..max_arity {
                    widened_elixir_arity_names.insert(
                        crate::analyzer::elixir_spec::format_elixir_arity_name(base, arity),
                    );
                }
            }
        }
    }
    for (sym_id, &new_min) in &new_elixir_min_arities {
        if let Some(def_short) = sym_name_by_id.get(sym_id.as_str()) {
            if let Some((base, max_arity)) =
                crate::analyzer::elixir_spec::split_elixir_arity_name(def_short)
            {
                let upper = old_elixir_min_arities
                    .get(sym_id)
                    .copied()
                    .unwrap_or(max_arity);
                if new_min < upper {
                    for arity in new_min..upper {
                        widened_elixir_arity_names.insert(
                            crate::analyzer::elixir_spec::format_elixir_arity_name(base, arity),
                        );
                    }
                }
            }
        }
    }
    let (symbol_index, old_is_test_by_id, old_elixir_method_exec) = if is_fresh_build {
        (
            build_symbol_index(
                &[],
                &existing_files,
                &deleted_set,
                &replaced_uris,
                &parsed_files,
                workspace_crates,
                &existing_mod_aliases,
            ),
            BTreeMap::new(),
            BTreeMap::new(),
        )
    } else {
        let rows = db.load_symbol_index_rows(&space_id)?;
        let old_tests: BTreeMap<String, bool> = rows
            .iter()
            .filter(|r| replaced_uris.contains(r.source_uri.as_str()))
            .map(|r| {
                (
                    r.cell_id.clone(),
                    r.is_test || crate::storage::is_test_rel_path(&r.source_uri),
                )
            })
            .collect();
        let old_elixir_protocol_owners: BTreeSet<String> = rows
            .iter()
            .filter(|r| {
                r.cell_type == "code.interface"
                    && existing_files.get(&r.source_uri).is_some_and(|rec| {
                        crate::sync_rules::language_family(&rec.language) == "elixir"
                    })
            })
            .map(|r| r.label.clone())
            .collect();
        let old_exec: BTreeMap<String, bool> = rows
            .iter()
            .filter(|r| {
                r.cell_type == "code.method"
                    && existing_files.get(&r.source_uri).is_some_and(|rec| {
                        crate::sync_rules::language_family(&rec.language) == "elixir"
                    })
            })
            .map(|r| {
                let exec = r.label.rsplit_once("::").is_some_and(|(owner, _)| {
                    owner.ends_with(']') || old_elixir_protocol_owners.contains(owner)
                });
                (r.cell_id.clone(), exec)
            })
            .collect();
        (
            build_symbol_index(
                &rows,
                &existing_files,
                &deleted_set,
                &replaced_uris,
                &parsed_files,
                workspace_crates,
                &existing_mod_aliases,
            ),
            old_tests,
            old_exec,
        )
    };
    if !old_elixir_method_exec.is_empty() {
        for entry in &symbol_index.entries {
            if entry.language_family != "elixir" || entry.cell_type != "code.method" {
                continue;
            }
            if old_elixir_method_exec
                .get(entry.id.as_str())
                .is_some_and(|&old_exec| {
                    old_exec != symbol_index.is_elixir_executable_callable(entry)
                })
            {
                changed_meta_cell_ids.insert(entry.id.clone());
                let short = entry
                    .qualified_name
                    .rsplit("::")
                    .next()
                    .unwrap_or(&entry.qualified_name);
                widened_elixir_arity_names.insert(short.to_owned());
                if let Some((base, max_arity)) =
                    crate::analyzer::elixir_spec::split_elixir_arity_name(short)
                {
                    let min_a = match (
                        old_elixir_min_arities.get(entry.id.as_str()),
                        new_elixir_min_arities.get(entry.id.as_str()),
                    ) {
                        (Some(&o), Some(&n)) => o.min(n),
                        (Some(&o), None) => o,
                        (None, Some(&n)) => n,
                        (None, None) => max_arity,
                    };
                    for arity in min_a..max_arity {
                        widened_elixir_arity_names.insert(
                            crate::analyzer::elixir_spec::format_elixir_arity_name(base, arity),
                        );
                    }
                }
            }
        }
    }
    if !old_is_test_by_id.is_empty() {
        for file in &parsed_files {
            let is_elixir = file.language == "elixir";
            for sym in &file.symbols {
                if sym.kind == crate::model::SymbolKind::File {
                    continue;
                }
                if old_is_test_by_id
                    .get(&sym.id)
                    .is_some_and(|&old_test| old_test != sym.is_test)
                {
                    if let Ok(id) = Id::new(sym.id.as_str()) {
                        changed_meta_cell_ids.insert(id);
                    }
                    if is_elixir {
                        if let Some((base, max_arity)) =
                            crate::analyzer::elixir_spec::split_elixir_arity_name(&sym.name)
                        {
                            let min_a = match (
                                old_elixir_min_arities.get(&sym.id),
                                new_elixir_min_arities.get(&sym.id),
                            ) {
                                (Some(&o), Some(&n)) => o.min(n),
                                (Some(&o), None) => o,
                                (None, Some(&n)) => n,
                                (None, None) => max_arity,
                            };
                            for arity in min_a..max_arity {
                                widened_elixir_arity_names.insert(
                                    crate::analyzer::elixir_spec::format_elixir_arity_name(
                                        base, arity,
                                    ),
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    let mut drop_inc_ids = BTreeSet::new();
    let mut existing_changed_cells = Vec::new();
    if !is_fresh_build {
        for uri in deleted_set.iter().chain(replaced_uris.iter()) {
            let incs = db.space_store().query_incidences_view(
                &IncidenceQuery::new()
                    .in_space(space_id.clone())
                    .with_source_uri(*uri),
            )?;
            for inc in incs {
                drop_inc_ids.insert(inc.id);
            }
            existing_changed_cells.extend(
                db.space_store().query_cells_view(
                    &CellQuery::new()
                        .in_space(space_id.clone())
                        .with_source_uri(*uri),
                )?,
            );
        }
    }

    let existing_changed_ids: BTreeSet<Id> = existing_changed_cells
        .iter()
        .map(|c| c.id.clone())
        .collect();
    let defined = crate::sync_phases::build_defined_cells_and_payloads(&space_id, &parsed_files)?;
    let keep_cell_ids = defined.keep_cell_ids;
    let new_defined_cells = defined.new_defined_cells;
    let new_payloads = defined.new_payloads;
    let mut doomed_cell_ids = crate::sync_phases::collect_doomed_cells(
        existing_changed_cells,
        &deleted_set,
        &keep_cell_ids,
    );

    let accepted_resolutions = if is_fresh_build && !needs_full_reindex {
        Vec::new()
    } else {
        db.space_store()
            .list_accepted_resolutions(&space_id, None, None)?
    };
    let accepted_pairs: BTreeSet<(String, String, String)> = accepted_resolutions
        .iter()
        .map(|r| {
            (
                r.from_cell_id.as_str().to_owned(),
                r.target_cell_id.as_str().to_owned(),
                r.relation_type.clone(),
            )
        })
        .collect();

    let (mut needed_stubs, mut new_incidences) =
        crate::sync_phases::resolve_parsed_relations_parallel(
            &space_id,
            &parsed_files,
            &symbol_index,
            &accepted_pairs,
        )?;

    let res_ctx = crate::sync_phases::ResolutionSyncCtx {
        db: &db,
        space_id: &space_id,
        accepted_resolutions: &accepted_resolutions,
        doomed_cell_ids: &doomed_cell_ids,
        keep_cell_ids: &keep_cell_ids,
        needs_full_reindex: is_fresh_build,
    };
    let stale_resolution_keys = crate::sync_phases::reconcile_accepted_resolutions(
        &res_ctx,
        &mut new_incidences,
        &mut drop_inc_ids,
    )?;

    let rebound_uris = if !is_fresh_build {
        let rebind_ctx = crate::sync_rebind::RebindContext {
            db: &db,
            space_id: &space_id,
            repo_root,
            registry: effective_registry,
            index: &symbol_index,
            existing_files: &existing_files,
            existing_mod_aliases: &existing_mod_aliases,
            existing_changed_ids: &existing_changed_ids,
            deleted_set: &deleted_set,
            replaced_uris: &replaced_uris,
            parsed_files: &parsed_files,
            doomed_cell_ids: &doomed_cell_ids,
            changed_meta_cell_ids: &changed_meta_cell_ids,
            widened_elixir_arity_names: &widened_elixir_arity_names,
            accepted_pairs: &accepted_pairs,
            has_new_mod_path_alias,
        };
        crate::sync_rebind::rebind_incremental_callers(
            &rebind_ctx,
            &mut drop_inc_ids,
            &mut needed_stubs,
            &mut new_incidences,
        )?
    } else {
        BTreeSet::new()
    };

    let mut live_files: BTreeSet<String> = existing_files
        .keys()
        .filter(|rel| !deleted_set.contains(rel.as_str()))
        .cloned()
        .collect();
    for file in &parsed_files {
        live_files.insert(file.rel_path.clone());
    }
    let crates_ctx = crate::sync_phases::CratesSyncCtx {
        db: &db,
        space_id: &space_id,
        symbol_index: &symbol_index,
        live_files: &live_files,
        parsed_files: &parsed_files,
        new_payloads: &new_payloads,
        deleted_set: &deleted_set,
        replaced_uris: &replaced_uris,
        rebound_uris: &rebound_uris,
        needs_full_reindex: is_fresh_build,
    };
    let crate_cells = crate::sync_phases::reconcile_crates_and_depends(
        &crates_ctx,
        &mut drop_inc_ids,
        &mut doomed_cell_ids,
        &mut new_incidences,
    )?;
    drop((
        symbol_index,
        live_files,
        keep_cell_ids,
        existing_changed_ids,
        accepted_resolutions,
        accepted_pairs,
        rebound_uris,
    ));

    let face_cells = crate::sync_phases::reconcile_module_faces(
        &db,
        &space_id,
        &parsed_files,
        is_fresh_build,
        &mut doomed_cell_ids,
    )?;

    let boundary_cells = {
        let sources_by_path: BTreeMap<&str, &str> = succeeded_files
            .iter()
            .filter_map(|f| {
                std::str::from_utf8(&f.bytes)
                    .ok()
                    .map(|s| (f.rel_path.as_str(), s))
            })
            .collect();
        let boundary_ctx = crate::boundary::BoundarySyncCtx {
            db: &db,
            space_id: &space_id,
            repo_root,
            existing_files: &existing_files,
            deleted_set: &deleted_set,
            replaced_uris: &replaced_uris,
            parsed_files: &parsed_files,
            sources_by_path: &sources_by_path,
            needs_full_reindex: is_fresh_build,
        };
        crate::boundary::reconcile_boundaries(
            &boundary_ctx,
            &mut drop_inc_ids,
            &mut doomed_cell_ids,
            &mut new_incidences,
        )?
    };

    let patch = crate::sync_phases::assemble_sync_patch(crate::sync_phases::PatchAssembly {
        space_id: space_id.clone(),
        drop_inc_ids,
        crate_cells,
        new_defined_cells,
        boundary_cells,
        face_cells,
        needed_stubs,
        new_incidences,
        doomed_cell_ids,
    });

    let upserted_files: Vec<IndexedFileRecord> = succeeded_files
        .iter()
        .map(|file| IndexedFileRecord {
            rel_path: file.rel_path.clone(),
            sha256: file.sha256.clone(),
            language: file.language.clone(),
        })
        .collect();
    let replace_payload_files: Vec<String> =
        parsed_files.iter().map(|f| f.rel_path.clone()).collect();
    // Free large intermediate parsing/scanning buffers before SQLite transaction & PatchTracker.
    drop((
        succeeded_files,
        to_parse,
        added_paths,
        skipped_paths,
        deleted_set,
        replaced_uris,
        added,
        modified,
        existing_mod_alias_set,
    ));
    drop((scanned, parsed_files, existing_files, existing_mod_aliases));
    let zset_delta = if !is_fresh_build {
        Some(patch.to_zset_delta(db.space_store())?)
    } else {
        None
    };
    let receipt = db.commit_sync(SyncCommit {
        space_id: &space_id,
        upserted_files: &upserted_files,
        deleted_files: &deleted,
        replace_payload_files: &replace_payload_files,
        new_payloads: &new_payloads,
        patch,
        unresolved_uri: UNRESOLVED_SOURCE_URI,
        unindexed_extensions: &unindexed_extensions,
        skipped_files: &skipped_files,
        reset_all: needs_full_reindex,
        extractor_version: EXTRACTOR_VERSION,
        stale_resolution_keys: &stale_resolution_keys,
        new_mod_path_aliases: &new_mod_path_aliases,
        repo_root: Some(&repo_root_str),
        zset_delta: zset_delta.as_ref(),
    })?;

    let _ = crate::sync_auto::sync_auto_evidence(
        &mut db,
        &space_id,
        repo_root,
        repo_config.auto_discover_evidence,
    );
    let _ = crate::federation::sync_federated_morphisms(
        &mut db,
        &space_id,
        repo_root,
        &effective_linked,
    );
    crate::storage_sync::try_nonblocking_wal_checkpoint(db.space_store().connection());

    let (_, unresolved_cells) = db.count_cells()?;

    parse_warnings.extend(config_warnings);
    Ok(SyncReport {
        files_added,
        files_modified,
        files_deleted: deleted.len(),
        files_unchanged: unchanged,
        files_skipped,
        seeded_from_main,
        reindexed: needs_full_reindex,
        parse_warnings,
        cells_added: receipt.added_cell_ids.len(),
        cells_updated: receipt.updated_cell_ids.len(),
        cells_removed: receipt.removed_cell_ids.len(),
        incidences_added: receipt.added_incidence_ids.len(),
        incidences_updated: receipt.updated_incidence_ids.len(),
        incidences_removed: receipt.removed_incidence_ids.len(),
        unresolved_cells,
    })
}

fn parse_files_parallel(
    files: &[&DiskFile],
    registry: &AnalyzerRegistry,
    lenient: bool,
) -> Result<(Vec<ExtractedFile>, Vec<ParseWarning>)> {
    if files.len() < 8 {
        return parse_chunk(files, registry, lenient);
    }

    let workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .clamp(1, 8)
        .min(files.len());
    let chunk_size = files.len().div_ceil(workers);
    let chunks: Vec<&[&DiskFile]> = files.chunks(chunk_size).collect();

    let chunk_results: Vec<Result<(Vec<ExtractedFile>, Vec<ParseWarning>)>> =
        std::thread::scope(|scope| {
            let handles: Vec<_> = chunks
                .into_iter()
                .map(|chunk| scope.spawn(move || parse_chunk(chunk, registry, lenient)))
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().map_err(|_| {
                        CodeGraphenError::InvalidInput("parser worker thread panicked".to_owned())
                    })?
                })
                .collect()
        });

    let mut extracted = Vec::with_capacity(files.len());
    let mut warnings = Vec::new();
    for batch in chunk_results {
        let (ok_files, warn_files) = batch?;
        extracted.extend(ok_files);
        warnings.extend(warn_files);
    }
    Ok((extracted, warnings))
}

fn parse_chunk(
    chunk: &[&DiskFile],
    registry: &AnalyzerRegistry,
    lenient: bool,
) -> Result<(Vec<ExtractedFile>, Vec<ParseWarning>)> {
    let mut extracted = Vec::with_capacity(chunk.len());
    let mut warnings = Vec::new();
    for file in chunk {
        match parse_one(file, registry) {
            Ok(parsed) => extracted.push(parsed),
            Err(CodeGraphenError::Parse { path, reason }) if lenient => {
                warnings.push(ParseWarning {
                    rel_path: path,
                    reason,
                });
            }
            Err(err) => return Err(err),
        }
    }
    Ok((extracted, warnings))
}

fn parse_one(file: &DiskFile, registry: &AnalyzerRegistry) -> Result<ExtractedFile> {
    let content = std::str::from_utf8(&file.bytes).map_err(|err| CodeGraphenError::Parse {
        path: file.rel_path.clone(),
        reason: format!("file is not valid UTF-8: {err}"),
    })?;
    let analyzer = registry
        .analyzer_for_path(Path::new(&file.rel_path))
        .ok_or_else(|| {
            CodeGraphenError::InvalidInput(format!("no analyzer for {}", file.rel_path))
        })?;
    let mut extracted = analyzer.extract_file(&file.rel_path, content)?;
    // `sync` stores empty snippets in SQLite (lazy disk hydration on read); free them immediately.
    for sym in &mut extracted.symbols {
        sym.snippet = String::new();
    }
    Ok(extracted)
}

pub(crate) fn should_descend(entry: &DirEntry) -> bool {
    if entry.depth() == 0 {
        return true;
    }
    let name = entry.file_name().to_str().unwrap_or("");
    if entry.file_type().is_some_and(|ft| ft.is_dir()) {
        if name.starts_with('.') {
            return false;
        }
        return !matches!(
            name,
            "target"
                | "node_modules"
                | "venv"
                | "__pycache__"
                | "dist"
                | "build"
                | "out"
                | "coverage"
                | "vendor"
                | "Pods"
                | "DerivedData"
        );
    }
    true
}

fn has_missing_spec_ext(registry: &AnalyzerRegistry, spec_exts: &[String]) -> bool {
    spec_exts.iter().any(|ext| {
        registry
            .analyzer_for_path(Path::new(&format!("probe.{ext}")))
            .is_none()
    })
}

fn is_ignored_non_code_ext(ext: &str) -> bool {
    matches!(
        ext,
        "lock"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "svg"
            | "ico"
            | "pdf"
            | "zip"
            | "gz"
            | "tar"
            | "xz"
            | "wasm"
            | "db"
            | "sqlite"
            | "sqlite3"
            | "json"
            | "toml"
            | "yaml"
            | "yml"
            | "ini"
            | "cfg"
            | "txt"
            | "csv"
            | "tsv"
            | "html"
            | "css"
            | "scss"
            | "map"
            | "o"
            | "so"
            | "dylib"
            | "a"
            | "exe"
            | "dll"
            | "bin"
            | "ttf"
            | "otf"
            | "woff"
            | "woff2"
            | "mp3"
            | "mp4"
            | "wav"
            | "mov"
            | "xml"
            | "gitignore"
            | "gitattributes"
            | "editorconfig"
            | "env"
            | "example"
            | "bak"
            | "tmp"
            | "log"
            | "sum"
    )
}

#[allow(clippy::type_complexity)]
fn scan_files(
    repo_root: &Path,
    registry: &AnalyzerRegistry,
) -> Result<(BTreeMap<String, DiskFile>, BTreeMap<String, usize>)> {
    let mut unindexed: BTreeMap<String, usize> = BTreeMap::new();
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
    let mut candidates: Vec<(String, std::path::PathBuf, String)> = Vec::new();
    for entry in walker.build() {
        let entry = entry.map_err(|err| CodeGraphenError::Io(std::io::Error::other(err)))?;
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Some(analyzer) = registry.analyzer_for_path(entry.path()) else {
            if let Some(ext) = entry.path().extension().and_then(|e| e.to_str()) {
                let norm = ext.to_ascii_lowercase();
                if !norm.is_empty() && !is_ignored_non_code_ext(&norm) {
                    *unindexed.entry(norm).or_insert(0) += 1;
                }
            }
            continue;
        };
        let rel = entry
            .path()
            .strip_prefix(repo_root)
            .map_err(|err| CodeGraphenError::InvalidInput(err.to_string()))?;
        let rel_path = rel.to_string_lossy().replace('\\', "/");
        candidates.push((
            rel_path,
            entry.into_path(),
            analyzer.language_id().to_owned(),
        ));
    }
    let files = crate::sync_phases::read_disk_files_parallel(&candidates)?;
    Ok((files, unindexed))
}

fn classify_changes<'a>(
    existing: &BTreeMap<String, IndexedFileRecord>,
    scanned: &'a BTreeMap<String, DiskFile>,
) -> (Vec<&'a DiskFile>, Vec<&'a DiskFile>, Vec<String>, usize) {
    let mut added = Vec::new();
    let mut modified = Vec::new();
    let mut unchanged = 0usize;
    for (rel_path, disk) in scanned {
        match existing.get(rel_path) {
            None => added.push(disk),
            Some(prev) if prev.sha256 != disk.sha256 || prev.language != disk.language => {
                modified.push(disk)
            }
            Some(_) => unchanged += 1,
        }
    }
    let deleted: Vec<String> = existing
        .keys()
        .filter(|rel_path| !scanned.contains_key(*rel_path))
        .cloned()
        .collect();
    (added, modified, deleted, unchanged)
}

pub(crate) fn compact_inc_id(raw_key: &str) -> Result<Id> {
    let hex = sha256_hex(raw_key.as_bytes());
    Ok(Id::new(format!("i:{}", &hex[..20]))?)
}

pub(crate) fn code_provenance_uri_only(rel_path: &str) -> Result<Provenance> {
    Ok(Provenance::new(
        SourceRef::new(SourceKind::Code).with_uri(rel_path)?,
        Confidence::new(1.0)?,
    ))
}

pub(crate) fn code_provenance(rel_path: &str, local_id: &str) -> Result<Provenance> {
    Ok(Provenance::new(
        SourceRef::new(SourceKind::Code)
            .with_uri(rel_path)?
            .with_source_local_id(local_id)?,
        Confidence::new(1.0)?,
    ))
}

pub(crate) fn cell_source_uri(cell: &Cell) -> &str {
    cell.provenance
        .as_ref()
        .and_then(|p| p.source.uri.as_deref())
        .unwrap_or("")
}

pub(crate) fn inc_source_uri(inc: &Incidence) -> &str {
    inc.provenance
        .as_ref()
        .and_then(|p| p.source.uri.as_deref())
        .unwrap_or("")
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub(crate) use crate::sync_resolve::{build_symbol_index, SymbolIndex};
pub(crate) use crate::sync_rules::{
    is_generic_method_name, language_family_for_id, make_unresolved_cell, resolve_relation,
};
pub(crate) use crate::sync_workspace::{crate_group_for_file, discover_workspace_crates};

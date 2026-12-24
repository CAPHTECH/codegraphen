//! Incremental repository synchronization using parallel parsing,
//! a single atomic HigherGraphen `SpacePatch`, and row-level SQLite diffs.

use crate::analyzer::AnalyzerRegistry;
use crate::config::RepoConfig;
use crate::error::{CodeGraphenError, Result};
use crate::model::{
    ExtractedFile, ExtractedRelation, ParseWarning, RelationTarget, SymbolKind, SymbolPayload,
    SymbolRefTarget, SyncReport,
};
use crate::storage::{
    accepted_incidence_id, build_accepted_incidence, ensure_self_gitignore, is_test_rel_path,
    CodeGraphDb, IndexedFileRecord, SyncCommit,
};
use higher_graphen_core::{Confidence, Id, Provenance, SourceKind, SourceRef};
use higher_graphen_structure::space::{
    Cell, CellQuery, DanglingPolicy, Incidence, IncidenceOrientation, IncidenceQuery, SpacePatch,
    SpaceReader, TraversalDirection,
};
use ignore::{DirEntry, WalkBuilder};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::path::Path;

struct SyncLockGuard {
    _file: File,
}

fn acquire_sync_lock(db_path: &Path) -> Result<SyncLockGuard> {
    if let Some(parent) = db_path.parent() {
        if !parent.as_os_str().is_empty() {
            if !parent.exists() {
                std::fs::create_dir_all(parent)?;
            }
            if !parent.join(".gitignore").exists() {
                ensure_self_gitignore(parent)?;
            }
        }
    }
    let mut lock_os: OsString = db_path.as_os_str().to_os_string();
    lock_os.push(".sync.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_os)?;
    file.lock()?;
    Ok(SyncLockGuard { _file: file })
}

/// Stable HigherGraphen `Space` identifier used by `codegraphen`.
pub const CODE_SPACE_ID: &str = "space:codegraphen";
/// Synthetic `SourceRef.uri` assigned to unresolved placeholder symbol cells.
pub const UNRESOLVED_SOURCE_URI: &str = "codegraphen://unresolved";
/// Monotonic index/extractor format version persisted in SQLite `hg_meta`.
/// Bump whenever AST extraction, symbol IDs, edge semantics, context mapping, or
/// storage schema change so existing `.codegraphen/index.db` files rebuild cleanly
/// on the next sync.
pub const EXTRACTOR_VERSION: &str = "5";

struct DiskFile {
    rel_path: String,
    language: String,
    sha256: String,
    bytes: Vec<u8>,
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

    let repo_config = RepoConfig::load(repo_root, &options.spec_extensions);
    let owned_registry;
    let effective_registry = if has_missing_spec_ext(registry, &repo_config.spec_extensions) {
        owned_registry = AnalyzerRegistry::with_spec_extensions(&repo_config.spec_extensions);
        &owned_registry
    } else {
        registry
    };

    let (scanned_initial, unindexed_initial) = scan_files(repo_root, effective_registry)?;

    // Lock-free read-only fast path: skip advisory lock and SQLite writes completely
    // when an initialized DB is already up to date with disk and metadata.
    if db_path.is_file() {
        let db = CodeGraphDb::open(db_path)?;
        let had_snapshot = db.has_snapshot()?;
        let stored_version = db.load_extractor_version()?;
        if had_snapshot && stored_version.as_deref() == Some(EXTRACTOR_VERSION) {
            let existing_files = db.load_indexed_files()?;
            let (added, modified, deleted, unchanged) =
                classify_changes(&existing_files, &scanned_initial);
            if added.is_empty()
                && modified.is_empty()
                && deleted.is_empty()
                && db.sync_metadata_matches(&unindexed_initial, &[])?
            {
                let (_, unresolved_cells) = db.count_cells()?;
                return Ok(SyncReport {
                    files_unchanged: unchanged,
                    unresolved_cells,
                    ..SyncReport::default()
                });
            }
        }
    }

    // Serialize mutating syncs and cold/upgrade rebuilds across concurrent agents.
    let _sync_lock = acquire_sync_lock(db_path)?;
    let seeded_from_main = crate::worktree::seed_worktree_db_if_needed(repo_root, db_path);
    let mut db = CodeGraphDb::open(db_path)?;
    let had_snapshot = db.has_snapshot()?;
    let stored_version = db.load_extractor_version()?;
    let version_mismatch = stored_version.as_deref() != Some(EXTRACTOR_VERSION);
    let needs_full_reindex = version_mismatch && had_snapshot;
    let existing_files = if needs_full_reindex {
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
        let (_, unresolved_cells) = db.count_cells()?;
        return Ok(SyncReport {
            files_unchanged: unchanged,
            seeded_from_main,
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
        let (_, unresolved_cells) = db.count_cells()?;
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
    let symbol_index = if needs_full_reindex {
        build_symbol_index(
            &[],
            &existing_files,
            &deleted_set,
            &replaced_uris,
            &parsed_files,
            workspace_crates,
        )
    } else {
        let rows = db.load_symbol_index_rows(&space_id)?;
        build_symbol_index(
            &rows,
            &existing_files,
            &deleted_set,
            &replaced_uris,
            &parsed_files,
            workspace_crates,
        )
    };

    let mut drop_inc_ids = BTreeSet::new();
    let mut existing_changed_cells = Vec::new();
    if !needs_full_reindex {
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

    let mut keep_cell_ids = BTreeSet::new();
    let mut new_defined_cells = Vec::new();
    let mut new_payloads = Vec::new();
    for extracted in &parsed_files {
        let file_is_spec = matches!(extracted.language.as_str(), "markdown" | "spec");
        for sym in &extracted.symbols {
            let cell_id = Id::new(sym.id.clone())?;
            keep_cell_ids.insert(cell_id.clone());
            let prov = code_provenance(&extracted.rel_path, &sym.qualified_name)?;
            let context_name = if file_is_spec || sym.kind.is_spec() {
                "context:spec"
            } else if sym.is_test {
                "context:test"
            } else {
                "context:code"
            };
            new_defined_cells.push(
                Cell::new(cell_id, space_id.clone(), 0, sym.kind.cell_type())
                    .with_label(sym.qualified_name.clone())
                    .with_context(Id::new(context_name)?)
                    .with_provenance(prov),
            );
            new_payloads.push(SymbolPayload {
                id: sym.id.clone(),
                rel_path: extracted.rel_path.clone(),
                language: extracted.language.clone(),
                kind: sym.kind.as_str().to_owned(),
                name: sym.name.clone(),
                qualified_name: sym.qualified_name.clone(),
                start_line: sym.start_line,
                end_line: sym.end_line,
                signature: sym.signature.clone(),
                snippet: sym.snippet.clone(),
                is_test: sym.is_test,
            });
        }
    }

    let doomed_cell_ids: BTreeSet<Id> = existing_changed_cells
        .into_iter()
        .filter(|cell| {
            cell.cell_type != "code.unresolved"
                && (deleted_set.contains(cell_source_uri(cell))
                    || !keep_cell_ids.contains(&cell.id))
        })
        .map(|cell| cell.id)
        .collect();

    let accepted_resolutions = db
        .space_store()
        .list_accepted_resolutions(&space_id, None, None)?;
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

    let mut needed_stubs: BTreeMap<Id, Cell> = BTreeMap::new();
    let mut new_incidences: BTreeMap<Id, Incidence> = BTreeMap::new();
    for extracted in &parsed_files {
        for rel in &extracted.relations {
            let incs = resolve_relation(
                &space_id,
                extracted,
                rel,
                &symbol_index,
                &accepted_pairs,
                &mut needed_stubs,
            )?;
            for inc in incs {
                new_incidences.insert(inc.id.clone(), inc);
            }
        }
    }

    // Reconcile persisted accepted resolutions: materialize surviving resolutions and
    // prune stale resolutions whose source or target symbol was deleted.
    let mut stale_resolution_keys = Vec::new();
    for res in &accepted_resolutions {
        let from_alive = !doomed_cell_ids.contains(&res.from_cell_id)
            && (keep_cell_ids.contains(&res.from_cell_id)
                || (!needs_full_reindex
                    && db.space_store().get_cell(&res.from_cell_id)?.is_some()));
        let target_alive = !doomed_cell_ids.contains(&res.target_cell_id)
            && (keep_cell_ids.contains(&res.target_cell_id)
                || (!needs_full_reindex
                    && db.space_store().get_cell(&res.target_cell_id)?.is_some()));
        if from_alive && target_alive {
            let inc = build_accepted_incidence(&space_id, res)?;
            new_incidences.insert(inc.id.clone(), inc);
            if res.relation_type == "calls" && !needs_full_reindex {
                for poss_id in db.load_possible_calls_between(
                    &space_id,
                    res.from_cell_id.as_str(),
                    res.target_cell_id.as_str(),
                )? {
                    drop_inc_ids.insert(poss_id);
                }
            }
        } else {
            stale_resolution_keys.push(res.resolution_key.clone());
            if !needs_full_reindex {
                let inc_id = accepted_incidence_id(
                    res.from_cell_id.as_str(),
                    res.target_cell_id.as_str(),
                    &res.relation_type,
                )?;
                if db.space_store().get_incidence(&inc_id)?.is_some() {
                    drop_inc_ids.insert(inc_id);
                }
            }
        }
    }

    if !needs_full_reindex {
        let mut candidate_rebinds: BTreeMap<Id, Incidence> = BTreeMap::new();
        for doomed_id in &doomed_cell_ids {
            for inc in db.space_store().incident_edges(
                &space_id,
                doomed_id,
                TraversalDirection::Incoming,
                &[],
            )? {
                if !drop_inc_ids.contains(&inc.id) {
                    candidate_rebinds.insert(inc.id.clone(), inc);
                }
            }
        }
        if !parsed_files.is_empty() {
            for inc in db.load_unresolved_incoming_incidences(&space_id, UNRESOLVED_SOURCE_URI)? {
                if !drop_inc_ids.contains(&inc.id) {
                    candidate_rebinds.insert(inc.id.clone(), inc);
                }
            }
        }
        for inc in candidate_rebinds.values() {
            if let Some(rebound) = maybe_rebind_incidence(
                db.space_store(),
                &space_id,
                inc,
                &doomed_cell_ids,
                &existing_files,
                effective_registry,
                &symbol_index,
                &mut needed_stubs,
            )? {
                new_incidences.insert(rebound.id.clone(), rebound);
            }
        }
    }

    // Build ONE atomic SpacePatch in dependency-safe order.
    let mut patch = SpacePatch::new(space_id.clone()).with_dangling_policy(DanglingPolicy::Reject);
    for inc_id in drop_inc_ids {
        patch = patch.remove_incidence(inc_id);
    }
    for cell in new_defined_cells {
        patch = patch.upsert_cell(cell);
    }
    for stub in needed_stubs.into_values() {
        patch = patch.upsert_cell(stub);
    }
    for inc in new_incidences.into_values() {
        patch = patch.upsert_incidence(inc);
    }
    for cell_id in doomed_cell_ids {
        patch = patch.remove_cell(cell_id);
    }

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
    })?;

    let (_, unresolved_cells) = db.count_cells()?;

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
    analyzer.extract_file(&file.rel_path, content)
}

fn should_descend(entry: &DirEntry) -> bool {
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
    let mut files = BTreeMap::new();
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
        let bytes = std::fs::read(entry.path())?;
        let sha256 = sha256_hex(&bytes);
        files.insert(
            rel_path.clone(),
            DiskFile {
                rel_path,
                language: analyzer.language_id().to_owned(),
                sha256,
                bytes,
            },
        );
    }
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

fn language_family(lang: &str) -> &'static str {
    match lang {
        "typescript" | "tsx" | "javascript" => "js_ts",
        "rust" => "rust",
        "python" => "python",
        "go" => "go",
        "kotlin" => "kotlin",
        "swift" => "swift",
        "php" => "php",
        "markdown" | "spec" => "spec",
        _ => "other",
    }
}

enum ResolveOutcome {
    Unique(Id),
    Ambiguous(Vec<Id>),
    Unresolved,
}

#[derive(Clone)]
struct SymbolEntry {
    id: Id,
    rel_path: String,
    cell_type: String,
    qualified_name: String,
    is_test: bool,
    language_family: &'static str,
}

impl SymbolEntry {
    fn matches_type_method(&self, ty: &str, method: &str) -> bool {
        let exact = format!("{ty}::{method}");
        if self.qualified_name == exact || self.qualified_name.ends_with(&format!("::{exact}")) {
            return true;
        }
        let trait_prefix = format!("{ty}[");
        let suffix = format!("]::{method}");
        if let Some(rest) = self.qualified_name.strip_prefix(&trait_prefix).or_else(|| {
            self.qualified_name
                .split_once(&format!("::{trait_prefix}"))
                .map(|(_, after)| after)
        }) {
            return rest.ends_with(&suffix) && !rest[..rest.len() - suffix.len()].contains(']');
        }
        false
    }
}

struct SymbolIndex {
    by_short_name: BTreeMap<String, Vec<SymbolEntry>>,
    by_qualified: BTreeMap<String, Vec<SymbolEntry>>,
    workspace_crates: BTreeMap<String, Vec<String>>,
    non_empty_crate_roots: Vec<String>,
}

impl SymbolIndex {
    fn insert(&mut self, entry: SymbolEntry) {
        let short = entry
            .qualified_name
            .rsplit("::")
            .next()
            .unwrap_or(&entry.qualified_name)
            .to_owned();
        self.by_qualified
            .entry(entry.qualified_name.clone())
            .or_default()
            .push(entry.clone());
        self.by_short_name.entry(short).or_default().push(entry);
    }

    fn resolve(
        &self,
        relation_type: &str,
        caller_rel_path: &str,
        caller_lang_family: &str,
        caller_is_test: bool,
        target: &SymbolRefTarget,
        import_aliases: &BTreeMap<String, String>,
    ) -> ResolveOutcome {
        match relation_type {
            "calls" => self.resolve_call(
                caller_rel_path,
                caller_lang_family,
                caller_is_test,
                target,
                import_aliases,
            ),
            "references" => self.resolve_call(
                caller_rel_path,
                caller_lang_family,
                caller_is_test,
                target,
                import_aliases,
            ),
            "implements_method" => {
                let cands = self.candidates_for_name(&target.name, |e| {
                    e.language_family == caller_lang_family && e.cell_type == "code.method"
                });
                pick_outcome(&cands, caller_rel_path, caller_is_test)
            }
            "corresponds_to" => {
                // Spec/doc links match defined non-file, non-spec code symbols across languages.
                let exact = self.candidates_for_name(&target.name, |e| {
                    e.language_family != "spec"
                        && !matches!(
                            e.cell_type.as_str(),
                            "code.file" | "code.spec_section" | "code.spec_item"
                        )
                });
                if exact.len() == 1 {
                    return ResolveOutcome::Unique(exact[0].id.clone());
                }
                let prod_only: Vec<&SymbolEntry> =
                    exact.iter().copied().filter(|e| !e.is_test).collect();
                if prod_only.len() == 1 {
                    return ResolveOutcome::Unique(prod_only[0].id.clone());
                }
                if (2..=4).contains(&prod_only.len()) {
                    return ResolveOutcome::Ambiguous(
                        prod_only.into_iter().map(|e| e.id.clone()).collect(),
                    );
                }
                ResolveOutcome::Unresolved
            }
            "implements" => {
                let cands = self.candidates_for_name(&target.name, |e| {
                    e.language_family == caller_lang_family
                        && matches!(e.cell_type.as_str(), "code.trait" | "code.interface")
                });
                pick_best(&cands, caller_rel_path, caller_is_test)
                    .map_or(ResolveOutcome::Unresolved, ResolveOutcome::Unique)
            }
            "extends" => {
                let cands = self.candidates_for_name(&target.name, |e| {
                    e.language_family == caller_lang_family
                        && matches!(
                            e.cell_type.as_str(),
                            "code.class" | "code.interface" | "code.trait" | "code.struct"
                        )
                });
                pick_best(&cands, caller_rel_path, caller_is_test)
                    .map_or(ResolveOutcome::Unresolved, ResolveOutcome::Unique)
            }
            _ => {
                let cands = self.candidates_for_name(&target.name, |e| {
                    e.language_family == caller_lang_family && e.cell_type != "code.file"
                });
                pick_best(&cands, caller_rel_path, caller_is_test)
                    .map_or(ResolveOutcome::Unresolved, ResolveOutcome::Unique)
            }
        }
    }

    fn resolve_call(
        &self,
        caller_rel_path: &str,
        caller_lang_family: &str,
        caller_is_test: bool,
        target: &SymbolRefTarget,
        import_aliases: &BTreeMap<String, String>,
    ) -> ResolveOutcome {
        // 1. Honor file-local `use` / import aliases first (e.g. `use crate::alpha::compute as run_compute;`).
        if !target.is_method_call && !target.name.contains("::") {
            if let Some(aliased) = import_aliases.get(&target.name) {
                if is_external_stdlib_path(aliased) {
                    return ResolveOutcome::Unresolved;
                }
                let outcome = self.resolve_qualified_path(
                    aliased,
                    caller_rel_path,
                    caller_lang_family,
                    caller_is_test,
                );
                match outcome {
                    ResolveOutcome::Unresolved => {
                        // Explicit import from an external crate or unindexed module must never
                        // fall through and mis-bind to an unrelated local symbol of the same name.
                        if aliased.contains("::") {
                            return ResolveOutcome::Unresolved;
                        }
                    }
                    other => return other,
                }
            }
        }

        let short = target.name.rsplit("::").next().unwrap_or(&target.name);
        let all_short: Vec<&SymbolEntry> = self
            .by_short_name
            .get(short)
            .map(|list| {
                list.iter()
                    .filter(|e| {
                        e.language_family == caller_lang_family && is_callable(&e.cell_type)
                    })
                    .collect()
            })
            .unwrap_or_default();

        // 2. `self.method(...)` or `Self::assoc(...)` -> bind to the enclosing type first,
        // then same-file fallback, then unique non-generic inherited method on a base class.
        if target.is_self_call {
            if let Some(ref owner) = target.owner_type {
                let own_methods: Vec<&SymbolEntry> = all_short
                    .iter()
                    .copied()
                    .filter(|e| e.matches_type_method(owner, short))
                    .collect();
                let outcome = pick_outcome(&own_methods, caller_rel_path, caller_is_test);
                if !matches!(outcome, ResolveOutcome::Unresolved) {
                    return outcome;
                }
            }
            let same_file: Vec<&SymbolEntry> = all_short
                .iter()
                .copied()
                .filter(|e| e.rel_path == caller_rel_path)
                .collect();
            let same_file_outcome = pick_outcome(&same_file, caller_rel_path, caller_is_test);
            if !matches!(same_file_outcome, ResolveOutcome::Unresolved) {
                return same_file_outcome;
            }
            if is_generic_method_name(short) {
                return ResolveOutcome::Unresolved;
            }
            return pick_outcome(&all_short, caller_rel_path, caller_is_test);
        }

        // 3. Qualified calls (`std::fs::write`, `fs::write`, `formatter::write`, `core_lib::fn`, `Store::new`, `super::leaf`).
        if target.name.contains("::") {
            let expanded = expand_leading_module_alias(&target.name, import_aliases);
            return self.resolve_qualified_path(
                &expanded,
                caller_rel_path,
                caller_lang_family,
                caller_is_test,
            );
        }

        // 4. Typed receiver method call (`recv.method(...)` where `recv`'s type was inferred).
        if let Some(ref recv_ty) = target.receiver_type_hint {
            let recv_methods: Vec<&SymbolEntry> = all_short
                .iter()
                .copied()
                .filter(|e| e.matches_type_method(recv_ty, short))
                .collect();
            let outcome = pick_outcome(&recv_methods, caller_rel_path, caller_is_test);
            if !matches!(outcome, ResolveOutcome::Unresolved) {
                return outcome;
            }
            if is_generic_method_name(short) || is_stdlib_concrete_type(recv_ty) {
                return ResolveOutcome::Unresolved;
            }
            // If a trait object / generic receiver had no exact type-method match, allow
            // non-generic methods with multiple local candidates to surface as `possible_calls`
            // (never promoting to a confirmed `calls` edge for a mismatched receiver type).
            let fallback = pick_outcome(&all_short, caller_rel_path, caller_is_test);
            return match fallback {
                ResolveOutcome::Ambiguous(ids) => ResolveOutcome::Ambiguous(ids),
                _ => ResolveOutcome::Unresolved,
            };
        }

        // 5. Untyped method call (`recv.method(...)` with unknown receiver type).
        if target.is_method_call {
            if is_generic_method_name(short) {
                return ResolveOutcome::Unresolved;
            }
            return pick_outcome(&all_short, caller_rel_path, caller_is_test);
        }

        // 6. Bare unqualified function call (`foo(...)`).
        let same_file: Vec<&SymbolEntry> = all_short
            .iter()
            .copied()
            .filter(|e| e.rel_path == caller_rel_path)
            .collect();
        if same_file.len() == 1 {
            return ResolveOutcome::Unique(same_file[0].id.clone());
        }

        // A bare cross-file call `foo()` invokes a free function, not an unrelated struct method.
        let free_fns: Vec<&SymbolEntry> = all_short
            .iter()
            .copied()
            .filter(|e| e.cell_type == "code.function")
            .collect();
        if !free_fns.is_empty() {
            return pick_outcome(&free_fns, caller_rel_path, caller_is_test);
        }
        ResolveOutcome::Unresolved
    }

    fn crate_root_for_file<'a>(&'a self, rel_path: &'a str) -> Option<&'a str> {
        for root in &self.non_empty_crate_roots {
            if rel_path.starts_with(root.as_str())
                && rel_path.as_bytes().get(root.len()) == Some(&b'/')
            {
                return Some(root.as_str());
            }
        }
        if let Some(prefix) = infer_crate_root_from_path(rel_path) {
            return Some(prefix);
        }
        Some("")
    }

    fn file_in_crate_root(&self, rel_path: &str, crate_root: &str) -> bool {
        if crate_root.is_empty() {
            return !self.non_empty_crate_roots.iter().any(|root| {
                rel_path.starts_with(root.as_str())
                    && rel_path.as_bytes().get(root.len()) == Some(&b'/')
            });
        }
        rel_path.starts_with(crate_root) && rel_path.as_bytes().get(crate_root.len()) == Some(&b'/')
    }

    fn resolve_qualified_path(
        &self,
        raw_path: &str,
        caller_rel_path: &str,
        caller_lang_family: &str,
        caller_is_test: bool,
    ) -> ResolveOutcome {
        if is_external_stdlib_path(raw_path) {
            return ResolveOutcome::Unresolved;
        }
        let short = raw_path.rsplit("::").next().unwrap_or(raw_path);
        let Some(cands) = self.by_short_name.get(short) else {
            return ResolveOutcome::Unresolved;
        };
        let callable: Vec<&SymbolEntry> = cands
            .iter()
            .filter(|e| e.language_family == caller_lang_family && is_callable(&e.cell_type))
            .collect();
        if callable.is_empty() {
            return ResolveOutcome::Unresolved;
        }
        if !raw_path.contains("::") {
            return pick_outcome(&callable, caller_rel_path, caller_is_test);
        }

        // Case A: `self::...` relative to caller's file/module.
        if let Some(rest) = raw_path.strip_prefix("self::") {
            let caller_dir = parent_dir(caller_rel_path);
            let matched = if let Some((mod_prefix, _)) = rest.rsplit_once("::") {
                let last_seg = mod_prefix.rsplit("::").next().unwrap_or(mod_prefix);
                if last_seg
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_uppercase())
                {
                    callable
                        .into_iter()
                        .filter(|e| {
                            e.rel_path == caller_rel_path && e.matches_type_method(last_seg, short)
                        })
                        .collect()
                } else {
                    let target_mod = if caller_dir.is_empty() {
                        mod_prefix.to_owned()
                    } else {
                        format!("{}/{}", caller_dir, mod_prefix.replace("::", "/"))
                    };
                    match_module_or_subtree(&callable, &target_mod)
                }
            } else {
                callable
                    .into_iter()
                    .filter(|e| e.rel_path == caller_rel_path)
                    .collect()
            };
            return pick_outcome(&matched, caller_rel_path, caller_is_test);
        }

        // Case B: `super::...` relative to caller's enclosing module directory.
        if raw_path.starts_with("super::") {
            let mut rest = raw_path;
            let mut levels = 0usize;
            while let Some(tail) = rest.strip_prefix("super::") {
                levels += 1;
                rest = tail;
            }
            let caller_crate_root = self.crate_root_for_file(caller_rel_path).unwrap_or("");
            let base_in_crate: Vec<&SymbolEntry> = callable
                .iter()
                .copied()
                .filter(|e| self.file_in_crate_root(&e.rel_path, caller_crate_root))
                .collect();
            let mut ancestor = parent_dir(caller_rel_path);
            let steps = if is_mod_root_file(caller_rel_path) {
                levels
            } else {
                levels.saturating_sub(1)
            };
            for _ in 0..steps {
                ancestor = parent_dir(ancestor);
            }
            let matched = if let Some((mod_prefix, _)) = rest.rsplit_once("::") {
                let last_seg = mod_prefix.rsplit("::").next().unwrap_or(mod_prefix);
                if last_seg
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_uppercase())
                {
                    let type_cands: Vec<&SymbolEntry> = base_in_crate
                        .into_iter()
                        .filter(|e| e.matches_type_method(last_seg, short))
                        .collect();
                    let in_same: Vec<&SymbolEntry> = type_cands
                        .iter()
                        .copied()
                        .filter(|e| e.rel_path == caller_rel_path)
                        .collect();
                    if !in_same.is_empty() {
                        in_same
                    } else {
                        let in_ancestor: Vec<&SymbolEntry> = type_cands
                            .iter()
                            .copied()
                            .filter(|e| parent_dir(&e.rel_path) == ancestor)
                            .collect();
                        if !in_ancestor.is_empty() {
                            in_ancestor
                        } else {
                            type_cands
                        }
                    }
                } else {
                    let target_mod = if ancestor.is_empty() {
                        mod_prefix.replace("::", "/")
                    } else {
                        format!("{ancestor}/{}", mod_prefix.replace("::", "/"))
                    };
                    match_module_or_subtree(&base_in_crate, &target_mod)
                }
            } else {
                if levels == 1 {
                    let same_file: Vec<&SymbolEntry> = base_in_crate
                        .iter()
                        .copied()
                        .filter(|e| e.rel_path == caller_rel_path)
                        .collect();
                    if !same_file.is_empty() {
                        return pick_outcome(&same_file, caller_rel_path, caller_is_test);
                    }
                }
                let direct: Vec<&SymbolEntry> = base_in_crate
                    .iter()
                    .copied()
                    .filter(|e| parent_dir(&e.rel_path) == ancestor)
                    .collect();
                if !direct.is_empty() {
                    direct
                } else {
                    let fallback_dir = parent_dir(ancestor);
                    base_in_crate
                        .into_iter()
                        .filter(|e| parent_dir(&e.rel_path) == fallback_dir)
                        .collect()
                }
            };
            return pick_outcome(&matched, caller_rel_path, caller_is_test);
        }

        // Case C: `crate::...` scoped strictly to the caller's own workspace crate.
        if let Some(rest) = raw_path.strip_prefix("crate::") {
            let caller_crate_root = self.crate_root_for_file(caller_rel_path).unwrap_or("");
            let crate_cands: Vec<&SymbolEntry> = callable
                .into_iter()
                .filter(|e| self.file_in_crate_root(&e.rel_path, caller_crate_root))
                .collect();
            let matched =
                match_within_crate_roots(&crate_cands, &[caller_crate_root], rest, short, false);
            return pick_outcome(&matched, caller_rel_path, caller_is_test);
        }

        // Case D: Leading segment matches a known workspace crate (including custom `[lib] name`).
        if let Some((first_seg, rest)) = raw_path.split_once("::") {
            if let Some(roots) = self.workspace_crates.get(first_seg) {
                let root_refs: Vec<&str> = roots.iter().map(String::as_str).collect();
                let crate_cands: Vec<&SymbolEntry> = callable
                    .into_iter()
                    .filter(|e| {
                        root_refs
                            .iter()
                            .any(|root| self.file_in_crate_root(&e.rel_path, root))
                    })
                    .collect();
                if crate_cands.is_empty() {
                    return ResolveOutcome::Unresolved;
                }
                let matched = match_within_crate_roots(&crate_cands, &root_refs, rest, short, true);
                return pick_outcome(&matched, caller_rel_path, caller_is_test);
            }
        }

        // Case E: Type-qualified (`Store::new`) or relative module-qualified (`formatter::write`).
        let (mod_prefix, _) = raw_path.rsplit_once("::").unwrap_or((raw_path, short));
        let last_seg = mod_prefix.rsplit("::").next().unwrap_or(mod_prefix);
        if last_seg
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_uppercase())
        {
            let typed: Vec<&SymbolEntry> = callable
                .into_iter()
                .filter(|e| {
                    e.matches_type_method(last_seg, short)
                        || e.qualified_name == raw_path
                        || e.qualified_name.ends_with(&format!("::{raw_path}"))
                })
                .collect();
            return pick_outcome(&typed, caller_rel_path, caller_is_test);
        }

        let caller_crate_root = self.crate_root_for_file(caller_rel_path).unwrap_or("");
        let exact: Vec<&SymbolEntry> = callable
            .iter()
            .copied()
            .filter(|e| rel_path_matches_module(&e.rel_path, mod_prefix))
            .collect();
        if !exact.is_empty() {
            let same_crate: Vec<&SymbolEntry> = exact
                .iter()
                .copied()
                .filter(|e| self.file_in_crate_root(&e.rel_path, caller_crate_root))
                .collect();
            let chosen = if same_crate.is_empty() {
                exact
            } else {
                same_crate
            };
            return pick_outcome(&chosen, caller_rel_path, caller_is_test);
        }
        let subtree: Vec<&SymbolEntry> = callable
            .into_iter()
            .filter(|e| rel_path_matches_module_subtree(&e.rel_path, mod_prefix))
            .collect();
        if !subtree.is_empty() {
            let same_crate: Vec<&SymbolEntry> = subtree
                .iter()
                .copied()
                .filter(|e| self.file_in_crate_root(&e.rel_path, caller_crate_root))
                .collect();
            let chosen = if same_crate.is_empty() {
                subtree
            } else {
                same_crate
            };
            return pick_outcome(&chosen, caller_rel_path, caller_is_test);
        }
        ResolveOutcome::Unresolved
    }

    fn candidates_for_name<'a, F>(&'a self, name: &str, pred: F) -> Vec<&'a SymbolEntry>
    where
        F: Fn(&SymbolEntry) -> bool,
    {
        if let Some(exact) = self.by_qualified.get(name) {
            let filtered: Vec<&SymbolEntry> = exact.iter().filter(|e| pred(e)).collect();
            if !filtered.is_empty() {
                return filtered;
            }
        }
        let short = name.rsplit("::").next().unwrap_or(name);
        let Some(cands) = self.by_short_name.get(short) else {
            return Vec::new();
        };
        if name.contains("::") {
            let suffix = format!("::{name}");
            return cands
                .iter()
                .filter(|e| {
                    pred(e) && (e.qualified_name == name || e.qualified_name.ends_with(&suffix))
                })
                .collect();
        }
        cands.iter().filter(|e| pred(e)).collect()
    }
}

fn is_external_stdlib_path(path: &str) -> bool {
    matches!(path, "std" | "core" | "alloc")
        || path.starts_with("std::")
        || path.starts_with("core::")
        || path.starts_with("alloc::")
}

fn is_stdlib_concrete_type(ty: &str) -> bool {
    matches!(
        ty,
        "String"
            | "Vec"
            | "VecDeque"
            | "HashMap"
            | "HashSet"
            | "BTreeMap"
            | "BTreeSet"
            | "Path"
            | "PathBuf"
            | "File"
            | "OsStr"
            | "OsString"
            | "Duration"
            | "Instant"
            | "SystemTime"
            | "Option"
            | "Result"
            | "BufReader"
            | "BufWriter"
    )
}

fn expand_leading_module_alias(name: &str, import_aliases: &BTreeMap<String, String>) -> String {
    if let Some((first, rest)) = name.split_once("::") {
        if let Some(target) = import_aliases.get(first) {
            return format!("{target}::{rest}");
        }
    }
    name.to_owned()
}

fn rel_path_matches_module(rel_path: &str, mod_prefix: &str) -> bool {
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

fn rel_path_matches_module_subtree(rel_path: &str, mod_prefix: &str) -> bool {
    let mod_path = mod_prefix.replace("::", "/");
    let stem = rel_path
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(rel_path);
    stem.starts_with(&format!("{mod_path}/")) || stem.contains(&format!("/{mod_path}/"))
}

fn match_module_or_subtree<'a>(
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

fn match_within_crate_roots<'a>(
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

fn rel_path_within_crate<'a>(rel_path: &'a str, crate_root: &str) -> Option<&'a str> {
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

fn is_mod_root_file(rel_path: &str) -> bool {
    let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    matches!(name, "mod.rs" | "lib.rs" | "main.rs")
}

fn infer_crate_root_from_path(rel_path: &str) -> Option<&str> {
    for marker in ["/src/", "/tests/", "/examples/", "/benches/"] {
        if let Some((prefix, _)) = rel_path.split_once(marker) {
            if !prefix.is_empty() {
                return Some(prefix);
            }
        }
    }
    None
}

fn discover_workspace_crates(repo_root: &Path) -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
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
        for crate_name in parse_cargo_crate_names(&content) {
            let norm = crate_name.replace('-', "_");
            if !norm.is_empty() {
                let roots = map.entry(norm).or_default();
                if !roots.iter().any(|r| r == &rel_dir) {
                    roots.push(rel_dir.clone());
                }
            }
        }
    }
    map
}

fn parse_cargo_crate_names(content: &str) -> Vec<String> {
    let mut section = "";
    let mut names = Vec::new();
    for raw_line in content.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim();
            continue;
        }
        if !matches!(section, "package" | "lib") {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            if key.trim() == "name" {
                let cleaned = val.trim().trim_matches('"').trim_matches('\'').trim();
                if !cleaned.is_empty() && !names.iter().any(|n| n == cleaned) {
                    names.push(cleaned.to_owned());
                }
            }
        }
    }
    names
}

fn is_generic_method_name(name: &str) -> bool {
    matches!(
        name,
        "new"
            | "default"
            | "clone"
            | "fmt"
            | "from"
            | "into"
            | "try_from"
            | "try_into"
            | "eq"
            | "cmp"
            | "partial_cmp"
            | "hash"
            | "deref"
            | "drop"
            | "as_ref"
            | "as_mut"
            | "as_str"
            | "as_slice"
            | "as_bytes"
            | "as_deref"
            | "to_string"
            | "len"
            | "is_empty"
            | "iter"
            | "into_iter"
            | "next"
            | "push"
            | "pop"
            | "insert"
            | "remove"
            | "get"
            | "get_mut"
            | "set"
            | "clear"
            | "retain"
            | "drain"
            | "sort"
            | "sort_by"
            | "dedup"
            | "truncate"
            | "reverse"
            | "first"
            | "last"
            | "min"
            | "max"
            | "clamp"
            | "count"
            | "sum"
            | "zip"
            | "chain"
            | "enumerate"
            | "take"
            | "skip"
            | "extend"
            | "collect"
            | "unwrap"
            | "unwrap_or"
            | "unwrap_or_else"
            | "unwrap_or_default"
            | "expect"
            | "ok"
            | "ok_or"
            | "ok_or_else"
            | "err"
            | "is_some"
            | "is_none"
            | "is_ok"
            | "is_err"
            | "map"
            | "map_err"
            | "flat_map"
            | "filter_map"
            | "for_each"
            | "inspect"
            | "peek"
            | "copied"
            | "cloned"
            | "and_then"
            | "or_else"
            | "filter"
            | "any"
            | "all"
            | "find"
            | "fold"
            | "contains"
            | "starts_with"
            | "ends_with"
            | "trim"
            | "split"
            | "join"
            | "replace"
            | "to_owned"
            | "to_vec"
            | "to_lowercase"
            | "to_uppercase"
            | "write"
            | "write_all"
            | "write_str"
            | "write_fmt"
            | "read"
            | "read_to_string"
            | "flush"
            | "close"
            | "open"
            | "parse"
            | "chars"
            | "bytes"
            | "lines"
            | "display"
            | "exists"
            | "is_file"
            | "is_dir"
            | "parent"
    )
}

fn filter_prod_candidates<'a>(
    cands: &[&'a SymbolEntry],
    caller_rel_path: &str,
    caller_is_test: bool,
) -> Vec<&'a SymbolEntry> {
    if caller_is_test {
        return cands.to_vec();
    }
    let non_test: Vec<&SymbolEntry> = cands.iter().copied().filter(|e| !e.is_test).collect();
    if !non_test.is_empty() {
        return non_test;
    }
    // Never bind a production call to a test helper in a different file;
    // keep same-file `prod -> test` so `audit` can flag the context mismatch.
    cands
        .iter()
        .copied()
        .filter(|e| e.rel_path == caller_rel_path)
        .collect()
}

fn pick_outcome(
    cands: &[&SymbolEntry],
    caller_rel_path: &str,
    caller_is_test: bool,
) -> ResolveOutcome {
    if cands.is_empty() {
        return ResolveOutcome::Unresolved;
    }
    if let Some(best) = pick_best(cands, caller_rel_path, caller_is_test) {
        return ResolveOutcome::Unique(best);
    }
    let pool = filter_prod_candidates(cands, caller_rel_path, caller_is_test);
    if pool.is_empty() {
        return ResolveOutcome::Unresolved;
    }
    let mut ids: Vec<Id> = pool.into_iter().map(|e| e.id.clone()).collect();
    ids.sort();
    ids.dedup();
    if ids.len() == 1 {
        ResolveOutcome::Unique(ids.remove(0))
    } else {
        ResolveOutcome::Ambiguous(ids)
    }
}

fn pick_best(cands: &[&SymbolEntry], caller_rel_path: &str, caller_is_test: bool) -> Option<Id> {
    let pool = filter_prod_candidates(cands, caller_rel_path, caller_is_test);
    if pool.is_empty() {
        return None;
    }
    if pool.len() == 1 {
        return Some(pool[0].id.clone());
    }

    let same_file: Vec<&SymbolEntry> = pool
        .iter()
        .copied()
        .filter(|e| e.rel_path == caller_rel_path)
        .collect();
    if same_file.len() == 1 {
        return Some(same_file[0].id.clone());
    }

    None
}

fn is_callable(cell_type: &str) -> bool {
    matches!(cell_type, "code.function" | "code.method")
}

fn parent_dir(rel_path: &str) -> &str {
    rel_path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
}

fn build_symbol_index(
    existing_rows: &[crate::storage::SymbolIndexRow],
    existing_files: &BTreeMap<String, IndexedFileRecord>,
    deleted_uris: &BTreeSet<&str>,
    replaced_uris: &BTreeSet<&str>,
    parsed_files: &[ExtractedFile],
    mut workspace_crates: BTreeMap<String, Vec<String>>,
) -> SymbolIndex {
    let mut known_dirs: BTreeSet<String> = workspace_crates
        .values()
        .flat_map(|roots| roots.iter().cloned())
        .collect();
    let mut infer_crate = |rel_path: &str, fam: &str| {
        if fam != "rust" {
            return;
        }
        if let Some(prefix) = infer_crate_root_from_path(rel_path) {
            if known_dirs.insert(prefix.to_owned()) {
                let dir_name = prefix.rsplit('/').next().unwrap_or(prefix);
                let norm = dir_name.replace('-', "_");
                if !norm.is_empty() {
                    let roots = workspace_crates.entry(norm).or_default();
                    if !roots.iter().any(|r| r == prefix) {
                        roots.push(prefix.to_owned());
                    }
                }
            }
        }
    };

    let mut index = SymbolIndex {
        by_short_name: BTreeMap::new(),
        by_qualified: BTreeMap::new(),
        workspace_crates: BTreeMap::new(),
        non_empty_crate_roots: Vec::new(),
    };
    for row in existing_rows {
        if deleted_uris.contains(row.source_uri.as_str())
            || replaced_uris.contains(row.source_uri.as_str())
        {
            continue;
        }
        let fam = existing_files
            .get(&row.source_uri)
            .map(|rec| language_family(&rec.language))
            .unwrap_or("other");
        infer_crate(&row.source_uri, fam);
        if let Ok(id) = Id::new(row.cell_id.clone()) {
            index.insert(SymbolEntry {
                id,
                rel_path: row.source_uri.clone(),
                cell_type: row.cell_type.clone(),
                qualified_name: row.label.clone(),
                is_test: row.is_test || is_test_rel_path(&row.source_uri),
                language_family: fam,
            });
        }
    }
    for file in parsed_files {
        let fam = language_family(&file.language);
        infer_crate(&file.rel_path, fam);
        for sym in &file.symbols {
            if sym.kind == SymbolKind::File {
                continue;
            }
            if let Ok(id) = Id::new(sym.id.clone()) {
                index.insert(SymbolEntry {
                    id,
                    rel_path: file.rel_path.clone(),
                    cell_type: sym.kind.cell_type().to_owned(),
                    qualified_name: sym.qualified_name.clone(),
                    is_test: sym.is_test,
                    language_family: fam,
                });
            }
        }
    }
    for roots in workspace_crates.values_mut() {
        roots.sort();
        roots.dedup();
    }
    let mut non_empty_roots: Vec<String> = workspace_crates
        .values()
        .flat_map(|roots| roots.iter().filter(|r| !r.is_empty()).cloned())
        .collect();
    non_empty_roots.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    non_empty_roots.dedup();
    index.workspace_crates = workspace_crates;
    index.non_empty_crate_roots = non_empty_roots;
    index
}

fn resolve_relation(
    space_id: &Id,
    extracted: &ExtractedFile,
    rel: &ExtractedRelation,
    index: &SymbolIndex,
    accepted_pairs: &BTreeSet<(String, String, String)>,
    needed_stubs: &mut BTreeMap<Id, Cell>,
) -> Result<Vec<Incidence>> {
    let from_id = Id::new(rel.from_id.clone())?;
    let caller_fam = language_family(&extracted.language);
    let is_soft = matches!(
        rel.relation_type.as_str(),
        "references" | "corresponds_to" | "implements_method"
    );

    match &rel.target {
        RelationTarget::LocalCell(cell_id) => {
            let to_id = Id::new(cell_id.clone())?;
            let inc_id = Id::new(format!(
                "inc:{}:{}:{}->{}",
                extracted.rel_path, rel.relation_type, rel.from_id, cell_id
            ))?;
            let prov = code_provenance(&extracted.rel_path, cell_id)?;
            Ok(vec![Incidence::new(
                inc_id,
                space_id.clone(),
                from_id,
                to_id,
                rel.relation_type.clone(),
                IncidenceOrientation::Directed,
            )
            .with_provenance(prov)])
        }
        RelationTarget::SymbolRef(target) => {
            let local_hint = hint_key(target);
            let caller_is_test = extracted
                .symbols
                .iter()
                .find(|s| s.id == rel.from_id)
                .map(|s| s.is_test)
                .unwrap_or_else(|| is_test_rel_path(&extracted.rel_path));
            match index.resolve(
                &rel.relation_type,
                &extracted.rel_path,
                caller_fam,
                caller_is_test,
                target,
                &extracted.import_aliases,
            ) {
                ResolveOutcome::Unique(resolved) => {
                    let inc_id = Id::new(format!(
                        "inc:{}:{}:{}->{}",
                        extracted.rel_path, rel.relation_type, rel.from_id, local_hint
                    ))?;
                    let prov = code_provenance(&extracted.rel_path, &local_hint)?;
                    Ok(vec![Incidence::new(
                        inc_id,
                        space_id.clone(),
                        from_id,
                        resolved,
                        rel.relation_type.clone(),
                        IncidenceOrientation::Directed,
                    )
                    .with_provenance(prov)])
                }
                ResolveOutcome::Ambiguous(cands) => {
                    let max_fanout = if is_soft { 4 } else { 5 };
                    if rel.relation_type == "calls" && cands.len() <= max_fanout {
                        let conf = Confidence::new((1.0 / cands.len() as f64).clamp(0.05, 0.95))?;
                        let mut out = Vec::with_capacity(cands.len());
                        for cand_id in cands {
                            if accepted_pairs.contains(&(
                                rel.from_id.clone(),
                                cand_id.as_str().to_owned(),
                                "calls".to_owned(),
                            )) {
                                continue;
                            }
                            let inc_id = Id::new(format!(
                                "inc:{}:possible_calls:{}->{}",
                                extracted.rel_path, rel.from_id, cand_id
                            ))?;
                            let prov = Provenance::new(
                                SourceRef::new(SourceKind::Code)
                                    .with_uri(&extracted.rel_path)?
                                    .with_source_local_id(&local_hint)?,
                                conf,
                            );
                            out.push(
                                Incidence::new(
                                    inc_id,
                                    space_id.clone(),
                                    from_id.clone(),
                                    cand_id,
                                    "possible_calls".to_owned(),
                                    IncidenceOrientation::Directed,
                                )
                                .with_provenance(prov),
                            );
                        }
                        Ok(out)
                    } else if is_soft && cands.len() <= max_fanout {
                        let conf = Confidence::new((1.0 / cands.len() as f64).clamp(0.05, 0.95))?;
                        let mut out = Vec::with_capacity(cands.len());
                        for cand_id in cands {
                            let inc_id = Id::new(format!(
                                "inc:{}:{}:{}->{}",
                                extracted.rel_path, rel.relation_type, rel.from_id, cand_id
                            ))?;
                            let prov = Provenance::new(
                                SourceRef::new(SourceKind::Code)
                                    .with_uri(&extracted.rel_path)?
                                    .with_source_local_id(&local_hint)?,
                                conf,
                            );
                            out.push(
                                Incidence::new(
                                    inc_id,
                                    space_id.clone(),
                                    from_id.clone(),
                                    cand_id,
                                    rel.relation_type.clone(),
                                    IncidenceOrientation::Directed,
                                )
                                .with_provenance(prov),
                            );
                        }
                        Ok(out)
                    } else if is_soft {
                        Ok(Vec::new())
                    } else {
                        let stub = make_unresolved_cell(space_id, &rel.relation_type, &local_hint)?;
                        let stub_id = stub.id.clone();
                        needed_stubs.entry(stub_id.clone()).or_insert(stub);
                        let inc_id = Id::new(format!(
                            "inc:{}:{}:{}->{}",
                            extracted.rel_path, rel.relation_type, rel.from_id, local_hint
                        ))?;
                        let prov = code_provenance(&extracted.rel_path, &local_hint)?;
                        Ok(vec![Incidence::new(
                            inc_id,
                            space_id.clone(),
                            from_id,
                            stub_id,
                            rel.relation_type.clone(),
                            IncidenceOrientation::Directed,
                        )
                        .with_provenance(prov)])
                    }
                }
                ResolveOutcome::Unresolved => {
                    if is_soft {
                        return Ok(Vec::new());
                    }
                    let stub = make_unresolved_cell(space_id, &rel.relation_type, &local_hint)?;
                    let stub_id = stub.id.clone();
                    needed_stubs.entry(stub_id.clone()).or_insert(stub);
                    let inc_id = Id::new(format!(
                        "inc:{}:{}:{}->{}",
                        extracted.rel_path, rel.relation_type, rel.from_id, local_hint
                    ))?;
                    let prov = code_provenance(&extracted.rel_path, &local_hint)?;
                    Ok(vec![Incidence::new(
                        inc_id,
                        space_id.clone(),
                        from_id,
                        stub_id,
                        rel.relation_type.clone(),
                        IncidenceOrientation::Directed,
                    )
                    .with_provenance(prov)])
                }
            }
        }
    }
}

fn hint_key(target: &SymbolRefTarget) -> String {
    if !target.name.contains("::") {
        if let Some(ref ty) = target.receiver_type_hint {
            return format!("{ty}::{}", target.name);
        }
    }
    target.name.clone()
}

#[allow(clippy::too_many_arguments)]
fn maybe_rebind_incidence<S: SpaceReader + ?Sized>(
    store: &S,
    space_id: &Id,
    inc: &Incidence,
    doomed_cells: &BTreeSet<Id>,
    existing_files: &BTreeMap<String, IndexedFileRecord>,
    registry: &AnalyzerRegistry,
    index: &SymbolIndex,
    needed_stubs: &mut BTreeMap<Id, Cell>,
) -> Result<Option<Incidence>> {
    let target_cell = store.get_cell(&inc.to_cell_id)?;
    let target_is_doomed = doomed_cells.contains(&inc.to_cell_id);
    let target_is_stub = target_cell
        .as_ref()
        .is_some_and(|cell| cell.cell_type == "code.unresolved");
    if !target_is_doomed && !target_is_stub {
        return Ok(None);
    }
    let caller_uri = inc_source_uri(inc);
    let caller_fam = existing_files
        .get(caller_uri)
        .map(|r| language_family(&r.language))
        .or_else(|| {
            registry
                .analyzer_for_path(Path::new(caller_uri))
                .map(|a| language_family(a.language_id()))
        })
        .unwrap_or("other");
    let target_symbol = inc
        .provenance
        .as_ref()
        .and_then(|p| p.source.source_local_id.as_deref())
        .filter(|s| !s.is_empty())
        .or_else(|| target_cell.as_ref().and_then(|cell| cell.label.as_deref()))
        .unwrap_or(inc.to_cell_id.as_str());
    let mut ref_target = SymbolRefTarget::plain(target_symbol);
    if let Some((prefix, _)) = target_symbol.rsplit_once("::") {
        let ty = prefix.rsplit("::").next().unwrap_or(prefix).trim();
        if ty.chars().next().is_some_and(|ch| ch.is_ascii_uppercase()) {
            ref_target.receiver_type_hint = Some(ty.to_owned());
        }
    }
    let empty_aliases = BTreeMap::new();
    let caller_is_test = store.get_cell(&inc.from_cell_id)?.is_some_and(|cell| {
        cell.context_ids
            .iter()
            .any(|c| c.as_str() == "context:test")
    }) || is_test_rel_path(caller_uri);
    let desired_to = match index.resolve(
        &inc.relation_type,
        caller_uri,
        caller_fam,
        caller_is_test,
        &ref_target,
        &empty_aliases,
    ) {
        ResolveOutcome::Unique(resolved) => resolved,
        ResolveOutcome::Ambiguous(_) | ResolveOutcome::Unresolved => {
            let stub = make_unresolved_cell(space_id, &inc.relation_type, target_symbol)?;
            let stub_id = stub.id.clone();
            needed_stubs.entry(stub_id.clone()).or_insert(stub);
            stub_id
        }
    };
    if desired_to == inc.to_cell_id {
        return Ok(None);
    }
    let mut updated = inc.clone();
    updated.to_cell_id = desired_to;
    Ok(Some(updated))
}

fn make_unresolved_cell(space_id: &Id, relation_type: &str, symbol_name: &str) -> Result<Cell> {
    let cell_id = Id::new(format!("unresolved:{relation_type}:{symbol_name}"))?;
    let prov = Provenance::new(
        SourceRef::new(SourceKind::Code)
            .with_uri(UNRESOLVED_SOURCE_URI)?
            .with_source_local_id(symbol_name)?,
        Confidence::new(0.5)?,
    );
    Ok(Cell::new(cell_id, space_id.clone(), 0, "code.unresolved")
        .with_label(symbol_name)
        .with_provenance(prov))
}

fn code_provenance(rel_path: &str, local_id: &str) -> Result<Provenance> {
    Ok(Provenance::new(
        SourceRef::new(SourceKind::Code)
            .with_uri(rel_path)?
            .with_source_local_id(local_id)?,
        Confidence::new(1.0)?,
    ))
}

fn cell_source_uri(cell: &Cell) -> &str {
    cell.provenance
        .as_ref()
        .and_then(|p| p.source.uri.as_deref())
        .unwrap_or("")
}

fn inc_source_uri(inc: &Incidence) -> &str {
    inc.provenance
        .as_ref()
        .and_then(|p| p.source.uri.as_deref())
        .unwrap_or("")
}

fn sha256_hex(bytes: &[u8]) -> String {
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

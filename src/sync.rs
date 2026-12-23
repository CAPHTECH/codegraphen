//! Incremental repository synchronization using parallel parsing,
//! a single atomic HigherGraphen `SpacePatch`, and row-level SQLite diffs.

use crate::analyzer::AnalyzerRegistry;
use crate::config::RepoConfig;
use crate::error::{CodeGraphenError, Result};
use crate::model::{
    ExtractedFile, ExtractedRelation, ParseWarning, RelationTarget, SymbolKind, SymbolPayload,
    SymbolRefTarget, SyncReport,
};
use crate::storage::{is_test_rel_path, CodeGraphDb, IndexedFileRecord, SyncCommit};
use higher_graphen_core::{Confidence, Id, Provenance, SourceKind, SourceRef};
use higher_graphen_structure::space::{
    Cell, CellQuery, DanglingPolicy, InMemorySpaceStore, Incidence, IncidenceOrientation, Space,
    SpacePatch,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use walkdir::{DirEntry, WalkDir};

/// Stable HigherGraphen `Space` identifier used by `codegraphen`.
pub const CODE_SPACE_ID: &str = "space:codegraphen";
/// Synthetic `SourceRef.uri` assigned to unresolved placeholder symbol cells.
pub const UNRESOLVED_SOURCE_URI: &str = "codegraphen://unresolved";
/// Monotonic index/extractor format version persisted in SQLite `meta`.
/// Bump whenever AST extraction, symbol IDs, edge semantics, or context mapping
/// change so existing `.codegraphen/index.db` files rebuild cleanly on the next sync.
pub const EXTRACTOR_VERSION: &str = "2";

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

    // Fast path: skip loading the graph completely on no-op sync.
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
    let mut store = if needs_full_reindex {
        InMemorySpaceStore::new()
    } else {
        db.load_store(&space_id)?
    };
    if store.space(&space_id).is_none() {
        store.insert_space(Space::new(space_id.clone(), "CodeGraph"))?;
    }

    let deleted_set: BTreeSet<&str> = deleted.iter().map(String::as_str).collect();
    let replaced_uris: BTreeSet<&str> = parsed_files.iter().map(|f| f.rel_path.as_str()).collect();
    let existing_test_ids = if needs_full_reindex {
        BTreeSet::new()
    } else {
        db.load_test_cell_ids()?
    };
    let symbol_index = build_symbol_index(
        &store,
        &space_id,
        &existing_files,
        &deleted_set,
        &replaced_uris,
        &existing_test_ids,
        &parsed_files,
    );

    let existing_incidences = store.incidences_in_space(&space_id)?;
    let mut drop_inc_ids = BTreeSet::new();
    for inc in &existing_incidences {
        let uri = inc_source_uri(inc);
        if deleted_set.contains(uri) || replaced_uris.contains(uri) {
            drop_inc_ids.insert(inc.id.clone());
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

    let doomed_cell_ids = collect_doomed_defined_cells(
        &store,
        &space_id,
        &deleted_set,
        &replaced_uris,
        &keep_cell_ids,
    )?;

    let mut needed_stubs: BTreeMap<Id, Cell> = BTreeMap::new();
    let mut new_incidences: BTreeMap<Id, Incidence> = BTreeMap::new();
    for extracted in &parsed_files {
        for rel in &extracted.relations {
            let incs =
                resolve_relation(&space_id, extracted, rel, &symbol_index, &mut needed_stubs)?;
            for inc in incs {
                new_incidences.insert(inc.id.clone(), inc);
            }
        }
    }

    let mut active_endpoints = BTreeSet::new();
    for inc in &existing_incidences {
        if drop_inc_ids.contains(&inc.id) {
            continue;
        }
        if let Some(rebound) = maybe_rebind_incidence(
            &store,
            &space_id,
            inc,
            &doomed_cell_ids,
            &existing_files,
            effective_registry,
            &symbol_index,
            &mut needed_stubs,
        )? {
            active_endpoints.insert(rebound.from_cell_id.clone());
            active_endpoints.insert(rebound.to_cell_id.clone());
            new_incidences.insert(rebound.id.clone(), rebound);
        } else if !new_incidences.contains_key(&inc.id) {
            active_endpoints.insert(inc.from_cell_id.clone());
            active_endpoints.insert(inc.to_cell_id.clone());
        }
    }
    for inc in new_incidences.values() {
        active_endpoints.insert(inc.from_cell_id.clone());
        active_endpoints.insert(inc.to_cell_id.clone());
    }

    let existing_stubs = store.query_cells(
        &CellQuery::new()
            .in_space(space_id.clone())
            .with_source_uri(UNRESOLVED_SOURCE_URI),
    );
    let orphan_stub_ids: Vec<Id> = existing_stubs
        .into_iter()
        .map(|cell| cell.id)
        .filter(|id| !needed_stubs.contains_key(id) && !active_endpoints.contains(id))
        .collect();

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
    for stub_id in orphan_stub_ids {
        patch = patch.remove_cell(stub_id);
    }

    let receipt = store.apply_patch(patch)?;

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
    db.commit_sync(SyncCommit {
        upserted_files: &upserted_files,
        deleted_files: &deleted,
        replace_payload_files: &replace_payload_files,
        new_payloads: &new_payloads,
        store: &store,
        receipt: &receipt,
        unresolved_uri: UNRESOLVED_SOURCE_URI,
        unindexed_extensions: &unindexed_extensions,
        skipped_files: &skipped_files,
        reset_all: needs_full_reindex,
        extractor_version: EXTRACTOR_VERSION,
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
    if entry.file_type().is_dir() {
        return !matches!(
            name,
            ".git"
                | ".codegraphen"
                | ".casegraphen"
                | "target"
                | "node_modules"
                | ".venv"
                | "venv"
                | "__pycache__"
                | ".pytest_cache"
                | ".mypy_cache"
                | ".ruff_cache"
                | ".tox"
                | "dist"
                | "build"
                | "out"
                | "coverage"
                | ".next"
                | ".nuxt"
                | ".svelte-kit"
                | "vendor"
                | ".gradle"
                | ".idea"
                | ".build"
                | ".swiftpm"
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
    for entry in WalkDir::new(repo_root)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(should_descend)
    {
        let entry = entry.map_err(|err| CodeGraphenError::Io(std::io::Error::other(err)))?;
        if !entry.file_type().is_file() {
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
    crate_prefix: String,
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
                let alias_short = aliased.rsplit("::").next().unwrap_or(aliased);
                let mut alias_cands = self.candidates_for_name(aliased, |e| {
                    e.language_family == caller_lang_family && is_callable(&e.cell_type)
                });
                if alias_cands.len() > 1 {
                    if let Some((prefix, _)) = aliased.rsplit_once("::") {
                        let mod_suffix = format!("{}.rs", prefix.replace("::", "/"));
                        let mod_dir_suffix = format!("{}/mod.rs", prefix.replace("::", "/"));
                        let by_mod: Vec<&SymbolEntry> = alias_cands
                            .iter()
                            .copied()
                            .filter(|e| {
                                e.rel_path == mod_suffix
                                    || e.rel_path.ends_with(&format!("/{mod_suffix}"))
                                    || e.rel_path == mod_dir_suffix
                                    || e.rel_path.ends_with(&format!("/{mod_dir_suffix}"))
                                    || e.rel_path
                                        .contains(&format!("/{}/", prefix.replace("::", "/")))
                            })
                            .collect();
                        if !by_mod.is_empty() {
                            alias_cands = by_mod;
                        }
                    }
                }
                if alias_cands.is_empty() && alias_short != target.name {
                    alias_cands = self.candidates_for_name(alias_short, |e| {
                        e.language_family == caller_lang_family && is_callable(&e.cell_type)
                    });
                }
                match pick_outcome(&alias_cands, caller_rel_path, caller_is_test) {
                    ResolveOutcome::Unresolved => {}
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

        if target.is_self_call {
            if let Some(ref owner) = target.owner_type {
                let own_methods: Vec<&SymbolEntry> = all_short
                    .iter()
                    .copied()
                    .filter(|e| e.matches_type_method(owner, short))
                    .collect();
                match pick_outcome(&own_methods, caller_rel_path, caller_is_test) {
                    ResolveOutcome::Unresolved => {}
                    other => return other,
                }
            }
        }

        if let Some(ref recv_ty) = target.receiver_type_hint {
            let recv_methods: Vec<&SymbolEntry> = all_short
                .iter()
                .copied()
                .filter(|e| e.matches_type_method(recv_ty, short))
                .collect();
            match pick_outcome(&recv_methods, caller_rel_path, caller_is_test) {
                ResolveOutcome::Unresolved => {}
                other => return other,
            }
        }

        if target.name.contains("::") {
            let qual_cands = self.candidates_for_name(&target.name, |e| {
                e.language_family == caller_lang_family && is_callable(&e.cell_type)
            });
            match pick_outcome(&qual_cands, caller_rel_path, caller_is_test) {
                ResolveOutcome::Unresolved => {}
                other => return other,
            }
        }

        if !target.is_method_call {
            let same_file: Vec<&SymbolEntry> = all_short
                .iter()
                .copied()
                .filter(|e| e.rel_path == caller_rel_path)
                .collect();
            if same_file.len() == 1 {
                return ResolveOutcome::Unique(same_file[0].id.clone());
            }
        }

        let outcome = pick_outcome(&all_short, caller_rel_path, caller_is_test);
        if matches!(outcome, ResolveOutcome::Ambiguous(_))
            && target.is_method_call
            && target.receiver_type_hint.is_none()
            && is_generic_method_name(short)
        {
            return ResolveOutcome::Unresolved;
        }
        outcome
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
            let matched: Vec<&SymbolEntry> = cands
                .iter()
                .filter(|e| {
                    pred(e) && (e.qualified_name == name || e.qualified_name.ends_with(&suffix))
                })
                .collect();
            if !matched.is_empty() {
                return matched;
            }
        }
        cands.iter().filter(|e| pred(e)).collect()
    }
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
            | "as_str"
            | "to_string"
            | "len"
            | "is_empty"
            | "iter"
            | "into_iter"
            | "next"
            | "push"
            | "pop"
            | "extend"
            | "collect"
            | "unwrap"
            | "expect"
            | "ok"
            | "err"
            | "map"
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
    let mut pool = filter_prod_candidates(cands, caller_rel_path, caller_is_test);
    if pool.is_empty() {
        return ResolveOutcome::Unresolved;
    }
    if pool.len() > 1 {
        let caller_crate = crate_prefix(caller_rel_path);
        let same_crate: Vec<&SymbolEntry> = pool
            .iter()
            .copied()
            .filter(|e| e.crate_prefix == caller_crate)
            .collect();
        if !same_crate.is_empty() {
            pool = same_crate;
        }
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

    let caller_dir = parent_dir(caller_rel_path);
    let same_dir: Vec<&SymbolEntry> = pool
        .iter()
        .copied()
        .filter(|e| parent_dir(&e.rel_path) == caller_dir)
        .collect();
    if same_dir.len() == 1 {
        return Some(same_dir[0].id.clone());
    }

    let caller_crate = crate_prefix(caller_rel_path);
    let same_crate: Vec<&SymbolEntry> = pool
        .iter()
        .copied()
        .filter(|e| e.crate_prefix == caller_crate)
        .collect();
    if same_crate.len() == 1 {
        return Some(same_crate[0].id.clone());
    }
    None
}

fn is_callable(cell_type: &str) -> bool {
    matches!(cell_type, "code.function" | "code.method")
}

fn crate_prefix(rel_path: &str) -> String {
    let mut parts = rel_path.split('/');
    let Some(first) = parts.next() else {
        return "root".to_owned();
    };
    if matches!(
        first,
        "crates"
            | "tools"
            | "examples"
            | "packages"
            | "apps"
            | "services"
            | "modules"
            | "cmd"
            | "internal"
            | "libs"
    ) {
        if let Some(second) = parts.next() {
            return format!("{first}/{second}");
        }
    }
    "root".to_owned()
}

fn parent_dir(rel_path: &str) -> &str {
    rel_path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
}

fn build_symbol_index(
    store: &InMemorySpaceStore,
    space_id: &Id,
    existing_files: &BTreeMap<String, IndexedFileRecord>,
    deleted_uris: &BTreeSet<&str>,
    replaced_uris: &BTreeSet<&str>,
    existing_test_ids: &BTreeSet<String>,
    parsed_files: &[ExtractedFile],
) -> SymbolIndex {
    let mut index = SymbolIndex {
        by_short_name: BTreeMap::new(),
        by_qualified: BTreeMap::new(),
    };
    if let Ok(cells) = store.cells_in_space(space_id) {
        for cell in cells {
            if cell.cell_type == "code.file" || cell.cell_type == "code.unresolved" {
                continue;
            }
            let uri = cell_source_uri(&cell).to_owned();
            if deleted_uris.contains(uri.as_str()) || replaced_uris.contains(uri.as_str()) {
                continue;
            }
            if let Some(label) = cell.label {
                let is_test =
                    existing_test_ids.contains(cell.id.as_str()) || is_test_rel_path(&uri);
                let prefix = crate_prefix(&uri);
                let fam = existing_files
                    .get(&uri)
                    .map(|rec| language_family(&rec.language))
                    .unwrap_or("other");
                index.insert(SymbolEntry {
                    id: cell.id,
                    rel_path: uri,
                    crate_prefix: prefix,
                    cell_type: cell.cell_type,
                    qualified_name: label,
                    is_test,
                    language_family: fam,
                });
            }
        }
    }
    for file in parsed_files {
        let fam = language_family(&file.language);
        for sym in &file.symbols {
            if sym.kind == SymbolKind::File {
                continue;
            }
            if let Ok(id) = Id::new(sym.id.clone()) {
                index.insert(SymbolEntry {
                    id,
                    rel_path: file.rel_path.clone(),
                    crate_prefix: crate_prefix(&file.rel_path),
                    cell_type: sym.kind.cell_type().to_owned(),
                    qualified_name: sym.qualified_name.clone(),
                    is_test: sym.is_test,
                    language_family: fam,
                });
            }
        }
    }
    index
}

fn resolve_relation(
    space_id: &Id,
    extracted: &ExtractedFile,
    rel: &ExtractedRelation,
    index: &SymbolIndex,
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
fn maybe_rebind_incidence(
    store: &InMemorySpaceStore,
    space_id: &Id,
    inc: &Incidence,
    doomed_cells: &BTreeSet<Id>,
    existing_files: &BTreeMap<String, IndexedFileRecord>,
    registry: &AnalyzerRegistry,
    index: &SymbolIndex,
    needed_stubs: &mut BTreeMap<Id, Cell>,
) -> Result<Option<Incidence>> {
    let target_is_doomed = doomed_cells.contains(&inc.to_cell_id);
    let target_is_stub = store
        .cell(&inc.to_cell_id)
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
        .or_else(|| {
            store
                .cell(&inc.to_cell_id)
                .and_then(|cell| cell.label.as_deref())
        })
        .unwrap_or(inc.to_cell_id.as_str());
    let mut ref_target = SymbolRefTarget::plain(target_symbol);
    if let Some((prefix, _)) = target_symbol.rsplit_once("::") {
        let ty = prefix.rsplit("::").next().unwrap_or(prefix).trim();
        if ty.chars().next().is_some_and(|ch| ch.is_ascii_uppercase()) {
            ref_target.receiver_type_hint = Some(ty.to_owned());
        }
    }
    let empty_aliases = BTreeMap::new();
    let caller_is_test = store.cell(&inc.from_cell_id).is_some_and(|cell| {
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

fn collect_doomed_defined_cells(
    store: &InMemorySpaceStore,
    space_id: &Id,
    deleted_uris: &BTreeSet<&str>,
    replaced_uris: &BTreeSet<&str>,
    keep_cell_ids: &BTreeSet<Id>,
) -> Result<BTreeSet<Id>> {
    let mut doomed = BTreeSet::new();
    for cell in store.cells_in_space(space_id)? {
        if cell.cell_type == "code.unresolved" {
            continue;
        }
        let uri = cell_source_uri(&cell);
        if deleted_uris.contains(uri)
            || (replaced_uris.contains(uri) && !keep_cell_ids.contains(&cell.id))
        {
            doomed.insert(cell.id);
        }
    }
    Ok(doomed)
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

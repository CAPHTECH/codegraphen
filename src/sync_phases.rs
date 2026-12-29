//! Sequential phase helpers extracted from `sync_repository_with_options`
//! to keep the orchestrator concise and auditable.

use crate::error::{CodeGraphenError, Result};
use crate::model::{ExtractedFile, SymbolKind, SymbolPayload};
use crate::storage::{accepted_incidence_id, build_accepted_incidence, CodeGraphDb};
use crate::sync::{
    cell_source_uri, code_provenance, code_provenance_uri_only, compact_inc_id,
    crate_group_for_file, resolve_relation, sha256_hex, DiskFile, SymbolIndex, CRATES_SOURCE_URI,
    DEPENDS_SOURCE_URI,
};
use higher_graphen_core::{Confidence, Id, Provenance, SourceKind, SourceRef};
use higher_graphen_store_sqlite::AcceptedResolution;
use higher_graphen_structure::space::{
    Cell, CellQuery, DanglingPolicy, Incidence, IncidenceOrientation, IncidenceQuery, SpacePatch,
    SpaceReader,
};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) struct DefinedCellsOut {
    pub keep_cell_ids: BTreeSet<Id>,
    pub new_defined_cells: Vec<Cell>,
    pub new_payloads: Vec<SymbolPayload>,
}

pub(crate) fn build_defined_cells_and_payloads(
    space_id: &Id,
    parsed_files: &[ExtractedFile],
) -> Result<DefinedCellsOut> {
    let mut keep_cell_ids = BTreeSet::new();
    let mut new_defined_cells = Vec::new();
    let mut new_payloads = Vec::new();
    for extracted in parsed_files {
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
            let cell_dim = if sym.kind == SymbolKind::File { 1 } else { 0 };
            let mut cell = Cell::new(cell_id, space_id.clone(), cell_dim, sym.kind.cell_type())
                .with_label(sym.qualified_name.clone())
                .with_context(Id::new(context_name)?)
                .with_provenance(prov);
            for cfg_ctx in &sym.cfg_contexts {
                if let Ok(ctx_id) = Id::new(cfg_ctx.clone()) {
                    cell = cell.with_context(ctx_id);
                }
            }
            new_defined_cells.push(cell);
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
                snippet: String::new(),
                is_test: sym.is_test,
            });
        }
    }
    Ok(DefinedCellsOut {
        keep_cell_ids,
        new_defined_cells,
        new_payloads,
    })
}

pub(crate) fn collect_doomed_cells(
    existing_changed_cells: Vec<Cell>,
    deleted_set: &BTreeSet<&str>,
    keep_cell_ids: &BTreeSet<Id>,
) -> BTreeSet<Id> {
    existing_changed_cells
        .into_iter()
        .filter(|cell| {
            cell.cell_type != "code.unresolved"
                && cell.cell_type != "code.crate"
                && (deleted_set.contains(cell_source_uri(cell))
                    || (cell.cell_type != "code.module_face" && !keep_cell_ids.contains(&cell.id)))
        })
        .map(|cell| cell.id)
        .collect()
}

pub(crate) struct ResolutionSyncCtx<'a> {
    pub db: &'a CodeGraphDb,
    pub space_id: &'a Id,
    pub accepted_resolutions: &'a [AcceptedResolution],
    pub doomed_cell_ids: &'a BTreeSet<Id>,
    pub keep_cell_ids: &'a BTreeSet<Id>,
    pub needs_full_reindex: bool,
}

pub(crate) fn reconcile_accepted_resolutions(
    ctx: &ResolutionSyncCtx<'_>,
    new_incidences: &mut BTreeMap<Id, Incidence>,
    drop_inc_ids: &mut BTreeSet<Id>,
) -> Result<Vec<String>> {
    let mut stale_resolution_keys = Vec::new();
    for res in ctx.accepted_resolutions {
        let from_alive = !ctx.doomed_cell_ids.contains(&res.from_cell_id)
            && (ctx.keep_cell_ids.contains(&res.from_cell_id)
                || (!ctx.needs_full_reindex
                    && ctx.db.space_store().get_cell(&res.from_cell_id)?.is_some()));
        let target_alive = !ctx.doomed_cell_ids.contains(&res.target_cell_id)
            && (ctx.keep_cell_ids.contains(&res.target_cell_id)
                || (!ctx.needs_full_reindex
                    && ctx
                        .db
                        .space_store()
                        .get_cell(&res.target_cell_id)?
                        .is_some()));
        if from_alive && target_alive {
            let inc = build_accepted_incidence(ctx.space_id, res)?;
            new_incidences.insert(inc.id.clone(), inc);
            if res.relation_type == "calls" && !ctx.needs_full_reindex {
                for poss_id in ctx.db.load_possible_calls_between(
                    ctx.space_id,
                    res.from_cell_id.as_str(),
                    res.target_cell_id.as_str(),
                )? {
                    drop_inc_ids.insert(poss_id);
                }
            }
        } else {
            stale_resolution_keys.push(res.resolution_key.clone());
            if !ctx.needs_full_reindex {
                let inc_id = accepted_incidence_id(
                    res.from_cell_id.as_str(),
                    res.target_cell_id.as_str(),
                    &res.relation_type,
                )?;
                if ctx.db.space_store().get_incidence(&inc_id)?.is_some() {
                    drop_inc_ids.insert(inc_id);
                }
            }
        }
    }
    Ok(stale_resolution_keys)
}

pub(crate) struct CratesSyncCtx<'a> {
    pub db: &'a CodeGraphDb,
    pub space_id: &'a Id,
    pub symbol_index: &'a SymbolIndex,
    pub live_files: &'a BTreeSet<String>,
    pub parsed_files: &'a [ExtractedFile],
    pub new_payloads: &'a [SymbolPayload],
    pub deleted_set: &'a BTreeSet<&'a str>,
    pub replaced_uris: &'a BTreeSet<&'a str>,
    pub rebound_uris: &'a BTreeSet<String>,
    pub needs_full_reindex: bool,
}

pub(crate) fn reconcile_crates_and_depends(
    ctx: &CratesSyncCtx<'_>,
    drop_inc_ids: &mut BTreeSet<Id>,
    doomed_cell_ids: &mut BTreeSet<Id>,
    new_incidences: &mut BTreeMap<Id, Incidence>,
) -> Result<BTreeMap<Id, Cell>> {
    let code_ctx_id = Id::new("context:code")?;
    let crates_source_ref = SourceRef::new(SourceKind::Code).with_uri(CRATES_SOURCE_URI)?;
    let mut crate_cells: BTreeMap<Id, Cell> = BTreeMap::new();
    let mut live_crate_ids: BTreeSet<Id> = BTreeSet::new();
    for rel_path in ctx.live_files {
        let group = crate_group_for_file(ctx.symbol_index, rel_path);
        let crate_id = Id::new(format!("crate:{group}"))?;
        live_crate_ids.insert(crate_id.clone());
        crate_cells.entry(crate_id.clone()).or_insert_with(|| {
            Cell::new(crate_id, ctx.space_id.clone(), 2, "code.crate")
                .with_label(group)
                .with_context(code_ctx_id.clone())
                .with_provenance(Provenance::new(crates_source_ref.clone(), Confidence::ONE))
        });
    }
    for file in ctx.parsed_files {
        let group = crate_group_for_file(ctx.symbol_index, &file.rel_path);
        let crate_id = Id::new(format!("crate:{group}"))?;
        let file_id = Id::new(format!("file:{}", file.rel_path))?;
        let inc_id = compact_inc_id(&format!(
            "inc:{}:contains:{}->{}",
            file.rel_path, crate_id, file_id
        ))?;
        new_incidences.insert(
            inc_id.clone(),
            Incidence::new(
                inc_id,
                ctx.space_id.clone(),
                crate_id,
                file_id,
                "contains".to_owned(),
                IncidenceOrientation::Directed,
            )
            .with_provenance(code_provenance_uri_only(&file.rel_path)?),
        );
    }
    if !ctx.needs_full_reindex {
        for inc in ctx.db.space_store().query_incidences_view(
            &IncidenceQuery::new()
                .in_space(ctx.space_id.clone())
                .with_source_uri(DEPENDS_SOURCE_URI),
        )? {
            drop_inc_ids.insert(inc.id);
        }
        for crate_cell in ctx.db.space_store().query_cells_view(
            &CellQuery::new()
                .in_space(ctx.space_id.clone())
                .with_source_uri(CRATES_SOURCE_URI),
        )? {
            if !live_crate_ids.contains(&crate_cell.id) {
                doomed_cell_ids.insert(crate_cell.id);
            }
        }
    }
    let mut cell_to_file: BTreeMap<String, String> = BTreeMap::new();
    if !ctx.needs_full_reindex {
        for (cid, rel_path) in ctx.db.load_all_symbol_paths()? {
            if !ctx.deleted_set.contains(rel_path.as_str()) {
                cell_to_file.insert(cid, rel_path);
            }
        }
    }
    for p in ctx.new_payloads {
        cell_to_file.insert(p.id.clone(), p.rel_path.clone());
    }
    let mut file_deps: BTreeSet<(String, String)> = BTreeSet::new();
    let mut crate_deps: BTreeSet<(String, String)> = BTreeSet::new();
    let mut record_call_dep = |from_s: &str, to_s: &str| {
        if let (Some(f_src), Some(f_dst)) = (cell_to_file.get(from_s), cell_to_file.get(to_s)) {
            if f_src != f_dst {
                file_deps.insert((f_src.clone(), f_dst.clone()));
            }
            let c_src = crate_group_for_file(ctx.symbol_index, f_src);
            let c_dst = crate_group_for_file(ctx.symbol_index, f_dst);
            if c_src != c_dst {
                crate_deps.insert((c_src, c_dst));
            }
        }
    };
    if !ctx.needs_full_reindex {
        for (from_s, to_s, _, _) in ctx.db.load_typed_edges_by_types(&["calls"])? {
            if let Some(f_src) = cell_to_file.get(&from_s) {
                if !ctx.replaced_uris.contains(f_src.as_str())
                    && !ctx.rebound_uris.contains(f_src.as_str())
                {
                    record_call_dep(&from_s, &to_s);
                }
            }
        }
    }
    for inc in new_incidences.values() {
        if inc.relation_type == "calls" && !inc.to_cell_id.as_str().starts_with("unresolved:") {
            record_call_dep(inc.from_cell_id.as_str(), inc.to_cell_id.as_str());
        }
    }
    let dep_prov = Provenance::new(
        SourceRef::new(SourceKind::Code).with_uri(DEPENDS_SOURCE_URI)?,
        Confidence::ONE,
    );
    for (f_src, f_dst) in file_deps {
        let from_id = Id::new(format!("file:{f_src}"))?;
        let to_id = Id::new(format!("file:{f_dst}"))?;
        let inc_id = compact_inc_id(&format!("inc:dep:file:{f_src}->{f_dst}"))?;
        new_incidences.insert(
            inc_id.clone(),
            Incidence::new(
                inc_id,
                ctx.space_id.clone(),
                from_id,
                to_id,
                "depends_on".to_owned(),
                IncidenceOrientation::Directed,
            )
            .with_provenance(dep_prov.clone()),
        );
    }
    for (c_src, c_dst) in crate_deps {
        let from_id = Id::new(format!("crate:{c_src}"))?;
        let to_id = Id::new(format!("crate:{c_dst}"))?;
        if live_crate_ids.contains(&from_id) && live_crate_ids.contains(&to_id) {
            let inc_id = compact_inc_id(&format!("inc:dep:crate:{c_src}->{c_dst}"))?;
            new_incidences.insert(
                inc_id.clone(),
                Incidence::new(
                    inc_id,
                    ctx.space_id.clone(),
                    from_id,
                    to_id,
                    "depends_on".to_owned(),
                    IncidenceOrientation::Directed,
                )
                .with_provenance(dep_prov.clone()),
            );
        }
    }
    Ok(crate_cells)
}

pub(crate) fn reconcile_module_faces(
    db: &CodeGraphDb,
    space_id: &Id,
    parsed_files: &[ExtractedFile],
    needs_full_reindex: bool,
    doomed_cell_ids: &mut BTreeSet<Id>,
) -> Result<Vec<Cell>> {
    let mut face_cells: Vec<Cell> = Vec::new();
    for extracted in parsed_files {
        let face_id = Id::new(format!("face:mod:{}", extracted.rel_path))?;
        if extracted.symbols.len() < 3 {
            if !needs_full_reindex && db.space_store().get_cell(&face_id)?.is_some() {
                doomed_cell_ids.insert(face_id);
            }
            continue;
        }
        let file_id = Id::new(format!("file:{}", extracted.rel_path))?;
        let face = Cell::new(face_id, space_id.clone(), 2, "code.module_face")
            .with_label(extracted.rel_path.clone())
            .with_context(Id::new("context:code")?)
            .with_provenance(code_provenance_uri_only(&extracted.rel_path)?)
            .with_boundary_cell(file_id);
        face_cells.push(face);
    }
    Ok(face_cells)
}

pub(crate) struct PatchAssembly {
    pub space_id: Id,
    pub drop_inc_ids: BTreeSet<Id>,
    pub crate_cells: BTreeMap<Id, Cell>,
    pub new_defined_cells: Vec<Cell>,
    pub boundary_cells: Vec<Cell>,
    pub face_cells: Vec<Cell>,
    pub needed_stubs: BTreeMap<Id, Cell>,
    pub new_incidences: BTreeMap<Id, Incidence>,
    pub doomed_cell_ids: BTreeSet<Id>,
}

pub(crate) fn assemble_sync_patch(a: PatchAssembly) -> SpacePatch {
    let mut patch = SpacePatch::new(a.space_id).with_dangling_policy(DanglingPolicy::Reject);
    for inc_id in a.drop_inc_ids {
        patch = patch.remove_incidence(inc_id);
    }
    for cell in a.crate_cells.into_values() {
        patch = patch.upsert_cell(cell);
    }
    for cell in a.new_defined_cells {
        patch = patch.upsert_cell(cell);
    }
    for cell in a.boundary_cells {
        patch = patch.upsert_cell(cell);
    }
    for face in a.face_cells {
        patch = patch.upsert_cell(face);
    }
    for stub in a.needed_stubs.into_values() {
        patch = patch.upsert_cell(stub);
    }
    for inc in a.new_incidences.into_values() {
        patch = patch.upsert_incidence(inc);
    }
    let mut doomed_vec: Vec<Id> = a.doomed_cell_ids.into_iter().collect();
    // Remove higher-dimensional `face:mod:*` 2-cells before their boundary `file:*` 1-cells.
    doomed_vec.sort_by_key(|id| (!id.as_str().starts_with("face:mod:"), id.clone()));
    for cell_id in doomed_vec {
        patch = patch.remove_cell(cell_id);
    }
    patch
}

#[allow(clippy::type_complexity)]
pub(crate) fn resolve_parsed_relations_parallel(
    space_id: &Id,
    parsed_files: &[ExtractedFile],
    symbol_index: &SymbolIndex,
    accepted_pairs: &BTreeSet<(String, String, String)>,
) -> Result<(BTreeMap<Id, Cell>, BTreeMap<Id, Incidence>)> {
    if parsed_files.len() < 32 {
        return resolve_relations_chunk(space_id, parsed_files, symbol_index, accepted_pairs);
    }
    let workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .clamp(1, 8)
        .min(parsed_files.len());
    let chunk_size = parsed_files.len().div_ceil(workers);
    let chunks: Vec<&[ExtractedFile]> = parsed_files.chunks(chunk_size).collect();
    let chunk_results: Vec<Result<(BTreeMap<Id, Cell>, BTreeMap<Id, Incidence>)>> =
        std::thread::scope(|scope| {
            let handles: Vec<_> = chunks
                .into_iter()
                .map(|chunk| {
                    scope.spawn(move || {
                        resolve_relations_chunk(space_id, chunk, symbol_index, accepted_pairs)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().map_err(|_| {
                        CodeGraphenError::InvalidInput("resolver worker thread panicked".to_owned())
                    })?
                })
                .collect()
        });

    let mut needed_stubs = BTreeMap::new();
    let mut new_incidences = BTreeMap::new();
    for res in chunk_results {
        let (stubs, incs) = res?;
        for (id, cell) in stubs {
            needed_stubs.entry(id).or_insert(cell);
        }
        new_incidences.extend(incs);
    }
    Ok((needed_stubs, new_incidences))
}

#[allow(clippy::type_complexity)]
fn resolve_relations_chunk(
    space_id: &Id,
    chunk: &[ExtractedFile],
    symbol_index: &SymbolIndex,
    accepted_pairs: &BTreeSet<(String, String, String)>,
) -> Result<(BTreeMap<Id, Cell>, BTreeMap<Id, Incidence>)> {
    let mut needed_stubs = BTreeMap::new();
    let mut new_incidences = BTreeMap::new();
    for extracted in chunk {
        for rel in &extracted.relations {
            for inc in resolve_relation(
                space_id,
                extracted,
                rel,
                symbol_index,
                accepted_pairs,
                &mut needed_stubs,
            )? {
                new_incidences.insert(inc.id.clone(), inc);
            }
        }
    }
    Ok((needed_stubs, new_incidences))
}

pub(crate) fn read_disk_files_parallel(
    candidates: &[(String, std::path::PathBuf, String)],
) -> Result<BTreeMap<String, DiskFile>> {
    let read_chunk = |chunk: &[(String, std::path::PathBuf, String)]| -> Result<Vec<DiskFile>> {
        let mut out = Vec::with_capacity(chunk.len());
        for (rel_path, abs_path, language) in chunk {
            let bytes = std::fs::read(abs_path)?;
            let sha256 = sha256_hex(&bytes);
            out.push(DiskFile {
                rel_path: rel_path.clone(),
                language: language.clone(),
                sha256,
                bytes,
            });
        }
        Ok(out)
    };
    let mut files = BTreeMap::new();
    if candidates.len() < 16 {
        for disk in read_chunk(candidates)? {
            files.insert(disk.rel_path.clone(), disk);
        }
        return Ok(files);
    }
    let workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .clamp(1, 8)
        .min(candidates.len());
    let chunk_size = candidates.len().div_ceil(workers);
    let chunks: Vec<&[(String, std::path::PathBuf, String)]> =
        candidates.chunks(chunk_size).collect();
    let results: Vec<Result<Vec<DiskFile>>> = std::thread::scope(|scope| {
        let handles: Vec<_> = chunks
            .into_iter()
            .map(|c| scope.spawn(move || read_chunk(c)))
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join().map_err(|_| {
                    CodeGraphenError::InvalidInput("scanner worker thread panicked".to_owned())
                })?
            })
            .collect()
    });
    for batch in results {
        for disk in batch? {
            files.insert(disk.rel_path.clone(), disk);
        }
    }
    Ok(files)
}

pub(crate) fn is_ignored_non_code_ext(ext: &str) -> bool {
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

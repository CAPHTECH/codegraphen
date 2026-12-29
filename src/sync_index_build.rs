//! Construction helpers for [`SymbolIndex`].

use crate::analyzer::elixir_spec::{
    decode_elixir_macro_entry, decode_elixir_min_arity_entry, decode_elixir_private_entry,
    decode_elixir_ref_hint_entry,
};
use crate::model::{ExtractedFile, SymbolKind};
use crate::storage::{is_test_rel_path, IndexedFileRecord, SymbolIndexRow};
use crate::sync_resolve::{SymbolEntry, SymbolIndex};
use crate::sync_rules::language_family;
use crate::sync_workspace::{
    compute_reachable_crates, infer_crate_root_from_path, is_mod_root_file, WorkspaceCrateGraph,
};
use higher_graphen_core::Id;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub(crate) fn build_symbol_index(
    existing_rows: &[SymbolIndexRow],
    existing_files: &BTreeMap<String, IndexedFileRecord>,
    deleted_uris: &BTreeSet<&str>,
    replaced_uris: &BTreeSet<&str>,
    parsed_files: &[ExtractedFile],
    mut workspace_graph: WorkspaceCrateGraph,
    existing_mod_aliases: &[(String, String, String)],
) -> SymbolIndex {
    let mut known_dirs: BTreeSet<String> = workspace_graph
        .crate_roots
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
                    let roots = workspace_graph.crate_roots.entry(norm).or_default();
                    if !roots.iter().any(|r| r == prefix) {
                        roots.push(prefix.to_owned());
                    }
                }
            }
        }
    };

    let mut index = SymbolIndex {
        entries: Vec::new(),
        by_short_name: HashMap::new(),
        by_qualified: HashMap::new(),
        by_type_method: HashMap::new(),
        elixir_by_base_name: HashMap::new(),
        elixir_min_arities: HashMap::new(),
        elixir_macros: HashSet::new(),
        elixir_privates: HashSet::new(),
        workspace_crates: BTreeMap::new(),
        non_empty_crate_roots: Vec::new(),
        manifest_dirs: BTreeSet::new(),
        reachable_prod_crates: BTreeMap::new(),
        reachable_test_crates: BTreeMap::new(),
        path_mod_targets: HashMap::new(),
        crate_path_mod_targets: HashMap::new(),
    };
    for row in existing_rows {
        if deleted_uris.contains(row.source_uri.as_str())
            || replaced_uris.contains(row.source_uri.as_str())
            || row.source_uri == crate::boundary::BOUNDARY_SOURCE_URI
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
                crate_root: String::new(),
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
                    crate_root: String::new(),
                    cell_type: sym.kind.cell_type().to_owned(),
                    qualified_name: sym.qualified_name.clone(),
                    is_test: sym.is_test,
                    language_family: fam,
                });
            }
        }
    }
    for roots in workspace_graph.crate_roots.values_mut() {
        roots.sort();
        roots.dedup();
    }
    let mut non_empty_roots: Vec<String> = workspace_graph
        .crate_roots
        .values()
        .flat_map(|roots| roots.iter().filter(|r| !r.is_empty()).cloned())
        .collect();
    non_empty_roots.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    non_empty_roots.dedup();
    index.reachable_prod_crates = compute_reachable_crates(&workspace_graph, false);
    index.reachable_test_crates = compute_reachable_crates(&workspace_graph, true);
    index.manifest_dirs = workspace_graph.manifest_dirs;
    index.workspace_crates = workspace_graph.crate_roots;
    index.non_empty_crate_roots = non_empty_roots;

    // Precompute `crate_root` once per symbol entry now that `non_empty_crate_roots` is finalized.
    let mut root_cache: HashMap<String, String> = HashMap::new();
    for entry in &mut index.entries {
        if let Some(cached) = root_cache.get(&entry.rel_path) {
            entry.crate_root = cached.clone();
        } else {
            let root = compute_crate_root(&index.non_empty_crate_roots, &entry.rel_path).to_owned();
            root_cache.insert(entry.rel_path.clone(), root.clone());
            entry.crate_root = root;
        }
    }

    // Populate `#[path = "..."] mod x;` lookup tables from surviving and newly parsed files.
    let mut register_alias = |decl_file: &str, mod_name: &str, target_rel: &str| {
        index
            .path_mod_targets
            .entry(decl_file.to_owned())
            .or_default()
            .insert(mod_name.to_owned(), target_rel.to_owned());
        let crate_root = index
            .crate_root_for_file(decl_file)
            .unwrap_or("")
            .to_owned();
        if is_mod_root_file(decl_file) {
            index
                .crate_path_mod_targets
                .entry(crate_root)
                .or_default()
                .insert(mod_name.to_owned(), target_rel.to_owned());
        }
    };
    let mut elixir_min_arities: HashMap<String, usize> = HashMap::new();
    let mut elixir_macros: HashSet<String> = HashSet::new();
    let mut elixir_privates: HashSet<String> = HashSet::new();
    for (decl, mod_name, target) in existing_mod_aliases {
        if !deleted_uris.contains(decl.as_str()) && !replaced_uris.contains(decl.as_str()) {
            if let Some((sym_id, min_arity)) = decode_elixir_min_arity_entry(mod_name, target) {
                elixir_min_arities.insert(sym_id.to_owned(), min_arity);
            } else if let Some(sym_id) = decode_elixir_macro_entry(mod_name, target) {
                elixir_macros.insert(sym_id.to_owned());
            } else if let Some(sym_id) = decode_elixir_private_entry(mod_name, target) {
                elixir_privates.insert(sym_id.to_owned());
            } else if decode_elixir_ref_hint_entry(mod_name, target).is_some() {
                // Per-file Elixir stubless-reference hint; consumed only by `sync_rebind`.
            } else {
                register_alias(decl, mod_name, target);
            }
        }
    }
    for file in parsed_files {
        for (mod_name, val) in &file.import_aliases {
            if let Some(target_rel) = val.strip_prefix("__path__:") {
                register_alias(&file.rel_path, mod_name, target_rel);
            } else if let Some((sym_id, min_arity)) = decode_elixir_min_arity_entry(mod_name, val) {
                elixir_min_arities.insert(sym_id.to_owned(), min_arity);
            } else if let Some(sym_id) = decode_elixir_macro_entry(mod_name, val) {
                elixir_macros.insert(sym_id.to_owned());
            } else if let Some(sym_id) = decode_elixir_private_entry(mod_name, val) {
                elixir_privates.insert(sym_id.to_owned());
            } else if decode_elixir_ref_hint_entry(mod_name, val).is_some() {
                // Per-file Elixir stubless-reference hint; consumed only by `sync_rebind`.
            }
        }
    }
    index.elixir_min_arities = elixir_min_arities;
    index.elixir_macros = elixir_macros;
    index.elixir_privates = elixir_privates;
    index
}

fn compute_crate_root<'a>(non_empty_crate_roots: &'a [String], rel_path: &'a str) -> &'a str {
    for root in non_empty_crate_roots {
        if rel_path.starts_with(root.as_str()) && rel_path.as_bytes().get(root.len()) == Some(&b'/')
        {
            return root.as_str();
        }
    }
    if let Some(prefix) = infer_crate_root_from_path(rel_path) {
        return prefix;
    }
    ""
}

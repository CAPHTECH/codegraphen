//! Elixir metadata extraction and diffing helpers for incremental `sync`.

use crate::analyzer::elixir_spec::{
    decode_elixir_macro_entry, decode_elixir_min_arity_entry, decode_elixir_private_entry,
    decode_elixir_ref_hint_entry, format_elixir_arity_name, split_elixir_arity_name,
};
use crate::model::{ExtractedFile, SymbolKind};
use crate::storage::{is_test_rel_path, IndexedFileRecord, SymbolIndexRow};
use crate::sync_resolve::SymbolIndex;
use crate::sync_rules::language_family;
use higher_graphen_core::Id;
use std::collections::{BTreeMap, BTreeSet};

/// Extracted alias and Elixir resolution metadata collected from newly parsed files.
pub(crate) struct ParsedAliasMeta {
    pub(crate) new_mod_path_aliases: Vec<(String, String, String)>,
    pub(crate) new_rust_path_aliases: Vec<(String, String, String)>,
    pub(crate) new_elixir_min_arities: BTreeMap<String, usize>,
    pub(crate) new_elixir_macros: BTreeSet<String>,
    pub(crate) new_elixir_privates: BTreeSet<String>,
}

/// Collects Rust `#[path = ...]` aliases and Elixir resolution metadata from parsed files.
pub(crate) fn collect_parsed_alias_meta(parsed_files: &[ExtractedFile]) -> ParsedAliasMeta {
    let mut new_mod_path_aliases: Vec<(String, String, String)> = Vec::new();
    let mut new_rust_path_aliases: Vec<(String, String, String)> = Vec::new();
    let mut new_elixir_min_arities: BTreeMap<String, usize> = BTreeMap::new();
    let mut new_elixir_macros: BTreeSet<String> = BTreeSet::new();
    let mut new_elixir_privates: BTreeSet<String> = BTreeSet::new();

    for extracted in parsed_files {
        for (mod_name, val) in &extracted.import_aliases {
            if let Some(target_rel) = val.strip_prefix("__path__:") {
                let entry = (
                    extracted.rel_path.clone(),
                    mod_name.clone(),
                    target_rel.to_owned(),
                );
                new_rust_path_aliases.push(entry.clone());
                new_mod_path_aliases.push(entry);
            } else if let Some((sym_id, min_arity)) = decode_elixir_min_arity_entry(mod_name, val) {
                new_elixir_min_arities.insert(sym_id.to_owned(), min_arity);
                new_mod_path_aliases.push((
                    extracted.rel_path.clone(),
                    mod_name.clone(),
                    val.clone(),
                ));
            } else if let Some(sym_id) = decode_elixir_macro_entry(mod_name, val) {
                new_elixir_macros.insert(sym_id.to_owned());
                new_mod_path_aliases.push((
                    extracted.rel_path.clone(),
                    mod_name.clone(),
                    val.clone(),
                ));
            } else if let Some(sym_id) = decode_elixir_private_entry(mod_name, val) {
                new_elixir_privates.insert(sym_id.to_owned());
                new_mod_path_aliases.push((
                    extracted.rel_path.clone(),
                    mod_name.clone(),
                    val.clone(),
                ));
            } else if decode_elixir_ref_hint_entry(mod_name, val).is_some() {
                new_mod_path_aliases.push((
                    extracted.rel_path.clone(),
                    mod_name.clone(),
                    val.clone(),
                ));
            }
        }
    }

    ParsedAliasMeta {
        new_mod_path_aliases,
        new_rust_path_aliases,
        new_elixir_min_arities,
        new_elixir_macros,
        new_elixir_privates,
    }
}

/// Diff result between previous and newly parsed Elixir metadata.
pub(crate) struct ElixirMetaDiff {
    pub(crate) changed_meta_cell_ids: BTreeSet<Id>,
    pub(crate) old_elixir_min_arities: BTreeMap<String, usize>,
    pub(crate) widened_elixir_arity_names: BTreeSet<String>,
}

/// Computes changed metadata cells and widened arity names across replaced Elixir files.
pub(crate) fn diff_elixir_alias_meta(
    existing_mod_aliases: &[(String, String, String)],
    replaced_uris: &BTreeSet<&str>,
    parsed_files: &[ExtractedFile],
    parsed_meta: &ParsedAliasMeta,
) -> ElixirMetaDiff {
    let mut changed_meta_cell_ids: BTreeSet<Id> = BTreeSet::new();
    let mut old_elixir_min_arities: BTreeMap<String, usize> = BTreeMap::new();
    let mut old_elixir_macros: BTreeSet<String> = BTreeSet::new();
    let mut old_elixir_privates: BTreeSet<String> = BTreeSet::new();

    for (decl, key, val) in existing_mod_aliases {
        if !replaced_uris.contains(decl.as_str()) {
            continue;
        }
        if let Some((sym_id, old_min)) = decode_elixir_min_arity_entry(key, val) {
            old_elixir_min_arities.insert(sym_id.to_owned(), old_min);
            let narrowed_or_removed = match parsed_meta.new_elixir_min_arities.get(sym_id) {
                None => true,
                Some(&new_min) => new_min > old_min,
            };
            if narrowed_or_removed {
                if let Ok(id) = Id::new(sym_id) {
                    changed_meta_cell_ids.insert(id);
                }
            }
        } else if let Some(sym_id) = decode_elixir_macro_entry(key, val) {
            old_elixir_macros.insert(sym_id.to_owned());
        } else if let Some(sym_id) = decode_elixir_private_entry(key, val) {
            old_elixir_privates.insert(sym_id.to_owned());
        }
    }

    let mut widened_elixir_arity_names: BTreeSet<String> = BTreeSet::new();
    let sym_name_by_id: BTreeMap<&str, &str> = parsed_files
        .iter()
        .flat_map(|f| f.symbols.iter().map(|s| (s.id.as_str(), s.name.as_str())))
        .collect();

    for sym_id in old_elixir_macros
        .symmetric_difference(&parsed_meta.new_elixir_macros)
        .chain(old_elixir_privates.symmetric_difference(&parsed_meta.new_elixir_privates))
    {
        if let Ok(id) = Id::new(sym_id) {
            changed_meta_cell_ids.insert(id);
        }
        if let Some(def_short) = sym_name_by_id.get(sym_id.as_str()) {
            widened_elixir_arity_names.insert((*def_short).to_owned());
            insert_arity_range(
                &mut widened_elixir_arity_names,
                def_short,
                sym_id,
                &old_elixir_min_arities,
                &parsed_meta.new_elixir_min_arities,
            );
        }
    }

    for (sym_id, &new_min) in &parsed_meta.new_elixir_min_arities {
        if let Some(def_short) = sym_name_by_id.get(sym_id.as_str()) {
            if let Some((base, max_arity)) = split_elixir_arity_name(def_short) {
                let upper = old_elixir_min_arities
                    .get(sym_id)
                    .copied()
                    .unwrap_or(max_arity);
                if new_min < upper {
                    for arity in new_min..upper {
                        widened_elixir_arity_names.insert(format_elixir_arity_name(base, arity));
                    }
                }
            }
        }
    }

    ElixirMetaDiff {
        changed_meta_cell_ids,
        old_elixir_min_arities,
        widened_elixir_arity_names,
    }
}

/// Captures previous `is_test` flags for replaced files and Elixir method executability flags.
pub(crate) fn snapshot_old_flags(
    rows: &[SymbolIndexRow],
    existing_files: &BTreeMap<String, IndexedFileRecord>,
    replaced_uris: &BTreeSet<&str>,
) -> (BTreeMap<String, bool>, BTreeMap<String, bool>) {
    let old_tests: BTreeMap<String, bool> = rows
        .iter()
        .filter(|r| replaced_uris.contains(r.source_uri.as_str()))
        .map(|r| {
            (
                r.cell_id.clone(),
                r.is_test || is_test_rel_path(&r.source_uri),
            )
        })
        .collect();
    let old_elixir_protocol_owners: BTreeSet<String> = rows
        .iter()
        .filter(|r| {
            r.cell_type == "code.interface"
                && existing_files
                    .get(&r.source_uri)
                    .is_some_and(|rec| language_family(&rec.language) == "elixir")
        })
        .map(|r| r.label.clone())
        .collect();
    let old_exec: BTreeMap<String, bool> = rows
        .iter()
        .filter(|r| {
            r.cell_type == "code.method"
                && existing_files
                    .get(&r.source_uri)
                    .is_some_and(|rec| language_family(&rec.language) == "elixir")
        })
        .map(|r| {
            let exec = r.label.rsplit_once("::").is_some_and(|(owner, _)| {
                owner.ends_with(']') || old_elixir_protocol_owners.contains(owner)
            });
            (r.cell_id.clone(), exec)
        })
        .collect();
    (old_tests, old_exec)
}

/// Records `exec_callable` and `is_test` metadata flips into `diff` after building the index.
pub(crate) fn record_post_index_meta_flips(
    symbol_index: &SymbolIndex,
    parsed_files: &[ExtractedFile],
    old_is_test_by_id: &BTreeMap<String, bool>,
    old_elixir_method_exec: &BTreeMap<String, bool>,
    new_elixir_min_arities: &BTreeMap<String, usize>,
    diff: &mut ElixirMetaDiff,
) {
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
                diff.changed_meta_cell_ids.insert(entry.id.clone());
                let short = entry
                    .qualified_name
                    .rsplit("::")
                    .next()
                    .unwrap_or(&entry.qualified_name);
                diff.widened_elixir_arity_names.insert(short.to_owned());
                insert_arity_range(
                    &mut diff.widened_elixir_arity_names,
                    short,
                    entry.id.as_str(),
                    &diff.old_elixir_min_arities,
                    new_elixir_min_arities,
                );
            }
        }
    }
    if !old_is_test_by_id.is_empty() {
        for file in parsed_files {
            let is_elixir = file.language == "elixir";
            for sym in &file.symbols {
                if sym.kind == SymbolKind::File {
                    continue;
                }
                if old_is_test_by_id
                    .get(&sym.id)
                    .is_some_and(|&old_test| old_test != sym.is_test)
                {
                    if let Ok(id) = Id::new(sym.id.as_str()) {
                        diff.changed_meta_cell_ids.insert(id);
                    }
                    if is_elixir {
                        insert_arity_range(
                            &mut diff.widened_elixir_arity_names,
                            &sym.name,
                            &sym.id,
                            &diff.old_elixir_min_arities,
                            new_elixir_min_arities,
                        );
                    }
                }
            }
        }
    }
}

fn insert_arity_range(
    out: &mut BTreeSet<String>,
    short: &str,
    sym_id: &str,
    old_min_map: &BTreeMap<String, usize>,
    new_min_map: &BTreeMap<String, usize>,
) {
    if let Some((base, max_arity)) = split_elixir_arity_name(short) {
        let min_a = match (old_min_map.get(sym_id), new_min_map.get(sym_id)) {
            (Some(&o), Some(&n)) => o.min(n),
            (Some(&o), None) => o,
            (None, Some(&n)) => n,
            (None, None) => max_arity,
        };
        for arity in min_a..max_arity {
            out.insert(format_elixir_arity_name(base, arity));
        }
    }
}

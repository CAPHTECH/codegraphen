//! Single-path incremental caller rebinding.
//!
//! Collects affected real caller files whose outgoing edges touch doomed symbols
//! or unresolved stubs matching newly added symbols / `#[path = "..."]` module aliases,
//! re-parses each affected file from disk, and re-resolves every non-`contains` relation
//! through the canonical [`crate::sync::resolve_relation`] path (never synthesizing
//! a plain symbol target with stripped call-kind or empty import aliases).

use crate::analyzer::AnalyzerRegistry;
use crate::error::Result;
use crate::model::ExtractedFile;
use crate::storage::{CodeGraphDb, IndexedFileRecord};
use crate::sync::{
    inc_source_uri, make_unresolved_cell, resolve_relation, SymbolIndex, UNRESOLVED_SOURCE_URI,
};
use higher_graphen_core::Id;
use higher_graphen_structure::space::{
    Cell, Incidence, IncidenceQuery, SpaceReader, TraversalDirection,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub(crate) struct RebindContext<'a> {
    pub db: &'a CodeGraphDb,
    pub space_id: &'a Id,
    pub repo_root: &'a Path,
    pub registry: &'a AnalyzerRegistry,
    pub index: &'a SymbolIndex,
    pub existing_files: &'a BTreeMap<String, IndexedFileRecord>,
    pub existing_changed_ids: &'a BTreeSet<Id>,
    pub deleted_set: &'a BTreeSet<&'a str>,
    pub replaced_uris: &'a BTreeSet<&'a str>,
    pub parsed_files: &'a [ExtractedFile],
    pub doomed_cell_ids: &'a BTreeSet<Id>,
    pub changed_meta_cell_ids: &'a BTreeSet<Id>,
    pub widened_elixir_arity_names: &'a BTreeSet<String>,
    pub accepted_pairs: &'a BTreeSet<(String, String, String)>,
    pub has_new_mod_path_alias: bool,
}

/// Identifies affected caller files and re-resolves them via `resolve_relation`.
///
/// Returns the set of caller relative paths that were successfully re-parsed and
/// re-resolved (so callers can exclude them when aggregating `depends_on` edges).
pub(crate) fn rebind_incremental_callers(
    ctx: &RebindContext<'_>,
    drop_inc_ids: &mut BTreeSet<Id>,
    needed_stubs: &mut BTreeMap<Id, Cell>,
    new_incidences: &mut BTreeMap<Id, Incidence>,
) -> Result<BTreeSet<String>> {
    let mut added_short_names = BTreeSet::new();
    let mut added_elixir_callable_bases = BTreeSet::new();
    let mut added_elixir_type_names = BTreeSet::new();
    let mut competing_target_ids: BTreeSet<Id> = BTreeSet::new();
    for extracted in ctx.parsed_files {
        let is_elixir = extracted.language == "elixir";
        for sym in &extracted.symbols {
            if Id::new(sym.id.as_str()).is_ok_and(|cid| {
                !ctx.existing_changed_ids.contains(&cid) || ctx.changed_meta_cell_ids.contains(&cid)
            }) {
                added_short_names.insert(sym.name.as_str());
                if let Some((_, tail)) = sym.qualified_name.rsplit_once("::") {
                    added_short_names.insert(tail);
                }
                if is_elixir {
                    if let Some(idxs) = ctx.index.by_qualified.get(&sym.qualified_name) {
                        for &i in idxs {
                            let peer = &ctx.index.entries[i];
                            if peer.language_family == "elixir"
                                && peer.id.as_str() != sym.id.as_str()
                                && !ctx.replaced_uris.contains(peer.rel_path.as_str())
                                && !ctx.deleted_set.contains(peer.rel_path.as_str())
                            {
                                competing_target_ids.insert(peer.id.clone());
                            }
                        }
                    }
                    match sym.kind {
                        crate::model::SymbolKind::Function | crate::model::SymbolKind::Method => {
                            if let Some((base, _)) =
                                crate::analyzer::elixir_spec::split_elixir_arity_name(&sym.name)
                            {
                                added_elixir_callable_bases.insert(base);
                                if let Some((mod_prefix, _)) = sym.qualified_name.rsplit_once("::")
                                {
                                    if let Some(idxs) = ctx.index.elixir_by_base_name.get(base) {
                                        for &i in idxs {
                                            let peer = &ctx.index.entries[i];
                                            if peer.language_family == "elixir"
                                                && peer.id.as_str() != sym.id.as_str()
                                                && !ctx
                                                    .replaced_uris
                                                    .contains(peer.rel_path.as_str())
                                                && !ctx.deleted_set.contains(peer.rel_path.as_str())
                                                && peer
                                                    .qualified_name
                                                    .rsplit_once("::")
                                                    .map(|(m, _)| m)
                                                    == Some(mod_prefix)
                                            {
                                                competing_target_ids.insert(peer.id.clone());
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        crate::model::SymbolKind::Struct
                        | crate::model::SymbolKind::Module
                        | crate::model::SymbolKind::Interface
                        | crate::model::SymbolKind::TypeAlias
                            if !sym.name.is_empty() =>
                        {
                            added_elixir_type_names.insert(sym.name.as_str());
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    for widened in ctx.widened_elixir_arity_names {
        added_short_names.insert(widened.as_str());
    }

    let real_caller = |uri: &str| {
        !uri.is_empty()
            && ctx.existing_files.contains_key(uri)
            && !ctx.deleted_set.contains(uri)
            && !ctx.replaced_uris.contains(uri)
    };

    let mut affected_callers = BTreeSet::new();
    let mut doomed_fallback_incs = Vec::new();
    for doomed_id in ctx
        .doomed_cell_ids
        .iter()
        .chain(ctx.changed_meta_cell_ids.iter())
        .chain(competing_target_ids.iter())
    {
        for inc in ctx.db.space_store().incident_edges(
            ctx.space_id,
            doomed_id,
            TraversalDirection::Incoming,
            &[],
        )? {
            if !drop_inc_ids.contains(&inc.id)
                && !matches!(inc.relation_type.as_str(), "depends_on" | "contains")
            {
                let uri = inc_source_uri(&inc);
                if real_caller(uri) {
                    affected_callers.insert(uri.to_owned());
                    if ctx.doomed_cell_ids.contains(doomed_id) {
                        doomed_fallback_incs.push(inc);
                    }
                }
            }
        }
    }

    // Comment-only and body-only edits add zero new symbol IDs and zero new `#[path]`
    // aliases, so they skip the unresolved-stub scan completely.
    let mut src_cache: BTreeMap<String, Option<String>> = BTreeMap::new();
    if !added_short_names.is_empty() || ctx.has_new_mod_path_alias {
        for inc in ctx
            .db
            .load_unresolved_incoming_incidences(ctx.space_id, UNRESOLVED_SOURCE_URI)?
        {
            if drop_inc_ids.contains(&inc.id)
                || matches!(inc.relation_type.as_str(), "depends_on" | "contains")
            {
                continue;
            }
            let uri = inc_source_uri(&inc);
            if !real_caller(uri) || affected_callers.contains(uri) {
                continue;
            }
            let short = unresolved_short_name(&inc);
            let matched = ctx.has_new_mod_path_alias
                || added_short_names.contains(short)
                || src_cache
                    .entry(uri.to_owned())
                    .or_insert_with(|| std::fs::read_to_string(ctx.repo_root.join(uri)).ok())
                    .as_deref()
                    .is_some_and(|src| file_aliases_short(src, short, &added_short_names));
            if matched {
                affected_callers.insert(uri.to_owned());
            }
        }
    }

    // Unresolved Elixir captures (`&Mod.fun/1`), struct literals (`%Mod.User{}`), and
    // protocol impl targets (`defimpl P, for: Mod.User`) emit no placeholder stub, so
    // re-parse surviving Elixir files whose source could reference a newly added target.
    let mut capture_bases = added_elixir_callable_bases;
    for name in ctx.widened_elixir_arity_names {
        if let Some((base, _)) = crate::analyzer::elixir_spec::split_elixir_arity_name(name) {
            capture_bases.insert(base);
        }
    }
    if !capture_bases.is_empty() || !added_elixir_type_names.is_empty() {
        for (uri, rec) in ctx.existing_files {
            if rec.language != "elixir" || !real_caller(uri) || affected_callers.contains(uri) {
                continue;
            }
            let maybe_affected = src_cache
                .entry(uri.clone())
                .or_insert_with(|| std::fs::read_to_string(ctx.repo_root.join(uri)).ok())
                .as_deref()
                .is_some_and(|src| {
                    let has_capture = !capture_bases.is_empty()
                        && (src.contains('&') || src.contains("defimpl"))
                        && capture_bases.iter().any(|base| src.contains(base));
                    let has_type_ref = !added_elixir_type_names.is_empty()
                        && (src.contains('%')
                            || src.contains("defimpl")
                            || src.contains("@behaviour"))
                        && added_elixir_type_names.iter().any(|ty| src.contains(ty));
                    has_capture || has_type_ref
                });
            if maybe_affected {
                affected_callers.insert(uri.clone());
            }
        }
    }

    rebind_affected_caller_files(
        ctx,
        &affected_callers,
        &doomed_fallback_incs,
        drop_inc_ids,
        needed_stubs,
        new_incidences,
    )
}

fn rebind_affected_caller_files(
    ctx: &RebindContext<'_>,
    affected_callers: &BTreeSet<String>,
    doomed_fallback_incs: &[Incidence],
    drop_inc_ids: &mut BTreeSet<Id>,
    needed_stubs: &mut BTreeMap<Id, Cell>,
    new_incidences: &mut BTreeMap<Id, Incidence>,
) -> Result<BTreeSet<String>> {
    let store = ctx.db.space_store();
    let mut rebound = BTreeSet::new();
    for caller_rel in affected_callers {
        let parsed = std::fs::read(ctx.repo_root.join(caller_rel))
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|src| {
                ctx.registry
                    .analyzer_for_path(Path::new(caller_rel))
                    .and_then(|a| a.extract_file(caller_rel, &src).ok())
            });
        if let Some(re_extracted) = parsed {
            let old_incs = store.query_incidences_view(
                &IncidenceQuery::new()
                    .in_space(ctx.space_id.clone())
                    .with_source_uri(caller_rel.as_str()),
            )?;
            for inc in old_incs {
                if !matches!(inc.relation_type.as_str(), "contains" | "depends_on") {
                    drop_inc_ids.insert(inc.id);
                }
            }
            for rel in &re_extracted.relations {
                if rel.relation_type == "contains" {
                    continue;
                }
                for inc in resolve_relation(
                    ctx.space_id,
                    &re_extracted,
                    rel,
                    ctx.index,
                    ctx.accepted_pairs,
                    needed_stubs,
                )? {
                    new_incidences.insert(inc.id.clone(), inc);
                }
            }
            rebound.insert(caller_rel.clone());
        } else {
            for inc in doomed_fallback_incs
                .iter()
                .filter(|i| inc_source_uri(i) == caller_rel)
            {
                let stub = make_unresolved_cell(
                    ctx.space_id,
                    &inc.relation_type,
                    unresolved_target_label(inc),
                )?;
                let stub_id = stub.id.clone();
                needed_stubs.entry(stub_id.clone()).or_insert(stub);
                let mut updated = inc.clone();
                updated.to_cell_id = stub_id;
                new_incidences.insert(updated.id.clone(), updated);
            }
        }
    }
    Ok(rebound)
}

fn unresolved_target_label(inc: &Incidence) -> &str {
    inc.provenance
        .as_ref()
        .and_then(|p| p.source.source_local_id.as_deref())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let id = inc.to_cell_id.as_str();
            id.strip_prefix("unresolved:")
                .and_then(|rest| rest.split_once(':').map(|(_, sym)| sym))
                .unwrap_or(id)
        })
}

fn unresolved_short_name(inc: &Incidence) -> &str {
    let raw = unresolved_target_label(inc);
    raw.rsplit("::").next().unwrap_or(raw).trim()
}

fn file_aliases_short(src: &str, short: &str, added: &BTreeSet<&str>) -> bool {
    let needle = format!("as {short}");
    src.contains(&needle) && added.iter().any(|n| src.contains(n))
}

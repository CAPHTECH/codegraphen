//! In-memory [`SymbolIndex`] construction and call/reference resolution.

use crate::model::{ExtractedFile, SymbolKind, SymbolRefTarget};
use crate::storage::{is_test_rel_path, IndexedFileRecord};
use crate::sync_qualified::{
    expand_leading_module_alias, filter_prod_candidates, is_external_stdlib_path_for_family,
    is_stdlib_concrete_type, pick_best, pick_outcome,
};
use crate::sync_rules::{is_generic_method_name, language_family};
use crate::sync_workspace::{
    compute_reachable_crates, infer_crate_root_from_path, is_mod_root_file, WorkspaceCrateGraph,
};
use higher_graphen_core::Id;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub(crate) enum ResolveOutcome {
    Unique(Id),
    Ambiguous(Vec<Id>),
    Unresolved,
}

#[derive(Clone)]
pub(crate) struct SymbolEntry {
    pub(crate) id: Id,
    pub(crate) rel_path: String,
    pub(crate) crate_root: String,
    pub(crate) cell_type: String,
    pub(crate) qualified_name: String,
    pub(crate) is_test: bool,
    pub(crate) language_family: &'static str,
}

impl SymbolEntry {
    pub(crate) fn matches_type_method(&self, ty: &str, method: &str) -> bool {
        let Some(owner_part) = self
            .qualified_name
            .strip_suffix(method)
            .and_then(|s| s.strip_suffix("::"))
        else {
            return false;
        };
        if owner_part == ty
            || owner_part
                .strip_suffix(ty)
                .is_some_and(|prefix| prefix.ends_with("::"))
        {
            return true;
        }
        if let Some(before_close) = owner_part.strip_suffix(']') {
            let mut search_from = 0;
            while let Some(pos) = before_close[search_from..].find('[') {
                let abs = search_from + pos;
                let prefix = &before_close[..abs];
                let inside = &before_close[abs + 1..];
                if !inside.contains(']')
                    && (prefix == ty || prefix.strip_suffix(ty).is_some_and(|p| p.ends_with("::")))
                {
                    return true;
                }
                search_from = abs + 1;
            }
        }
        false
    }
}

pub(crate) struct SymbolIndex {
    pub(crate) entries: Vec<SymbolEntry>,
    pub(crate) by_short_name: HashMap<String, Vec<usize>>,
    pub(crate) by_qualified: HashMap<String, Vec<usize>>,
    pub(crate) by_type_method: HashMap<String, HashMap<String, Vec<usize>>>,
    pub(crate) elixir_by_base_name: HashMap<String, Vec<usize>>,
    pub(crate) elixir_min_arities: HashMap<String, usize>,
    pub(crate) elixir_macros: HashSet<String>,
    pub(crate) elixir_privates: HashSet<String>,
    pub(crate) workspace_crates: BTreeMap<String, Vec<String>>,
    pub(crate) non_empty_crate_roots: Vec<String>,
    pub(crate) manifest_dirs: BTreeSet<String>,
    pub(crate) reachable_prod_crates: BTreeMap<String, BTreeSet<String>>,
    pub(crate) reachable_test_crates: BTreeMap<String, BTreeSet<String>>,
    pub(crate) path_mod_targets: HashMap<String, HashMap<String, String>>,
    pub(crate) crate_path_mod_targets: HashMap<String, HashMap<String, String>>,
}

impl SymbolIndex {
    fn insert(&mut self, entry: SymbolEntry) {
        let idx = self.entries.len();
        let short = entry
            .qualified_name
            .rsplit("::")
            .next()
            .unwrap_or(&entry.qualified_name)
            .to_owned();
        let qualified = entry.qualified_name.clone();
        let is_elixir = entry.language_family == "elixir";
        self.entries.push(entry);
        if is_elixir {
            if let Some((base, _)) = crate::analyzer::elixir_spec::split_elixir_arity_name(&short) {
                self.elixir_by_base_name
                    .entry(base.to_owned())
                    .or_default()
                    .push(idx);
            }
        }
        if let Some((owner_part, _)) = qualified.rsplit_once("::") {
            let method_map = self.by_type_method.entry(short.clone()).or_default();
            let simple_owner = owner_part.rsplit("::").next().unwrap_or(owner_part);
            if !simple_owner.is_empty() {
                method_map
                    .entry(simple_owner.to_owned())
                    .or_default()
                    .push(idx);
            }
            if let Some(before_close) = owner_part.strip_suffix(']') {
                let mut search_from = 0;
                while let Some(pos) = before_close[search_from..].find('[') {
                    let abs = search_from + pos;
                    let inside = &before_close[abs + 1..];
                    if !inside.contains(']') {
                        let prefix = &before_close[..abs];
                        let trait_owner = prefix.rsplit("::").next().unwrap_or(prefix);
                        if !trait_owner.is_empty() && trait_owner != simple_owner {
                            method_map
                                .entry(trait_owner.to_owned())
                                .or_default()
                                .push(idx);
                        }
                    }
                    search_from = abs + 1;
                }
            }
        }
        self.by_qualified.entry(qualified).or_default().push(idx);
        self.by_short_name.entry(short).or_default().push(idx);
    }
    pub(crate) fn resolve(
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
                false,
            ),
            "references" => self.resolve_call(
                caller_rel_path,
                caller_lang_family,
                caller_is_test,
                target,
                import_aliases,
                true,
            ),
            "implements_method" => {
                if caller_lang_family == "elixir" {
                    let exact: Vec<&SymbolEntry> = self
                        .by_qualified
                        .get(&target.name)
                        .map(|idxs| {
                            idxs.iter()
                                .map(|&i| &self.entries[i])
                                .filter(|e| {
                                    e.language_family == "elixir" && e.cell_type == "code.method"
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    return pick_outcome(&exact, caller_rel_path, caller_is_test);
                }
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
                if caller_lang_family == "elixir" {
                    let exact: Vec<&SymbolEntry> = self
                        .by_qualified
                        .get(&target.name)
                        .map(|idxs| {
                            idxs.iter()
                                .map(|&i| &self.entries[i])
                                .filter(|e| {
                                    e.language_family == "elixir"
                                        && matches!(
                                            e.cell_type.as_str(),
                                            "code.trait"
                                                | "code.interface"
                                                | "code.module"
                                                | "code.struct"
                                        )
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    return pick_best(&exact, caller_rel_path, caller_is_test)
                        .map_or(ResolveOutcome::Unresolved, ResolveOutcome::Unique);
                }
                let cands = self.candidates_for_name(&target.name, |e| {
                    e.language_family == caller_lang_family
                        && matches!(e.cell_type.as_str(), "code.trait" | "code.interface")
                });
                pick_best(&cands, caller_rel_path, caller_is_test)
                    .map_or(ResolveOutcome::Unresolved, ResolveOutcome::Unique)
            }
            "imports" => {
                if caller_lang_family == "elixir" {
                    let exact: Vec<&SymbolEntry> = self
                        .by_qualified
                        .get(&target.name)
                        .map(|idxs| {
                            idxs.iter()
                                .map(|&i| &self.entries[i])
                                .filter(|e| {
                                    e.language_family == "elixir" && e.cell_type != "code.file"
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    return pick_best(&exact, caller_rel_path, caller_is_test)
                        .map_or(ResolveOutcome::Unresolved, ResolveOutcome::Unique);
                }
                let expanded = expand_leading_module_alias(&target.name, import_aliases);
                if expanded.contains("::") {
                    let outcome = self.resolve_qualified_path(
                        &expanded,
                        caller_rel_path,
                        caller_lang_family,
                        caller_is_test,
                        None,
                    );
                    if !matches!(outcome, ResolveOutcome::Unresolved) {
                        return outcome;
                    }
                }
                let cands = self.candidates_for_name(&target.name, |e| {
                    e.language_family == caller_lang_family && e.cell_type != "code.file"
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
        is_reference: bool,
    ) -> ResolveOutcome {
        // 1. Honor file-local `use` / import aliases first (e.g. `use crate::alpha::compute as run_compute;`).
        if caller_lang_family == "elixir"
            && is_reference
            && crate::analyzer::elixir_spec::split_elixir_arity_name(&target.name).is_none()
        {
            let expanded = if target.name.contains("::") {
                expand_leading_module_alias(&target.name, import_aliases)
            } else {
                import_aliases
                    .get(&target.name)
                    .cloned()
                    .unwrap_or_else(|| target.name.clone())
            };
            if is_external_stdlib_path_for_family(&expanded, caller_lang_family) {
                return ResolveOutcome::Unresolved;
            }
            let exact: Vec<&SymbolEntry> = self
                .by_qualified
                .get(&expanded)
                .map(|idxs| {
                    idxs.iter()
                        .map(|&i| &self.entries[i])
                        .filter(|e| {
                            e.language_family == "elixir"
                                && matches!(
                                    e.cell_type.as_str(),
                                    "code.module"
                                        | "code.struct"
                                        | "code.interface"
                                        | "code.type_alias"
                                )
                        })
                        .collect()
                })
                .unwrap_or_default();
            return pick_outcome(&exact, caller_rel_path, caller_is_test);
        }

        if !target.is_method_call && !target.name.contains("::") {
            if let Some(aliased) = import_aliases.get(&target.name) {
                if is_external_stdlib_path_for_family(aliased, caller_lang_family) {
                    return ResolveOutcome::Unresolved;
                }
                let outcome = self.resolve_qualified_path(
                    aliased,
                    caller_rel_path,
                    caller_lang_family,
                    caller_is_test,
                    target.owner_type.as_deref(),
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
        let caller_crate_root = self.crate_root_for_file(caller_rel_path).unwrap_or("");

        // 2. `self.method(...)` or `Self::assoc(...)` -> bind to the enclosing type first,
        // then same-file fallback, then unique non-generic inherited method on a base class.
        if target.is_self_call {
            if let Some(ref owner) = target.owner_type {
                let own_methods = self.callable_type_method_candidates(
                    owner,
                    short,
                    caller_crate_root,
                    caller_lang_family,
                    caller_is_test,
                    false,
                );
                let outcome = pick_outcome(&own_methods, caller_rel_path, caller_is_test);
                if !matches!(outcome, ResolveOutcome::Unresolved) {
                    return outcome;
                }
            }
            let all_short = self.callable_short_candidates(
                short,
                caller_crate_root,
                caller_lang_family,
                caller_is_test,
            );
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
                target.owner_type.as_deref(),
            );
        }

        // 4. Typed receiver method call (`recv.method(...)` where `recv`'s type was inferred).
        if let Some(ref recv_ty) = target.receiver_type_hint {
            let recv_methods = self.callable_type_method_candidates(
                recv_ty,
                short,
                caller_crate_root,
                caller_lang_family,
                caller_is_test,
                caller_lang_family == "rust",
            );
            let outcome = pick_outcome(&recv_methods, caller_rel_path, caller_is_test);
            if !matches!(outcome, ResolveOutcome::Unresolved) {
                return outcome;
            }
            if is_generic_method_name(short) || is_stdlib_concrete_type(recv_ty) {
                return ResolveOutcome::Unresolved;
            }
            let all_short = self.callable_short_candidates(
                short,
                caller_crate_root,
                caller_lang_family,
                caller_is_test,
            );
            let method_pool: Vec<&SymbolEntry> = if caller_lang_family == "rust" {
                all_short
                    .into_iter()
                    .filter(|e| e.cell_type == "code.method")
                    .collect()
            } else {
                all_short
            };
            // If a trait object / generic receiver had no exact type-method match, allow
            // non-generic methods with 1..=5 local candidates to surface as `possible_calls`
            // (never promoting to a confirmed `calls` edge for a mismatched receiver type).
            let is_type_param = recv_ty.len() == 1
                && recv_ty
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_uppercase());
            if is_type_param && caller_lang_family == "rust" {
                let pool = filter_prod_candidates(&method_pool, caller_rel_path, caller_is_test);
                let mut ids: Vec<Id> = pool.into_iter().map(|e| e.id.clone()).collect();
                ids.sort();
                ids.dedup();
                return if ids.is_empty() || ids.len() > 5 {
                    ResolveOutcome::Unresolved
                } else {
                    ResolveOutcome::Ambiguous(ids)
                };
            }
            let fallback = pick_outcome(&method_pool, caller_rel_path, caller_is_test);
            return match fallback {
                ResolveOutcome::Ambiguous(ids) => ResolveOutcome::Ambiguous(ids),
                _ => ResolveOutcome::Unresolved,
            };
        }

        // 5. Untyped method call (`recv.method(...)` with unknown receiver type).
        // In Rust, `.f()` can NEVER call a free function (`code.function`), must not
        // cross from production into test-only methods, and without a known receiver type
        // is routed to `possible_calls` candidates (never promoted to a confirmed `calls` edge).
        if target.is_method_call {
            if is_generic_method_name(short) {
                return ResolveOutcome::Unresolved;
            }
            let all_short = self.callable_short_candidates(
                short,
                caller_crate_root,
                caller_lang_family,
                caller_is_test,
            );
            let method_pool: Vec<&SymbolEntry> = if caller_lang_family == "rust" {
                all_short
                    .into_iter()
                    .filter(|e| e.cell_type == "code.method")
                    .collect()
            } else {
                all_short
            };
            if caller_lang_family == "rust" {
                let pool = filter_prod_candidates(&method_pool, caller_rel_path, caller_is_test);
                let mut ids: Vec<Id> = pool.into_iter().map(|e| e.id.clone()).collect();
                ids.sort();
                ids.dedup();
                return if ids.is_empty() || ids.len() > 5 {
                    ResolveOutcome::Unresolved
                } else {
                    ResolveOutcome::Ambiguous(ids)
                };
            }
            return pick_outcome(&method_pool, caller_rel_path, caller_is_test);
        }

        // 6. Bare unqualified function call (`foo(...)`) or bare value reference (`foo`).
        if is_reference && is_generic_method_name(short) {
            return ResolveOutcome::Unresolved;
        }
        let all_short = self.callable_short_candidates(
            short,
            caller_crate_root,
            caller_lang_family,
            caller_is_test,
        );
        if caller_lang_family == "elixir" {
            // Never bind an unimported bare Elixir call to an unrelated module's function.
            let top_level_same_file: Vec<&SymbolEntry> = all_short
                .into_iter()
                .filter(|e| e.rel_path == caller_rel_path && !e.qualified_name.contains("::"))
                .collect();
            if top_level_same_file.len() == 1 {
                return ResolveOutcome::Unique(top_level_same_file[0].id.clone());
            }
            let fallback: Vec<&SymbolEntry> = self
                .elixir_default_arg_bare_candidates(short)
                .into_iter()
                .filter(|e| e.rel_path == caller_rel_path && !e.qualified_name.contains("::"))
                .collect();
            if fallback.len() == 1 {
                return ResolveOutcome::Unique(fallback[0].id.clone());
            }
            return ResolveOutcome::Unresolved;
        }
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
    pub(crate) fn crate_root_for_file<'a>(&'a self, rel_path: &'a str) -> Option<&'a str> {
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
    pub(crate) fn file_in_crate_root(&self, rel_path: &str, crate_root: &str) -> bool {
        if crate_root.is_empty() {
            return !self.non_empty_crate_roots.iter().any(|root| {
                rel_path.starts_with(root.as_str())
                    && rel_path.as_bytes().get(root.len()) == Some(&b'/')
            });
        }
        rel_path.starts_with(crate_root) && rel_path.as_bytes().get(crate_root.len()) == Some(&b'/')
    }
    pub(crate) fn candidates_for_name<'a, F>(&'a self, name: &str, pred: F) -> Vec<&'a SymbolEntry>
    where
        F: Fn(&SymbolEntry) -> bool,
    {
        if let Some(exact) = self.by_qualified.get(name) {
            let filtered: Vec<&SymbolEntry> = exact
                .iter()
                .map(|&i| &self.entries[i])
                .filter(|e| pred(e))
                .collect();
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
                .map(|&i| &self.entries[i])
                .filter(|e| {
                    pred(e) && (e.qualified_name == name || e.qualified_name.ends_with(&suffix))
                })
                .collect();
        }
        cands
            .iter()
            .map(|&i| &self.entries[i])
            .filter(|e| pred(e))
            .collect()
    }
}

pub(crate) fn build_symbol_index(
    existing_rows: &[crate::storage::SymbolIndexRow],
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
            if let Some((sym_id, min_arity)) =
                crate::analyzer::elixir_spec::decode_elixir_min_arity_entry(mod_name, target)
            {
                elixir_min_arities.insert(sym_id.to_owned(), min_arity);
            } else if let Some(sym_id) =
                crate::analyzer::elixir_spec::decode_elixir_macro_entry(mod_name, target)
            {
                elixir_macros.insert(sym_id.to_owned());
            } else if let Some(sym_id) =
                crate::analyzer::elixir_spec::decode_elixir_private_entry(mod_name, target)
            {
                elixir_privates.insert(sym_id.to_owned());
            } else if crate::analyzer::elixir_spec::decode_elixir_ref_hint_entry(mod_name, target)
                .is_some()
            {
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
            } else if let Some((sym_id, min_arity)) =
                crate::analyzer::elixir_spec::decode_elixir_min_arity_entry(mod_name, val)
            {
                elixir_min_arities.insert(sym_id.to_owned(), min_arity);
            } else if let Some(sym_id) =
                crate::analyzer::elixir_spec::decode_elixir_macro_entry(mod_name, val)
            {
                elixir_macros.insert(sym_id.to_owned());
            } else if let Some(sym_id) =
                crate::analyzer::elixir_spec::decode_elixir_private_entry(mod_name, val)
            {
                elixir_privates.insert(sym_id.to_owned());
            } else if crate::analyzer::elixir_spec::decode_elixir_ref_hint_entry(mod_name, val)
                .is_some()
            {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_entry(qname: &str) -> SymbolEntry {
        SymbolEntry {
            id: Id::new(format!("sym:a.rs:method:{qname}")).expect("valid id"),
            rel_path: "src/a.rs".to_owned(),
            crate_root: String::new(),
            cell_type: "code.method".to_owned(),
            qualified_name: qname.to_owned(),
            is_test: false,
            language_family: "rust",
        }
    }

    #[test]
    fn matches_type_method_covers_exact_and_trait_impls() {
        assert!(mk_entry("Store::new").matches_type_method("Store", "new"));
        assert!(mk_entry("m::Store::new").matches_type_method("Store", "new"));
        assert!(mk_entry("Store[Trait]::run").matches_type_method("Store", "run"));
        assert!(mk_entry("m::Store[std::fmt::Display]::fmt").matches_type_method("Store", "fmt"));
        assert!(!mk_entry("MyStore::new").matches_type_method("Store", "new"));
        assert!(!mk_entry("Store[A[B]]::run").matches_type_method("Store", "run"));
        assert!(!mk_entry("Store::other").matches_type_method("Store", "new"));
    }

    #[test]
    fn elixir_multi_segment_disambiguation_and_default_arg_fallback() {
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
        let insert_ex = |idx: &mut SymbolIndex, rel: &str, kind: &str, qname: &str| {
            let id = Id::new(format!("sym:{rel}:{kind}:{qname}")).expect("id");
            idx.insert(SymbolEntry {
                id: id.clone(),
                rel_path: rel.to_owned(),
                crate_root: String::new(),
                cell_type: format!("code.{kind}"),
                qualified_name: qname.to_owned(),
                is_test: false,
                language_family: "elixir",
            });
            id
        };

        let acc_create = insert_ex(
            &mut index,
            "lib/my_app/accounts/user.ex",
            "function",
            "MyApp::Accounts::User::create/1",
        );
        let _bill_create = insert_ex(
            &mut index,
            "lib/my_app/billing/user.ex",
            "function",
            "MyApp::Billing::User::create/1",
        );
        let client_fetch_2 = insert_ex(
            &mut index,
            "lib/my_app/client.ex",
            "function",
            "MyApp::Client::fetch/2",
        );
        index
            .elixir_min_arities
            .insert(client_fetch_2.as_str().to_owned(), 1);
        let _client_strict_2 = insert_ex(
            &mut index,
            "lib/my_app/client.ex",
            "function",
            "MyApp::Client::strict/2",
        );
        let exact_1 = insert_ex(
            &mut index,
            "lib/my_app/exact.ex",
            "function",
            "MyApp::Exact::fetch/1",
        );
        let _exact_2 = insert_ex(
            &mut index,
            "lib/my_app/exact.ex",
            "function",
            "MyApp::Exact::fetch/2",
        );
        let rust_kernel_new = Id::new("sym:src/kernel.rs:method:Kernel::new").expect("id");
        index.insert(SymbolEntry {
            id: rust_kernel_new.clone(),
            rel_path: "src/kernel.rs".to_owned(),
            crate_root: String::new(),
            cell_type: "code.method".to_owned(),
            qualified_name: "Kernel::new".to_owned(),
            is_test: false,
            language_family: "rust",
        });

        let no_aliases = BTreeMap::new();
        // Multi-segment disambiguation resolves strictly to Accounts::User::create/1.
        match index.resolve(
            "calls",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Accounts::User::create/1"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, acc_create),
            _ => panic!("expected unique MyApp::Accounts::User::create/1"),
        }
        // Suffix-only module names MUST NOT match full Elixir owner paths.
        for wrong in [
            "Accounts::User::create/1",
            "User::create/1",
            "OtherApp::User::create/1",
            "Client::fetch/1",
        ] {
            assert!(
                matches!(
                    index.resolve(
                        "calls",
                        "lib/my_app/service.ex",
                        "elixir",
                        false,
                        &SymbolRefTarget::plain(wrong),
                        &no_aliases,
                    ),
                    ResolveOutcome::Unresolved
                ),
                "suffix/unindexed module name {wrong} must not resolve"
            );
        }
        // Default-arg fallback binds fetch/1 -> fetch/2 when min_arity=1 is declared.
        match index.resolve(
            "calls",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Client::fetch/1"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, client_fetch_2),
            _ => panic!("expected default-arg fallback to MyApp::Client::fetch/2"),
        }
        // Higher-arity definition WITHOUT declared default args must NOT match fewer args.
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/service.ex",
                "elixir",
                false,
                &SymbolRefTarget::plain("MyApp::Client::strict/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/service.ex",
                "elixir",
                false,
                &SymbolRefTarget::plain("strict/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        // Exact arity match takes priority over higher-arity definition.
        match index.resolve(
            "calls",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Exact::fetch/1"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, exact_1),
            _ => panic!("expected exact match MyApp::Exact::fetch/1"),
        }
        // Rust user-defined `Kernel::new` is NOT suppressed, while Elixir `Kernel::is_nil/1` is.
        match index.resolve(
            "calls",
            "src/main.rs",
            "rust",
            false,
            &SymbolRefTarget::plain("Kernel::new"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, rust_kernel_new),
            _ => panic!("expected Rust Kernel::new to resolve cleanly"),
        }
        assert!(is_external_stdlib_path_for_family(
            "Kernel::is_nil/1",
            "elixir"
        ));
        assert!(!is_external_stdlib_path_for_family("Kernel::new", "rust"));

        // Behaviour module declaring both `@callback run/1` (code.method) and `def run/1`
        // (code.function) resolves calls to the executable function instead of becoming ambiguous;
        // callback-only declarations on a `code.module` stay unresolved while `defprotocol`
        // (`code.interface`) dispatch methods remain reachable.
        let _beh_mod = insert_ex(&mut index, "lib/my_app/beh.ex", "module", "MyApp::Beh");
        let beh_fn = insert_ex(
            &mut index,
            "lib/my_app/beh.ex",
            "function",
            "MyApp::Beh::run/1",
        );
        let _beh_cb = insert_ex(
            &mut index,
            "lib/my_app/beh.ex",
            "method",
            "MyApp::Beh::run/1",
        );
        let _cb_only_mod = insert_ex(
            &mut index,
            "lib/my_app/callback_only.ex",
            "module",
            "MyApp::CallbackOnly",
        );
        let _cb_only = insert_ex(
            &mut index,
            "lib/my_app/callback_only.ex",
            "method",
            "MyApp::CallbackOnly::missing/1",
        );
        let _proto_iface = insert_ex(
            &mut index,
            "lib/my_app/proto.ex",
            "interface",
            "MyApp::Proto",
        );
        let proto_method = insert_ex(
            &mut index,
            "lib/my_app/proto.ex",
            "method",
            "MyApp::Proto::serialize/1",
        );
        match index.resolve(
            "calls",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Beh::run/1"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, beh_fn),
            _ => panic!("expected executable MyApp::Beh::run/1 over @callback"),
        }
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/service.ex",
                "elixir",
                false,
                &SymbolRefTarget::plain("MyApp::CallbackOnly::missing/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        match index.resolve(
            "calls",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Proto::serialize/1"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, proto_method),
            _ => panic!("expected protocol dispatch MyApp::Proto::serialize/1"),
        }

        // Elixir `@behaviour` (`implements`) requires exact qualified module match.
        let storage_mod = insert_ex(
            &mut index,
            "lib/my_app/storage.ex",
            "module",
            "MyApp::Storage",
        );
        assert!(matches!(
            index.resolve(
                "implements",
                "lib/my_app/service.ex",
                "elixir",
                false,
                &SymbolRefTarget::plain("Storage"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        match index.resolve(
            "implements",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Storage"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, storage_mod),
            _ => panic!("expected exact MyApp::Storage behaviour match"),
        }

        // Elixir `imports` requires exact qualified match (no suffix fallback), and bare
        // unimported calls must not bind to another module's default-arg function.
        let other_acc_user = insert_ex(
            &mut index,
            "lib/other/accounts/user.ex",
            "struct",
            "Other::Accounts::User",
        );
        assert!(matches!(
            index.resolve(
                "imports",
                "lib/my_app/service.ex",
                "elixir",
                false,
                &SymbolRefTarget::plain("Accounts::User"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        match index.resolve(
            "imports",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("Other::Accounts::User"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, other_acc_user),
            _ => panic!("expected exact Other::Accounts::User import match"),
        }
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/service.ex",
                "elixir",
                false,
                &SymbolRefTarget::plain("fetch/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));

        // Elixir `implements_method` requires exact qualified protocol match (no suffix fallback).
        assert!(matches!(
            index.resolve(
                "implements_method",
                "lib/my_app/impl.ex",
                "elixir",
                false,
                &SymbolRefTarget::plain("Proto::serialize/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        match index.resolve(
            "implements_method",
            "lib/my_app/impl.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Proto::serialize/1"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, proto_method),
            _ => panic!("expected exact MyApp::Proto::serialize/1 implements_method match"),
        }

        // Callable-kind hints (`only: :functions` / `only: :macros`) filter both exact
        // and default-argument Elixir matches.
        let mac_exact = insert_ex(
            &mut index,
            "lib/my_app/macros.ex",
            "function",
            "MyApp::Macros::dbg_mac/1",
        );
        index.elixir_macros.insert(mac_exact.as_str().to_owned());
        let mac_def = insert_ex(
            &mut index,
            "lib/my_app/macros.ex",
            "function",
            "MyApp::Macros::opt_mac/2",
        );
        index.elixir_macros.insert(mac_def.as_str().to_owned());
        index
            .elixir_min_arities
            .insert(mac_def.as_str().to_owned(), 1);

        let fn_only = |name: &str| SymbolRefTarget {
            name: name.to_owned(),
            is_self_call: false,
            is_method_call: false,
            receiver_type_hint: None,
            owner_type: Some(crate::analyzer::elixir_spec::ELIXIR_ONLY_FUNCTIONS_HINT.to_owned()),
        };
        let mac_only = |name: &str| SymbolRefTarget {
            name: name.to_owned(),
            is_self_call: false,
            is_method_call: false,
            receiver_type_hint: None,
            owner_type: Some(crate::analyzer::elixir_spec::ELIXIR_ONLY_MACROS_HINT.to_owned()),
        };

        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/caller.ex",
                "elixir",
                false,
                &fn_only("MyApp::Accounts::User::create/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unique(id) if id == acc_create
        ));
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/caller.ex",
                "elixir",
                false,
                &fn_only("MyApp::Client::fetch/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unique(id) if id == client_fetch_2
        ));
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/caller.ex",
                "elixir",
                false,
                &fn_only("MyApp::Macros::dbg_mac/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/caller.ex",
                "elixir",
                false,
                &fn_only("MyApp::Macros::opt_mac/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/caller.ex",
                "elixir",
                false,
                &mac_only("MyApp::Macros::dbg_mac/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unique(id) if id == mac_exact
        ));
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/caller.ex",
                "elixir",
                false,
                &mac_only("MyApp::Macros::opt_mac/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unique(id) if id == mac_def
        ));
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/caller.ex",
                "elixir",
                false,
                &mac_only("MyApp::Accounts::User::create/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/caller.ex",
                "elixir",
                false,
                &mac_only("MyApp::Client::fetch/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unresolved
        ));

        // Elixir qualified paths must resolve independently of Rust Cargo workspace crate names.
        index
            .workspace_crates
            .insert("MyApp".to_owned(), vec!["crates/my_app".to_owned()]);
        match index.resolve(
            "calls",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Accounts::User::create/1"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, acc_create),
            _ => panic!("expected MyApp::Accounts::User::create/1 despite matching Rust crate"),
        }
        match index.resolve(
            "calls",
            "lib/my_app/service.ex",
            "elixir",
            false,
            &SymbolRefTarget::plain("MyApp::Client::fetch/1"),
            &no_aliases,
        ) {
            ResolveOutcome::Unique(id) => assert_eq!(id, client_fetch_2),
            _ => panic!("expected MyApp::Client::fetch/1 default fallback despite Rust crate"),
        }

        // Private definitions (`defp`/`defmacrop`/`defguardp`) bind ONLY to same-file local calls.
        let priv_fn = insert_ex(
            &mut index,
            "lib/my_app/secret.ex",
            "function",
            "MyApp::Secret::hidden/1",
        );
        index.elixir_privates.insert(priv_fn.as_str().to_owned());
        let local_hint = |name: &str| SymbolRefTarget {
            name: name.to_owned(),
            is_self_call: false,
            is_method_call: false,
            receiver_type_hint: None,
            owner_type: Some(crate::analyzer::elixir_spec::ELIXIR_LOCAL_CALL_HINT.to_owned()),
        };
        assert!(matches!(
            index.resolve(
                "calls",
                "lib/my_app/secret.ex",
                "elixir",
                false,
                &local_hint("MyApp::Secret::hidden/1"),
                &no_aliases,
            ),
            ResolveOutcome::Unique(id) if id == priv_fn
        ));
        for target in [
            SymbolRefTarget::plain("MyApp::Secret::hidden/1"),
            fn_only("MyApp::Secret::hidden/1"),
            mac_only("MyApp::Secret::hidden/1"),
            local_hint("MyApp::Secret::hidden/1"),
        ] {
            let caller = if target.owner_type.as_deref()
                == Some(crate::analyzer::elixir_spec::ELIXIR_LOCAL_CALL_HINT)
            {
                "lib/my_app/other.ex"
            } else {
                "lib/my_app/secret.ex"
            };
            assert!(
                matches!(
                    index.resolve("calls", caller, "elixir", false, &target, &no_aliases),
                    ResolveOutcome::Unresolved
                ),
                "private Elixir def must not resolve for caller={caller} target={target:?}"
            );
        }
    }
}

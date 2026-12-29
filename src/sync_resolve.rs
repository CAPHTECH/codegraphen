//! In-memory [`SymbolIndex`] construction and call/reference resolution.

use crate::model::SymbolRefTarget;
use crate::sync_qualified::{
    expand_leading_module_alias, filter_prod_candidates, is_external_stdlib_path_for_family,
    is_stdlib_concrete_type, pick_best, pick_outcome,
};
use crate::sync_rules::is_generic_method_name;
use crate::sync_workspace::infer_crate_root_from_path;
use higher_graphen_core::Id;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub(crate) use crate::sync_index_build::build_symbol_index;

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
    pub(crate) fn insert(&mut self, entry: SymbolEntry) {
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

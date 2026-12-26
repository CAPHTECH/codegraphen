//! In-memory [`SymbolIndex`] construction and call/reference resolution.

use crate::model::{ExtractedFile, SymbolKind, SymbolRefTarget};
use crate::storage::{is_test_rel_path, IndexedFileRecord};
use crate::sync_qualified::{
    expand_leading_module_alias, filter_prod_candidates, is_callable, is_external_stdlib_path,
    is_stdlib_concrete_type, pick_best, pick_outcome,
};
use crate::sync_rules::{is_generic_method_name, language_family};
use crate::sync_workspace::{
    compute_reachable_crates, infer_crate_root_from_path, is_mod_root_file, WorkspaceCrateGraph,
};
use higher_graphen_core::Id;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) enum ResolveOutcome {
    Unique(Id),
    Ambiguous(Vec<Id>),
    Unresolved,
}

#[derive(Clone)]
pub(crate) struct SymbolEntry {
    pub(crate) id: Id,
    pub(crate) rel_path: String,
    pub(crate) cell_type: String,
    pub(crate) qualified_name: String,
    pub(crate) is_test: bool,
    pub(crate) language_family: &'static str,
}

impl SymbolEntry {
    pub(crate) fn matches_type_method(&self, ty: &str, method: &str) -> bool {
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

pub(crate) struct SymbolIndex {
    pub(crate) by_short_name: BTreeMap<String, Vec<SymbolEntry>>,
    pub(crate) by_qualified: BTreeMap<String, Vec<SymbolEntry>>,
    pub(crate) workspace_crates: BTreeMap<String, Vec<String>>,
    pub(crate) non_empty_crate_roots: Vec<String>,
    pub(crate) manifest_dirs: BTreeSet<String>,
    pub(crate) reachable_prod_crates: BTreeMap<String, BTreeSet<String>>,
    pub(crate) reachable_test_crates: BTreeMap<String, BTreeSet<String>>,
    pub(crate) path_mod_targets: BTreeMap<(String, String), String>,
    pub(crate) crate_path_mod_targets: BTreeMap<(String, String), String>,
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
            "imports" => {
                let expanded = expand_leading_module_alias(&target.name, import_aliases);
                if expanded.contains("::") {
                    let outcome = self.resolve_qualified_path(
                        &expanded,
                        caller_rel_path,
                        caller_lang_family,
                        caller_is_test,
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
                        e.language_family == caller_lang_family
                            && is_callable(&e.cell_type)
                            && (caller_lang_family != "rust"
                                || self.candidate_allowed_by_cargo_deps(
                                    caller_rel_path,
                                    caller_is_test,
                                    &e.rel_path,
                                ))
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
            let method_pool: Vec<&SymbolEntry> = if caller_lang_family == "rust" {
                all_short
                    .iter()
                    .copied()
                    .filter(|e| e.cell_type == "code.method")
                    .collect()
            } else {
                all_short.clone()
            };
            let recv_methods: Vec<&SymbolEntry> = method_pool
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
            let method_pool: Vec<&SymbolEntry> = if caller_lang_family == "rust" {
                all_short
                    .iter()
                    .copied()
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
    pub(crate) fn candidate_allowed_by_cargo_deps(
        &self,
        caller_rel_path: &str,
        caller_is_test: bool,
        cand_rel_path: &str,
    ) -> bool {
        let Some(caller_root) = self.crate_root_for_file(caller_rel_path) else {
            return true;
        };
        let Some(cand_root) = self.crate_root_for_file(cand_rel_path) else {
            return true;
        };
        if caller_root == cand_root {
            return true;
        }
        if !self.manifest_dirs.contains(caller_root) || !self.manifest_dirs.contains(cand_root) {
            return true;
        }
        let table = if caller_is_test {
            &self.reachable_test_crates
        } else {
            &self.reachable_prod_crates
        };
        table
            .get(caller_root)
            .is_none_or(|allowed| allowed.contains(cand_root))
    }
    pub(crate) fn candidates_for_name<'a, F>(&'a self, name: &str, pred: F) -> Vec<&'a SymbolEntry>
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
        by_short_name: BTreeMap::new(),
        by_qualified: BTreeMap::new(),
        workspace_crates: BTreeMap::new(),
        non_empty_crate_roots: Vec::new(),
        manifest_dirs: BTreeSet::new(),
        reachable_prod_crates: BTreeMap::new(),
        reachable_test_crates: BTreeMap::new(),
        path_mod_targets: BTreeMap::new(),
        crate_path_mod_targets: BTreeMap::new(),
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

    // Populate `#[path = "..."] mod x;` lookup tables from surviving and newly parsed files.
    let mut register_alias = |decl_file: &str, mod_name: &str, target_rel: &str| {
        index.path_mod_targets.insert(
            (decl_file.to_owned(), mod_name.to_owned()),
            target_rel.to_owned(),
        );
        let crate_root = index
            .crate_root_for_file(decl_file)
            .unwrap_or("")
            .to_owned();
        if is_mod_root_file(decl_file) {
            index
                .crate_path_mod_targets
                .insert((crate_root, mod_name.to_owned()), target_rel.to_owned());
        }
    };
    for (decl, mod_name, target) in existing_mod_aliases {
        if !deleted_uris.contains(decl.as_str()) && !replaced_uris.contains(decl.as_str()) {
            register_alias(decl, mod_name, target);
        }
    }
    for file in parsed_files {
        for (mod_name, val) in &file.import_aliases {
            if let Some(target_rel) = val.strip_prefix("__path__:") {
                register_alias(&file.rel_path, mod_name, target_rel);
            }
        }
    }
    index
}

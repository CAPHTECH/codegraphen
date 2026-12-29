//! Qualified path resolution and candidate selection helpers for [`SymbolIndex`].

use crate::sync_resolve::{ResolveOutcome, SymbolEntry, SymbolIndex};
use crate::sync_workspace::{
    is_mod_root_file, match_file_and_inline_split, match_in_path_mod_target,
    match_inline_qualified_name, match_module_or_subtree, match_within_crate_roots, parent_dir,
    rel_path_matches_module, rel_path_matches_module_subtree,
};
use higher_graphen_core::Id;
use std::collections::BTreeMap;

impl SymbolIndex {
    pub(crate) fn resolve_qualified_path(
        &self,
        raw_path: &str,
        caller_rel_path: &str,
        caller_lang_family: &str,
        caller_is_test: bool,
        elixir_callable_filter: Option<&str>,
    ) -> ResolveOutcome {
        if is_external_stdlib_path_for_family(raw_path, caller_lang_family) {
            return ResolveOutcome::Unresolved;
        }
        let short = raw_path.rsplit("::").next().unwrap_or(raw_path);
        // Fast O(1) path for direct type-qualified calls (`Store::new`, `Service::transform`):
        // skip scanning all `by_short_name[short]` entries when `raw_path` goes straight to Case E.
        if let Some((mod_prefix, _)) = raw_path.rsplit_once("::") {
            if caller_lang_family == "elixir" {
                let exact: Vec<&SymbolEntry> = self
                    .by_qualified
                    .get(raw_path)
                    .map(|idxs| {
                        idxs.iter()
                            .map(|&i| &self.entries[i])
                            .filter(|e| {
                                e.language_family == "elixir"
                                    && self.is_elixir_executable_callable(e)
                                    && self.matches_elixir_callable_filter(
                                        e,
                                        elixir_callable_filter,
                                        caller_rel_path,
                                    )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if !exact.is_empty() {
                    return pick_outcome(&exact, caller_rel_path, caller_is_test);
                }
                let fallback: Vec<&SymbolEntry> = self
                    .elixir_default_arg_type_candidates(mod_prefix, short)
                    .into_iter()
                    .filter(|e| {
                        self.matches_elixir_callable_filter(
                            e,
                            elixir_callable_filter,
                            caller_rel_path,
                        )
                    })
                    .collect();
                return pick_outcome(&fallback, caller_rel_path, caller_is_test);
            }
            let first_seg = raw_path.split_once("::").map(|(f, _)| f).unwrap_or("");
            let last_seg = mod_prefix.rsplit("::").next().unwrap_or(mod_prefix);
            let is_case_e = !raw_path.starts_with("__path__:")
                && !matches!(first_seg, "self" | "super" | "crate")
                && !self.workspace_crates.contains_key(first_seg);
            if is_case_e
                && last_seg
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_uppercase())
            {
                let caller_crate_root = self.crate_root_for_file(caller_rel_path).unwrap_or("");
                if mod_prefix.contains("::") {
                    let exact_mod_typed = self.callable_type_method_candidates(
                        mod_prefix,
                        short,
                        caller_crate_root,
                        caller_lang_family,
                        caller_is_test,
                        false,
                    );
                    if !exact_mod_typed.is_empty() {
                        return pick_outcome(&exact_mod_typed, caller_rel_path, caller_is_test);
                    }
                }
                let typed = self.callable_type_method_candidates(
                    last_seg,
                    short,
                    caller_crate_root,
                    caller_lang_family,
                    caller_is_test,
                    false,
                );
                return pick_outcome(&typed, caller_rel_path, caller_is_test);
            }
        }
        let Some(cands) = self.by_short_name.get(short) else {
            return ResolveOutcome::Unresolved;
        };
        let callable: Vec<&SymbolEntry> = cands
            .iter()
            .map(|&i| &self.entries[i])
            .filter(|e| e.language_family == caller_lang_family && is_callable(&e.cell_type))
            .collect();
        if callable.is_empty() {
            return ResolveOutcome::Unresolved;
        }
        if !raw_path.contains("::") {
            return pick_outcome(&callable, caller_rel_path, caller_is_test);
        }

        // Case 0: Rust `#[path = "..."] mod x;` resolved alias (`__path__:<rel_path>::<rest>`).
        if let Some(after_tag) = raw_path.strip_prefix("__path__:") {
            if let Some((target_file, rest)) = after_tag.split_once("::") {
                let matched = match_in_path_mod_target(&callable, target_file, rest, short);
                if !matched.is_empty() {
                    return pick_outcome(&matched, caller_rel_path, caller_is_test);
                }
            }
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
                    let same_file_inline = match_inline_qualified_name(
                        &callable
                            .iter()
                            .copied()
                            .filter(|e| e.rel_path == caller_rel_path)
                            .collect::<Vec<_>>(),
                        rest,
                    );
                    if !same_file_inline.is_empty() {
                        same_file_inline
                    } else {
                        let target_mod = if caller_dir.is_empty() {
                            mod_prefix.to_owned()
                        } else {
                            format!("{}/{}", caller_dir, mod_prefix.replace("::", "/"))
                        };
                        match_module_or_subtree(&callable, &target_mod)
                    }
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
                    let inline_hits = match_inline_qualified_name(&base_in_crate, rest);
                    if !inline_hits.is_empty() {
                        inline_hits
                    } else {
                        let target_mod = if ancestor.is_empty() {
                            mod_prefix.replace("::", "/")
                        } else {
                            format!("{ancestor}/{}", mod_prefix.replace("::", "/"))
                        };
                        let hits = match_module_or_subtree(&base_in_crate, &target_mod);
                        if !hits.is_empty() {
                            hits
                        } else {
                            let parent_anc = parent_dir(ancestor);
                            let up_mod = if parent_anc.is_empty() {
                                mod_prefix.replace("::", "/")
                            } else {
                                format!("{parent_anc}/{}", mod_prefix.replace("::", "/"))
                            };
                            match_module_or_subtree(&base_in_crate, &up_mod)
                        }
                    }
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
            if let Some((first_seg, tail)) = rest.split_once("::") {
                if let Some(target_file) = self
                    .crate_path_mod_targets
                    .get(caller_crate_root)
                    .and_then(|m| m.get(first_seg))
                {
                    let matched = match_in_path_mod_target(&callable, target_file, tail, short);
                    if !matched.is_empty() {
                        return pick_outcome(&matched, caller_rel_path, caller_is_test);
                    }
                }
            }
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
                    .iter()
                    .copied()
                    .filter(|e| {
                        root_refs
                            .iter()
                            .any(|root| self.file_in_crate_root(&e.rel_path, root))
                    })
                    .collect();
                let matched = match_within_crate_roots(&crate_cands, &root_refs, rest, short, true);
                if !matched.is_empty() {
                    return pick_outcome(&matched, caller_rel_path, caller_is_test);
                }
                // Follow transitive workspace dependencies for crates that re-export types/functions
                // from sibling workspace crates (e.g. `higher_graphen_runtime::CompletionReviewRequest::new`).
                let mut dep_roots: Vec<String> = Vec::new();
                for root in roots {
                    if let Some(allowed) = self.reachable_prod_crates.get(root) {
                        for dep in allowed {
                            if dep != root && !dep_roots.iter().any(|d| d == dep) {
                                dep_roots.push(dep.clone());
                            }
                        }
                    }
                }
                if !dep_roots.is_empty() {
                    let dep_refs: Vec<&str> = dep_roots.iter().map(String::as_str).collect();
                    let dep_cands: Vec<&SymbolEntry> = callable
                        .into_iter()
                        .filter(|e| {
                            dep_refs
                                .iter()
                                .any(|root| self.file_in_crate_root(&e.rel_path, root))
                        })
                        .collect();
                    let dep_matched =
                        match_within_crate_roots(&dep_cands, &dep_refs, rest, short, true);
                    if !dep_matched.is_empty() {
                        return pick_outcome(&dep_matched, caller_rel_path, caller_is_test);
                    }
                }
                return ResolveOutcome::Unresolved;
            }
        }

        // Case E: Type-qualified (`Store::new`) or relative module-qualified (`formatter::write`,
        // `tests::test_cache_root`, `census::json_kinds`).
        let caller_crate_root = self.crate_root_for_file(caller_rel_path).unwrap_or("");
        let allowed_callable: Vec<&SymbolEntry> = if caller_lang_family == "rust" {
            callable
                .iter()
                .copied()
                .filter(|e| {
                    self.crate_dep_allowed(caller_crate_root, caller_is_test, &e.crate_root)
                })
                .collect()
        } else {
            callable.clone()
        };

        let (mod_prefix, _) = raw_path.rsplit_once("::").unwrap_or((raw_path, short));
        let last_seg = mod_prefix.rsplit("::").next().unwrap_or(mod_prefix);
        if last_seg
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_uppercase())
        {
            let typed: Vec<&SymbolEntry> = allowed_callable
                .into_iter()
                .filter(|e| {
                    e.matches_type_method(last_seg, short)
                        || e.qualified_name == raw_path
                        || e.qualified_name.ends_with(&format!("::{raw_path}"))
                })
                .collect();
            return pick_outcome(&typed, caller_rel_path, caller_is_test);
        }

        // First check Rust `#[path = "..."] mod x;` declarations in caller file or crate root.
        if let Some((first_seg, tail)) = raw_path.split_once("::") {
            if let Some(target_file) = self
                .path_mod_targets
                .get(caller_rel_path)
                .and_then(|m| m.get(first_seg))
                .or_else(|| {
                    self.crate_path_mod_targets
                        .get(caller_crate_root)
                        .and_then(|m| m.get(first_seg))
                })
            {
                let matched = match_in_path_mod_target(&allowed_callable, target_file, tail, short);
                if !matched.is_empty() {
                    return pick_outcome(&matched, caller_rel_path, caller_is_test);
                }
            }
        }

        // First match inline module qualified names (e.g. `tests::test_cache_root`, `census::json_kinds`).
        let inline_hits = match_inline_qualified_name(&allowed_callable, raw_path);
        if !inline_hits.is_empty() {
            let same_file: Vec<&SymbolEntry> = inline_hits
                .iter()
                .copied()
                .filter(|e| e.rel_path == caller_rel_path)
                .collect();
            if !same_file.is_empty() {
                return pick_outcome(&same_file, caller_rel_path, caller_is_test);
            }
            let same_crate: Vec<&SymbolEntry> = inline_hits
                .iter()
                .copied()
                .filter(|e| self.file_in_crate_root(&e.rel_path, caller_crate_root))
                .collect();
            let chosen = if same_crate.is_empty() {
                inline_hits
            } else {
                same_crate
            };
            return pick_outcome(&chosen, caller_rel_path, caller_is_test);
        }

        // Mixed file-module + inline-module qualified names (e.g. `cache::tests::test_cache_root`).
        let same_crate_pool: Vec<&SymbolEntry> = allowed_callable
            .iter()
            .copied()
            .filter(|e| self.file_in_crate_root(&e.rel_path, caller_crate_root))
            .collect();
        let mixed_same_crate =
            match_file_and_inline_split(&same_crate_pool, &[caller_crate_root], raw_path);
        if !mixed_same_crate.is_empty() {
            return pick_outcome(&mixed_same_crate, caller_rel_path, caller_is_test);
        }

        let exact: Vec<&SymbolEntry> = allowed_callable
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
        let subtree: Vec<&SymbolEntry> = allowed_callable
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

    pub(crate) fn callable_short_candidates<'a>(
        &'a self,
        short: &str,
        caller_crate_root: &str,
        caller_lang_family: &str,
        caller_is_test: bool,
    ) -> Vec<&'a SymbolEntry> {
        self.by_short_name
            .get(short)
            .map(|idxs| {
                idxs.iter()
                    .map(|&i| &self.entries[i])
                    .filter(|e| {
                        e.language_family == caller_lang_family
                            && is_callable(&e.cell_type)
                            && (caller_lang_family != "rust"
                                || self.crate_dep_allowed(
                                    caller_crate_root,
                                    caller_is_test,
                                    &e.crate_root,
                                ))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn callable_type_method_candidates<'a>(
        &'a self,
        ty: &str,
        method: &str,
        caller_crate_root: &str,
        caller_lang_family: &str,
        caller_is_test: bool,
        methods_only: bool,
    ) -> Vec<&'a SymbolEntry> {
        let lookup_ty = ty.rsplit("::").next().unwrap_or(ty);
        let Some(idxs) = self
            .by_type_method
            .get(method)
            .and_then(|by_ty| by_ty.get(lookup_ty))
        else {
            return Vec::new();
        };
        idxs.iter()
            .map(|&i| &self.entries[i])
            .filter(|e| {
                e.language_family == caller_lang_family
                    && if methods_only {
                        e.cell_type == "code.method"
                    } else {
                        is_callable(&e.cell_type)
                    }
                    && (caller_lang_family != "rust"
                        || self.crate_dep_allowed(caller_crate_root, caller_is_test, &e.crate_root))
                    && e.matches_type_method(ty, method)
            })
            .collect()
    }

    pub(crate) fn is_elixir_executable_callable(&self, entry: &SymbolEntry) -> bool {
        match entry.cell_type.as_str() {
            "code.function" => true,
            "code.method" => {
                let Some((owner_part, _)) = entry.qualified_name.rsplit_once("::") else {
                    return false;
                };
                if owner_part.ends_with(']') {
                    return true;
                }
                self.by_qualified.get(owner_part).is_some_and(|idxs| {
                    idxs.iter().any(|&i| {
                        let owner = &self.entries[i];
                        owner.language_family == "elixir" && owner.cell_type == "code.interface"
                    })
                })
            }
            _ => false,
        }
    }

    pub(crate) fn matches_elixir_callable_filter(
        &self,
        entry: &SymbolEntry,
        filter: Option<&str>,
        caller_rel_path: &str,
    ) -> bool {
        if self.elixir_privates.contains(entry.id.as_str())
            && !(filter == Some(crate::analyzer::elixir_spec::ELIXIR_LOCAL_CALL_HINT)
                && entry.rel_path == caller_rel_path)
        {
            return false;
        }
        match filter {
            Some(crate::analyzer::elixir_spec::ELIXIR_ONLY_FUNCTIONS_HINT) => {
                !self.elixir_macros.contains(entry.id.as_str())
            }
            Some(crate::analyzer::elixir_spec::ELIXIR_ONLY_MACROS_HINT) => {
                self.elixir_macros.contains(entry.id.as_str())
            }
            _ => true,
        }
    }

    pub(crate) fn elixir_default_arg_type_candidates<'a>(
        &'a self,
        mod_prefix: &str,
        short: &str,
    ) -> Vec<&'a SymbolEntry> {
        let Some((base, call_arity)) = crate::analyzer::elixir_spec::split_elixir_arity_name(short)
        else {
            return Vec::new();
        };
        let Some(idxs) = self.elixir_by_base_name.get(base) else {
            return Vec::new();
        };
        idxs.iter()
            .map(|&i| &self.entries[i])
            .filter(|e| {
                if e.language_family != "elixir" || !self.is_elixir_executable_callable(e) {
                    return false;
                }
                let def_short = e
                    .qualified_name
                    .rsplit("::")
                    .next()
                    .unwrap_or(&e.qualified_name);
                let Some((def_base, def_arity)) =
                    crate::analyzer::elixir_spec::split_elixir_arity_name(def_short)
                else {
                    return false;
                };
                def_base == base
                    && e.qualified_name
                        .strip_suffix(def_short)
                        .and_then(|s| s.strip_suffix("::"))
                        == Some(mod_prefix)
                    && self
                        .elixir_min_arities
                        .get(e.id.as_str())
                        .is_some_and(|&min_a| call_arity >= min_a && call_arity < def_arity)
            })
            .collect()
    }

    pub(crate) fn elixir_default_arg_bare_candidates<'a>(
        &'a self,
        short: &str,
    ) -> Vec<&'a SymbolEntry> {
        let Some((base, call_arity)) = crate::analyzer::elixir_spec::split_elixir_arity_name(short)
        else {
            return Vec::new();
        };
        let Some(idxs) = self.elixir_by_base_name.get(base) else {
            return Vec::new();
        };
        idxs.iter()
            .map(|&i| &self.entries[i])
            .filter(|e| {
                if e.language_family != "elixir" || !is_callable(&e.cell_type) {
                    return false;
                }
                let def_short = e
                    .qualified_name
                    .rsplit("::")
                    .next()
                    .unwrap_or(&e.qualified_name);
                crate::analyzer::elixir_spec::split_elixir_arity_name(def_short).is_some_and(
                    |(def_base, def_arity)| {
                        def_base == base
                            && self
                                .elixir_min_arities
                                .get(e.id.as_str())
                                .is_some_and(|&min_a| call_arity >= min_a && call_arity < def_arity)
                    },
                )
            })
            .collect()
    }

    pub(crate) fn crate_dep_allowed(
        &self,
        caller_root: &str,
        caller_is_test: bool,
        cand_root: &str,
    ) -> bool {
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
}

pub(crate) fn is_external_stdlib_path(path: &str) -> bool {
    let p = path.trim_start_matches("::");
    matches!(p, "std" | "core" | "alloc")
        || p.starts_with("std::")
        || p.starts_with("core::")
        || p.starts_with("alloc::")
}

pub(crate) fn is_external_stdlib_path_for_family(path: &str, lang_family: &str) -> bool {
    if is_external_stdlib_path(path) {
        return true;
    }
    if lang_family == "elixir" {
        let p = path.trim_start_matches("::");
        return matches!(p, "Kernel" | "Elixir::Kernel")
            || p.starts_with("Kernel::")
            || p.starts_with("Elixir::Kernel::");
    }
    false
}

pub(crate) fn is_stdlib_concrete_type(ty: &str) -> bool {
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
            | "OsStr"
            | "OsString"
            | "Duration"
            | "Option"
            | "Result"
            | "Mutex"
            | "RwLock"
            | "Arc"
            | "Rc"
            | "Box"
    )
}

pub(crate) fn expand_leading_module_alias(
    name: &str,
    import_aliases: &BTreeMap<String, String>,
) -> String {
    let stripped = name.trim_start_matches("::");
    if let Some((first, rest)) = stripped.split_once("::") {
        if let Some(target) = import_aliases.get(first) {
            return format!("{target}::{rest}");
        }
    }
    stripped.to_owned()
}

pub(crate) fn filter_prod_candidates<'a>(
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

pub(crate) fn pick_outcome(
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

pub(crate) fn pick_best(
    cands: &[&SymbolEntry],
    caller_rel_path: &str,
    caller_is_test: bool,
) -> Option<Id> {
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

pub(crate) fn is_callable(cell_type: &str) -> bool {
    matches!(cell_type, "code.function" | "code.method")
}

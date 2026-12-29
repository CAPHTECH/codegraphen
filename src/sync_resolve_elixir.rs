//! Elixir-specific resolution helpers for [`SymbolIndex`].

use crate::analyzer::elixir_spec::{
    split_elixir_arity_name, ELIXIR_LOCAL_CALL_HINT, ELIXIR_ONLY_FUNCTIONS_HINT,
    ELIXIR_ONLY_MACROS_HINT,
};
use crate::sync_qualified::{is_callable, pick_outcome};
use crate::sync_resolve::{ResolveOutcome, SymbolEntry, SymbolIndex};

impl SymbolIndex {
    pub(crate) fn resolve_elixir_qualified_path(
        &self,
        raw_path: &str,
        mod_prefix: &str,
        short: &str,
        caller_rel_path: &str,
        caller_is_test: bool,
        elixir_callable_filter: Option<&str>,
    ) -> ResolveOutcome {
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
                self.matches_elixir_callable_filter(e, elixir_callable_filter, caller_rel_path)
            })
            .collect();
        pick_outcome(&fallback, caller_rel_path, caller_is_test)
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
            && !(filter == Some(ELIXIR_LOCAL_CALL_HINT) && entry.rel_path == caller_rel_path)
        {
            return false;
        }
        match filter {
            Some(ELIXIR_ONLY_FUNCTIONS_HINT) => !self.elixir_macros.contains(entry.id.as_str()),
            Some(ELIXIR_ONLY_MACROS_HINT) => self.elixir_macros.contains(entry.id.as_str()),
            _ => true,
        }
    }

    pub(crate) fn elixir_default_arg_type_candidates<'a>(
        &'a self,
        mod_prefix: &str,
        short: &str,
    ) -> Vec<&'a SymbolEntry> {
        let Some((base, call_arity)) = split_elixir_arity_name(short) else {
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
                let Some((def_base, def_arity)) = split_elixir_arity_name(def_short) else {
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
        let Some((base, call_arity)) = split_elixir_arity_name(short) else {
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
                split_elixir_arity_name(def_short).is_some_and(|(def_base, def_arity)| {
                    def_base == base
                        && self
                            .elixir_min_arities
                            .get(e.id.as_str())
                            .is_some_and(|&min_a| call_arity >= min_a && call_arity < def_arity)
                })
            })
            .collect()
    }
}

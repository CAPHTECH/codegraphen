//! Tree-sitter based Elixir analyzer.
//!
//! Conforms to [`crate::analyzer::elixir_spec::ElixirExtractor`].

use super::elixir_decls::extract_container_body;
use super::elixir_directives::{is_exunit_macro, is_kernel_builtin, is_special_form};
use crate::analyzer::common::{parse_tree, require_no_syntax_errors, FileBuilder};
use crate::analyzer::elixir_spec::{
    encode_elixir_ref_hint_entry, format_elixir_arity_name, is_elixir_test_path,
    normalize_elixir_module_name, split_elixir_arity_name, ElixirExtractor, ELIXIR_EXTENSIONS,
    ELIXIR_LANGUAGE_ID, ELIXIR_LOCAL_CALL_HINT, ELIXIR_ONLY_FUNCTIONS_HINT,
    ELIXIR_ONLY_MACROS_HINT,
};
use crate::analyzer::LanguageAnalyzer;
use crate::error::Result;
use crate::model::{ExtractedFile, RelationTarget, SymbolRefTarget};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

/// Extracts Elixir (`.ex`, `.exs`) modules, structs, protocols, implementations,
/// functions/macros/guards/delegates with canonical `name/arity`, lexical directives,
/// attributes, and ExUnit tests.
#[derive(Clone, Debug, Default)]
pub struct ElixirAnalyzer;

impl ElixirAnalyzer {
    /// Creates a new Elixir analyzer.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl ElixirExtractor for ElixirAnalyzer {
    fn extract_elixir_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        let language = tree_sitter_elixir::LANGUAGE.into();
        let tree = parse_tree(&language, rel_path, source)?;
        let root = tree.root_node();
        require_no_syntax_errors(root, rel_path, source)?;

        let mut builder = FileBuilder::new(rel_path, ELIXIR_LANGUAGE_ID, source);
        let file_is_test = builder.file_is_test || is_elixir_test_path(rel_path);
        builder.file_is_test = file_is_test;

        let file_id = builder.file_id.clone();
        let mut scope = LexicalScope::new(None, file_is_test);
        extract_container_body(
            &mut builder,
            root,
            &file_id,
            ContainerKind::TopLevel,
            &mut scope,
            None,
        );

        let mut ref_hints: BTreeSet<String> = BTreeSet::new();
        for rel in &builder.relations {
            if matches!(
                rel.relation_type.as_str(),
                "references" | "implements" | "implements_method"
            ) {
                if let RelationTarget::SymbolRef(t) = &rel.target {
                    let tail = t.name.rsplit("::").next().unwrap_or(&t.name);
                    if let Some((base, _)) = split_elixir_arity_name(tail) {
                        ref_hints.insert(format!("fn:{base}"));
                    } else if !tail.is_empty() {
                        ref_hints.insert(format!("ty:{tail}"));
                    }
                }
            }
        }
        for hint in ref_hints {
            let (k, v) = encode_elixir_ref_hint_entry(&hint);
            builder.add_import_alias(k, v);
        }

        Ok(builder.finish())
    }
}

impl LanguageAnalyzer for ElixirAnalyzer {
    fn language_id(&self) -> &'static str {
        ELIXIR_LANGUAGE_ID
    }

    fn extensions(&self) -> &'static [&'static str] {
        ELIXIR_EXTENSIONS
    }

    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        self.extract_elixir_file(rel_path, source)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ContainerKind {
    TopLevel,
    Module,
    Protocol,
    Impl,
}

#[derive(Clone, Debug)]
pub(super) struct LocalDefInfo {
    pub(super) min_arity: usize,
    pub(super) max_arity: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ImportKindFilter {
    All,
    Functions,
    Macros,
    Sigils,
}

impl ImportKindFilter {
    pub(super) fn owner_hint(self) -> Option<String> {
        match self {
            Self::Functions => Some(ELIXIR_ONLY_FUNCTIONS_HINT.to_owned()),
            Self::Macros => Some(ELIXIR_ONLY_MACROS_HINT.to_owned()),
            Self::All | Self::Sigils => None,
        }
    }

    pub(super) fn accepts_name(self, name: &str) -> bool {
        match self {
            Self::Sigils => name.starts_with("sigil_"),
            Self::All | Self::Functions | Self::Macros => true,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct UnqualifiedImport {
    pub(super) module: String,
    pub(super) excluded: BTreeSet<(String, usize)>,
    pub(super) kind_filter: ImportKindFilter,
}

#[derive(Clone, Debug)]
pub(super) struct DirectiveSnapshot {
    pub(super) is_test: bool,
    pub(super) aliases: BTreeMap<String, String>,
    pub(super) imported_functions: BTreeMap<(String, usize), String>,
    pub(super) unqualified_imports: Vec<UnqualifiedImport>,
    pub(super) excluded_kernel: BTreeSet<(String, usize)>,
    pub(super) kernel_only: Option<BTreeSet<(String, usize)>>,
}

#[derive(Clone, Debug)]
pub(super) struct LexicalScope {
    pub(super) enclosing_module: Option<String>,
    pub(super) is_test: bool,
    pub(super) aliases: BTreeMap<String, String>,
    pub(super) imported_functions: BTreeMap<(String, usize), String>,
    pub(super) unqualified_imports: Vec<UnqualifiedImport>,
    pub(super) excluded_kernel: BTreeSet<(String, usize)>,
    pub(super) kernel_only: Option<BTreeSet<(String, usize)>>,
    pub(super) local_defs: Rc<BTreeMap<String, Vec<LocalDefInfo>>>,
    pub(super) emitted_consts: BTreeSet<String>,
    pub(super) bound_vars: BTreeSet<String>,
}

impl LexicalScope {
    pub(super) fn new(enclosing_module: Option<String>, is_test: bool) -> Self {
        Self {
            enclosing_module,
            is_test,
            aliases: BTreeMap::new(),
            imported_functions: BTreeMap::new(),
            unqualified_imports: Vec::new(),
            excluded_kernel: BTreeSet::new(),
            kernel_only: None,
            local_defs: Rc::new(BTreeMap::new()),
            emitted_consts: BTreeSet::new(),
            bound_vars: BTreeSet::new(),
        }
    }

    pub(super) fn child_container(
        parent: &LexicalScope,
        enclosing_module: Option<String>,
        is_test: bool,
    ) -> Self {
        Self {
            enclosing_module,
            is_test,
            aliases: parent.aliases.clone(),
            imported_functions: parent.imported_functions.clone(),
            unqualified_imports: parent.unqualified_imports.clone(),
            excluded_kernel: parent.excluded_kernel.clone(),
            kernel_only: parent.kernel_only.clone(),
            local_defs: Rc::new(BTreeMap::new()),
            emitted_consts: BTreeSet::new(),
            bound_vars: BTreeSet::new(),
        }
    }

    pub(super) fn snapshot_directives(&self) -> DirectiveSnapshot {
        DirectiveSnapshot {
            is_test: self.is_test,
            aliases: self.aliases.clone(),
            imported_functions: self.imported_functions.clone(),
            unqualified_imports: self.unqualified_imports.clone(),
            excluded_kernel: self.excluded_kernel.clone(),
            kernel_only: self.kernel_only.clone(),
        }
    }

    pub(super) fn from_snapshot(
        enclosing_module: Option<String>,
        local_defs: Rc<BTreeMap<String, Vec<LocalDefInfo>>>,
        snap: DirectiveSnapshot,
    ) -> Self {
        Self {
            enclosing_module,
            is_test: snap.is_test,
            aliases: snap.aliases,
            imported_functions: snap.imported_functions,
            unqualified_imports: snap.unqualified_imports,
            excluded_kernel: snap.excluded_kernel,
            kernel_only: snap.kernel_only,
            local_defs,
            emitted_consts: BTreeSet::new(),
            bound_vars: BTreeSet::new(),
        }
    }

    pub(super) fn add_alias(&mut self, short: String, full: String) {
        if !short.is_empty() && !full.is_empty() {
            self.aliases.insert(short, full);
        }
    }

    pub(super) fn add_unqualified_import(
        &mut self,
        module: String,
        excluded: BTreeSet<(String, usize)>,
        kind_filter: ImportKindFilter,
    ) {
        if module.is_empty() {
            return;
        }
        if let Some(existing) = self
            .unqualified_imports
            .iter_mut()
            .find(|imp| imp.module == module)
        {
            existing.excluded = excluded;
            existing.kind_filter = kind_filter;
        } else {
            self.unqualified_imports.push(UnqualifiedImport {
                module,
                excluded,
                kind_filter,
            });
        }
    }

    pub(super) fn add_local_def(&mut self, name: &str, min_arity: usize, max_arity: usize) {
        let map = Rc::make_mut(&mut self.local_defs);
        let entries = map.entry(name.to_owned()).or_default();
        if let Some(existing) = entries.iter_mut().find(|d| d.max_arity == max_arity) {
            existing.min_arity = existing.min_arity.min(min_arity);
        } else {
            entries.push(LocalDefInfo {
                min_arity,
                max_arity,
            });
        }
    }

    pub(super) fn resolve_module(&self, raw: &str) -> String {
        let trimmed = raw.trim();
        if trimmed == "__MODULE__" {
            return self.enclosing_module.clone().unwrap_or_default();
        }
        let is_absolute = trimmed.starts_with("Elixir.");
        let normalized = normalize_elixir_module_name(trimmed);
        if normalized.is_empty() || is_absolute {
            return normalized;
        }
        let mut parts = normalized.split("::");
        let first = match parts.next() {
            Some(f) => f,
            None => return String::new(),
        };
        if first == "__MODULE__" {
            let rest: Vec<&str> = parts.collect();
            return match &self.enclosing_module {
                Some(enclosing) if !enclosing.is_empty() && !rest.is_empty() => {
                    format!("{enclosing}::{}", rest.join("::"))
                }
                Some(enclosing) if !enclosing.is_empty() => enclosing.clone(),
                _ => normalized,
            };
        }
        if let Some(aliased) = self.aliases.get(first) {
            let rest: Vec<&str> = parts.collect();
            if rest.is_empty() {
                aliased.clone()
            } else {
                format!("{aliased}::{}", rest.join("::"))
            }
        } else {
            normalized
        }
    }

    pub(super) fn has_local_def(&self, name: &str, arity: usize) -> bool {
        self.enclosing_module.is_some()
            && self.local_defs.get(name).is_some_and(|defs| {
                defs.iter()
                    .any(|d| d.min_arity <= arity && arity <= d.max_arity)
            })
    }

    pub(super) fn is_local_or_explicit_import(&self, name: &str, arity: usize) -> bool {
        self.has_local_def(name, arity)
            || self
                .imported_functions
                .contains_key(&(name.to_owned(), arity))
    }

    pub(super) fn is_ignored_builtin(&self, name: &str, arity: usize) -> bool {
        if is_special_form(name) || (self.is_test && is_exunit_macro(name)) {
            return true;
        }
        if is_kernel_builtin(name, arity) {
            let key = (name.to_owned(), arity);
            if self.excluded_kernel.contains(&key) {
                return false;
            }
            return match &self.kernel_only {
                Some(only) => only.contains(&key),
                None => true,
            };
        }
        false
    }

    pub(super) fn resolve_local_call(
        &self,
        name: &str,
        arity: usize,
        allow_macros_only: bool,
    ) -> SymbolRefTarget {
        if let (Some(enclosing), Some(defs)) = (&self.enclosing_module, self.local_defs.get(name)) {
            if let Some(exact) = defs.iter().find(|d| d.max_arity == arity) {
                return SymbolRefTarget {
                    name: format!(
                        "{enclosing}::{}",
                        format_elixir_arity_name(name, exact.max_arity)
                    ),
                    is_self_call: false,
                    is_method_call: false,
                    receiver_type_hint: None,
                    owner_type: Some(ELIXIR_LOCAL_CALL_HINT.to_owned()),
                };
            }
            if let Some(range_match) = defs
                .iter()
                .find(|d| d.min_arity <= arity && arity <= d.max_arity)
            {
                return SymbolRefTarget {
                    name: format!(
                        "{enclosing}::{}",
                        format_elixir_arity_name(name, range_match.max_arity)
                    ),
                    is_self_call: false,
                    is_method_call: false,
                    receiver_type_hint: None,
                    owner_type: Some(ELIXIR_LOCAL_CALL_HINT.to_owned()),
                };
            }
        }

        if let Some(target_mod) = self.imported_functions.get(&(name.to_owned(), arity)) {
            return SymbolRefTarget::plain(format!(
                "{target_mod}::{}",
                format_elixir_arity_name(name, arity)
            ));
        }

        if let Some((imp_mod, kind_filter)) =
            self.single_eligible_unqualified_import(name, arity, allow_macros_only)
        {
            return SymbolRefTarget {
                name: format!("{imp_mod}::{}", format_elixir_arity_name(name, arity)),
                is_self_call: false,
                is_method_call: false,
                receiver_type_hint: None,
                owner_type: kind_filter.owner_hint(),
            };
        }

        SymbolRefTarget::plain(format_elixir_arity_name(name, arity))
    }

    pub(super) fn single_eligible_unqualified_import(
        &self,
        name: &str,
        arity: usize,
        allow_macros_only: bool,
    ) -> Option<(&str, ImportKindFilter)> {
        let key = (name.to_owned(), arity);
        let mut eligible = self.unqualified_imports.iter().filter(|imp| {
            imp.kind_filter.accepts_name(name)
                && (allow_macros_only || imp.kind_filter != ImportKindFilter::Macros)
                && !imp.excluded.contains(&key)
        });
        let first = eligible.next()?;
        eligible
            .next()
            .is_none()
            .then_some((first.module.as_str(), first.kind_filter))
    }
}

//! Tree-sitter based Elixir analyzer.
//!
//! Conforms to [`crate::analyzer::elixir_spec::ElixirExtractor`].

use crate::analyzer::common::{
    node_text, parse_tree, qualify, require_no_syntax_errors, strip_quotes, truncate_snippet,
    FileBuilder,
};
use crate::analyzer::elixir_spec::{
    encode_elixir_macro_entry, encode_elixir_min_arity_entry, encode_elixir_private_entry,
    encode_elixir_ref_hint_entry, format_elixir_arity_name, format_exunit_test_name,
    is_elixir_test_path, normalize_elixir_module_name, split_elixir_arity_name, ElixirExtractor,
    ELIXIR_EXTENSIONS, ELIXIR_LANGUAGE_ID, ELIXIR_LOCAL_CALL_HINT, ELIXIR_ONLY_FUNCTIONS_HINT,
    ELIXIR_ONLY_MACROS_HINT, RESERVED_ELIXIR_ATTRIBUTES,
};
use crate::analyzer::LanguageAnalyzer;
use crate::error::Result;
use crate::model::{ExtractedFile, RelationTarget, SymbolKind, SymbolRefTarget};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use tree_sitter::Node;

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
enum ContainerKind {
    TopLevel,
    Module,
    Protocol,
    Impl,
}

#[derive(Clone, Debug)]
struct LocalDefInfo {
    min_arity: usize,
    max_arity: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ImportKindFilter {
    All,
    Functions,
    Macros,
    Sigils,
}

impl ImportKindFilter {
    fn owner_hint(self) -> Option<String> {
        match self {
            Self::Functions => Some(ELIXIR_ONLY_FUNCTIONS_HINT.to_owned()),
            Self::Macros => Some(ELIXIR_ONLY_MACROS_HINT.to_owned()),
            Self::All | Self::Sigils => None,
        }
    }

    fn accepts_name(self, name: &str) -> bool {
        match self {
            Self::Sigils => name.starts_with("sigil_"),
            Self::All | Self::Functions | Self::Macros => true,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct UnqualifiedImport {
    module: String,
    excluded: BTreeSet<(String, usize)>,
    kind_filter: ImportKindFilter,
}

#[derive(Clone, Debug)]
struct DirectiveSnapshot {
    is_test: bool,
    aliases: BTreeMap<String, String>,
    imported_functions: BTreeMap<(String, usize), String>,
    unqualified_imports: Vec<UnqualifiedImport>,
    excluded_kernel: BTreeSet<(String, usize)>,
    kernel_only: Option<BTreeSet<(String, usize)>>,
}

#[derive(Clone, Debug)]
struct LexicalScope {
    enclosing_module: Option<String>,
    is_test: bool,
    aliases: BTreeMap<String, String>,
    imported_functions: BTreeMap<(String, usize), String>,
    unqualified_imports: Vec<UnqualifiedImport>,
    excluded_kernel: BTreeSet<(String, usize)>,
    kernel_only: Option<BTreeSet<(String, usize)>>,
    local_defs: Rc<BTreeMap<String, Vec<LocalDefInfo>>>,
    emitted_consts: BTreeSet<String>,
    bound_vars: BTreeSet<String>,
}

impl LexicalScope {
    fn new(enclosing_module: Option<String>, is_test: bool) -> Self {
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

    fn child_container(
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

    fn snapshot_directives(&self) -> DirectiveSnapshot {
        DirectiveSnapshot {
            is_test: self.is_test,
            aliases: self.aliases.clone(),
            imported_functions: self.imported_functions.clone(),
            unqualified_imports: self.unqualified_imports.clone(),
            excluded_kernel: self.excluded_kernel.clone(),
            kernel_only: self.kernel_only.clone(),
        }
    }

    fn from_snapshot(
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

    fn add_alias(&mut self, short: String, full: String) {
        if !short.is_empty() && !full.is_empty() {
            self.aliases.insert(short, full);
        }
    }

    fn add_unqualified_import(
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

    fn add_local_def(&mut self, name: &str, min_arity: usize, max_arity: usize) {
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

    fn resolve_module(&self, raw: &str) -> String {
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

    fn has_local_def(&self, name: &str, arity: usize) -> bool {
        self.enclosing_module.is_some()
            && self.local_defs.get(name).is_some_and(|defs| {
                defs.iter()
                    .any(|d| d.min_arity <= arity && arity <= d.max_arity)
            })
    }

    fn is_local_or_explicit_import(&self, name: &str, arity: usize) -> bool {
        self.has_local_def(name, arity)
            || self
                .imported_functions
                .contains_key(&(name.to_owned(), arity))
    }

    fn is_ignored_builtin(&self, name: &str, arity: usize) -> bool {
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

    fn resolve_local_call(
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

    fn single_eligible_unqualified_import(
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

struct MergedClauseGroup<'tree> {
    ident: String,
    min_arity: usize,
    max_arity: usize,
    is_delegate: bool,
    is_macro: bool,
    is_private: bool,
    clauses: Vec<Node<'tree>>,
    first_node: Node<'tree>,
    last_node: Node<'tree>,
    delegate_target: Option<String>,
    delegate_as: Option<String>,
}

struct ImplContext {
    proto_qname: String,
    scope_prefix: String,
}

fn call_target_name<'a>(node: Node<'a>, source: &'a str) -> Option<&'a str> {
    let target = node.child_by_field_name("target")?;
    if target.kind() == "identifier" {
        let text = node_text(target, source).trim();
        (!text.is_empty()).then_some(text)
    } else {
        None
    }
}

fn call_positional_args<'tree>(node: Node<'tree>) -> Vec<Node<'tree>> {
    let mut args = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "arguments" {
            let mut ac = child.walk();
            for arg in child.named_children(&mut ac) {
                if arg.kind() != "comment" {
                    args.push(arg);
                }
            }
            break;
        }
    }
    args
}

fn find_do_block<'tree>(node: Node<'tree>) -> Option<Node<'tree>> {
    let mut cursor = node.walk();
    let found = node.children(&mut cursor).find(|c| c.kind() == "do_block");
    found
}

fn find_keyword_value<'tree>(
    args: &[Node<'tree>],
    source: &str,
    key_name: &str,
) -> Option<Node<'tree>> {
    for arg in args {
        if arg.kind() == "keywords" {
            let mut cursor = arg.walk();
            for pair in arg.named_children(&mut cursor) {
                if pair.kind() == "pair" {
                    if let (Some(k), Some(v)) = (
                        pair.child_by_field_name("key"),
                        pair.child_by_field_name("value"),
                    ) {
                        let ktext = node_text(k, source).trim().trim_end_matches(':').trim();
                        if ktext == key_name {
                            return Some(v);
                        }
                    }
                }
            }
        }
    }
    None
}

fn collect_body_statements<'tree>(container: Node<'tree>) -> Vec<Node<'tree>> {
    let mut stmts = Vec::new();
    let mut cursor = container.walk();
    for child in container.named_children(&mut cursor) {
        if child.kind() != "comment" {
            stmts.push(child);
        }
    }
    stmts
}

fn push_body_node<'tree>(node: Node<'tree>, out: &mut Vec<Node<'tree>>) {
    if node.kind() == "block" {
        for inner in collect_body_statements(node) {
            push_body_node(inner, out);
        }
    } else {
        out.push(node);
    }
}

fn collect_call_body_nodes<'tree>(call_node: Node<'tree>, source: &str) -> Vec<Node<'tree>> {
    let mut nodes = Vec::new();
    if let Some(do_block) = find_do_block(call_node) {
        nodes.extend(collect_body_statements(do_block));
    }
    let args = call_positional_args(call_node);
    if let Some(do_val) = find_keyword_value(&args, source, "do") {
        push_body_node(do_val, &mut nodes);
    }
    nodes
}

fn collect_module_statements<'tree>(call_node: Node<'tree>, source: &str) -> Vec<Node<'tree>> {
    collect_call_body_nodes(call_node, source)
}

fn is_struct_or_exception_decl(stmts: &[Node<'_>], source: &str) -> bool {
    stmts.iter().any(|stmt| {
        stmt.kind() == "call"
            && matches!(
                call_target_name(*stmt, source),
                Some("defstruct" | "defexception")
            )
    })
}

fn has_use_exunit_case(
    stmts: &[Node<'_>],
    source: &str,
    parent_scope: &LexicalScope,
    module_qname: &str,
) -> bool {
    let mut probe_scope = LexicalScope::child_container(
        parent_scope,
        Some(module_qname.to_owned()),
        parent_scope.is_test,
    );
    for stmt in stmts {
        if stmt.kind() != "call" {
            continue;
        }
        match call_target_name(*stmt, source) {
            Some("alias") => {
                let _ = apply_alias_to_scope(*stmt, source, &mut probe_scope);
            }
            Some("require") => {
                let _ = apply_require_to_scope(*stmt, source, &mut probe_scope);
            }
            Some("defmodule" | "defprotocol") => {
                if let Some(name_node) = call_positional_args(*stmt).first() {
                    if let Some(decl) = resolve_declared_module_name(
                        node_text(*name_node, source),
                        probe_scope.enclosing_module.as_deref(),
                    ) {
                        if let Some((alias_short, alias_full)) = decl.implicit_alias {
                            probe_scope.add_alias(alias_short, alias_full);
                        }
                    }
                }
            }
            Some("use") => {
                if let Some(first) = call_positional_args(*stmt).first() {
                    if probe_scope.resolve_module(node_text(*first, source)) == "ExUnit::Case" {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

fn unwrap_when_head<'tree>(node: Node<'tree>, source: &str) -> (Node<'tree>, Option<Node<'tree>>) {
    if node.kind() == "binary_operator" {
        if let Some(op) = node.child_by_field_name("operator") {
            if node_text(op, source).trim() == "when" {
                if let (Some(left), Some(right)) = (
                    node.child_by_field_name("left"),
                    node.child_by_field_name("right"),
                ) {
                    return (left, Some(right));
                }
            }
        }
    }
    (node, None)
}

fn is_default_arg(node: Node<'_>, source: &str) -> bool {
    if node.kind() == "binary_operator" {
        if let Some(op) = node.child_by_field_name("operator") {
            return node_text(op, source).trim() == r"\\";
        }
    }
    false
}

struct ParsedDefHead<'tree> {
    ident: String,
    min_arity: usize,
    max_arity: usize,
    param_nodes: Vec<Node<'tree>>,
    guard_node: Option<Node<'tree>>,
}

fn parse_def_head<'tree>(call_node: Node<'tree>, source: &str) -> Option<ParsedDefHead<'tree>> {
    let args = call_positional_args(call_node);
    let first = *args.first()?;
    let (mut head, guard_node) = unwrap_when_head(first, source);
    if head.kind() == "block" {
        let mut cursor = head.walk();
        let found = head
            .named_children(&mut cursor)
            .find(|c| c.kind() != "comment");
        drop(cursor);
        if let Some(node) = found {
            head = node;
        }
    }
    match head.kind() {
        "identifier" => {
            let ident = node_text(head, source).trim().to_owned();
            if ident.is_empty() {
                return None;
            }
            Some(ParsedDefHead {
                ident,
                min_arity: 0,
                max_arity: 0,
                param_nodes: Vec::new(),
                guard_node,
            })
        }
        "call" => {
            let ident = call_target_name(head, source)?.to_owned();
            let raw_params = call_positional_args(head);
            // Exclude trailing keywords only when they belong to a single-line `do:`?
            // Wait: in `def foo(a, opts \\ [])`, `raw_params` are the parameters inside `(...)`.
            let max_arity = raw_params.len();
            let default_count = raw_params
                .iter()
                .filter(|p| is_default_arg(**p, source))
                .count();
            let min_arity = max_arity.saturating_sub(default_count);
            Some(ParsedDefHead {
                ident,
                min_arity,
                max_arity,
                param_nodes: raw_params,
                guard_node,
            })
        }
        "binary_operator" => {
            let op = head.child_by_field_name("operator")?;
            let ident = node_text(op, source).trim().to_owned();
            if ident.is_empty() {
                return None;
            }
            let mut param_nodes = Vec::with_capacity(2);
            if let Some(left) = head.child_by_field_name("left") {
                param_nodes.push(left);
            }
            if let Some(right) = head.child_by_field_name("right") {
                param_nodes.push(right);
            }
            let max_arity = param_nodes.len();
            let default_count = param_nodes
                .iter()
                .filter(|p| is_default_arg(**p, source))
                .count();
            let min_arity = max_arity.saturating_sub(default_count);
            Some(ParsedDefHead {
                ident,
                min_arity,
                max_arity,
                param_nodes,
                guard_node,
            })
        }
        "unary_operator" => {
            let op = head.child_by_field_name("operator")?;
            let ident = node_text(op, source).trim().to_owned();
            if ident.is_empty() {
                return None;
            }
            let mut param_nodes = Vec::with_capacity(1);
            if let Some(operand) = head.child_by_field_name("operand") {
                param_nodes.push(operand);
            }
            let max_arity = param_nodes.len();
            let default_count = param_nodes
                .iter()
                .filter(|p| is_default_arg(**p, source))
                .count();
            let min_arity = max_arity.saturating_sub(default_count);
            Some(ParsedDefHead {
                ident,
                min_arity,
                max_arity,
                param_nodes,
                guard_node,
            })
        }
        _ => None,
    }
}

fn is_def_keyword(name: &str) -> bool {
    matches!(
        name,
        "def" | "defp" | "defmacro" | "defmacrop" | "defguard" | "defguardp" | "defdelegate"
    )
}

fn extract_atom_name(node: Node<'_>, source: &str) -> Option<String> {
    let text = node_text(node, source).trim();
    if let Some(stripped) = text.strip_prefix(':') {
        let clean = strip_quotes(stripped).trim();
        if !clean.is_empty() {
            return Some(clean.to_owned());
        }
    }
    None
}

fn extract_container_body(
    builder: &mut FileBuilder<'_>,
    container: Node<'_>,
    owner_id: &str,
    kind: ContainerKind,
    scope: &mut LexicalScope,
    impl_ctx: Option<&ImplContext>,
) {
    let stmts = collect_body_statements(container);
    extract_statements(builder, &stmts, owner_id, kind, scope, impl_ctx, None);
}

#[allow(clippy::too_many_arguments)]
fn extract_statements(
    builder: &mut FileBuilder<'_>,
    stmts: &[Node<'_>],
    owner_id: &str,
    kind: ContainerKind,
    scope: &mut LexicalScope,
    impl_ctx: Option<&ImplContext>,
    describe: Option<&str>,
) {
    // Pass 1: register all local function/macro/guard/delegate definitions for forward refs & defaults.
    for stmt in stmts {
        if stmt.kind() == "call" {
            if let Some(kw) = call_target_name(*stmt, builder.source) {
                if is_def_keyword(kw) {
                    if let Some(head) = parse_def_head(*stmt, builder.source) {
                        scope.add_local_def(&head.ident, head.min_arity, head.max_arity);
                    }
                }
            }
        }
    }

    // Track clause groups in order of first appearance for multi-clause merging.
    let mut clause_groups: Vec<MergedClauseGroup<'_>> = Vec::new();
    let mut group_indices: BTreeMap<(String, usize), usize> = BTreeMap::new();

    // Snapshot only the mutable lexical directives per clause; `local_defs` is shared via `Rc`.
    let mut clause_scopes: Vec<(usize, Node<'_>, DirectiveSnapshot)> = Vec::new();

    for stmt in stmts {
        match stmt.kind() {
            "call" => {
                let kw = call_target_name(*stmt, builder.source).unwrap_or("");
                match kw {
                    "defmodule" => {
                        handle_defmodule(builder, *stmt, owner_id, scope);
                    }
                    "defprotocol" => {
                        handle_defprotocol(builder, *stmt, owner_id, scope);
                    }
                    "defimpl" => {
                        handle_defimpl(builder, *stmt, owner_id, scope);
                    }
                    "alias" => {
                        handle_alias(builder, *stmt, owner_id, scope);
                    }
                    "import" => {
                        handle_import(builder, *stmt, owner_id, scope);
                    }
                    "require" => {
                        handle_require(builder, *stmt, owner_id, scope);
                    }
                    "use" => {
                        handle_use(builder, *stmt, owner_id, scope);
                    }
                    "defstruct" | "defexception" => {
                        let args = call_positional_args(*stmt);
                        for arg in args {
                            scan_expr(builder, arg, owner_id, scope, 0);
                        }
                    }
                    "describe" if scope.is_test => {
                        let args = call_positional_args(*stmt);
                        let desc = args
                            .first()
                            .map(|n| strip_quotes(node_text(*n, builder.source)).to_owned());
                        let next_desc = desc.as_deref().or(describe);
                        let body = collect_call_body_nodes(*stmt, builder.source);
                        let mut describe_scope = scope.clone();
                        extract_statements(
                            builder,
                            &body,
                            owner_id,
                            kind,
                            &mut describe_scope,
                            impl_ctx,
                            next_desc,
                        );
                    }
                    "test" if scope.is_test => {
                        handle_exunit_test(builder, *stmt, owner_id, scope, describe);
                    }
                    "setup" | "setup_all" if scope.is_test => {
                        let mut setup_scope = scope.clone();
                        for pat in call_positional_args(*stmt) {
                            if pat.kind() != "keywords" {
                                scan_pattern_refs(builder, pat, owner_id, &mut setup_scope);
                                collect_pattern_vars(
                                    pat,
                                    builder.source,
                                    &mut setup_scope.bound_vars,
                                );
                            }
                        }
                        scan_call_body(builder, *stmt, owner_id, &setup_scope);
                    }
                    k if is_def_keyword(k) => {
                        if let Some(head) = parse_def_head(*stmt, builder.source) {
                            let key = (head.ident.clone(), head.max_arity);
                            let idx = match group_indices.get(&key) {
                                Some(&i) => i,
                                None => {
                                    let i = clause_groups.len();
                                    clause_groups.push(MergedClauseGroup {
                                        ident: head.ident,
                                        min_arity: head.min_arity,
                                        max_arity: head.max_arity,
                                        is_delegate: false,
                                        is_macro: matches!(
                                            k,
                                            "defmacro" | "defmacrop" | "defguard" | "defguardp"
                                        ),
                                        is_private: matches!(k, "defp" | "defmacrop" | "defguardp"),
                                        clauses: Vec::new(),
                                        first_node: *stmt,
                                        last_node: *stmt,
                                        delegate_target: None,
                                        delegate_as: None,
                                    });
                                    group_indices.insert(key, i);
                                    i
                                }
                            };
                            let group = &mut clause_groups[idx];
                            group.min_arity = group.min_arity.min(head.min_arity);
                            group.is_private =
                                group.is_private && matches!(k, "defp" | "defmacrop" | "defguardp");
                            if k == "defdelegate" {
                                let (delegate_target, delegate_as) =
                                    extract_delegate_target(*stmt, builder.source, scope);
                                group.is_delegate = true;
                                group.delegate_target = delegate_target;
                                group.delegate_as = delegate_as;
                            }
                            group.clauses.push(*stmt);
                            group.last_node = *stmt;
                            clause_scopes.push((idx, *stmt, scope.snapshot_directives()));
                        }
                    }
                    _ => {
                        scan_expr(builder, *stmt, owner_id, scope, 0);
                    }
                }
            }
            "unary_operator" => {
                if !handle_module_attribute(builder, *stmt, owner_id, scope) {
                    scan_expr(builder, *stmt, owner_id, scope, 0);
                }
            }
            _ => {
                scan_expr(builder, *stmt, owner_id, scope, 0);
            }
        }
    }

    // Emit one merged symbol per (ident, max_arity) group.
    let mut group_sym_ids: Vec<String> = Vec::with_capacity(clause_groups.len());
    let sym_kind = match kind {
        ContainerKind::Protocol | ContainerKind::Impl => SymbolKind::Method,
        ContainerKind::TopLevel | ContainerKind::Module => SymbolKind::Function,
    };

    for group in &clause_groups {
        let name = format_elixir_arity_name(&group.ident, group.max_arity);
        let qname = if let Some(ictx) = impl_ctx {
            format!("{}::{}", ictx.scope_prefix, name)
        } else {
            qualify(scope.enclosing_module.as_deref(), &name)
        };
        let sym_id = builder.add_symbol(
            group.first_node,
            owner_id,
            sym_kind,
            name.clone(),
            qname,
            scope.is_test,
        );

        // Merge span and snippet across first..=last clause (O(1) on newly appended symbol).
        if group.clauses.len() > 1 {
            let end_line = group.last_node.end_position().row + 1;
            let start_byte = group.first_node.start_byte();
            let end_byte = group.last_node.end_byte();
            if let Some(sym) = builder.symbols.last_mut().filter(|s| s.id == sym_id) {
                sym.end_line = end_line;
                if let Some(merged_slice) = builder.source.get(start_byte..end_byte) {
                    sym.snippet = truncate_snippet(merged_slice, 4000);
                }
            }
        }

        if let Some(ictx) = impl_ctx {
            let iface_method = format!("{}::{}", ictx.proto_qname, name);
            builder.add_plain_ref(&sym_id, "implements_method", iface_method);
        }

        if group.min_arity < group.max_arity {
            let (k, v) = encode_elixir_min_arity_entry(&sym_id, group.min_arity);
            builder.add_import_alias(k, v);
        }

        if group.is_macro {
            let (k, v) = encode_elixir_macro_entry(&sym_id);
            builder.add_import_alias(k, v);
        }

        if group.is_private {
            let (k, v) = encode_elixir_private_entry(&sym_id);
            builder.add_import_alias(k, v);
        }

        if group.is_delegate {
            if let Some(target_mod) = &group.delegate_target {
                let target_fn = group.delegate_as.as_deref().unwrap_or(&group.ident);
                let target = format!(
                    "{target_mod}::{}",
                    format_elixir_arity_name(target_fn, group.max_arity)
                );
                builder.add_plain_ref(&sym_id, "calls", target);
            }
        }

        group_sym_ids.push(sym_id);
    }

    // Scan every clause's parameter patterns, guards, and body using the merged symbol ID.
    let shared_local_defs = Rc::clone(&scope.local_defs);
    let enclosing_module = scope.enclosing_module.clone();
    for (group_idx, clause_node, directive_snap) in clause_scopes {
        let sym_id = &group_sym_ids[group_idx];
        let mut clause_scope = LexicalScope::from_snapshot(
            enclosing_module.clone(),
            Rc::clone(&shared_local_defs),
            directive_snap,
        );
        if let Some(head) = parse_def_head(clause_node, builder.source) {
            for param in head.param_nodes {
                scan_pattern_refs(builder, param, sym_id, &mut clause_scope);
                collect_pattern_vars(param, builder.source, &mut clause_scope.bound_vars);
            }
            if let Some(guard) = head.guard_node {
                scan_expr(builder, guard, sym_id, &mut clause_scope, 0);
            }
        }
        scan_call_body(builder, clause_node, sym_id, &clause_scope);
    }
}

fn extract_delegate_target(
    call_node: Node<'_>,
    source: &str,
    scope: &LexicalScope,
) -> (Option<String>, Option<String>) {
    let args = call_positional_args(call_node);
    let target_mod = find_keyword_value(&args, source, "to")
        .map(|n| scope.resolve_module(node_text(n, source)))
        .filter(|s| !s.is_empty());
    let target_as =
        find_keyword_value(&args, source, "as").and_then(|n| extract_atom_name(n, source));
    (target_mod, target_as)
}

struct DeclaredModuleName {
    short_name: String,
    qname: String,
    implicit_alias: Option<(String, String)>,
}

fn resolve_declared_module_name(
    raw_text: &str,
    parent_enclosing: Option<&str>,
) -> Option<DeclaredModuleName> {
    let trimmed = raw_text.trim();
    let is_absolute = trimmed.starts_with("Elixir.");
    let raw_name = normalize_elixir_module_name(trimmed);
    if raw_name.is_empty() {
        return None;
    }
    let last_seg = |s: &str| s.rsplit("::").next().unwrap_or(s).to_owned();
    if is_absolute {
        return Some(DeclaredModuleName {
            short_name: last_seg(&raw_name),
            qname: raw_name,
            implicit_alias: None,
        });
    }
    if let Some(suffix) = raw_name.strip_prefix("__MODULE__::") {
        let qname = qualify(parent_enclosing, suffix);
        return Some(DeclaredModuleName {
            short_name: last_seg(suffix),
            qname,
            implicit_alias: None,
        });
    }
    if raw_name == "__MODULE__" {
        let qname = parent_enclosing?.to_owned();
        if qname.is_empty() {
            return None;
        }
        return Some(DeclaredModuleName {
            short_name: last_seg(&qname),
            qname,
            implicit_alias: None,
        });
    }
    let qname = qualify(parent_enclosing, &raw_name);
    let implicit_alias = parent_enclosing.and_then(|parent_mod| {
        let first_seg = raw_name.split("::").next()?;
        (!first_seg.is_empty())
            .then(|| (first_seg.to_owned(), format!("{parent_mod}::{first_seg}")))
    });
    Some(DeclaredModuleName {
        short_name: last_seg(&raw_name),
        qname,
        implicit_alias,
    })
}

fn handle_defmodule(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    owner_id: &str,
    parent_scope: &mut LexicalScope,
) {
    let args = call_positional_args(call_node);
    let Some(name_node) = args.first() else {
        return;
    };
    let raw_text = node_text(*name_node, builder.source);
    let Some(decl) =
        resolve_declared_module_name(raw_text, parent_scope.enclosing_module.as_deref())
    else {
        return;
    };
    if let Some((alias_short, alias_full)) = decl.implicit_alias {
        parent_scope.add_alias(alias_short, alias_full);
    }
    let short_name = decl.short_name;
    let qname = decl.qname;
    let body_stmts = collect_module_statements(call_node, builder.source);

    let sym_kind = if is_struct_or_exception_decl(&body_stmts, builder.source) {
        SymbolKind::Struct
    } else {
        SymbolKind::Module
    };
    let is_test = parent_scope.is_test
        || has_use_exunit_case(&body_stmts, builder.source, parent_scope, &qname);
    let mod_id = builder.add_symbol(
        call_node,
        owner_id,
        sym_kind,
        short_name,
        qname.clone(),
        is_test,
    );

    let mut mod_scope = LexicalScope::child_container(parent_scope, Some(qname), is_test);
    extract_statements(
        builder,
        &body_stmts,
        &mod_id,
        ContainerKind::Module,
        &mut mod_scope,
        None,
        None,
    );
}

fn handle_defprotocol(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    owner_id: &str,
    parent_scope: &mut LexicalScope,
) {
    let args = call_positional_args(call_node);
    let Some(name_node) = args.first() else {
        return;
    };
    let raw_text = node_text(*name_node, builder.source);
    let Some(decl) =
        resolve_declared_module_name(raw_text, parent_scope.enclosing_module.as_deref())
    else {
        return;
    };
    if let Some((alias_short, alias_full)) = decl.implicit_alias {
        parent_scope.add_alias(alias_short, alias_full);
    }
    let short_name = decl.short_name;
    let qname = decl.qname;
    let body_stmts = collect_module_statements(call_node, builder.source);

    let proto_id = builder.add_symbol(
        call_node,
        owner_id,
        SymbolKind::Interface,
        short_name,
        qname.clone(),
        parent_scope.is_test,
    );
    let mut proto_scope =
        LexicalScope::child_container(parent_scope, Some(qname), parent_scope.is_test);
    extract_statements(
        builder,
        &body_stmts,
        &proto_id,
        ContainerKind::Protocol,
        &mut proto_scope,
        None,
        None,
    );
}

fn handle_defimpl(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    owner_id: &str,
    parent_scope: &LexicalScope,
) {
    let args = call_positional_args(call_node);
    let Some(proto_node) = args.first() else {
        return;
    };
    let proto_qname = parent_scope.resolve_module(node_text(*proto_node, builder.source));
    if proto_qname.is_empty() {
        return;
    }
    builder.add_plain_ref(owner_id, "implements", proto_qname.clone());

    let mut targets = Vec::new();
    if let Some(for_node) = find_keyword_value(&args, builder.source, "for") {
        if for_node.kind() == "list" {
            let mut cursor = for_node.walk();
            for item in for_node.named_children(&mut cursor) {
                if item.kind() == "comment" {
                    continue;
                }
                let resolved = parent_scope.resolve_module(node_text(item, builder.source));
                if !resolved.is_empty() {
                    builder.add_plain_ref(owner_id, "references", resolved.clone());
                    targets.push(resolved);
                }
            }
        } else {
            let resolved = parent_scope.resolve_module(node_text(for_node, builder.source));
            if !resolved.is_empty() {
                builder.add_plain_ref(owner_id, "references", resolved.clone());
                targets.push(resolved);
            }
        }
    } else if let Some(enclosing) = &parent_scope.enclosing_module {
        targets.push(enclosing.clone());
    }

    let proto_dotted = proto_qname.replace("::", ".");
    let scope_prefix = format!("{}[{proto_dotted}]", targets.join(","));
    let impl_ctx = ImplContext {
        proto_qname,
        scope_prefix,
    };

    let body_stmts = collect_module_statements(call_node, builder.source);
    let mut impl_scope = LexicalScope::child_container(
        parent_scope,
        Some(impl_ctx.scope_prefix.clone()),
        parent_scope.is_test,
    );
    extract_statements(
        builder,
        &body_stmts,
        owner_id,
        ContainerKind::Impl,
        &mut impl_scope,
        Some(&impl_ctx),
        None,
    );
}

fn expand_module_targets(
    first: Node<'_>,
    source: &str,
    scope: &LexicalScope,
) -> (bool, Vec<(String, String)>) {
    // Grouped directive syntax: `alias|import|require A.B.{C, D}` parses as `dot` with `tuple`.
    if first.kind() == "dot" {
        if let (Some(left), Some(right)) = (
            first.child_by_field_name("left"),
            first.child_by_field_name("right"),
        ) {
            if right.kind() == "tuple" {
                let prefix = scope.resolve_module(node_text(left, source));
                let mut out = Vec::new();
                let mut cursor = right.walk();
                for item in right.named_children(&mut cursor) {
                    if item.kind() == "comment" {
                        continue;
                    }
                    let suffix = normalize_elixir_module_name(node_text(item, source));
                    if suffix.is_empty() {
                        continue;
                    }
                    let full = if prefix.is_empty() {
                        suffix.clone()
                    } else {
                        format!("{prefix}::{suffix}")
                    };
                    let short = suffix
                        .rsplit("::")
                        .next()
                        .unwrap_or(suffix.as_str())
                        .to_owned();
                    out.push((short, full));
                }
                return (true, out);
            }
        }
    }

    let resolved = scope.resolve_module(node_text(first, source));
    if resolved.is_empty() {
        return (false, Vec::new());
    }
    let short = resolved
        .rsplit("::")
        .next()
        .unwrap_or(resolved.as_str())
        .to_owned();
    (false, vec![(short, resolved)])
}

fn apply_alias_to_scope(
    call_node: Node<'_>,
    source: &str,
    scope: &mut LexicalScope,
) -> Vec<String> {
    let mut imported = Vec::new();
    let args = call_positional_args(call_node);
    let Some(first) = args.first() else {
        return imported;
    };

    let (is_grouped, targets) = expand_module_targets(*first, source, scope);
    let as_override = (!is_grouped)
        .then(|| find_keyword_value(&args, source, "as"))
        .flatten()
        .map(|as_node| {
            let as_norm = normalize_elixir_module_name(node_text(as_node, source));
            as_norm
                .rsplit("::")
                .next()
                .unwrap_or(as_norm.as_str())
                .to_owned()
        });
    for (short, full) in targets {
        let alias_short = as_override.clone().unwrap_or(short);
        scope.add_alias(alias_short, full.clone());
        imported.push(full);
    }
    imported
}

fn handle_alias(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    owner_id: &str,
    scope: &mut LexicalScope,
) {
    for full in apply_alias_to_scope(call_node, builder.source, scope) {
        builder.add_plain_ref(owner_id, "imports", full);
    }
}

fn handle_import(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    owner_id: &str,
    scope: &mut LexicalScope,
) {
    let args = call_positional_args(call_node);
    let Some(first) = args.first() else {
        return;
    };
    let (_, targets) = expand_module_targets(*first, builder.source, scope);
    let only_node = find_keyword_value(&args, builder.source, "only");
    let except_node = find_keyword_value(&args, builder.source, "except");

    for (_, resolved) in targets {
        builder.add_plain_ref(owner_id, "imports", resolved.clone());

        if resolved == "Kernel" {
            if let Some(ex) = except_node.filter(|n| n.kind() == "list") {
                let pairs = parse_import_fn_arity_list(ex, builder.source);
                for pair in &pairs {
                    if let Some(only) = &mut scope.kernel_only {
                        only.remove(pair);
                    }
                    scope.excluded_kernel.insert(pair.clone());
                }
            } else if let Some(on) = only_node.filter(|n| n.kind() == "list") {
                let pairs: BTreeSet<(String, usize)> =
                    parse_import_fn_arity_list(on, builder.source)
                        .into_iter()
                        .collect();
                scope.imported_functions.retain(|_, m| m != "Kernel");
                scope.excluded_kernel.clear();
                scope.kernel_only = Some(pairs);
            } else {
                scope.excluded_kernel.clear();
                scope.kernel_only = None;
            }
            continue;
        }

        if let Some(on) = only_node {
            // Replacing a previous `import` of the same module clears stale `only:` / `except:` bindings.
            scope.imported_functions.retain(|_, m| m != &resolved);
            scope
                .unqualified_imports
                .retain(|imp| imp.module != resolved);
            if on.kind() == "list" {
                for (fn_name, arity) in parse_import_fn_arity_list(on, builder.source) {
                    scope
                        .imported_functions
                        .insert((fn_name, arity), resolved.clone());
                }
            } else {
                match extract_atom_name(on, builder.source).as_deref() {
                    Some("functions") => {
                        scope.add_unqualified_import(
                            resolved,
                            BTreeSet::new(),
                            ImportKindFilter::Functions,
                        );
                    }
                    Some("macros") => {
                        scope.add_unqualified_import(
                            resolved,
                            BTreeSet::new(),
                            ImportKindFilter::Macros,
                        );
                    }
                    Some("sigils") => {
                        scope.add_unqualified_import(
                            resolved,
                            BTreeSet::new(),
                            ImportKindFilter::Sigils,
                        );
                    }
                    _ => {}
                }
            }
            continue;
        }

        if let Some(ex) = except_node.filter(|n| n.kind() == "list") {
            let excluded: BTreeSet<(String, usize)> =
                parse_import_fn_arity_list(ex, builder.source)
                    .into_iter()
                    .collect();
            if scope.imported_functions.values().any(|m| m == &resolved) {
                scope
                    .imported_functions
                    .retain(|k, m| m != &resolved || !excluded.contains(k));
            } else if let Some(existing) = scope
                .unqualified_imports
                .iter_mut()
                .find(|imp| imp.module == resolved)
            {
                existing.excluded.extend(excluded);
            } else {
                scope.add_unqualified_import(resolved, excluded, ImportKindFilter::All);
            }
            continue;
        }

        // Unrestricted `import Mod` replaces any previous `only:` / `except:` bindings for `Mod`.
        scope.imported_functions.retain(|_, m| m != &resolved);
        scope
            .unqualified_imports
            .retain(|imp| imp.module != resolved);
        scope.add_unqualified_import(resolved, BTreeSet::new(), ImportKindFilter::All);
    }
}

fn parse_import_fn_arity_list(list_node: Node<'_>, source: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut cursor = list_node.walk();
    for item in list_node.named_children(&mut cursor) {
        if item.kind() == "keywords" {
            let mut kc = item.walk();
            for pair in item.named_children(&mut kc) {
                if pair.kind() == "pair" {
                    if let Some(entry) = parse_import_pair(pair, source) {
                        out.push(entry);
                    }
                }
            }
        } else if item.kind() == "pair" {
            if let Some(entry) = parse_import_pair(item, source) {
                out.push(entry);
            }
        }
    }
    out
}

fn parse_import_pair(pair: Node<'_>, source: &str) -> Option<(String, usize)> {
    let (k, v) = (
        pair.child_by_field_name("key")?,
        pair.child_by_field_name("value")?,
    );
    let raw_key = node_text(k, source).trim().trim_end_matches(':').trim();
    let fn_name = strip_quotes(raw_key).trim().to_owned();
    let arity = node_text(v, source).trim().parse::<usize>().ok()?;
    (!fn_name.is_empty()).then_some((fn_name, arity))
}

fn apply_require_to_scope(
    call_node: Node<'_>,
    source: &str,
    scope: &mut LexicalScope,
) -> Vec<String> {
    let mut imported = Vec::new();
    let args = call_positional_args(call_node);
    let Some(first) = args.first() else {
        return imported;
    };
    let (is_grouped, targets) = expand_module_targets(*first, source, scope);
    let as_override = (!is_grouped)
        .then(|| find_keyword_value(&args, source, "as"))
        .flatten()
        .map(|as_node| {
            let as_norm = normalize_elixir_module_name(node_text(as_node, source));
            as_norm
                .rsplit("::")
                .next()
                .unwrap_or(as_norm.as_str())
                .to_owned()
        })
        .filter(|s| !s.is_empty());
    for (_, resolved) in targets {
        if let Some(ref short) = as_override {
            scope.add_alias(short.clone(), resolved.clone());
        }
        imported.push(resolved);
    }
    imported
}

fn handle_require(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    owner_id: &str,
    scope: &mut LexicalScope,
) {
    for resolved in apply_require_to_scope(call_node, builder.source, scope) {
        builder.add_plain_ref(owner_id, "imports", resolved);
    }
}

fn handle_use(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    owner_id: &str,
    scope: &mut LexicalScope,
) {
    let args = call_positional_args(call_node);
    let Some(first) = args.first() else {
        return;
    };
    let resolved = scope.resolve_module(node_text(*first, builder.source));
    if resolved.is_empty() {
        return;
    }
    builder.add_plain_ref(owner_id, "imports", resolved);
}

fn handle_module_attribute(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    owner_id: &str,
    scope: &mut LexicalScope,
) -> bool {
    let Some(op) = node.child_by_field_name("operator") else {
        return false;
    };
    if node_text(op, builder.source).trim() != "@" {
        return false;
    }
    let Some(operand) = node.child_by_field_name("operand") else {
        return false;
    };
    if operand.kind() != "call" {
        return false;
    }
    let Some(attr_name) = call_target_name(operand, builder.source) else {
        return false;
    };
    let args = call_positional_args(operand);

    match attr_name {
        "behaviour" => {
            if let Some(mod_node) = args.first() {
                let resolved = scope.resolve_module(node_text(*mod_node, builder.source));
                if !resolved.is_empty() {
                    builder.add_plain_ref(owner_id, "implements", resolved);
                }
            }
            true
        }
        "callback" | "macrocallback" => {
            if let Some(spec_node) = args.first() {
                if let Some((cb_name, arity)) = parse_spec_signature(*spec_node, builder.source) {
                    let name = format_elixir_arity_name(&cb_name, arity);
                    let qname = qualify(scope.enclosing_module.as_deref(), &name);
                    builder.add_symbol(
                        node,
                        owner_id,
                        SymbolKind::Method,
                        name,
                        qname,
                        scope.is_test,
                    );
                }
            }
            true
        }
        "type" | "typep" | "opaque" => {
            if let Some(spec_node) = args.first() {
                if let Some((type_name, _arity)) = parse_spec_signature(*spec_node, builder.source)
                {
                    let qname = qualify(scope.enclosing_module.as_deref(), &type_name);
                    builder.add_symbol(
                        node,
                        owner_id,
                        SymbolKind::TypeAlias,
                        type_name,
                        qname,
                        scope.is_test,
                    );
                }
            }
            true
        }
        other => {
            if !RESERVED_ELIXIR_ATTRIBUTES.contains(&other) && !other.is_empty() {
                if scope.emitted_consts.insert(other.to_owned()) {
                    let qname = qualify(scope.enclosing_module.as_deref(), other);
                    builder.add_symbol(
                        node,
                        owner_id,
                        SymbolKind::Const,
                        other.to_owned(),
                        qname,
                        scope.is_test,
                    );
                }
                for arg in args {
                    scan_expr(builder, arg, owner_id, scope, 0);
                }
            }
            true
        }
    }
}

fn parse_spec_signature(spec_node: Node<'_>, source: &str) -> Option<(String, usize)> {
    let (without_when, _) = unwrap_when_head(spec_node, source);
    let lhs = if without_when.kind() == "binary_operator" {
        if let Some(op) = without_when.child_by_field_name("operator") {
            if node_text(op, source).trim() == "::" {
                without_when.child_by_field_name("left")?
            } else {
                without_when
            }
        } else {
            without_when
        }
    } else {
        without_when
    };
    match lhs.kind() {
        "identifier" => {
            let name = node_text(lhs, source).trim().to_owned();
            (!name.is_empty()).then_some((name, 0))
        }
        "call" => {
            let name = call_target_name(lhs, source)?.to_owned();
            let arity = call_positional_args(lhs).len();
            Some((name, arity))
        }
        _ => None,
    }
}

fn handle_exunit_test(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    owner_id: &str,
    scope: &mut LexicalScope,
    describe: Option<&str>,
) {
    let args = call_positional_args(call_node);
    let Some(desc_node) = args.first() else {
        return;
    };
    let desc = strip_quotes(node_text(*desc_node, builder.source));
    let name = format_exunit_test_name(describe, desc);
    let qname = qualify(scope.enclosing_module.as_deref(), &name);
    let test_id = builder.add_symbol(call_node, owner_id, SymbolKind::Function, name, qname, true);

    let mut test_scope = scope.clone();
    test_scope.is_test = true;
    for pat in args.iter().skip(1) {
        if pat.kind() != "keywords" {
            scan_pattern_refs(builder, *pat, &test_id, &mut test_scope);
            collect_pattern_vars(*pat, builder.source, &mut test_scope.bound_vars);
        }
    }
    scan_call_body(builder, call_node, &test_id, &test_scope);
}

fn is_special_form(name: &str) -> bool {
    matches!(
        name,
        "case"
            | "cond"
            | "with"
            | "for"
            | "try"
            | "receive"
            | "fn"
            | "quote"
            | "unquote"
            | "unquote_splicing"
            | "super"
            | "alias"
            | "import"
            | "require"
            | "use"
            | "when"
    )
}

fn is_exunit_macro(name: &str) -> bool {
    matches!(
        name,
        "test"
            | "describe"
            | "setup"
            | "setup_all"
            | "assert"
            | "refute"
            | "assert_raise"
            | "assert_receive"
            | "assert_received"
            | "refute_receive"
            | "refute_received"
            | "assert_in_delta"
            | "refute_in_delta"
            | "catch_error"
            | "catch_exit"
            | "catch_throw"
            | "flunk"
            | "doctest"
    )
}

fn is_kernel_builtin(name: &str, arity: usize) -> bool {
    matches!(
        (name, arity),
        (
            "if" | "unless"
                | "and"
                | "or"
                | "in"
                | "elem"
                | "div"
                | "rem"
                | "max"
                | "min"
                | "send"
                | "destructure"
                | "match?"
                | "tap"
                | "then"
                | "is_map_key"
                | "sigil_c"
                | "sigil_C"
                | "sigil_D"
                | "sigil_N"
                | "sigil_r"
                | "sigil_R"
                | "sigil_s"
                | "sigil_S"
                | "sigil_T"
                | "sigil_U"
                | "sigil_w"
                | "sigil_W",
            2
        ) | ("self" | "make_ref", 0)
            | ("node" | "binding", 0 | 1)
            | ("dbg", 0..=2)
            | (
                "throw"
                    | "exit"
                    | "defguard"
                    | "defguardp"
                    | "defstruct"
                    | "defexception"
                    | "not"
                    | "is_atom"
                    | "is_binary"
                    | "is_bitstring"
                    | "is_boolean"
                    | "is_float"
                    | "is_integer"
                    | "is_list"
                    | "is_map"
                    | "is_nil"
                    | "is_number"
                    | "is_pid"
                    | "is_port"
                    | "is_reference"
                    | "is_tuple"
                    | "is_non_struct_map"
                    | "length"
                    | "hd"
                    | "tl"
                    | "tuple_size"
                    | "map_size"
                    | "byte_size"
                    | "bit_size"
                    | "abs"
                    | "ceil"
                    | "floor"
                    | "round"
                    | "trunc"
                    | "to_string"
                    | "to_charlist",
                1
            )
            | (
                "raise"
                    | "def"
                    | "defp"
                    | "defmacro"
                    | "defmacrop"
                    | "defmodule"
                    | "defprotocol"
                    | "is_exception"
                    | "is_function"
                    | "is_struct"
                    | "inspect"
                    | "struct"
                    | "struct!"
                    | "var!"
                    | "get_in"
                    | "pop_in",
                1 | 2
            )
            | ("spawn" | "spawn_link" | "spawn_monitor", 1 | 3)
            | (
                "reraise"
                    | "defdelegate"
                    | "defimpl"
                    | "apply"
                    | "put_in"
                    | "update_in"
                    | "get_and_update_in",
                2 | 3
            )
            | (
                "put_elem" | "binary_part" | "function_exported?" | "macro_exported?",
                3
            )
    )
}

fn emit_local_call(
    builder: &mut FileBuilder<'_>,
    from_id: &str,
    scope: &LexicalScope,
    fn_name: &str,
    arity: usize,
) {
    if !fn_name.is_empty()
        && (scope.is_local_or_explicit_import(fn_name, arity)
            || !scope.is_ignored_builtin(fn_name, arity))
    {
        let resolved = scope.resolve_local_call(fn_name, arity, true);
        builder.add_ref(from_id, "calls", resolved);
    }
}

fn is_module_receiver(node: Node<'_>, source: &str) -> bool {
    match node.kind() {
        "alias" => true,
        "identifier" => node_text(node, source).trim() == "__MODULE__",
        "dot" => {
            if let Some(left) = node.child_by_field_name("left") {
                is_module_receiver(left, source)
            } else {
                false
            }
        }
        _ => false,
    }
}

fn is_custom_elixir_binary_op(op: &str) -> bool {
    matches!(
        op,
        "~>" | "<~" | "~>>" | "<<~" | "<~>" | "<|>" | "+++" | "---"
    )
}

fn is_bitwise_elixir_binary_op(op: &str) -> bool {
    matches!(op, "&&&" | "|||" | "^^^" | "<<<" | ">>>")
}

fn quote_allows_unquote(args: &[Node<'_>], source: &str) -> bool {
    let mut explicit_unquote = None;
    let mut has_bind_quoted = false;
    for arg in args {
        match arg.kind() {
            "keywords" => {
                let mut kc = arg.walk();
                for pair in arg.named_children(&mut kc) {
                    if pair.kind() == "pair" {
                        update_quote_unquote_opts(
                            pair,
                            source,
                            &mut explicit_unquote,
                            &mut has_bind_quoted,
                        );
                    }
                }
            }
            "list" => {
                let mut lc = arg.walk();
                for item in arg.named_children(&mut lc) {
                    if item.kind() == "keywords" {
                        let mut kc = item.walk();
                        for pair in item.named_children(&mut kc) {
                            if pair.kind() == "pair" {
                                update_quote_unquote_opts(
                                    pair,
                                    source,
                                    &mut explicit_unquote,
                                    &mut has_bind_quoted,
                                );
                            }
                        }
                    } else if item.kind() == "pair" {
                        update_quote_unquote_opts(
                            item,
                            source,
                            &mut explicit_unquote,
                            &mut has_bind_quoted,
                        );
                    }
                }
            }
            _ => {}
        }
    }
    explicit_unquote.unwrap_or(!has_bind_quoted)
}

fn update_quote_unquote_opts(
    pair: Node<'_>,
    source: &str,
    explicit_unquote: &mut Option<bool>,
    has_bind_quoted: &mut bool,
) {
    let key = pair
        .child_by_field_name("key")
        .map(|k| node_text(k, source).trim().trim_end_matches(':').trim())
        .unwrap_or("");
    if key == "bind_quoted" {
        *has_bind_quoted = true;
    } else if key == "unquote" {
        if let Some(val) = pair.child_by_field_name("value") {
            match node_text(val, source).trim() {
                "true" => *explicit_unquote = Some(true),
                "false" => *explicit_unquote = Some(false),
                _ => {}
            }
        }
    }
}

fn scan_expr(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    from_id: &str,
    scope: &mut LexicalScope,
    piped_extra_arity: usize,
) {
    match node.kind() {
        "binary_operator" => {
            if let Some(op) = node.child_by_field_name("operator") {
                let op_text = node_text(op, builder.source).trim();
                if op_text == "|>" {
                    if let Some(left) = node.child_by_field_name("left") {
                        scan_expr(builder, left, from_id, scope, 0);
                    }
                    if let Some(right) = node.child_by_field_name("right") {
                        scan_expr(builder, right, from_id, scope, 1);
                    }
                    return;
                }
                if op_text == "=" || op_text == "<-" {
                    if let Some(right) = node.child_by_field_name("right") {
                        scan_expr(builder, right, from_id, scope, 0);
                    }
                    if let Some(left) = node.child_by_field_name("left") {
                        scan_pattern_refs(builder, left, from_id, scope);
                        collect_pattern_vars(left, builder.source, &mut scope.bound_vars);
                    }
                    return;
                }
                if !op_text.is_empty()
                    && (scope.is_local_or_explicit_import(op_text, 2)
                        || is_custom_elixir_binary_op(op_text)
                        || (is_bitwise_elixir_binary_op(op_text)
                            && scope
                                .single_eligible_unqualified_import(op_text, 2, true)
                                .is_some()))
                {
                    emit_local_call(builder, from_id, scope, op_text, 2);
                }
            }
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                scan_expr(builder, child, from_id, scope, 0);
            }
        }
        "unary_operator" => {
            if let (Some(op), Some(operand)) = (
                node.child_by_field_name("operator"),
                node.child_by_field_name("operand"),
            ) {
                let op_text = node_text(op, builder.source).trim();
                if op_text == "@" {
                    // Module attribute reads (`@name`) are not zero-arity function calls.
                    if operand.kind() == "call" {
                        for arg in call_positional_args(operand) {
                            scan_expr(builder, arg, from_id, scope, 0);
                        }
                    }
                    return;
                }
                if op_text == "&" {
                    if operand.kind() == "integer" {
                        // Positional capture placeholder like `&1`.
                        return;
                    }
                    if try_handle_function_capture(builder, operand, from_id, scope) {
                        return;
                    }
                    scan_expr(builder, operand, from_id, scope, 0);
                    return;
                }
                if op_text != "^"
                    && (scope.is_local_or_explicit_import(op_text, 1)
                        || (op_text == "~~~"
                            && scope
                                .single_eligible_unqualified_import(op_text, 1, true)
                                .is_some()))
                {
                    emit_local_call(builder, from_id, scope, op_text, 1);
                }
            }
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                scan_expr(builder, child, from_id, scope, 0);
            }
        }
        "struct" => {
            let mut cursor = node.walk();
            let mut first = true;
            for child in node.named_children(&mut cursor) {
                if first && is_module_receiver(child, builder.source) {
                    let resolved = scope.resolve_module(node_text(child, builder.source));
                    if !resolved.is_empty() {
                        builder.add_plain_ref(from_id, "references", resolved);
                    }
                    first = false;
                    continue;
                }
                first = false;
                scan_expr(builder, child, from_id, scope, 0);
            }
        }
        "call" => {
            if let Some(target) = node.child_by_field_name("target") {
                let args = call_positional_args(node);
                let do_block = find_do_block(node);
                let do_extra_arity = usize::from(do_block.is_some());
                let arity = args.len() + piped_extra_arity + do_extra_arity;

                let mut is_cond = false;
                let mut is_receive = false;
                let mut is_scoped_gen = false;
                match target.kind() {
                    "dot" => {
                        if let Some(left) = target.child_by_field_name("left") {
                            if let Some(right) = target.child_by_field_name("right") {
                                if is_module_receiver(left, builder.source)
                                    && matches!(right.kind(), "identifier" | "operator_identifier")
                                {
                                    let mod_name =
                                        scope.resolve_module(node_text(left, builder.source));
                                    let fn_name = node_text(right, builder.source).trim();
                                    if !mod_name.is_empty() && !fn_name.is_empty() {
                                        if mod_name == "Kernel"
                                            && fn_name == "match?"
                                            && piped_extra_arity == 0
                                            && args.len() == 2
                                        {
                                            scan_pattern_first_arg_call(
                                                builder, &args, from_id, scope, false,
                                            );
                                            return;
                                        }
                                        builder.add_plain_ref(
                                            from_id,
                                            "calls",
                                            format!(
                                                "{mod_name}::{}",
                                                format_elixir_arity_name(fn_name, arity)
                                            ),
                                        );
                                    }
                                } else {
                                    scan_expr(builder, left, from_id, scope, 0);
                                }
                            } else {
                                // Anonymous function invocation: `Factory.build().(value)`.
                                scan_expr(builder, left, from_id, scope, 0);
                            }
                        }
                    }
                    "identifier" => {
                        let fn_name = node_text(target, builder.source).trim();
                        is_cond = fn_name == "cond";
                        is_receive = fn_name == "receive";
                        is_scoped_gen = matches!(fn_name, "with" | "for");
                        match fn_name {
                            "alias" => {
                                handle_alias(builder, node, from_id, scope);
                                return;
                            }
                            "import" => {
                                handle_import(builder, node, from_id, scope);
                                return;
                            }
                            "require" => {
                                handle_require(builder, node, from_id, scope);
                                return;
                            }
                            "use" => {
                                handle_use(builder, node, from_id, scope);
                                return;
                            }
                            "quote" => {
                                let stack = [quote_allows_unquote(&args, builder.source)];
                                for arg in args {
                                    if arg.kind() == "keywords" {
                                        let mut kc = arg.walk();
                                        for pair in arg.named_children(&mut kc) {
                                            if pair.kind() == "pair" {
                                                let key = pair
                                                    .child_by_field_name("key")
                                                    .map(|k| {
                                                        node_text(k, builder.source)
                                                            .trim()
                                                            .trim_end_matches(':')
                                                            .trim()
                                                    })
                                                    .unwrap_or("");
                                                if let Some(val) = pair.child_by_field_name("value")
                                                {
                                                    if key == "do" {
                                                        scan_quoted_ast(
                                                            builder, val, from_id, scope, &stack,
                                                        );
                                                    } else {
                                                        scan_expr(builder, val, from_id, scope, 0);
                                                    }
                                                }
                                            }
                                        }
                                    } else {
                                        scan_expr(builder, arg, from_id, scope, 0);
                                    }
                                }
                                if let Some(do_block) = do_block {
                                    scan_quoted_ast(builder, do_block, from_id, scope, &stack);
                                }
                                return;
                            }
                            "match?"
                                if piped_extra_arity == 0
                                    && args.len() == 2
                                    && !scope.is_local_or_explicit_import("match?", 2)
                                    && scope.is_ignored_builtin("match?", 2) =>
                            {
                                scan_pattern_first_arg_call(builder, &args, from_id, scope, false);
                                return;
                            }
                            "assert_receive" | "assert_received"
                                if scope.is_test
                                    && piped_extra_arity == 0
                                    && !args.is_empty()
                                    && !scope.is_local_or_explicit_import(fn_name, arity) =>
                            {
                                scan_pattern_first_arg_call(builder, &args, from_id, scope, true);
                                return;
                            }
                            "refute_receive" | "refute_received"
                                if scope.is_test
                                    && piped_extra_arity == 0
                                    && !args.is_empty()
                                    && !scope.is_local_or_explicit_import(fn_name, arity) =>
                            {
                                scan_pattern_first_arg_call(builder, &args, from_id, scope, false);
                                return;
                            }
                            _ => {}
                        }
                        emit_local_call(builder, from_id, scope, fn_name, arity);
                    }
                    _ => {
                        scan_expr(builder, target, from_id, scope, 0);
                    }
                }

                let mut gen_scope = is_scoped_gen.then(|| scope.clone());
                for arg in args {
                    if arg.kind() == "keywords" {
                        let mut kc = arg.walk();
                        for pair in arg.named_children(&mut kc) {
                            if pair.kind() == "pair" {
                                let key = pair
                                    .child_by_field_name("key")
                                    .map(|k| {
                                        node_text(k, builder.source)
                                            .trim()
                                            .trim_end_matches(':')
                                            .trim()
                                    })
                                    .unwrap_or("");
                                if let Some(val) = pair.child_by_field_name("value") {
                                    if matches!(key, "do" | "else" | "rescue" | "catch" | "after") {
                                        let mut branch_scope = match &gen_scope {
                                            Some(gs) if key == "do" => gs.clone(),
                                            _ => scope.clone(),
                                        };
                                        if (is_cond && key == "do")
                                            || (is_receive && key == "after")
                                        {
                                            scan_cond_expr(
                                                builder,
                                                val,
                                                from_id,
                                                &mut branch_scope,
                                            );
                                        } else {
                                            scan_expr(builder, val, from_id, &mut branch_scope, 0);
                                        }
                                    } else {
                                        let arg_scope = gen_scope.as_mut().unwrap_or(scope);
                                        scan_expr(builder, val, from_id, arg_scope, 0);
                                    }
                                }
                            } else {
                                let arg_scope = gen_scope.as_mut().unwrap_or(scope);
                                scan_expr(builder, pair, from_id, arg_scope, 0);
                            }
                        }
                    } else {
                        let arg_scope = gen_scope.as_mut().unwrap_or(scope);
                        scan_expr(builder, arg, from_id, arg_scope, 0);
                    }
                }
                if let Some(do_block) = do_block {
                    let main_base = gen_scope.as_ref().unwrap_or(scope);
                    scan_do_block_with_scopes(
                        builder, do_block, from_id, main_base, scope, is_cond, is_receive,
                    );
                }
            }
        }
        "do_block" => {
            scan_do_block(builder, node, from_id, scope);
        }
        "stab_clause" => {
            let mut block_scope = scope.clone();
            if let Some(left) = node.child_by_field_name("left") {
                collect_pattern_vars(left, builder.source, &mut block_scope.bound_vars);
                scan_pattern_refs(builder, left, from_id, &mut block_scope);
            }
            if let Some(right) = node.child_by_field_name("right") {
                scan_expr(builder, right, from_id, &mut block_scope, 0);
            }
        }
        "block" | "else_block" | "rescue_block" | "catch_block" | "after_block"
        | "anonymous_function" => {
            let mut block_scope = scope.clone();
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                scan_expr(builder, child, from_id, &mut block_scope, 0);
            }
        }
        "dot" => {
            if piped_extra_arity > 0 {
                if let (Some(left), Some(right)) = (
                    node.child_by_field_name("left"),
                    node.child_by_field_name("right"),
                ) {
                    if is_module_receiver(left, builder.source)
                        && matches!(right.kind(), "identifier" | "operator_identifier")
                    {
                        let mod_name = scope.resolve_module(node_text(left, builder.source));
                        let fn_name = node_text(right, builder.source).trim();
                        if !mod_name.is_empty() && !fn_name.is_empty() {
                            builder.add_plain_ref(
                                from_id,
                                "calls",
                                format!(
                                    "{mod_name}::{}",
                                    format_elixir_arity_name(fn_name, piped_extra_arity)
                                ),
                            );
                        }
                        return;
                    }
                }
            }
            if let Some(left) = node.child_by_field_name("left") {
                scan_expr(builder, left, from_id, scope, 0);
            }
        }
        "bitstring" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                scan_bitstring_segment(builder, child, from_id, scope);
            }
        }
        "sigil" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() == "sigil_name" {
                    let name = node_text(child, builder.source).trim();
                    if !name.is_empty() {
                        emit_local_call(builder, from_id, scope, &format!("sigil_{name}"), 2);
                    }
                } else {
                    scan_expr(builder, child, from_id, scope, 0);
                }
            }
        }
        "identifier" => {
            let fn_name = node_text(node, builder.source).trim();
            if piped_extra_arity > 0 {
                emit_local_call(builder, from_id, scope, fn_name, piped_extra_arity);
            } else if !fn_name.is_empty()
                && !fn_name.starts_with('_')
                && !matches!(fn_name, "__MODULE__" | "__ENV__" | "__CALLER__" | "__DIR__")
                && !scope.bound_vars.contains(fn_name)
            {
                if scope.is_local_or_explicit_import(fn_name, 0) {
                    let resolved = scope.resolve_local_call(fn_name, 0, true);
                    builder.add_ref(from_id, "calls", resolved);
                } else if !scope.is_ignored_builtin(fn_name, 0) {
                    if let Some((imp_mod, kind_filter)) =
                        scope.single_eligible_unqualified_import(fn_name, 0, true)
                    {
                        builder.add_ref(
                            from_id,
                            "calls",
                            SymbolRefTarget {
                                name: format!(
                                    "{imp_mod}::{}",
                                    format_elixir_arity_name(fn_name, 0)
                                ),
                                is_self_call: false,
                                is_method_call: false,
                                receiver_type_hint: None,
                                owner_type: kind_filter.owner_hint(),
                            },
                        );
                    }
                }
            }
        }
        _ => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                scan_expr(builder, child, from_id, scope, 0);
            }
        }
    }
}

fn scan_pattern_first_arg_call(
    builder: &mut FileBuilder<'_>,
    args: &[Node<'_>],
    from_id: &str,
    scope: &mut LexicalScope,
    propagate_bindings: bool,
) {
    // Evaluate non-pattern arguments (e.g. `match?` target expression, `assert_receive` timeout/msg)
    // before binding variables from the pattern argument.
    for arg in args.iter().skip(1) {
        scan_expr(builder, *arg, from_id, scope, 0);
    }
    if let Some(pat) = args.first() {
        if propagate_bindings {
            collect_pattern_vars(*pat, builder.source, &mut scope.bound_vars);
            scan_pattern_refs(builder, *pat, from_id, scope);
        } else {
            let mut pat_scope = scope.clone();
            collect_pattern_vars(*pat, builder.source, &mut pat_scope.bound_vars);
            scan_pattern_refs(builder, *pat, from_id, &mut pat_scope);
        }
    }
}

fn scan_bitstring_segment(
    builder: &mut FileBuilder<'_>,
    segment: Node<'_>,
    from_id: &str,
    scope: &mut LexicalScope,
) {
    if segment.kind() == "binary_operator" {
        if let Some(op) = segment.child_by_field_name("operator") {
            if node_text(op, builder.source).trim() == "::" {
                if let Some(left) = segment.child_by_field_name("left") {
                    scan_expr(builder, left, from_id, scope, 0);
                }
                if let Some(right) = segment.child_by_field_name("right") {
                    scan_bitstring_specifier(builder, right, from_id, scope);
                }
                return;
            }
        }
    }
    scan_expr(builder, segment, from_id, scope, 0);
}

fn scan_bitstring_specifier(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    from_id: &str,
    scope: &mut LexicalScope,
) {
    match node.kind() {
        "comment" | "identifier" | "integer" | "atom" => {}
        "binary_operator" => {
            let op_text = node
                .child_by_field_name("operator")
                .map(|op| node_text(op, builder.source).trim())
                .unwrap_or("");
            if op_text == "-" {
                if let Some(left) = node.child_by_field_name("left") {
                    scan_bitstring_specifier(builder, left, from_id, scope);
                }
                if let Some(right) = node.child_by_field_name("right") {
                    scan_bitstring_specifier(builder, right, from_id, scope);
                }
            } else {
                if let Some(left) = node.child_by_field_name("left") {
                    scan_expr(builder, left, from_id, scope, 0);
                }
                if let Some(right) = node.child_by_field_name("right") {
                    scan_expr(builder, right, from_id, scope, 0);
                }
            }
        }
        "call" => {
            if matches!(
                call_target_name(node, builder.source),
                Some("size" | "unit")
            ) {
                for arg in call_positional_args(node) {
                    scan_expr(builder, arg, from_id, scope, 0);
                }
            } else {
                scan_expr(builder, node, from_id, scope, 0);
            }
        }
        "block" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                scan_bitstring_specifier(builder, child, from_id, scope);
            }
        }
        _ => scan_expr(builder, node, from_id, scope, 0),
    }
}

fn scan_quoted_ast(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    from_id: &str,
    scope: &mut LexicalScope,
    quote_stack: &[bool],
) {
    if node.kind() == "call" {
        match call_target_name(node, builder.source) {
            Some("quote") => {
                let args = call_positional_args(node);
                let mut next_stack = quote_stack.to_vec();
                next_stack.push(quote_allows_unquote(&args, builder.source));
                for arg in args {
                    if arg.kind() == "keywords" {
                        let mut kc = arg.walk();
                        for pair in arg.named_children(&mut kc) {
                            if pair.kind() == "pair" {
                                let key = pair
                                    .child_by_field_name("key")
                                    .map(|k| {
                                        node_text(k, builder.source)
                                            .trim()
                                            .trim_end_matches(':')
                                            .trim()
                                    })
                                    .unwrap_or("");
                                if let Some(val) = pair.child_by_field_name("value") {
                                    let active_stack = if key == "do" {
                                        next_stack.as_slice()
                                    } else {
                                        quote_stack
                                    };
                                    scan_quoted_ast(builder, val, from_id, scope, active_stack);
                                }
                            }
                        }
                    } else {
                        scan_quoted_ast(builder, arg, from_id, scope, quote_stack);
                    }
                }
                if let Some(do_block) = find_do_block(node) {
                    scan_quoted_ast(builder, do_block, from_id, scope, &next_stack);
                }
                return;
            }
            Some("unquote" | "unquote_splicing") => {
                if let Some(idx) = quote_stack.iter().rposition(|&enabled| enabled) {
                    for arg in call_positional_args(node) {
                        if idx == 0 {
                            scan_expr(builder, arg, from_id, scope, 0);
                        } else {
                            scan_quoted_ast(builder, arg, from_id, scope, &quote_stack[..idx]);
                        }
                    }
                }
                return;
            }
            _ => {}
        }
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        scan_quoted_ast(builder, child, from_id, scope, quote_stack);
    }
}

fn collect_pattern_vars(node: Node<'_>, source: &str, out: &mut BTreeSet<String>) {
    match node.kind() {
        "comment" => {}
        "identifier" => {
            let name = node_text(node, source).trim();
            if !name.is_empty()
                && !name.starts_with('_')
                && !matches!(name, "__MODULE__" | "__ENV__" | "__CALLER__" | "__DIR__")
            {
                out.insert(name.to_owned());
            }
        }
        "unary_operator" => {
            if let Some(op) = node.child_by_field_name("operator") {
                if matches!(node_text(op, source).trim(), "^" | "@") {
                    return;
                }
            }
            if let Some(operand) = node.child_by_field_name("operand") {
                collect_pattern_vars(operand, source, out);
            }
        }
        "binary_operator" => {
            let op_text = node
                .child_by_field_name("operator")
                .map(|op| node_text(op, source).trim())
                .unwrap_or("");
            if matches!(op_text, r"\\" | "when" | "in" | "::") {
                if let Some(left) = node.child_by_field_name("left") {
                    collect_pattern_vars(left, source, out);
                }
            } else if op_text == "=>" {
                if let Some(right) = node.child_by_field_name("right") {
                    collect_pattern_vars(right, source, out);
                }
            } else if matches!(op_text, "=" | "|" | "<>" | "++" | ".." | "//") {
                if let Some(left) = node.child_by_field_name("left") {
                    collect_pattern_vars(left, source, out);
                }
                if let Some(right) = node.child_by_field_name("right") {
                    collect_pattern_vars(right, source, out);
                }
            }
        }
        "pair" => {
            if let Some(val) = node.child_by_field_name("value") {
                collect_pattern_vars(val, source, out);
            }
        }
        "struct" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor).skip(1) {
                collect_pattern_vars(child, source, out);
            }
        }
        "block" | "map" | "map_content" | "tuple" | "list" | "bitstring" | "arguments"
        | "keywords" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                collect_pattern_vars(child, source, out);
            }
        }
        _ => {}
    }
}

fn scan_pattern_refs(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    from_id: &str,
    scope: &mut LexicalScope,
) {
    match node.kind() {
        "comment" | "identifier" => {}
        "unary_operator" => {
            if let Some(op) = node.child_by_field_name("operator") {
                if matches!(node_text(op, builder.source).trim(), "^" | "@") {
                    return;
                }
            }
            if let Some(operand) = node.child_by_field_name("operand") {
                scan_pattern_refs(builder, operand, from_id, scope);
            }
        }
        "binary_operator" => {
            let op_text = node
                .child_by_field_name("operator")
                .map(|op| node_text(op, builder.source).trim())
                .unwrap_or("");
            if op_text == "when" {
                if let Some(left) = node.child_by_field_name("left") {
                    scan_pattern_refs(builder, left, from_id, scope);
                    collect_pattern_vars(left, builder.source, &mut scope.bound_vars);
                }
                if let Some(right) = node.child_by_field_name("right") {
                    scan_expr(builder, right, from_id, scope, 0);
                }
            } else if op_text == r"\\" {
                if let Some(left) = node.child_by_field_name("left") {
                    scan_pattern_refs(builder, left, from_id, scope);
                }
                if let Some(right) = node.child_by_field_name("right") {
                    scan_expr(builder, right, from_id, scope, 0);
                }
            } else if matches!(op_text, "in" | "::") {
                if let Some(left) = node.child_by_field_name("left") {
                    scan_pattern_refs(builder, left, from_id, scope);
                }
            } else if op_text == "=>" {
                if let Some(right) = node.child_by_field_name("right") {
                    scan_pattern_refs(builder, right, from_id, scope);
                }
            } else if matches!(op_text, "=" | "|" | "<>" | "++" | ".." | "//") {
                if let Some(left) = node.child_by_field_name("left") {
                    scan_pattern_refs(builder, left, from_id, scope);
                }
                if let Some(right) = node.child_by_field_name("right") {
                    scan_pattern_refs(builder, right, from_id, scope);
                }
            }
        }
        "struct" => {
            let mut cursor = node.walk();
            let mut first = true;
            for child in node.named_children(&mut cursor) {
                if child.kind() == "comment" {
                    continue;
                }
                if first && is_module_receiver(child, builder.source) {
                    let resolved = scope.resolve_module(node_text(child, builder.source));
                    if !resolved.is_empty() {
                        builder.add_plain_ref(from_id, "references", resolved);
                    }
                    first = false;
                    continue;
                }
                first = false;
                scan_pattern_refs(builder, child, from_id, scope);
            }
        }
        "pair" => {
            if let Some(val) = node.child_by_field_name("value") {
                scan_pattern_refs(builder, val, from_id, scope);
            }
        }
        "block" | "map" | "map_content" | "tuple" | "list" | "bitstring" | "arguments"
        | "keywords" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                scan_pattern_refs(builder, child, from_id, scope);
            }
        }
        _ => {}
    }
}

fn scan_call_body(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    from_id: &str,
    outer_scope: &LexicalScope,
) {
    if let Some(do_block) = find_do_block(call_node) {
        scan_do_block(builder, do_block, from_id, outer_scope);
        return;
    }
    let args = call_positional_args(call_node);
    for kw in ["do", "rescue", "catch", "else", "after"] {
        if let Some(val) = find_keyword_value(&args, builder.source, kw) {
            let mut kw_scope = outer_scope.clone();
            scan_expr(builder, val, from_id, &mut kw_scope, 0);
        }
    }
}

fn scan_cond_expr(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    from_id: &str,
    scope: &mut LexicalScope,
) {
    if node.kind() == "stab_clause" {
        let mut clause_scope = scope.clone();
        if let Some(left) = node.child_by_field_name("left") {
            scan_expr(builder, left, from_id, &mut clause_scope, 0);
        }
        if let Some(right) = node.child_by_field_name("right") {
            scan_expr(builder, right, from_id, &mut clause_scope, 0);
        }
        return;
    }
    if node.kind() == "block" {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            scan_cond_expr(builder, child, from_id, scope);
        }
        return;
    }
    scan_expr(builder, node, from_id, scope, 0);
}

fn scan_do_block(
    builder: &mut FileBuilder<'_>,
    do_block: Node<'_>,
    from_id: &str,
    outer_scope: &LexicalScope,
) {
    scan_do_block_with_scopes(
        builder,
        do_block,
        from_id,
        outer_scope,
        outer_scope,
        false,
        false,
    );
}

fn scan_do_block_with_scopes(
    builder: &mut FileBuilder<'_>,
    do_block: Node<'_>,
    from_id: &str,
    main_outer: &LexicalScope,
    alt_outer: &LexicalScope,
    is_cond: bool,
    is_receive: bool,
) {
    let mut main_scope = main_outer.clone();
    let mut cursor = do_block.walk();
    for child in do_block.named_children(&mut cursor) {
        if is_receive && child.kind() == "after_block" {
            let mut alt_scope = alt_outer.clone();
            let mut ac = child.walk();
            for after_child in child.named_children(&mut ac) {
                scan_cond_expr(builder, after_child, from_id, &mut alt_scope);
            }
        } else if matches!(
            child.kind(),
            "else_block" | "rescue_block" | "catch_block" | "after_block"
        ) {
            let mut alt_scope = alt_outer.clone();
            scan_expr(builder, child, from_id, &mut alt_scope, 0);
        } else if is_cond {
            scan_cond_expr(builder, child, from_id, &mut main_scope);
        } else {
            scan_expr(builder, child, from_id, &mut main_scope, 0);
        }
    }
}

fn try_handle_function_capture(
    builder: &mut FileBuilder<'_>,
    operand: Node<'_>,
    from_id: &str,
    scope: &LexicalScope,
) -> bool {
    if operand.kind() != "binary_operator" {
        return false;
    }
    let (Some(op), Some(left), Some(right)) = (
        operand.child_by_field_name("operator"),
        operand.child_by_field_name("left"),
        operand.child_by_field_name("right"),
    ) else {
        return false;
    };
    if node_text(op, builder.source).trim() != "/" {
        return false;
    }
    let Ok(arity) = node_text(right, builder.source).trim().parse::<usize>() else {
        return false;
    };

    let target = if left.kind() == "call" && call_positional_args(left).is_empty() {
        left.child_by_field_name("target").unwrap_or(left)
    } else {
        left
    };

    match target.kind() {
        "dot" => {
            if let (Some(mod_node), Some(fn_node)) = (
                target.child_by_field_name("left"),
                target.child_by_field_name("right"),
            ) {
                if is_module_receiver(mod_node, builder.source)
                    && matches!(fn_node.kind(), "identifier" | "operator_identifier")
                {
                    let mod_name = scope.resolve_module(node_text(mod_node, builder.source));
                    let fn_name = node_text(fn_node, builder.source).trim();
                    if !mod_name.is_empty() && !fn_name.is_empty() {
                        builder.add_plain_ref(
                            from_id,
                            "references",
                            format!("{mod_name}::{}", format_elixir_arity_name(fn_name, arity)),
                        );
                        return true;
                    }
                }
            }
            false
        }
        "identifier" | "operator_identifier" => {
            let fn_name = node_text(target, builder.source).trim();
            if !fn_name.is_empty() {
                let resolved = scope.resolve_local_call(fn_name, arity, false);
                builder.add_ref(from_id, "references", resolved);
                return true;
            }
            false
        }
        _ => false,
    }
}

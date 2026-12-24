//! Tree-sitter based Rust analyzer.

use crate::analyzer::common::{
    clean_simple_type, first_error_hint, is_ident, node_name, node_text, normalize_inline,
    parse_tree, qualify, starts_uppercase, FileBuilder,
};
use crate::analyzer::LanguageAnalyzer;
use crate::error::{CodeGraphenError, Result};
use crate::model::{ExtractedFile, SymbolKind, SymbolRefTarget};
use std::collections::{BTreeMap, BTreeSet};
use tree_sitter::Node;

/// Extracts Rust files, modules, types, traits, functions, methods, consts, and relations.
#[derive(Clone, Debug, Default)]
pub struct RustAnalyzer;

impl RustAnalyzer {
    /// Creates a new Rust analyzer.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl LanguageAnalyzer for RustAnalyzer {
    fn language_id(&self) -> &'static str {
        "rust"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["rs"]
    }

    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        let lang = tree_sitter_rust::LANGUAGE.into();
        let tree = parse_tree(&lang, rel_path, source)?;
        let root = tree.root_node();
        if root.has_error() {
            if let Err(syn_err) = syn::parse_file(source) {
                return Err(CodeGraphenError::Parse {
                    path: rel_path.to_owned(),
                    reason: format!(
                        "{syn_err} (tree-sitter: {})",
                        first_error_hint(root, source)
                    ),
                });
            }
        }

        let mut builder = FileBuilder::new(rel_path, "rust", source);
        let file_id = builder.file_id.clone();
        let file_is_test = builder.file_is_test;
        visit_items(&mut builder, root, &file_id, None, None, file_is_test);
        Ok(builder.finish())
    }
}

fn visit_items<'a>(
    builder: &mut FileBuilder<'a>,
    parent: Node<'_>,
    owner_id: &str,
    scope_prefix: Option<&str>,
    owner_type: Option<&str>,
    in_test: bool,
) {
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor) {
        let item_test = in_test || has_test_attr(child, builder.source);
        match child.kind() {
            "function_item" => {
                let kind = if owner_type.is_some() {
                    SymbolKind::Method
                } else {
                    SymbolKind::Function
                };
                record_named_item(
                    builder,
                    child,
                    owner_id,
                    scope_prefix,
                    owner_type,
                    kind,
                    true,
                    item_test,
                );
            }
            "function_signature_item" => {
                record_named_item(
                    builder,
                    child,
                    owner_id,
                    scope_prefix,
                    owner_type,
                    SymbolKind::Method,
                    false,
                    item_test,
                );
            }
            "struct_item" => {
                record_named_item(
                    builder,
                    child,
                    owner_id,
                    scope_prefix,
                    owner_type,
                    SymbolKind::Struct,
                    false,
                    item_test,
                );
            }
            "enum_item" => {
                record_named_item(
                    builder,
                    child,
                    owner_id,
                    scope_prefix,
                    owner_type,
                    SymbolKind::Enum,
                    false,
                    item_test,
                );
            }
            "trait_item" => {
                if let Some(trait_id) = record_named_item(
                    builder,
                    child,
                    owner_id,
                    scope_prefix,
                    owner_type,
                    SymbolKind::Trait,
                    false,
                    item_test,
                ) {
                    if let Some(body) = child.child_by_field_name("body") {
                        let name = node_name(child, builder.source).unwrap_or_default();
                        let next_scope = qualify(scope_prefix, &name);
                        visit_items(
                            builder,
                            body,
                            &trait_id,
                            Some(&next_scope),
                            Some(&name),
                            item_test,
                        );
                    }
                }
            }
            "mod_item" => {
                let mod_name = node_name(child, builder.source).unwrap_or_default();
                let mod_is_test = item_test || mod_name == "tests" || mod_name.ends_with("_tests");
                if let Some(mod_id) = record_named_item(
                    builder,
                    child,
                    owner_id,
                    scope_prefix,
                    owner_type,
                    SymbolKind::Module,
                    false,
                    mod_is_test,
                ) {
                    if let Some(body) = child.child_by_field_name("body") {
                        let next_scope = qualify(scope_prefix, &mod_name);
                        visit_items(builder, body, &mod_id, Some(&next_scope), None, mod_is_test);
                    } else if let Some(path_target) = extract_mod_path_attr(child, builder.source) {
                        if !mod_name.is_empty() {
                            let resolved = resolve_mod_path_attr(builder.rel_path, &path_target);
                            if !resolved.is_empty() {
                                builder.add_import_alias(mod_name, format!("__path__:{resolved}"));
                            }
                        }
                    }
                }
            }
            "type_item" => {
                record_named_item(
                    builder,
                    child,
                    owner_id,
                    scope_prefix,
                    owner_type,
                    SymbolKind::TypeAlias,
                    false,
                    item_test,
                );
            }
            "const_item" => {
                if let Some(const_id) = record_named_item(
                    builder,
                    child,
                    owner_id,
                    scope_prefix,
                    owner_type,
                    SymbolKind::Const,
                    false,
                    item_test,
                ) {
                    if let Some(value) = child.child_by_field_name("value") {
                        let empty_locals = BTreeSet::new();
                        collect_value_ref(builder, value, &const_id, owner_type, &empty_locals);
                    }
                }
            }
            "static_item" => {
                if let Some(static_id) = record_named_item(
                    builder,
                    child,
                    owner_id,
                    scope_prefix,
                    owner_type,
                    SymbolKind::Const,
                    false,
                    item_test,
                ) {
                    if let Some(value) = child.child_by_field_name("value") {
                        let empty_locals = BTreeSet::new();
                        collect_value_ref(builder, value, &static_id, owner_type, &empty_locals);
                    }
                }
            }
            "impl_item" => visit_impl(builder, child, owner_id, scope_prefix, item_test),
            "use_declaration" => {
                if let Some(arg) = child.child_by_field_name("argument") {
                    builder.add_plain_ref(
                        owner_id,
                        "imports",
                        node_text(arg, builder.source).to_owned(),
                    );
                    collect_use_aliases(arg, builder.source, "", builder);
                }
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn record_named_item(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    owner_id: &str,
    scope_prefix: Option<&str>,
    owner_type: Option<&str>,
    kind: SymbolKind,
    scan_calls: bool,
    is_test: bool,
) -> Option<String> {
    let name = node_name(node, builder.source)?;
    let qualified = qualify(scope_prefix, &name);
    let cfg_contexts = extract_cfg_contexts(node, builder.source);
    let sym_id = builder.add_symbol_with_contexts(
        node,
        owner_id,
        kind,
        name.clone(),
        qualified.clone(),
        is_test,
        cfg_contexts,
    );
    if kind == SymbolKind::Method {
        if let Some((type_trait, method_name)) = qualified.rsplit_once("::") {
            if let Some((_, trait_part)) = type_trait.split_once('[') {
                if let Some(trait_name) = trait_part.strip_suffix(']') {
                    if !trait_name.is_empty() && !method_name.is_empty() {
                        builder.add_plain_ref(
                            &sym_id,
                            "implements_method",
                            format!("{trait_name}::{method_name}"),
                        );
                    }
                }
            }
        }
    }
    if scan_calls {
        if let Some(params_node) = node.child_by_field_name("parameters") {
            collect_trait_bound_refs(builder, params_node, &sym_id);
        }
        if let Some(tp_node) = node.child_by_field_name("type_parameters") {
            collect_trait_bound_refs(builder, tp_node, &sym_id);
        }
        if let Some(body) = node.child_by_field_name("body") {
            let mut var_types = BTreeMap::new();
            let params = node.child_by_field_name("parameters");
            if let Some(params_node) = params {
                collect_param_types(params_node, builder.source, &mut var_types);
            }
            collect_let_types(body, builder.source, &mut var_types);
            let local_vars = collect_local_var_names(params, body, builder.source);
            collect_calls(builder, body, &sym_id, owner_type, &var_types, &local_vars);
        }
    }
    Some(sym_id)
}

fn visit_impl(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    owner_id: &str,
    scope_prefix: Option<&str>,
    in_test: bool,
) {
    let Some(type_node) = node.child_by_field_name("type") else {
        return;
    };
    let type_name = clean_simple_type(node_text(type_node, builder.source));
    let impl_label = if let Some(trait_node) = node.child_by_field_name("trait") {
        let trait_name = clean_simple_type(node_text(trait_node, builder.source));
        builder.add_plain_ref(owner_id, "implements", trait_name.clone());
        format!("{type_name}[{trait_name}]")
    } else {
        type_name.clone()
    };
    let impl_scope = qualify(scope_prefix, &impl_label);
    if let Some(body) = node.child_by_field_name("body") {
        visit_items(
            builder,
            body,
            owner_id,
            Some(&impl_scope),
            Some(&type_name),
            in_test,
        );
    }
}

fn collect_calls(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    caller_id: &str,
    owner_type: Option<&str>,
    var_types: &BTreeMap<String, String>,
    local_vars: &BTreeSet<String>,
) {
    match node.kind() {
        "call_expression" => {
            if let Some(func) = node.child_by_field_name("function") {
                if let Some(target) = extract_callee(func, builder.source, owner_type, var_types) {
                    if let Some(indirect) =
                        extract_indirect_conversion_hint(func, builder.source, &target)
                    {
                        builder.add_ref(caller_id, "references", indirect);
                    }
                    builder.add_ref(caller_id, "calls", target);
                }
            }
            if let Some(args) = node.child_by_field_name("arguments") {
                let mut cursor = args.walk();
                for arg in args.named_children(&mut cursor) {
                    collect_value_ref(builder, arg, caller_id, owner_type, local_vars);
                }
            }
        }
        "block" => {
            if let Some(last) = last_named_non_comment_child(node) {
                if !matches!(
                    last.kind(),
                    "expression_statement"
                        | "let_declaration"
                        | "use_declaration"
                        | "function_item"
                        | "struct_item"
                        | "enum_item"
                        | "impl_item"
                        | "trait_item"
                        | "mod_item"
                        | "const_item"
                        | "static_item"
                        | "type_item"
                        | "attribute_item"
                ) {
                    collect_value_ref(builder, last, caller_id, owner_type, local_vars);
                }
            }
        }
        "return_expression" => {
            if let Some(val) = node.named_child(0) {
                collect_value_ref(builder, val, caller_id, owner_type, local_vars);
            }
        }
        "let_declaration" => {
            if let Some(val) = node.child_by_field_name("value") {
                collect_value_ref(builder, val, caller_id, owner_type, local_vars);
            }
        }
        "assignment_expression" => {
            if let Some(right) = node.child_by_field_name("right") {
                collect_value_ref(builder, right, caller_id, owner_type, local_vars);
            }
        }
        "field_initializer" => {
            if let Some(val) = node.child_by_field_name("value") {
                collect_value_ref(builder, val, caller_id, owner_type, local_vars);
            }
        }
        "match_arm" => {
            if let Some(val) = node.child_by_field_name("value") {
                collect_value_ref(builder, val, caller_id, owner_type, local_vars);
            }
        }
        "closure_expression" => {
            if let Some(body) = node.child_by_field_name("body") {
                collect_value_ref(builder, body, caller_id, owner_type, local_vars);
            }
        }
        "macro_invocation" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() == "token_tree" {
                    collect_macro_calls(
                        builder, child, caller_id, owner_type, var_types, local_vars,
                    );
                }
            }
            return;
        }
        _ => {}
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_calls(builder, child, caller_id, owner_type, var_types, local_vars);
    }
}

fn last_named_non_comment_child(node: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|child| !matches!(child.kind(), "line_comment" | "block_comment"))
        .last()
}

fn collect_value_ref(
    builder: &mut FileBuilder<'_>,
    expr: Node<'_>,
    caller_id: &str,
    owner_type: Option<&str>,
    local_vars: &BTreeSet<String>,
) {
    match expr.kind() {
        "identifier" => {
            let name = normalize_inline(node_text(expr, builder.source));
            if !name.is_empty()
                && !matches!(name.as_str(), "self" | "Self")
                && !starts_uppercase(&name)
                && !local_vars.contains(&name)
                && !is_rust_ignored_macro_ident(&name)
            {
                builder.add_ref(
                    caller_id,
                    "references",
                    SymbolRefTarget {
                        name,
                        is_self_call: false,
                        is_method_call: false,
                        receiver_type_hint: None,
                        owner_type: owner_type.map(str::to_owned),
                    },
                );
            }
        }
        "scoped_identifier" => {
            let raw = strip_turbofish(&normalize_inline(node_text(expr, builder.source)));
            if !raw.is_empty() {
                if let Some(tail) = raw.strip_prefix("Self::") {
                    builder.add_ref(
                        caller_id,
                        "references",
                        SymbolRefTarget {
                            name: tail.to_owned(),
                            is_self_call: true,
                            is_method_call: false,
                            receiver_type_hint: owner_type.map(str::to_owned),
                            owner_type: owner_type.map(str::to_owned),
                        },
                    );
                    return;
                }
                let receiver_type_hint = raw
                    .rsplit_once("::")
                    .map(|(prefix, _)| prefix.rsplit("::").next().unwrap_or(prefix))
                    .filter(|ty| starts_uppercase(ty))
                    .map(str::to_owned);
                builder.add_ref(
                    caller_id,
                    "references",
                    SymbolRefTarget {
                        name: raw,
                        is_self_call: false,
                        is_method_call: false,
                        receiver_type_hint,
                        owner_type: owner_type.map(str::to_owned),
                    },
                );
            }
        }
        "generic_function" => {
            if let Some(func) = expr.child_by_field_name("function") {
                collect_value_ref(builder, func, caller_id, owner_type, local_vars);
            }
        }
        "reference_expression" | "type_cast_expression" => {
            if let Some(inner) = expr.child_by_field_name("value") {
                collect_value_ref(builder, inner, caller_id, owner_type, local_vars);
            }
        }
        "parenthesized_expression" => {
            if let Some(inner) = expr.named_child(0) {
                collect_value_ref(builder, inner, caller_id, owner_type, local_vars);
            }
        }
        "tuple_expression" | "array_expression" => {
            let mut cursor = expr.walk();
            for item in expr.named_children(&mut cursor) {
                collect_value_ref(builder, item, caller_id, owner_type, local_vars);
            }
        }
        "if_expression" => {
            if let Some(cons) = expr.child_by_field_name("consequence") {
                collect_value_ref(builder, cons, caller_id, owner_type, local_vars);
            }
            if let Some(alt) = expr.child_by_field_name("alternative") {
                collect_value_ref(builder, alt, caller_id, owner_type, local_vars);
            }
        }
        "else_clause" => {
            if let Some(inner) = expr.named_child(0) {
                collect_value_ref(builder, inner, caller_id, owner_type, local_vars);
            }
        }
        "block" => {
            if let Some(last) = last_named_non_comment_child(expr) {
                if !matches!(last.kind(), "expression_statement" | "let_declaration") {
                    collect_value_ref(builder, last, caller_id, owner_type, local_vars);
                }
            }
        }
        _ => {}
    }
}

fn collect_local_var_names(
    params: Option<Node<'_>>,
    body: Node<'_>,
    source: &str,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if let Some(params_node) = params {
        collect_pattern_idents(params_node, source, &mut out);
    }
    collect_body_binding_idents(body, source, &mut out);
    out
}

fn collect_body_binding_idents(node: Node<'_>, source: &str, out: &mut BTreeSet<String>) {
    match node.kind() {
        "let_declaration" | "for_expression" | "let_condition" => {
            if let Some(pat) = node.child_by_field_name("pattern") {
                collect_pattern_idents(pat, source, out);
            }
        }
        "closure_parameters" | "match_pattern" => {
            collect_pattern_idents(node, source, out);
        }
        _ => {}
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_body_binding_idents(child, source, out);
    }
}

fn collect_pattern_idents(node: Node<'_>, source: &str, out: &mut BTreeSet<String>) {
    match node.kind() {
        "identifier" => {
            let name = normalize_inline(node_text(node, source));
            if is_ident(&name) && !starts_uppercase(&name) && name != "_" {
                out.insert(name);
            }
            return;
        }
        "parameter" => {
            if let Some(pat) = node.child_by_field_name("pattern") {
                collect_pattern_idents(pat, source, out);
            }
            return;
        }
        "type_identifier" | "scoped_type_identifier" | "generic_type" | "scoped_identifier" => {
            return;
        }
        _ => {}
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        collect_pattern_idents(child, source, out);
    }
}

fn collect_macro_calls(
    builder: &mut FileBuilder<'_>,
    tree: Node<'_>,
    caller_id: &str,
    owner_type: Option<&str>,
    var_types: &BTreeMap<String, String>,
    local_vars: &BTreeSet<String>,
) {
    let mut cursor = tree.walk();
    let children: Vec<Node<'_>> = tree.children(&mut cursor).collect();
    let mut idx = 0usize;
    while idx < children.len() {
        let child = children[idx];
        if child.kind() == "token_tree" {
            let is_call_parens = node_text(child, builder.source).starts_with('(');
            if is_call_parens && idx >= 1 {
                let prev = children[idx - 1];
                let prev_text = normalize_inline(node_text(prev, builder.source));
                if prev.kind() == "identifier" && !prev_text.is_empty() {
                    let sep = (idx >= 2).then(|| node_text(children[idx - 2], builder.source));
                    if sep == Some(".") {
                        let recv = if idx >= 3 {
                            normalize_inline(node_text(children[idx - 3], builder.source))
                        } else {
                            String::new()
                        };
                        let recv_clean = recv.trim_start_matches('&').trim();
                        let target = if recv_clean == "self" {
                            SymbolRefTarget {
                                name: prev_text,
                                is_self_call: true,
                                is_method_call: true,
                                receiver_type_hint: owner_type.map(str::to_owned),
                                owner_type: owner_type.map(str::to_owned),
                            }
                        } else {
                            let hint = var_types.get(recv_clean).cloned();
                            SymbolRefTarget {
                                name: prev_text,
                                is_self_call: false,
                                is_method_call: true,
                                receiver_type_hint: hint,
                                owner_type: owner_type.map(str::to_owned),
                            }
                        };
                        builder.add_ref(caller_id, "calls", target);
                    } else if sep == Some("::") && idx >= 3 {
                        let ty = normalize_inline(node_text(children[idx - 3], builder.source));
                        let target = if ty == "Self" {
                            SymbolRefTarget {
                                name: prev_text,
                                is_self_call: true,
                                is_method_call: false,
                                receiver_type_hint: owner_type.map(str::to_owned),
                                owner_type: owner_type.map(str::to_owned),
                            }
                        } else if is_ident(&ty) {
                            let hint = starts_uppercase(&ty).then_some(ty.clone());
                            SymbolRefTarget {
                                name: format!("{ty}::{prev_text}"),
                                is_self_call: false,
                                is_method_call: false,
                                receiver_type_hint: hint,
                                owner_type: owner_type.map(str::to_owned),
                            }
                        } else {
                            SymbolRefTarget::plain(prev_text)
                        };
                        builder.add_ref(caller_id, "calls", target);
                    } else if !is_rust_ignored_macro_ident(&prev_text) {
                        builder.add_ref(
                            caller_id,
                            "calls",
                            SymbolRefTarget {
                                name: prev_text,
                                is_self_call: false,
                                is_method_call: false,
                                receiver_type_hint: None,
                                owner_type: owner_type.map(str::to_owned),
                            },
                        );
                    }
                }
            }
            collect_macro_calls(builder, child, caller_id, owner_type, var_types, local_vars);
            idx += 1;
            continue;
        }
        // Extract value-position function references inside macro token trees
        // (e.g. `assert!(items.iter().any(confirms_top))`, `json!({ "k": x.map(origin_site_json) })`).
        if child.kind() == "identifier" {
            let prev_tok = (idx >= 1).then(|| node_text(children[idx - 1], builder.source));
            let next_node = children.get(idx + 1).copied();
            let next_tok = next_node.map(|n| node_text(n, builder.source));
            let is_call = next_node.is_some_and(|n| {
                n.kind() == "token_tree" && node_text(n, builder.source).starts_with('(')
            });
            let is_scoped_start = next_tok == Some("::") && prev_tok != Some("::");
            if is_scoped_start && prev_tok != Some(".") {
                let mut segs = vec![normalize_inline(node_text(child, builder.source))];
                let mut end = idx;
                while end + 2 < children.len()
                    && node_text(children[end + 1], builder.source) == "::"
                    && children[end + 2].kind() == "identifier"
                {
                    segs.push(normalize_inline(node_text(
                        children[end + 2],
                        builder.source,
                    )));
                    end += 2;
                }
                let after = children.get(end + 1).copied();
                let after_is_call = after.is_some_and(|n| {
                    n.kind() == "token_tree" && node_text(n, builder.source).starts_with('(')
                });
                let after_tok = after.map(|n| node_text(n, builder.source));
                if !after_is_call && after_tok != Some("!") && segs.len() >= 2 {
                    let raw = segs.join("::");
                    let target = if let Some(tail) = raw.strip_prefix("Self::") {
                        SymbolRefTarget {
                            name: tail.to_owned(),
                            is_self_call: true,
                            is_method_call: false,
                            receiver_type_hint: owner_type.map(str::to_owned),
                            owner_type: owner_type.map(str::to_owned),
                        }
                    } else {
                        let hint = segs
                            .get(segs.len() - 2)
                            .filter(|ty| starts_uppercase(ty))
                            .cloned();
                        SymbolRefTarget {
                            name: raw,
                            is_self_call: false,
                            is_method_call: false,
                            receiver_type_hint: hint,
                            owner_type: owner_type.map(str::to_owned),
                        }
                    };
                    builder.add_ref(caller_id, "references", target);
                }
                idx = end + 1;
                continue;
            }
            let ident = normalize_inline(node_text(child, builder.source));
            if !is_call
                && prev_tok != Some(".")
                && prev_tok != Some("::")
                && !matches!(next_tok, Some("!" | ":" | "::"))
                && !ident.is_empty()
                && !starts_uppercase(&ident)
                && !local_vars.contains(&ident)
                && !is_rust_ignored_macro_ident(&ident)
                && !is_rust_keyword(&ident)
            {
                builder.add_ref(
                    caller_id,
                    "references",
                    SymbolRefTarget {
                        name: ident,
                        is_self_call: false,
                        is_method_call: false,
                        receiver_type_hint: None,
                        owner_type: owner_type.map(str::to_owned),
                    },
                );
            }
        }
        idx += 1;
    }
}

fn is_rust_keyword(name: &str) -> bool {
    matches!(
        name,
        "pub"
            | "fn"
            | "mut"
            | "ref"
            | "in"
            | "as"
            | "where"
            | "impl"
            | "trait"
            | "struct"
            | "enum"
            | "mod"
            | "use"
            | "const"
            | "static"
            | "type"
            | "unsafe"
            | "async"
            | "await"
            | "move"
            | "dyn"
            | "crate"
            | "super"
            | "self"
            | "Self"
            | "break"
            | "continue"
            | "extern"
            | "bool"
            | "str"
            | "usize"
            | "isize"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "f32"
            | "f64"
            | "char"
    )
}

fn is_rust_ignored_macro_ident(name: &str) -> bool {
    matches!(
        name,
        "if" | "else"
            | "match"
            | "while"
            | "for"
            | "loop"
            | "return"
            | "let"
            | "true"
            | "false"
            | "Some"
            | "None"
            | "Ok"
            | "Err"
            | "vec"
            | "format"
            | "assert"
            | "assert_eq"
            | "assert_ne"
            | "debug_assert"
            | "debug_assert_eq"
            | "println"
            | "eprintln"
            | "print"
            | "eprint"
            | "panic"
            | "dbg"
            | "matches"
            | "todo"
            | "unimplemented"
            | "unreachable"
            | "cfg"
            | "stringify"
            | "include_str"
            | "include_bytes"
            | "write"
            | "writeln"
            | "env"
    )
}

fn collect_use_aliases(node: Node<'_>, source: &str, prefix: &str, builder: &mut FileBuilder<'_>) {
    match node.kind() {
        "self" => {
            if let Some(last) = prefix.rsplit("::").next() {
                if is_ident(last) && !matches!(last, "crate" | "self" | "super") {
                    builder.add_import_alias(last.to_owned(), prefix.to_owned());
                }
            }
        }
        "identifier" => {
            let name = normalize_inline(node_text(node, source));
            let full = join_use_path(prefix, &name);
            if !name.is_empty() && !full.is_empty() {
                builder.add_import_alias(name, full);
            }
        }
        "scoped_identifier" => {
            let raw = normalize_inline(node_text(node, source));
            let full = join_use_path(prefix, &raw);
            if let Some(last) = full.rsplit("::").next() {
                if is_ident(last) {
                    builder.add_import_alias(last.to_owned(), full);
                }
            }
        }
        "use_as_clause" => {
            if let (Some(path_node), Some(alias_node)) = (
                node.child_by_field_name("path"),
                node.child_by_field_name("alias"),
            ) {
                let raw_path = normalize_inline(node_text(path_node, source));
                let alias = normalize_inline(node_text(alias_node, source));
                let full = join_use_path(prefix, &raw_path);
                if is_ident(&alias) && !full.is_empty() {
                    builder.add_import_alias(alias, full);
                }
            }
        }
        "scoped_use_list" => {
            let next_prefix = node
                .child_by_field_name("path")
                .map(|p| join_use_path(prefix, &normalize_inline(node_text(p, source))))
                .unwrap_or_else(|| prefix.to_owned());
            if let Some(list) = node.child_by_field_name("list") {
                collect_use_aliases(list, source, &next_prefix, builder);
            }
        }
        "use_list" => {
            let mut cursor = node.walk();
            for item in node.named_children(&mut cursor) {
                collect_use_aliases(item, source, prefix, builder);
            }
        }
        _ => {}
    }
}

fn join_use_path(prefix: &str, seg: &str) -> String {
    let seg = seg.trim();
    if seg.is_empty() || seg == "self" {
        prefix.to_owned()
    } else if prefix.is_empty() {
        seg.to_owned()
    } else {
        format!("{prefix}::{seg}")
    }
}

fn has_test_attr(node: Node<'_>, source: &str) -> bool {
    let mut prev = node.prev_sibling();
    while let Some(sib) = prev {
        match sib.kind() {
            "attribute_item" => {
                let text = normalize_inline(node_text(sib, source));
                if text.contains("cfg(test)")
                    || text == "#[test]"
                    || text.contains("::test]")
                    || text.contains("::test(")
                {
                    return true;
                }
                prev = sib.prev_sibling();
            }
            "line_comment" | "block_comment" => prev = sib.prev_sibling(),
            _ => break,
        }
    }
    false
}

fn collect_param_types(params: Node<'_>, source: &str, out: &mut BTreeMap<String, String>) {
    let mut cursor = params.walk();
    for child in params.children(&mut cursor) {
        if child.kind() != "parameter" {
            continue;
        }
        let (Some(pattern), Some(ty)) = (
            child.child_by_field_name("pattern"),
            child.child_by_field_name("type"),
        ) else {
            continue;
        };
        if let Some(var_name) = extract_pattern_ident(pattern, source) {
            let ty_name = clean_simple_type(node_text(ty, source));
            if starts_uppercase(&ty_name) {
                out.insert(var_name, ty_name);
            }
        }
    }
}

fn collect_let_types(node: Node<'_>, source: &str, out: &mut BTreeMap<String, String>) {
    if node.kind() == "let_declaration" {
        if let Some(pattern) = node.child_by_field_name("pattern") {
            if let Some(var_name) = extract_pattern_ident(pattern, source) {
                if let Some(ty) = node.child_by_field_name("type") {
                    let ty_name = clean_simple_type(node_text(ty, source));
                    if starts_uppercase(&ty_name) {
                        out.insert(var_name, ty_name);
                    }
                } else if let Some(value) = node.child_by_field_name("value") {
                    if let Some(ty_name) = infer_ctor_type(value, source) {
                        out.insert(var_name, ty_name);
                    }
                }
            }
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_let_types(child, source, out);
    }
}

fn extract_pattern_ident(pattern: Node<'_>, source: &str) -> Option<String> {
    let text = normalize_inline(node_text(pattern, source));
    let cleaned = text.strip_prefix("mut ").unwrap_or(&text).trim();
    is_ident(cleaned).then(|| cleaned.to_owned())
}

fn extract_indirect_conversion_hint(
    func: Node<'_>,
    source: &str,
    target: &SymbolRefTarget,
) -> Option<SymbolRefTarget> {
    let raw = normalize_inline(node_text(func, source));
    let method = target.name.rsplit("::").next().unwrap_or(&target.name);
    if matches!(method, "parse" | "from_str" | "try_from" | "try_into") {
        if let Some((_, generic_tail)) = raw.split_once("::<") {
            if let Some((ty_arg, _)) = generic_tail.split_once('>') {
                let ty = clean_simple_type(ty_arg);
                if starts_uppercase(&ty) {
                    let meth = if matches!(method, "parse" | "from_str") {
                        "from_str"
                    } else {
                        "try_from"
                    };
                    return Some(SymbolRefTarget {
                        name: format!("{ty}::{meth}"),
                        is_self_call: false,
                        is_method_call: false,
                        receiver_type_hint: Some(ty),
                        owner_type: target.owner_type.clone(),
                    });
                }
            }
        }
    }
    None
}

fn collect_trait_bound_refs(builder: &mut FileBuilder<'_>, node: Node<'_>, sym_id: &str) {
    let text = normalize_inline(node_text(node, builder.source));
    for marker in ["impl ", "dyn "] {
        let mut rest = text.as_str();
        while let Some(idx) = rest.find(marker) {
            let after = &rest[idx + marker.len()..];
            let tok: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ':')
                .collect();
            let clean = clean_simple_type(&tok);
            if starts_uppercase(&clean) && clean != "Self" {
                builder.add_plain_ref(sym_id, "references", clean);
            }
            rest = after;
        }
    }
}

fn extract_cfg_contexts(node: Node<'_>, source: &str) -> Vec<String> {
    let mut ctxs = BTreeSet::new();
    let mut prev = node.prev_sibling();
    while let Some(sib) = prev {
        match sib.kind() {
            "attribute_item" => {
                let text = normalize_inline(node_text(sib, source));
                if let Some(inner) = text
                    .strip_prefix("#[cfg(")
                    .and_then(|s| s.strip_suffix(")]"))
                {
                    parse_cfg_clause(inner, &mut ctxs);
                }
                prev = sib.prev_sibling();
            }
            "line_comment" | "block_comment" => prev = sib.prev_sibling(),
            _ => break,
        }
    }
    ctxs.into_iter().collect()
}

fn parse_cfg_clause(raw: &str, out: &mut BTreeSet<String>) {
    let t = raw.trim();
    if t == "test" {
        out.insert("context:cfg:test".to_owned());
        return;
    }
    if let Some((k, v)) = t.split_once('=') {
        let key = k.trim();
        let val = v.trim().trim_matches('"');
        if matches!(
            key,
            "feature" | "target_os" | "target_arch" | "target_family"
        ) && !val.is_empty()
        {
            out.insert(format!("context:cfg:{key}:{val}"));
        }
    }
}

fn extract_mod_path_attr(node: Node<'_>, source: &str) -> Option<String> {
    let mut prev = node.prev_sibling();
    while let Some(sib) = prev {
        match sib.kind() {
            "attribute_item" => {
                let text = normalize_inline(node_text(sib, source));
                if let Some(inner) = text.strip_prefix("#[").and_then(|s| s.strip_suffix(']')) {
                    let trimmed = inner.trim();
                    if let Some((key, val)) = trimmed.split_once('=') {
                        if key.trim() == "path" {
                            let v = val.trim();
                            let unquoted = v
                                .strip_prefix("r#\"")
                                .and_then(|s| s.strip_suffix("\"#"))
                                .or_else(|| v.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
                                .unwrap_or("");
                            if !unquoted.is_empty() {
                                return Some(unquoted.to_owned());
                            }
                        }
                    }
                }
                prev = sib.prev_sibling();
            }
            "line_comment" | "block_comment" => prev = sib.prev_sibling(),
            _ => break,
        }
    }
    None
}

fn resolve_mod_path_attr(declaring_rel_path: &str, attr_path: &str) -> String {
    let base_dir = declaring_rel_path
        .rsplit_once('/')
        .map(|(dir, _)| dir)
        .unwrap_or("");
    let combined = if base_dir.is_empty() {
        attr_path.to_owned()
    } else {
        format!("{base_dir}/{attr_path}")
    };
    let mut parts = Vec::new();
    let normalized = combined.replace('\\', "/");
    for seg in normalized.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

fn infer_ctor_type(value: Node<'_>, source: &str) -> Option<String> {
    match value.kind() {
        "identifier" => {
            let ty = normalize_inline(node_text(value, source));
            (starts_uppercase(&ty) && !matches!(ty.as_str(), "None" | "Some" | "Ok" | "Err"))
                .then_some(ty)
        }
        "struct_expression" => {
            let name_node = value.child_by_field_name("name")?;
            let ty = clean_simple_type(node_text(name_node, source));
            starts_uppercase(&ty).then_some(ty)
        }
        "call_expression" => {
            let func = value.child_by_field_name("function")?;
            match func.kind() {
                "scoped_identifier" => {
                    let raw = strip_turbofish(&normalize_inline(node_text(func, source)));
                    let (prefix, _) = raw.rsplit_once("::")?;
                    let ty = prefix.rsplit("::").next().unwrap_or(prefix).trim();
                    starts_uppercase(ty).then(|| ty.to_owned())
                }
                "generic_function" => {
                    let inner = func.child_by_field_name("function")?;
                    if inner.kind() == "scoped_identifier" {
                        let raw = strip_turbofish(&normalize_inline(node_text(inner, source)));
                        let (prefix, _) = raw.rsplit_once("::")?;
                        let ty = prefix.rsplit("::").next().unwrap_or(prefix).trim();
                        starts_uppercase(ty).then(|| ty.to_owned())
                    } else {
                        None
                    }
                }
                "field_expression" => {
                    let recv = func.child_by_field_name("value")?;
                    infer_ctor_type(recv, source)
                }
                _ => None,
            }
        }
        "reference_expression" => {
            let inner = value.child_by_field_name("value")?;
            infer_ctor_type(inner, source)
        }
        "parenthesized_expression" => {
            let inner = value.named_child(0)?;
            infer_ctor_type(inner, source)
        }
        _ => None,
    }
}

fn strip_turbofish(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == ':' && chars.peek() == Some(&':') {
            let mut look = chars.clone();
            look.next();
            if look.peek() == Some(&'<') {
                chars.next();
                chars.next();
                let mut depth = 1usize;
                for inner in chars.by_ref() {
                    if inner == '<' {
                        depth += 1;
                    } else if inner == '>' {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                }
                continue;
            }
        }
        out.push(ch);
    }
    out
}

fn extract_callee(
    node: Node<'_>,
    source: &str,
    owner_type: Option<&str>,
    var_types: &BTreeMap<String, String>,
) -> Option<SymbolRefTarget> {
    match node.kind() {
        "generic_function" => node
            .child_by_field_name("function")
            .and_then(|func| extract_callee(func, source, owner_type, var_types)),
        "identifier" => {
            let name = normalize_inline(node_text(node, source));
            (!name.is_empty()).then(|| SymbolRefTarget {
                name,
                is_self_call: false,
                is_method_call: false,
                receiver_type_hint: None,
                owner_type: owner_type.map(str::to_owned),
            })
        }
        "scoped_identifier" => {
            let raw = strip_turbofish(&normalize_inline(node_text(node, source)));
            if raw.is_empty() {
                return None;
            }
            if let Some(tail) = raw.strip_prefix("Self::") {
                return Some(SymbolRefTarget {
                    name: tail.to_owned(),
                    is_self_call: true,
                    is_method_call: false,
                    receiver_type_hint: owner_type.map(str::to_owned),
                    owner_type: owner_type.map(str::to_owned),
                });
            }
            let receiver_type_hint = raw
                .rsplit_once("::")
                .map(|(prefix, _)| prefix.rsplit("::").next().unwrap_or(prefix))
                .filter(|ty| starts_uppercase(ty))
                .map(str::to_owned);
            Some(SymbolRefTarget {
                name: raw,
                is_self_call: false,
                is_method_call: false,
                receiver_type_hint,
                owner_type: owner_type.map(str::to_owned),
            })
        }
        "field_expression" => {
            let field = node.child_by_field_name("field")?;
            let method = normalize_inline(node_text(field, source));
            if method.is_empty() {
                return None;
            }
            let receiver_node = node.child_by_field_name("value");
            let receiver = receiver_node
                .map(|v| normalize_inline(node_text(v, source)))
                .unwrap_or_default();
            let recv_clean = receiver.trim_start_matches('&').trim();
            if recv_clean == "self" {
                return Some(SymbolRefTarget {
                    name: method,
                    is_self_call: true,
                    is_method_call: true,
                    receiver_type_hint: owner_type.map(str::to_owned),
                    owner_type: owner_type.map(str::to_owned),
                });
            }
            let hint = var_types
                .get(recv_clean)
                .cloned()
                .or_else(|| receiver_node.and_then(|v| infer_ctor_type(v, source)));
            Some(SymbolRefTarget {
                name: method,
                is_self_call: false,
                is_method_call: true,
                receiver_type_hint: hint,
                owner_type: owner_type.map(str::to_owned),
            })
        }
        _ => None,
    }
}

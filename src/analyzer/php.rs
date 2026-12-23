//! Tree-sitter based PHP analyzer.

use crate::analyzer::common::{
    clean_simple_type, is_ident, node_name, node_text, normalize_inline, parse_tree, qualify,
    require_no_syntax_errors, starts_uppercase, FileBuilder,
};
use crate::analyzer::LanguageAnalyzer;
use crate::error::Result;
use crate::model::{ExtractedFile, SymbolKind, SymbolRefTarget};
use std::collections::BTreeMap;
use tree_sitter::Node;

/// Extracts PHP (`.php`) namespaces, classes, interfaces, traits, enums, functions, methods, and imports.
#[derive(Clone, Debug, Default)]
pub struct PhpAnalyzer;

impl PhpAnalyzer {
    /// Creates a new PHP analyzer.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl LanguageAnalyzer for PhpAnalyzer {
    fn language_id(&self) -> &'static str {
        "php"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["php"]
    }

    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        let lang = tree_sitter_php::LANGUAGE_PHP.into();
        let tree = parse_tree(&lang, rel_path, source)?;
        let root = tree.root_node();
        require_no_syntax_errors(root, rel_path, source)?;

        let mut builder = FileBuilder::new(rel_path, "php", source);
        let file_id = builder.file_id.clone();
        let file_is_test = builder.file_is_test;
        visit_items(&mut builder, root, &file_id, None, None, file_is_test);
        Ok(builder.finish())
    }
}

fn visit_items(
    builder: &mut FileBuilder<'_>,
    parent: Node<'_>,
    owner_id: &str,
    scope_prefix: Option<&str>,
    owner_type: Option<&str>,
    in_test: bool,
) {
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor) {
        match child.kind() {
            "namespace_definition" => {
                let ns_name = child
                    .child_by_field_name("name")
                    .map(|n| {
                        normalize_inline(node_text(n, builder.source))
                            .trim_start_matches('\\')
                            .replace('\\', "::")
                    })
                    .filter(|s| !s.is_empty());
                if let Some(name) = ns_name {
                    let ns_id = builder.add_symbol(
                        child,
                        owner_id,
                        SymbolKind::Module,
                        name.clone(),
                        name,
                        in_test,
                    );
                    if let Some(body) = child.child_by_field_name("body") {
                        visit_items(builder, body, &ns_id, scope_prefix, owner_type, in_test);
                    }
                } else if let Some(body) = child.child_by_field_name("body") {
                    visit_items(builder, body, owner_id, scope_prefix, owner_type, in_test);
                }
            }
            "class_declaration" => {
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let (bases, ifaces) = collect_php_clauses(child, builder.source);
                let is_test = in_test
                    || name.ends_with("Test")
                    || bases.iter().any(|b| b.ends_with("TestCase"));
                let qualified = qualify(scope_prefix, &name);
                let class_id = builder.add_symbol(
                    child,
                    owner_id,
                    SymbolKind::Class,
                    name.clone(),
                    qualified.clone(),
                    is_test,
                );
                for base in bases {
                    builder.add_plain_ref(&class_id, "extends", base);
                }
                for iface in ifaces {
                    builder.add_plain_ref(&class_id, "implements", iface);
                }
                if let Some(body) = child.child_by_field_name("body") {
                    visit_items(
                        builder,
                        body,
                        &class_id,
                        Some(&qualified),
                        Some(&name),
                        is_test,
                    );
                }
            }
            "interface_declaration" => {
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let (bases, _) = collect_php_clauses(child, builder.source);
                let qualified = qualify(scope_prefix, &name);
                let iface_id = builder.add_symbol(
                    child,
                    owner_id,
                    SymbolKind::Interface,
                    name.clone(),
                    qualified.clone(),
                    in_test,
                );
                for base in bases {
                    builder.add_plain_ref(&iface_id, "extends", base);
                }
                if let Some(body) = child.child_by_field_name("body") {
                    visit_items(
                        builder,
                        body,
                        &iface_id,
                        Some(&qualified),
                        Some(&name),
                        in_test,
                    );
                }
            }
            "trait_declaration" => {
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let qualified = qualify(scope_prefix, &name);
                let trait_id = builder.add_symbol(
                    child,
                    owner_id,
                    SymbolKind::Trait,
                    name.clone(),
                    qualified.clone(),
                    in_test,
                );
                if let Some(body) = child.child_by_field_name("body") {
                    visit_items(
                        builder,
                        body,
                        &trait_id,
                        Some(&qualified),
                        Some(&name),
                        in_test,
                    );
                }
            }
            "enum_declaration" => {
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let (_, ifaces) = collect_php_clauses(child, builder.source);
                let qualified = qualify(scope_prefix, &name);
                let enum_id = builder.add_symbol(
                    child,
                    owner_id,
                    SymbolKind::Enum,
                    name.clone(),
                    qualified.clone(),
                    in_test,
                );
                for iface in ifaces {
                    builder.add_plain_ref(&enum_id, "implements", iface);
                }
                if let Some(body) = child.child_by_field_name("body") {
                    visit_items(
                        builder,
                        body,
                        &enum_id,
                        Some(&qualified),
                        Some(&name),
                        in_test,
                    );
                }
            }
            "function_definition" => {
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let is_test = in_test
                    || has_php_test_marker(child, builder.source)
                    || name.starts_with("test");
                let qualified = qualify(scope_prefix, &name);
                let sym_id = builder.add_symbol(
                    child,
                    owner_id,
                    SymbolKind::Function,
                    name,
                    qualified,
                    is_test,
                );
                scan_callable(builder, child, &sym_id, owner_type);
            }
            "method_declaration" => {
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let is_test = in_test
                    || has_php_test_marker(child, builder.source)
                    || name.starts_with("test");
                let qualified = qualify(scope_prefix, &name);
                let sym_id = builder.add_symbol(
                    child,
                    owner_id,
                    SymbolKind::Method,
                    name,
                    qualified,
                    is_test,
                );
                scan_callable(builder, child, &sym_id, owner_type);
            }
            "const_declaration" => {
                let mut c_cursor = child.walk();
                for elem in child.named_children(&mut c_cursor) {
                    if elem.kind() == "const_element" {
                        if let Some(name_node) = elem.named_child(0) {
                            let name = normalize_inline(node_text(name_node, builder.source));
                            if !name.is_empty() {
                                let qualified = qualify(scope_prefix, &name);
                                builder.add_symbol(
                                    elem,
                                    owner_id,
                                    SymbolKind::Const,
                                    name,
                                    qualified,
                                    in_test,
                                );
                            }
                        }
                    }
                }
            }
            "namespace_use_declaration" => {
                let mut u_cursor = child.walk();
                for clause in child.named_children(&mut u_cursor) {
                    if clause.kind() == "namespace_use_clause" {
                        let raw = clause
                            .named_child(0)
                            .map(|n| node_text(n, builder.source))
                            .unwrap_or("");
                        let cleaned = normalize_inline(raw)
                            .trim_start_matches('\\')
                            .replace('\\', "::");
                        builder.add_plain_ref(owner_id, "imports", cleaned);
                    }
                }
            }
            _ => {}
        }
    }
}

fn collect_php_clauses(node: Node<'_>, source: &str) -> (Vec<String>, Vec<String>) {
    let mut bases = Vec::new();
    let mut ifaces = Vec::new();
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "base_clause" => {
                let mut b_cursor = child.walk();
                for item in child.named_children(&mut b_cursor) {
                    let target = clean_simple_type(node_text(item, source));
                    if !target.is_empty() {
                        bases.push(target);
                    }
                }
            }
            "class_interface_clause" => {
                let mut i_cursor = child.walk();
                for item in child.named_children(&mut i_cursor) {
                    let target = clean_simple_type(node_text(item, source));
                    if !target.is_empty() {
                        ifaces.push(target);
                    }
                }
            }
            _ => {}
        }
    }
    (bases, ifaces)
}

fn has_php_test_marker(node: Node<'_>, source: &str) -> bool {
    if let Some(attrs) = node.child_by_field_name("attributes") {
        let text = normalize_inline(node_text(attrs, source));
        if text.contains("Test") {
            return true;
        }
    }
    let mut prev = node.prev_sibling();
    while let Some(sib) = prev {
        if sib.kind() == "comment" {
            let text = node_text(sib, source);
            if text.contains("@test") {
                return true;
            }
            prev = sib.prev_sibling();
        } else {
            break;
        }
    }
    false
}

fn scan_callable(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    caller_id: &str,
    owner_type: Option<&str>,
) {
    let Some(body) = node.child_by_field_name("body") else {
        return;
    };
    let mut var_types = BTreeMap::new();
    if let Some(params) = node.child_by_field_name("parameters") {
        collect_param_types(params, builder.source, &mut var_types);
    }
    collect_assign_types(body, builder.source, &mut var_types);
    collect_calls(builder, body, caller_id, owner_type, &var_types);
}

fn collect_param_types(params: Node<'_>, source: &str, out: &mut BTreeMap<String, String>) {
    let mut cursor = params.walk();
    for child in params.named_children(&mut cursor) {
        if child.kind() != "simple_parameter" {
            continue;
        }
        let (Some(name_node), Some(ty_node)) = (
            child.child_by_field_name("name"),
            child.child_by_field_name("type"),
        ) else {
            continue;
        };
        let var = normalize_inline(node_text(name_node, source))
            .trim_start_matches('$')
            .to_owned();
        let ty = clean_simple_type(node_text(ty_node, source));
        if is_ident(&var) && starts_uppercase(&ty) {
            out.insert(var, ty);
        }
    }
}

fn collect_assign_types(node: Node<'_>, source: &str, out: &mut BTreeMap<String, String>) {
    if node.kind() == "assignment_expression" {
        if let (Some(left), Some(right)) = (
            node.child_by_field_name("left"),
            node.child_by_field_name("right"),
        ) {
            if right.kind() == "object_creation_expression" {
                let var = normalize_inline(node_text(left, source))
                    .trim_start_matches('$')
                    .to_owned();
                if is_ident(&var) {
                    if let Some(ty_node) = right.named_child(0) {
                        let ty = clean_simple_type(node_text(ty_node, source));
                        if starts_uppercase(&ty) {
                            out.insert(var, ty);
                        }
                    }
                }
            }
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_assign_types(child, source, out);
    }
}

fn collect_calls(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    caller_id: &str,
    owner_type: Option<&str>,
    var_types: &BTreeMap<String, String>,
) {
    match node.kind() {
        "function_call_expression" => {
            if let Some(func) = node.child_by_field_name("function") {
                let raw = normalize_inline(node_text(func, builder.source))
                    .trim_start_matches('\\')
                    .replace('\\', "::");
                if !raw.is_empty() {
                    builder.add_ref(
                        caller_id,
                        "calls",
                        SymbolRefTarget {
                            name: raw,
                            is_self_call: false,
                            is_method_call: false,
                            receiver_type_hint: None,
                            owner_type: owner_type.map(str::to_owned),
                        },
                    );
                }
            }
        }
        "member_call_expression" | "nullsafe_member_call_expression" => {
            if let (Some(obj), Some(name_node)) = (
                node.child_by_field_name("object"),
                node.child_by_field_name("name"),
            ) {
                let obj_text = normalize_inline(node_text(obj, builder.source));
                let method = normalize_inline(node_text(name_node, builder.source));
                if !method.is_empty() {
                    let target = if obj_text == "$this" {
                        SymbolRefTarget {
                            name: method,
                            is_self_call: true,
                            is_method_call: true,
                            receiver_type_hint: owner_type.map(str::to_owned),
                            owner_type: owner_type.map(str::to_owned),
                        }
                    } else {
                        let var_name = obj_text.trim_start_matches('$');
                        let hint = var_types.get(var_name).cloned();
                        SymbolRefTarget {
                            name: method,
                            is_self_call: false,
                            is_method_call: true,
                            receiver_type_hint: hint,
                            owner_type: owner_type.map(str::to_owned),
                        }
                    };
                    builder.add_ref(caller_id, "calls", target);
                }
            }
        }
        "scoped_call_expression" => {
            if let (Some(scope), Some(name_node)) = (
                node.child_by_field_name("scope"),
                node.child_by_field_name("name"),
            ) {
                let scope_text = normalize_inline(node_text(scope, builder.source));
                let method = normalize_inline(node_text(name_node, builder.source));
                if !method.is_empty() {
                    let target = if scope_text == "self" || scope_text == "static" {
                        SymbolRefTarget {
                            name: method,
                            is_self_call: true,
                            is_method_call: true,
                            receiver_type_hint: owner_type.map(str::to_owned),
                            owner_type: owner_type.map(str::to_owned),
                        }
                    } else {
                        let ty = clean_simple_type(&scope_text);
                        SymbolRefTarget {
                            name: format!("{ty}::{method}"),
                            is_self_call: false,
                            is_method_call: true,
                            receiver_type_hint: starts_uppercase(&ty).then_some(ty),
                            owner_type: owner_type.map(str::to_owned),
                        }
                    };
                    builder.add_ref(caller_id, "calls", target);
                }
            }
        }
        _ => {}
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_calls(builder, child, caller_id, owner_type, var_types);
    }
}

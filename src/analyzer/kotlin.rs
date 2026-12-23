//! Tree-sitter based Kotlin analyzer.

use crate::analyzer::common::{
    clean_simple_type, is_ident, node_name, node_text, normalize_inline, parse_tree, qualify,
    require_no_syntax_errors, starts_uppercase, FileBuilder,
};
use crate::analyzer::LanguageAnalyzer;
use crate::error::Result;
use crate::model::{ExtractedFile, SymbolKind, SymbolRefTarget};
use std::collections::BTreeMap;
use tree_sitter::Node;

/// Extracts Kotlin (`.kt`, `.kts`) classes, interfaces, objects, functions, methods, and imports.
#[derive(Clone, Debug, Default)]
pub struct KotlinAnalyzer;

impl KotlinAnalyzer {
    /// Creates a new Kotlin analyzer.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl LanguageAnalyzer for KotlinAnalyzer {
    fn language_id(&self) -> &'static str {
        "kotlin"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["kt", "kts"]
    }

    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        let lang = tree_sitter_kotlin_ng::LANGUAGE.into();
        let tree = parse_tree(&lang, rel_path, source)?;
        let root = tree.root_node();
        require_no_syntax_errors(root, rel_path, source)?;

        let mut builder = FileBuilder::new(rel_path, "kotlin", source);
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
        if child.kind() == "class_member_declaration" {
            visit_items(builder, child, owner_id, scope_prefix, owner_type, in_test);
            continue;
        }
        let item_test = in_test || has_test_annotation(child, builder.source);
        match child.kind() {
            "class_declaration" => {
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let kind = kotlin_class_kind(child, builder.source);
                let qualified = qualify(scope_prefix, &name);
                let class_id = builder.add_symbol(
                    child,
                    owner_id,
                    kind,
                    name.clone(),
                    qualified.clone(),
                    item_test,
                );
                record_delegation(builder, child, &class_id);
                if let Some(body) = find_child_kind(child, "class_body")
                    .or_else(|| find_child_kind(child, "enum_class_body"))
                {
                    visit_items(
                        builder,
                        body,
                        &class_id,
                        Some(&qualified),
                        Some(&name),
                        item_test,
                    );
                }
            }
            "object_declaration" => {
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let qualified = qualify(scope_prefix, &name);
                let obj_id = builder.add_symbol(
                    child,
                    owner_id,
                    SymbolKind::Class,
                    name.clone(),
                    qualified.clone(),
                    item_test,
                );
                record_delegation(builder, child, &obj_id);
                if let Some(body) = find_child_kind(child, "class_body") {
                    visit_items(
                        builder,
                        body,
                        &obj_id,
                        Some(&qualified),
                        Some(&name),
                        item_test,
                    );
                }
            }
            "companion_object" => {
                if let Some(body) = find_child_kind(child, "class_body") {
                    visit_items(builder, body, owner_id, scope_prefix, owner_type, item_test);
                }
            }
            "function_declaration" => {
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let kind = if scope_prefix.is_some() {
                    SymbolKind::Method
                } else {
                    SymbolKind::Function
                };
                let qualified = qualify(scope_prefix, &name);
                let sym_id = builder.add_symbol(child, owner_id, kind, name, qualified, item_test);
                scan_callable(builder, child, &sym_id, owner_type);
            }
            "type_alias" => {
                if let Some(name) = find_child_kind(child, "identifier")
                    .map(|n| normalize_inline(node_text(n, builder.source)))
                    .filter(|s| !s.is_empty())
                {
                    let qualified = qualify(scope_prefix, &name);
                    builder.add_symbol(
                        child,
                        owner_id,
                        SymbolKind::TypeAlias,
                        name,
                        qualified,
                        item_test,
                    );
                }
            }
            "import" => {
                let raw = normalize_inline(node_text(child, builder.source));
                let stripped = raw.strip_prefix("import ").unwrap_or(&raw);
                let path = stripped.split(" as ").next().unwrap_or(stripped).trim();
                builder.add_plain_ref(owner_id, "imports", path.replace('.', "::"));
            }
            _ => {}
        }
    }
}

fn kotlin_class_kind(node: Node<'_>, source: &str) -> SymbolKind {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if !child.is_named() && node_text(child, source) == "interface" {
            return SymbolKind::Interface;
        }
        if child.kind() == "modifiers" {
            let text = normalize_inline(node_text(child, source));
            if text.split_whitespace().any(|tok| tok == "enum") {
                return SymbolKind::Enum;
            }
        }
    }
    SymbolKind::Class
}

fn has_test_annotation(node: Node<'_>, source: &str) -> bool {
    let Some(mods) = find_child_kind(node, "modifiers") else {
        return false;
    };
    let mut cursor = mods.walk();
    for child in mods.named_children(&mut cursor) {
        if child.kind() == "annotation" {
            let text = normalize_inline(node_text(child, source));
            if text == "@Test" || text.ends_with(".Test") || text.starts_with("@Test(") {
                return true;
            }
        }
    }
    false
}

fn record_delegation(builder: &mut FileBuilder<'_>, node: Node<'_>, owner_id: &str) {
    let Some(list) = find_child_kind(node, "delegation_specifiers") else {
        return;
    };
    let mut cursor = list.walk();
    for spec in list.named_children(&mut cursor) {
        if spec.kind() != "delegation_specifier" {
            continue;
        }
        if let Some(ctor) = find_child_kind(spec, "constructor_invocation") {
            let ty_node = find_child_kind(ctor, "user_type").or_else(|| ctor.named_child(0));
            if let Some(n) = ty_node {
                let target = clean_simple_type(node_text(n, builder.source));
                builder.add_plain_ref(owner_id, "extends", target);
            }
        } else if let Some(ty_node) =
            find_child_kind(spec, "user_type").or_else(|| spec.named_child(0))
        {
            let target = clean_simple_type(node_text(ty_node, builder.source));
            builder.add_plain_ref(owner_id, "implements", target);
        }
    }
}

fn scan_callable(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    caller_id: &str,
    owner_type: Option<&str>,
) {
    let Some(body) = find_child_kind(node, "function_body") else {
        return;
    };
    let mut var_types = BTreeMap::new();
    if let Some(params) = find_child_kind(node, "function_value_parameters") {
        collect_param_types(params, builder.source, &mut var_types);
    }
    collect_prop_types(body, builder.source, &mut var_types);
    collect_calls(builder, body, caller_id, owner_type, &var_types);
}

fn collect_param_types(params: Node<'_>, source: &str, out: &mut BTreeMap<String, String>) {
    let mut cursor = params.walk();
    for child in params.named_children(&mut cursor) {
        if child.kind() != "parameter" {
            continue;
        }
        let Some(name_node) = find_child_kind(child, "identifier") else {
            continue;
        };
        let Some(type_node) =
            find_child_kind(child, "user_type").or_else(|| find_child_kind(child, "nullable_type"))
        else {
            continue;
        };
        let var = normalize_inline(node_text(name_node, source));
        let ty = clean_simple_type(node_text(type_node, source));
        if is_ident(&var) && starts_uppercase(&ty) {
            out.insert(var, ty);
        }
    }
}

fn collect_prop_types(node: Node<'_>, source: &str, out: &mut BTreeMap<String, String>) {
    if node.kind() == "property_declaration" {
        if let Some(decl) = find_child_kind(node, "variable_declaration") {
            if let Some(name_node) = find_child_kind(decl, "identifier") {
                let var = normalize_inline(node_text(name_node, source));
                if is_ident(&var) {
                    if let Some(type_node) = find_child_kind(decl, "user_type")
                        .or_else(|| find_child_kind(decl, "nullable_type"))
                    {
                        let ty = clean_simple_type(node_text(type_node, source));
                        if starts_uppercase(&ty) {
                            out.insert(var, ty);
                        }
                    } else if let Some(call) = find_child_kind(node, "call_expression") {
                        if let Some(first) = call.named_child(0) {
                            let ty = clean_simple_type(node_text(first, source));
                            if is_ident(&ty) && starts_uppercase(&ty) {
                                out.insert(var, ty);
                            }
                        }
                    }
                }
            }
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_prop_types(child, source, out);
    }
}

fn collect_calls(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    caller_id: &str,
    owner_type: Option<&str>,
    var_types: &BTreeMap<String, String>,
) {
    if node.kind() == "call_expression" {
        if let Some(func) = node.named_child(0) {
            if let Some(target) = extract_callee(func, builder.source, owner_type, var_types) {
                builder.add_ref(caller_id, "calls", target);
            }
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_calls(builder, child, caller_id, owner_type, var_types);
    }
}

fn extract_callee(
    func: Node<'_>,
    source: &str,
    owner_type: Option<&str>,
    var_types: &BTreeMap<String, String>,
) -> Option<SymbolRefTarget> {
    match func.kind() {
        "identifier" => {
            let name = normalize_inline(node_text(func, source));
            (!name.is_empty()).then(|| SymbolRefTarget {
                name,
                is_self_call: false,
                is_method_call: false,
                receiver_type_hint: None,
                owner_type: owner_type.map(str::to_owned),
            })
        }
        "navigation_expression" => {
            let recv_node = func.named_child(0)?;
            let member_node = func.named_child(1)?;
            let recv = normalize_inline(node_text(recv_node, source));
            let member = normalize_inline(node_text(member_node, source))
                .trim_start_matches('.')
                .to_owned();
            if member.is_empty() {
                return None;
            }
            if recv == "this" {
                return Some(SymbolRefTarget {
                    name: member,
                    is_self_call: true,
                    is_method_call: true,
                    receiver_type_hint: owner_type.map(str::to_owned),
                    owner_type: owner_type.map(str::to_owned),
                });
            }
            if let Some(hint) = var_types.get(&recv) {
                return Some(SymbolRefTarget {
                    name: member,
                    is_self_call: false,
                    is_method_call: true,
                    receiver_type_hint: Some(hint.clone()),
                    owner_type: owner_type.map(str::to_owned),
                });
            }
            if starts_uppercase(&recv) && is_ident(&recv) {
                return Some(SymbolRefTarget {
                    name: format!("{recv}::{member}"),
                    is_self_call: false,
                    is_method_call: true,
                    receiver_type_hint: Some(recv),
                    owner_type: owner_type.map(str::to_owned),
                });
            }
            Some(SymbolRefTarget {
                name: member,
                is_self_call: false,
                is_method_call: true,
                receiver_type_hint: None,
                owner_type: owner_type.map(str::to_owned),
            })
        }
        _ => None,
    }
}

fn find_child_kind<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    let mut cursor = node.walk();
    let result = node
        .named_children(&mut cursor)
        .find(|child| child.kind() == kind);
    result
}

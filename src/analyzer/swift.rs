//! Tree-sitter based Swift analyzer.

use crate::analyzer::common::{
    clean_simple_type, is_ident, node_name, node_text, normalize_inline, parse_tree, qualify,
    require_no_syntax_errors, starts_uppercase, FileBuilder,
};
use crate::analyzer::LanguageAnalyzer;
use crate::error::Result;
use crate::model::{ExtractedFile, SymbolKind, SymbolRefTarget};
use std::collections::BTreeMap;
use tree_sitter::Node;

/// Extracts Swift (`.swift`) classes, structs, enums, protocols, extensions, functions, and imports.
#[derive(Clone, Debug, Default)]
pub struct SwiftAnalyzer;

impl SwiftAnalyzer {
    /// Creates a new Swift analyzer.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl LanguageAnalyzer for SwiftAnalyzer {
    fn language_id(&self) -> &'static str {
        "swift"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["swift"]
    }

    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        let lang = tree_sitter_swift::LANGUAGE.into();
        let tree = parse_tree(&lang, rel_path, source)?;
        let root = tree.root_node();
        require_no_syntax_errors(root, rel_path, source)?;

        let mut builder = FileBuilder::new(rel_path, "swift", source);
        let file_id = builder.file_id.clone();
        let file_is_test = builder.file_is_test;
        visit_items(
            &mut builder,
            root,
            &file_id,
            None,
            None,
            file_is_test,
            false,
        );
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
    in_xctest: bool,
) {
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor) {
        let attr_test = has_swift_test_attr(child, builder.source);
        match child.kind() {
            "class_declaration" => {
                let decl_kind = child
                    .child_by_field_name("declaration_kind")
                    .map(|n| normalize_inline(node_text(n, builder.source)))
                    .unwrap_or_else(|| "class".to_owned());
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let bases = collect_inheritance(child, builder.source);
                let is_xctest = in_xctest || bases.iter().any(|b| b == "XCTestCase");
                let is_test = in_test || attr_test || is_xctest;

                if decl_kind == "extension" {
                    let ext_type = clean_simple_type(&name);
                    for base in bases {
                        builder.add_plain_ref(owner_id, "implements", base);
                    }
                    if let Some(body) = child.child_by_field_name("body") {
                        visit_items(
                            builder,
                            body,
                            owner_id,
                            Some(&ext_type),
                            Some(&ext_type),
                            is_test,
                            is_xctest,
                        );
                    }
                    continue;
                }

                let kind = match decl_kind.as_str() {
                    "struct" => SymbolKind::Struct,
                    "enum" => SymbolKind::Enum,
                    _ => SymbolKind::Class,
                };
                let qualified = qualify(scope_prefix, &name);
                let type_id = builder.add_symbol(
                    child,
                    owner_id,
                    kind,
                    name.clone(),
                    qualified.clone(),
                    is_test,
                );
                // Swift class inheritance uses a unified `: SuperOrProtocol` list,
                // so classes emit `extends` (matches classes and interfaces) while
                // structs/enums emit `implements`.
                let rel_type = if kind == SymbolKind::Class {
                    "extends"
                } else {
                    "implements"
                };
                for base in bases {
                    builder.add_plain_ref(&type_id, rel_type, base);
                }
                if let Some(body) = child.child_by_field_name("body") {
                    visit_items(
                        builder,
                        body,
                        &type_id,
                        Some(&qualified),
                        Some(&name),
                        is_test,
                        is_xctest,
                    );
                }
            }
            "protocol_declaration" => {
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let qualified = qualify(scope_prefix, &name);
                let proto_id = builder.add_symbol(
                    child,
                    owner_id,
                    SymbolKind::Interface,
                    name.clone(),
                    qualified.clone(),
                    in_test || attr_test,
                );
                for base in collect_inheritance(child, builder.source) {
                    builder.add_plain_ref(&proto_id, "extends", base);
                }
                if let Some(body) = child.child_by_field_name("body") {
                    visit_items(
                        builder,
                        body,
                        &proto_id,
                        Some(&qualified),
                        Some(&name),
                        in_test || attr_test,
                        false,
                    );
                }
            }
            "function_declaration" | "protocol_function_declaration" => {
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let kind = if scope_prefix.is_some() {
                    SymbolKind::Method
                } else {
                    SymbolKind::Function
                };
                let is_test = in_test || attr_test || (in_xctest && name.starts_with("test"));
                let qualified = qualify(scope_prefix, &name);
                let sym_id = builder.add_symbol(child, owner_id, kind, name, qualified, is_test);
                if child.kind() == "function_declaration" {
                    scan_callable(builder, child, &sym_id, owner_type);
                }
            }
            "typealias_declaration" => {
                if let Some(name) = node_name(child, builder.source) {
                    let qualified = qualify(scope_prefix, &name);
                    builder.add_symbol(
                        child,
                        owner_id,
                        SymbolKind::TypeAlias,
                        name,
                        qualified,
                        in_test || attr_test,
                    );
                }
            }
            "import_declaration" => {
                let mut i_cursor = child.walk();
                for item in child.named_children(&mut i_cursor) {
                    if item.kind() == "identifier" {
                        let cleaned = normalize_inline(node_text(item, builder.source));
                        builder.add_plain_ref(owner_id, "imports", cleaned.replace('.', "::"));
                    }
                }
            }
            _ => {}
        }
    }
}

fn has_swift_test_attr(node: Node<'_>, source: &str) -> bool {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() == "modifiers" {
            let mut m_cursor = child.walk();
            for m in child.named_children(&mut m_cursor) {
                if m.kind() == "attribute" {
                    let text = normalize_inline(node_text(m, source));
                    if text == "@Test" || text.starts_with("@Test(") {
                        return true;
                    }
                }
            }
        } else if child.kind() == "attribute" {
            let text = normalize_inline(node_text(child, source));
            if text == "@Test" || text.starts_with("@Test(") {
                return true;
            }
        }
    }
    false
}

fn collect_inheritance(node: Node<'_>, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() == "inheritance_specifier" {
            if let Some(from) = child.child_by_field_name("inherits_from") {
                let cleaned = clean_simple_type(node_text(from, source));
                if !cleaned.is_empty() {
                    out.push(cleaned);
                }
            }
        }
    }
    out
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
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() == "parameter" {
            let (Some(name_node), Some(type_node)) = (
                child.child_by_field_name("name"),
                child.child_by_field_name("type"),
            ) else {
                continue;
            };
            let var = normalize_inline(node_text(name_node, builder.source));
            let ty = clean_simple_type(node_text(type_node, builder.source));
            if is_ident(&var) && starts_uppercase(&ty) {
                var_types.insert(var, ty);
            }
        }
    }
    collect_prop_types(body, builder.source, &mut var_types);
    collect_calls(builder, body, caller_id, owner_type, &var_types);
}

fn collect_prop_types(node: Node<'_>, source: &str, out: &mut BTreeMap<String, String>) {
    if node.kind() == "property_declaration" {
        if let Some(name_node) = node.child_by_field_name("name") {
            let var = normalize_inline(node_text(name_node, source));
            if is_ident(&var) {
                let mut found_ty = None;
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if child.kind() == "type_annotation" {
                        let ty = clean_simple_type(node_text(child, source));
                        if starts_uppercase(&ty) {
                            found_ty = Some(ty);
                            break;
                        }
                    }
                }
                if found_ty.is_none() {
                    if let Some(val) = node.child_by_field_name("value") {
                        if val.kind() == "call_expression" {
                            if let Some(first) = val.named_child(0) {
                                let ty = clean_simple_type(node_text(first, source));
                                if is_ident(&ty) && starts_uppercase(&ty) {
                                    found_ty = Some(ty);
                                }
                            }
                        }
                    }
                }
                if let Some(ty) = found_ty {
                    out.insert(var, ty);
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
        "simple_identifier" => {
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
            let target_node = func.child_by_field_name("target")?;
            let suffix_node = func.child_by_field_name("suffix")?;
            let target_text = normalize_inline(node_text(target_node, source));
            let member = normalize_inline(node_text(suffix_node, source))
                .trim_start_matches('.')
                .to_owned();
            if member.is_empty() {
                return None;
            }
            if target_text == "self" || target_text == "Self" {
                return Some(SymbolRefTarget {
                    name: member,
                    is_self_call: true,
                    is_method_call: true,
                    receiver_type_hint: owner_type.map(str::to_owned),
                    owner_type: owner_type.map(str::to_owned),
                });
            }
            if let Some(hint) = var_types.get(&target_text) {
                return Some(SymbolRefTarget {
                    name: member,
                    is_self_call: false,
                    is_method_call: true,
                    receiver_type_hint: Some(hint.clone()),
                    owner_type: owner_type.map(str::to_owned),
                });
            }
            if starts_uppercase(&target_text) && is_ident(&target_text) {
                return Some(SymbolRefTarget {
                    name: format!("{target_text}::{member}"),
                    is_self_call: false,
                    is_method_call: true,
                    receiver_type_hint: Some(target_text),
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

//! Tree-sitter based Java analyzer.

use crate::analyzer::common::{
    clean_simple_type, is_ident, node_name, node_text, normalize_inline, parse_tree, qualify,
    require_no_syntax_errors, starts_uppercase, FileBuilder,
};
use crate::analyzer::LanguageAnalyzer;
use crate::error::Result;
use crate::model::{ExtractedFile, SymbolKind, SymbolRefTarget};
use std::collections::BTreeMap;
use tree_sitter::Node;

/// Extracts Java (`.java`) classes, interfaces, enums, records, methods, constructors, and imports.
#[derive(Clone, Debug, Default)]
pub struct JavaAnalyzer;

impl JavaAnalyzer {
    /// Creates a new Java analyzer.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl LanguageAnalyzer for JavaAnalyzer {
    fn language_id(&self) -> &'static str {
        "java"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["java"]
    }

    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        let lang = tree_sitter_java::LANGUAGE.into();
        let tree = parse_tree(&lang, rel_path, source)?;
        let root = tree.root_node();
        require_no_syntax_errors(root, rel_path, source)?;

        let mut builder = FileBuilder::new(rel_path, "java", source);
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
    let mut class_fields = BTreeMap::new();
    if parent.kind() == "class_body" || parent.kind() == "enum_body_declarations" {
        collect_field_types(parent, builder.source, &mut class_fields);
    }
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor) {
        let item_test = in_test || has_junit_annotation(child, builder.source);
        match child.kind() {
            "class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "record_declaration"
            | "annotation_type_declaration" => {
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let kind = match child.kind() {
                    "interface_declaration" | "annotation_type_declaration" => {
                        SymbolKind::Interface
                    }
                    "enum_declaration" => SymbolKind::Enum,
                    "record_declaration" => SymbolKind::Struct,
                    _ => SymbolKind::Class,
                };
                let qualified = qualify(scope_prefix, &name);
                let sym_id = builder.add_symbol(
                    child,
                    owner_id,
                    kind,
                    name.clone(),
                    qualified.clone(),
                    item_test,
                );
                record_inheritance(builder, child, &sym_id);
                if let Some(body) = child.child_by_field_name("body") {
                    visit_items(
                        builder,
                        body,
                        &sym_id,
                        Some(&qualified),
                        Some(&name),
                        item_test,
                    );
                }
            }
            "method_declaration" | "constructor_declaration" => {
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let qualified = qualify(scope_prefix, &name);
                let sym_id = builder.add_symbol(
                    child,
                    owner_id,
                    SymbolKind::Method,
                    name,
                    qualified,
                    item_test,
                );
                scan_callable(builder, child, &sym_id, owner_type, &class_fields);
            }
            "import_declaration" => {
                let raw = normalize_inline(node_text(child, builder.source));
                let path = raw
                    .strip_prefix("import static ")
                    .or_else(|| raw.strip_prefix("import "))
                    .unwrap_or(&raw)
                    .trim_end_matches(';')
                    .trim();
                if !path.is_empty() {
                    builder.add_plain_ref(owner_id, "imports", path.replace('.', "::"));
                }
            }
            "enum_body_declarations" => {
                visit_items(builder, child, owner_id, scope_prefix, owner_type, in_test);
            }
            _ => {}
        }
    }
}

fn has_junit_annotation(node: Node<'_>, source: &str) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() != "modifiers" {
            continue;
        }
        let mut mc = child.walk();
        for ann in child.named_children(&mut mc) {
            if ann.kind() == "marker_annotation" || ann.kind() == "annotation" {
                let text = normalize_inline(node_text(ann, source));
                if text == "@Test"
                    || text.starts_with("@Test(")
                    || text == "@ParameterizedTest"
                    || text.starts_with("@ParameterizedTest(")
                    || text == "@RepeatedTest"
                    || text.starts_with("@RepeatedTest(")
                {
                    return true;
                }
            }
        }
    }
    false
}

fn record_inheritance(builder: &mut FileBuilder<'_>, node: Node<'_>, owner_id: &str) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        let rel = match child.kind() {
            "superclass" => "extends",
            "super_interfaces" | "extends_interfaces" => "implements",
            _ => continue,
        };
        let mut tc = child.walk();
        for sub in child.named_children(&mut tc) {
            if sub.kind() == "type_list" {
                let mut lc = sub.walk();
                for ty in sub.named_children(&mut lc) {
                    let name = clean_simple_type(node_text(ty, builder.source));
                    if !name.is_empty() {
                        builder.add_plain_ref(owner_id, rel, name);
                    }
                }
            } else {
                let name = clean_simple_type(node_text(sub, builder.source));
                if !name.is_empty() {
                    builder.add_plain_ref(owner_id, rel, name);
                }
            }
        }
    }
}

fn collect_field_types(body: Node<'_>, source: &str, out: &mut BTreeMap<String, String>) {
    let mut cursor = body.walk();
    for child in body.named_children(&mut cursor) {
        if child.kind() != "field_declaration" {
            continue;
        }
        let Some(ty_node) = child.child_by_field_name("type") else {
            continue;
        };
        let ty = clean_simple_type(node_text(ty_node, source));
        if !starts_uppercase(&ty) {
            continue;
        }
        let mut dc = child.walk();
        for sub in child.named_children(&mut dc) {
            if sub.kind() == "variable_declarator" {
                if let Some(name_node) = sub.child_by_field_name("name") {
                    let var = normalize_inline(node_text(name_node, source));
                    if is_ident(&var) {
                        out.insert(var, ty.clone());
                    }
                }
            }
        }
    }
}

fn scan_callable(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    caller_id: &str,
    owner_type: Option<&str>,
    class_fields: &BTreeMap<String, String>,
) {
    let Some(body) = node.child_by_field_name("body") else {
        return;
    };
    let mut var_types = class_fields.clone();
    if let Some(params) = node.child_by_field_name("parameters") {
        let mut pc = params.walk();
        for param in params.named_children(&mut pc) {
            if let (Some(ty_n), Some(name_n)) = (
                param.child_by_field_name("type"),
                param.child_by_field_name("name"),
            ) {
                let ty = clean_simple_type(node_text(ty_n, builder.source));
                let var = normalize_inline(node_text(name_n, builder.source));
                if is_ident(&var) && starts_uppercase(&ty) {
                    var_types.insert(var, ty);
                }
            }
        }
    }
    collect_local_types(body, builder.source, &mut var_types);
    collect_calls(builder, body, caller_id, owner_type, &var_types);
}

fn collect_local_types(node: Node<'_>, source: &str, out: &mut BTreeMap<String, String>) {
    if node.kind() == "local_variable_declaration" {
        if let Some(ty_node) = node.child_by_field_name("type") {
            let ty = clean_simple_type(node_text(ty_node, source));
            if starts_uppercase(&ty) {
                let mut dc = node.walk();
                for sub in node.named_children(&mut dc) {
                    if sub.kind() == "variable_declarator" {
                        if let Some(name_n) = sub.child_by_field_name("name") {
                            let var = normalize_inline(node_text(name_n, source));
                            if is_ident(&var) {
                                out.insert(var, ty.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_local_types(child, source, out);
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
        "method_invocation" => {
            if let Some(name_n) = node.child_by_field_name("name") {
                let member = normalize_inline(node_text(name_n, builder.source));
                if !member.is_empty() {
                    let target = match node.child_by_field_name("object") {
                        None => SymbolRefTarget {
                            name: member,
                            is_self_call: owner_type.is_some(),
                            is_method_call: false,
                            receiver_type_hint: owner_type.map(str::to_owned),
                            owner_type: owner_type.map(str::to_owned),
                        },
                        Some(obj_n) => {
                            let recv = normalize_inline(node_text(obj_n, builder.source));
                            if recv == "this" || recv == "super" {
                                SymbolRefTarget {
                                    name: member,
                                    is_self_call: recv == "this",
                                    is_method_call: true,
                                    receiver_type_hint: owner_type.map(str::to_owned),
                                    owner_type: owner_type.map(str::to_owned),
                                }
                            } else if let Some(hint) = var_types.get(&recv) {
                                SymbolRefTarget {
                                    name: member,
                                    is_self_call: false,
                                    is_method_call: true,
                                    receiver_type_hint: Some(hint.clone()),
                                    owner_type: owner_type.map(str::to_owned),
                                }
                            } else if starts_uppercase(&recv) && is_ident(&recv) {
                                SymbolRefTarget {
                                    name: format!("{recv}::{member}"),
                                    is_self_call: false,
                                    is_method_call: true,
                                    receiver_type_hint: Some(recv),
                                    owner_type: owner_type.map(str::to_owned),
                                }
                            } else {
                                SymbolRefTarget {
                                    name: member,
                                    is_self_call: false,
                                    is_method_call: true,
                                    receiver_type_hint: None,
                                    owner_type: owner_type.map(str::to_owned),
                                }
                            }
                        }
                    };
                    builder.add_ref(caller_id, "calls", target);
                }
            }
        }
        "object_creation_expression" => {
            if let Some(ty_n) = node.child_by_field_name("type") {
                let name = clean_simple_type(node_text(ty_n, builder.source));
                if !name.is_empty() {
                    builder.add_plain_ref(caller_id, "references", name.clone());
                    builder.add_ref(
                        caller_id,
                        "calls",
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
        }
        _ => {}
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_calls(builder, child, caller_id, owner_type, var_types);
    }
}

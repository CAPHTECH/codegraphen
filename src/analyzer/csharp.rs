//! Tree-sitter based C# analyzer (`.cs`).

use crate::analyzer::common::{
    clean_simple_type, is_ident, node_name, node_text, normalize_inline, parse_tree, qualify,
    require_no_syntax_errors, starts_uppercase, FileBuilder,
};
use crate::analyzer::LanguageAnalyzer;
use crate::error::Result;
use crate::model::{ExtractedFile, SymbolKind, SymbolRefTarget};
use std::collections::BTreeMap;
use tree_sitter::Node;

/// Extracts C# namespaces, classes, structs, interfaces, records, enums, methods, and usings.
#[derive(Clone, Debug, Default)]
pub struct CSharpAnalyzer;

impl CSharpAnalyzer {
    /// Creates a new C# analyzer.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl LanguageAnalyzer for CSharpAnalyzer {
    fn language_id(&self) -> &'static str {
        "csharp"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["cs"]
    }

    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        let lang = tree_sitter_c_sharp::LANGUAGE.into();
        let tree = parse_tree(&lang, rel_path, source)?;
        let root = tree.root_node();
        require_no_syntax_errors(root, rel_path, source)?;

        let mut builder = FileBuilder::new(rel_path, "csharp", source);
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
    if parent.kind() == "declaration_list" {
        collect_field_types(parent, builder.source, &mut class_fields);
    }
    let mut current_scope = scope_prefix.map(str::to_owned);
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor) {
        let item_test = in_test || has_cs_test_attr(child, builder.source);
        match child.kind() {
            "file_scoped_namespace_declaration" => {
                if let Some(name_n) = child.child_by_field_name("name") {
                    let ns = normalize_inline(node_text(name_n, builder.source)).replace('.', "::");
                    if !ns.is_empty() {
                        current_scope = Some(qualify(scope_prefix, &ns));
                    }
                }
                visit_items(
                    builder,
                    child,
                    owner_id,
                    current_scope.as_deref(),
                    owner_type,
                    in_test,
                );
            }
            "namespace_declaration" => {
                let next_scope = child
                    .child_by_field_name("name")
                    .map(|n| normalize_inline(node_text(n, builder.source)).replace('.', "::"))
                    .filter(|s| !s.is_empty())
                    .map(|ns| qualify(current_scope.as_deref(), &ns));
                if let Some(body) = child.child_by_field_name("body") {
                    visit_items(
                        builder,
                        body,
                        owner_id,
                        next_scope.as_deref().or(current_scope.as_deref()),
                        owner_type,
                        in_test,
                    );
                }
            }
            "class_declaration"
            | "struct_declaration"
            | "interface_declaration"
            | "record_declaration"
            | "enum_declaration" => {
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let kind = match child.kind() {
                    "interface_declaration" => SymbolKind::Interface,
                    "enum_declaration" => SymbolKind::Enum,
                    "struct_declaration" | "record_declaration" => SymbolKind::Struct,
                    _ => SymbolKind::Class,
                };
                let qualified = qualify(current_scope.as_deref(), &name);
                let sym_id = builder.add_symbol(
                    child,
                    owner_id,
                    kind,
                    name.clone(),
                    qualified.clone(),
                    item_test,
                );
                record_base_list(builder, child, &sym_id);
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
                let qualified = qualify(current_scope.as_deref(), &name);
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
            "using_directive" => {
                let raw = normalize_inline(node_text(child, builder.source));
                let path = raw
                    .strip_prefix("global using ")
                    .or_else(|| raw.strip_prefix("using static "))
                    .or_else(|| raw.strip_prefix("using "))
                    .unwrap_or(&raw)
                    .trim_end_matches(';')
                    .trim();
                if !path.is_empty() && !path.contains('=') {
                    builder.add_plain_ref(owner_id, "imports", path.replace('.', "::"));
                }
            }
            _ => {}
        }
    }
}

fn has_cs_test_attr(node: Node<'_>, source: &str) -> bool {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() != "attribute_list" {
            continue;
        }
        let text = normalize_inline(node_text(child, source));
        for marker in ["Fact", "Theory", "Test", "TestMethod"] {
            if text.contains(marker) {
                return true;
            }
        }
    }
    false
}

fn record_base_list(builder: &mut FileBuilder<'_>, node: Node<'_>, owner_id: &str) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() != "base_list" {
            continue;
        }
        let mut bc = child.walk();
        for sub in child.named_children(&mut bc) {
            let name = clean_simple_type(node_text(sub, builder.source));
            if !name.is_empty() {
                builder.add_plain_ref(owner_id, "implements", name);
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
        let mut dc = child.walk();
        for sub in child.named_children(&mut dc) {
            if sub.kind() == "variable_declaration" {
                insert_var_decl_types(sub, source, out);
            }
        }
    }
}

fn insert_var_decl_types(decl: Node<'_>, source: &str, out: &mut BTreeMap<String, String>) {
    let Some(ty_n) = decl.child_by_field_name("type") else {
        return;
    };
    let ty = clean_simple_type(node_text(ty_n, source));
    if !starts_uppercase(&ty) {
        return;
    }
    let mut dc = decl.walk();
    for sub in decl.named_children(&mut dc) {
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
    if node.kind() == "variable_declaration" {
        insert_var_decl_types(node, source, out);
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
        "invocation_expression" => {
            if let Some(func) = node.child_by_field_name("function") {
                if let Some(target) = extract_callee(func, builder.source, owner_type, var_types) {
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

fn extract_callee(
    func: Node<'_>,
    source: &str,
    owner_type: Option<&str>,
    var_types: &BTreeMap<String, String>,
) -> Option<SymbolRefTarget> {
    match func.kind() {
        "identifier" => {
            let name = normalize_inline(node_text(func, source));
            is_ident(&name).then(|| SymbolRefTarget {
                name,
                is_self_call: owner_type.is_some(),
                is_method_call: false,
                receiver_type_hint: owner_type.map(str::to_owned),
                owner_type: owner_type.map(str::to_owned),
            })
        }
        "member_access_expression" => {
            let expr_n = func.child_by_field_name("expression")?;
            let name_n = func.child_by_field_name("name")?;
            let recv = normalize_inline(node_text(expr_n, source));
            let member = normalize_inline(node_text(name_n, source));
            if member.is_empty() {
                return None;
            }
            if recv == "this" || recv == "base" {
                Some(SymbolRefTarget {
                    name: member,
                    is_self_call: recv == "this",
                    is_method_call: true,
                    receiver_type_hint: owner_type.map(str::to_owned),
                    owner_type: owner_type.map(str::to_owned),
                })
            } else if let Some(hint) = var_types.get(&recv) {
                Some(SymbolRefTarget {
                    name: member,
                    is_self_call: false,
                    is_method_call: true,
                    receiver_type_hint: Some(hint.clone()),
                    owner_type: owner_type.map(str::to_owned),
                })
            } else if starts_uppercase(&recv) && is_ident(&recv) {
                Some(SymbolRefTarget {
                    name: format!("{recv}::{member}"),
                    is_self_call: false,
                    is_method_call: true,
                    receiver_type_hint: Some(recv),
                    owner_type: owner_type.map(str::to_owned),
                })
            } else {
                Some(SymbolRefTarget {
                    name: member,
                    is_self_call: false,
                    is_method_call: true,
                    receiver_type_hint: None,
                    owner_type: owner_type.map(str::to_owned),
                })
            }
        }
        _ => None,
    }
}

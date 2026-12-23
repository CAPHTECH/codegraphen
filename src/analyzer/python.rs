//! Tree-sitter based Python analyzer.

use crate::analyzer::common::{
    clean_simple_type, is_ident, node_name, node_text, normalize_inline, parse_tree, qualify,
    require_no_syntax_errors, starts_uppercase, FileBuilder,
};
use crate::analyzer::LanguageAnalyzer;
use crate::error::Result;
use crate::model::{ExtractedFile, SymbolKind, SymbolRefTarget};
use std::collections::BTreeMap;
use tree_sitter::Node;

/// Extracts Python (`.py`) classes, functions, methods, imports, inheritance, and calls.
#[derive(Clone, Debug, Default)]
pub struct PythonAnalyzer;

impl PythonAnalyzer {
    /// Creates a new Python analyzer.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl LanguageAnalyzer for PythonAnalyzer {
    fn language_id(&self) -> &'static str {
        "python"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["py"]
    }

    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        let lang = tree_sitter_python::LANGUAGE.into();
        let tree = parse_tree(&lang, rel_path, source)?;
        let root = tree.root_node();
        require_no_syntax_errors(root, rel_path, source)?;

        let mut builder = FileBuilder::new(rel_path, "python", source);
        let file_id = builder.file_id.clone();
        let file_is_test = builder.file_is_test;
        visit_block(&mut builder, root, &file_id, None, None, file_is_test);
        Ok(builder.finish())
    }
}

fn visit_block(
    builder: &mut FileBuilder<'_>,
    parent: Node<'_>,
    owner_id: &str,
    scope_prefix: Option<&str>,
    owner_type: Option<&str>,
    in_test: bool,
) {
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor) {
        visit_stmt(
            builder,
            child,
            owner_id,
            scope_prefix,
            owner_type,
            in_test,
            false,
        );
    }
}

fn visit_stmt(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    owner_id: &str,
    scope_prefix: Option<&str>,
    owner_type: Option<&str>,
    in_test: bool,
    decorated_test: bool,
) {
    match node.kind() {
        "decorated_definition" => {
            let mut is_test = decorated_test;
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() == "decorator" {
                    let text = normalize_inline(node_text(child, builder.source));
                    if text.contains("pytest") || text.contains("unittest") {
                        is_test = true;
                    }
                }
            }
            if let Some(def) = node.child_by_field_name("definition") {
                visit_stmt(
                    builder,
                    def,
                    owner_id,
                    scope_prefix,
                    owner_type,
                    in_test,
                    is_test,
                );
            }
        }
        "function_definition" => {
            let Some(name) = node_name(node, builder.source) else {
                return;
            };
            let kind = if scope_prefix.is_some() {
                SymbolKind::Method
            } else {
                SymbolKind::Function
            };
            let is_test = in_test || decorated_test || name.starts_with("test_");
            let qualified = qualify(scope_prefix, &name);
            let sym_id = builder.add_symbol(node, owner_id, kind, name, qualified, is_test);
            scan_callable(builder, node, &sym_id, owner_type);
        }
        "class_definition" => {
            let Some(name) = node_name(node, builder.source) else {
                return;
            };
            let mut is_test = in_test || decorated_test || name.starts_with("Test");
            let mut bases = Vec::new();
            if let Some(superclasses) = node.child_by_field_name("superclasses") {
                let mut cursor = superclasses.walk();
                for arg in superclasses.named_children(&mut cursor) {
                    let base = clean_simple_type(node_text(arg, builder.source));
                    if !base.is_empty() && is_ident(&base) {
                        if base.ends_with("TestCase") {
                            is_test = true;
                        }
                        bases.push(base);
                    }
                }
            }
            let qualified = qualify(scope_prefix, &name);
            let class_id = builder.add_symbol(
                node,
                owner_id,
                SymbolKind::Class,
                name.clone(),
                qualified.clone(),
                is_test,
            );
            for base in bases {
                builder.add_plain_ref(&class_id, "extends", base);
            }
            if let Some(body) = node.child_by_field_name("body") {
                visit_block(
                    builder,
                    body,
                    &class_id,
                    Some(&qualified),
                    Some(&name),
                    is_test,
                );
            }
        }
        "import_statement" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                let raw = match child.kind() {
                    "aliased_import" => child
                        .child_by_field_name("name")
                        .map(|n| node_text(n, builder.source))
                        .unwrap_or(""),
                    "dotted_name" => node_text(child, builder.source),
                    _ => "",
                };
                let cleaned = normalize_inline(raw).replace('.', "::");
                builder.add_plain_ref(owner_id, "imports", cleaned);
            }
        }
        "import_from_statement" => {
            let module = node
                .child_by_field_name("module_name")
                .map(|m| normalize_inline(node_text(m, builder.source)).replace('.', "::"))
                .unwrap_or_default();
            if !module.is_empty() {
                builder.add_plain_ref(owner_id, "imports", module);
            }
        }
        _ => {}
    }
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
        match child.kind() {
            "typed_parameter" => {
                let var = child
                    .named_child(0)
                    .map(|n| normalize_inline(node_text(n, source)))
                    .unwrap_or_default();
                if let Some(ty_node) = child.child_by_field_name("type") {
                    let ty = clean_simple_type(node_text(ty_node, source));
                    if is_ident(&var) && starts_uppercase(&ty) {
                        out.insert(var, ty);
                    }
                }
            }
            "typed_default_parameter" => {
                let (Some(name_node), Some(ty_node)) = (
                    child.child_by_field_name("name"),
                    child.child_by_field_name("type"),
                ) else {
                    continue;
                };
                let var = normalize_inline(node_text(name_node, source));
                let ty = clean_simple_type(node_text(ty_node, source));
                if is_ident(&var) && starts_uppercase(&ty) {
                    out.insert(var, ty);
                }
            }
            _ => {}
        }
    }
}

fn collect_assign_types(node: Node<'_>, source: &str, out: &mut BTreeMap<String, String>) {
    if node.kind() == "assignment" {
        if let Some(left) = node.child_by_field_name("left") {
            let var = normalize_inline(node_text(left, source));
            if is_ident(&var) {
                if let Some(ty_node) = node.child_by_field_name("type") {
                    let ty = clean_simple_type(node_text(ty_node, source));
                    if starts_uppercase(&ty) {
                        out.insert(var, ty);
                    }
                } else if let Some(right) = node.child_by_field_name("right") {
                    if let Some(ty) = infer_ctor_type(right, source) {
                        out.insert(var, ty);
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

fn infer_ctor_type(node: Node<'_>, source: &str) -> Option<String> {
    if node.kind() != "call" {
        return None;
    }
    let func = node.child_by_field_name("function")?;
    let ty = clean_simple_type(node_text(func, source));
    (is_ident(&ty) && starts_uppercase(&ty)).then_some(ty)
}

fn collect_calls(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    caller_id: &str,
    owner_type: Option<&str>,
    var_types: &BTreeMap<String, String>,
) {
    if node.kind() == "call" {
        if let Some(func) = node.child_by_field_name("function") {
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
        "attribute" => {
            let obj = func.child_by_field_name("object")?;
            let attr = func.child_by_field_name("attribute")?;
            let obj_text = normalize_inline(node_text(obj, source));
            let attr_text = normalize_inline(node_text(attr, source));
            if attr_text.is_empty() {
                return None;
            }
            if obj_text == "self" || obj_text == "cls" {
                return Some(SymbolRefTarget {
                    name: attr_text,
                    is_self_call: true,
                    is_method_call: true,
                    receiver_type_hint: owner_type.map(str::to_owned),
                    owner_type: owner_type.map(str::to_owned),
                });
            }
            if let Some(hint) = var_types.get(&obj_text) {
                return Some(SymbolRefTarget {
                    name: attr_text,
                    is_self_call: false,
                    is_method_call: true,
                    receiver_type_hint: Some(hint.clone()),
                    owner_type: owner_type.map(str::to_owned),
                });
            }
            if starts_uppercase(&obj_text) && is_ident(&obj_text) {
                return Some(SymbolRefTarget {
                    name: format!("{obj_text}::{attr_text}"),
                    is_self_call: false,
                    is_method_call: true,
                    receiver_type_hint: Some(obj_text),
                    owner_type: owner_type.map(str::to_owned),
                });
            }
            Some(SymbolRefTarget {
                name: attr_text,
                is_self_call: false,
                is_method_call: true,
                receiver_type_hint: None,
                owner_type: owner_type.map(str::to_owned),
            })
        }
        _ => None,
    }
}

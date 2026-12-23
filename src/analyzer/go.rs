//! Tree-sitter based Go analyzer.

use crate::analyzer::common::{
    clean_simple_type, is_ident, node_name, node_text, normalize_inline, parse_tree, qualify,
    require_no_syntax_errors, starts_uppercase, strip_quotes, FileBuilder,
};
use crate::analyzer::LanguageAnalyzer;
use crate::error::Result;
use crate::model::{ExtractedFile, SymbolKind, SymbolRefTarget};
use std::collections::BTreeMap;
use tree_sitter::Node;

/// Extracts Go (`.go`) structs, interfaces, functions, receiver methods, consts, and imports.
#[derive(Clone, Debug, Default)]
pub struct GoAnalyzer;

impl GoAnalyzer {
    /// Creates a new Go analyzer.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl LanguageAnalyzer for GoAnalyzer {
    fn language_id(&self) -> &'static str {
        "go"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["go"]
    }

    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        let lang = tree_sitter_go::LANGUAGE.into();
        let tree = parse_tree(&lang, rel_path, source)?;
        let root = tree.root_node();
        require_no_syntax_errors(root, rel_path, source)?;

        let mut builder = FileBuilder::new(rel_path, "go", source);
        let file_id = builder.file_id.clone();
        let file_is_test = builder.file_is_test;
        visit_top_level(&mut builder, root, &file_id, file_is_test);
        Ok(builder.finish())
    }
}

fn visit_top_level(builder: &mut FileBuilder<'_>, root: Node<'_>, file_id: &str, in_test: bool) {
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        match child.kind() {
            "function_declaration" => {
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let is_test = in_test || is_go_test_fn(&name);
                let sym_id = builder.add_symbol(
                    child,
                    file_id,
                    SymbolKind::Function,
                    name.clone(),
                    name,
                    is_test,
                );
                scan_callable(builder, child, &sym_id, None, None);
            }
            "method_declaration" => {
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let (recv_var, recv_type) = extract_receiver(child, builder.source);
                let qualified = qualify(recv_type.as_deref(), &name);
                let sym_id = builder.add_symbol(
                    child,
                    file_id,
                    SymbolKind::Method,
                    name,
                    qualified,
                    in_test,
                );
                scan_callable(
                    builder,
                    child,
                    &sym_id,
                    recv_var.as_deref(),
                    recv_type.as_deref(),
                );
            }
            "type_declaration" => visit_type_decl(builder, child, file_id, in_test),
            "const_declaration" => visit_const_decl(builder, child, file_id, in_test),
            "import_declaration" => visit_import_decl(builder, child, file_id),
            _ => {}
        }
    }
}

fn is_go_test_fn(name: &str) -> bool {
    name.starts_with("Test")
        || name.starts_with("Benchmark")
        || name.starts_with("Fuzz")
        || name.starts_with("Example")
}

fn extract_receiver(node: Node<'_>, source: &str) -> (Option<String>, Option<String>) {
    let Some(recv_list) = node.child_by_field_name("receiver") else {
        return (None, None);
    };
    let mut cursor = recv_list.walk();
    for param in recv_list.named_children(&mut cursor) {
        if param.kind() != "parameter_declaration" {
            continue;
        }
        let recv_var = param
            .child_by_field_name("name")
            .map(|n| normalize_inline(node_text(n, source)))
            .filter(|s| is_ident(s));
        let recv_type = param
            .child_by_field_name("type")
            .map(|t| clean_simple_type(node_text(t, source)))
            .filter(|s| !s.is_empty());
        return (recv_var, recv_type);
    }
    (None, None)
}

fn visit_type_decl(builder: &mut FileBuilder<'_>, node: Node<'_>, file_id: &str, in_test: bool) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "type_spec" => {
                let Some(name) = node_name(child, builder.source) else {
                    continue;
                };
                let type_node = child.child_by_field_name("type");
                let kind = match type_node.map(|n| n.kind()) {
                    Some("struct_type") => SymbolKind::Struct,
                    Some("interface_type") => SymbolKind::Interface,
                    _ => SymbolKind::TypeAlias,
                };
                let type_id =
                    builder.add_symbol(child, file_id, kind, name.clone(), name.clone(), in_test);
                if kind == SymbolKind::Interface {
                    if let Some(iface) = type_node {
                        visit_interface_methods(builder, iface, &type_id, &name, in_test);
                    }
                }
            }
            "type_alias" => {
                if let Some(name) = node_name(child, builder.source) {
                    builder.add_symbol(
                        child,
                        file_id,
                        SymbolKind::TypeAlias,
                        name.clone(),
                        name,
                        in_test,
                    );
                }
            }
            _ => {}
        }
    }
}

fn visit_interface_methods(
    builder: &mut FileBuilder<'_>,
    iface: Node<'_>,
    iface_id: &str,
    iface_name: &str,
    in_test: bool,
) {
    let mut cursor = iface.walk();
    for child in iface.named_children(&mut cursor) {
        if child.kind() == "method_elem" {
            if let Some(name) = node_name(child, builder.source) {
                let qualified = qualify(Some(iface_name), &name);
                builder.add_symbol(
                    child,
                    iface_id,
                    SymbolKind::Method,
                    name,
                    qualified,
                    in_test,
                );
            }
        }
    }
}

fn visit_const_decl(builder: &mut FileBuilder<'_>, node: Node<'_>, file_id: &str, in_test: bool) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() == "const_spec" {
            if let Some(name) = node_name(child, builder.source) {
                builder.add_symbol(
                    child,
                    file_id,
                    SymbolKind::Const,
                    name.clone(),
                    name,
                    in_test,
                );
            }
        }
    }
}

fn visit_import_decl(builder: &mut FileBuilder<'_>, node: Node<'_>, file_id: &str) {
    if node.kind() == "import_spec" {
        if let Some(path) = node.child_by_field_name("path") {
            let cleaned = strip_quotes(node_text(path, builder.source)).to_owned();
            builder.add_plain_ref(file_id, "imports", cleaned);
        }
        return;
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        visit_import_decl(builder, child, file_id);
    }
}

fn scan_callable(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    caller_id: &str,
    recv_var: Option<&str>,
    owner_type: Option<&str>,
) {
    let Some(body) = node.child_by_field_name("body") else {
        return;
    };
    let mut var_types = BTreeMap::new();
    if let (Some(rv), Some(rt)) = (recv_var, owner_type) {
        var_types.insert(rv.to_owned(), rt.to_owned());
    }
    if let Some(params) = node.child_by_field_name("parameters") {
        collect_param_types(params, builder.source, &mut var_types);
    }
    collect_local_types(body, builder.source, &mut var_types);
    collect_calls(builder, body, caller_id, recv_var, owner_type, &var_types);
}

fn collect_param_types(params: Node<'_>, source: &str, out: &mut BTreeMap<String, String>) {
    let mut cursor = params.walk();
    for child in params.named_children(&mut cursor) {
        if child.kind() != "parameter_declaration" {
            continue;
        }
        let Some(ty_node) = child.child_by_field_name("type") else {
            continue;
        };
        let ty = clean_simple_type(node_text(ty_node, source));
        if !starts_uppercase(&ty) {
            continue;
        }
        let mut p_cursor = child.walk();
        for name_node in child.children_by_field_name("name", &mut p_cursor) {
            let var = normalize_inline(node_text(name_node, source));
            if is_ident(&var) {
                out.insert(var, ty.clone());
            }
        }
    }
}

fn collect_local_types(node: Node<'_>, source: &str, out: &mut BTreeMap<String, String>) {
    match node.kind() {
        "var_spec" => {
            if let (Some(name_node), Some(ty_node)) = (
                node.child_by_field_name("name"),
                node.child_by_field_name("type"),
            ) {
                let var = normalize_inline(node_text(name_node, source));
                let ty = clean_simple_type(node_text(ty_node, source));
                if is_ident(&var) && starts_uppercase(&ty) {
                    out.insert(var, ty);
                }
            }
        }
        "short_var_declaration" => {
            if let (Some(left), Some(right)) = (
                node.child_by_field_name("left"),
                node.child_by_field_name("right"),
            ) {
                let var = normalize_inline(node_text(left, source));
                let rhs = right.named_child(0).unwrap_or(right);
                if is_ident(&var) {
                    if let Some(ty) = infer_go_rhs_type(rhs, source) {
                        out.insert(var, ty);
                    }
                }
            }
        }
        _ => {}
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_local_types(child, source, out);
    }
}

fn infer_go_rhs_type(node: Node<'_>, source: &str) -> Option<String> {
    match node.kind() {
        "composite_literal" => {
            let ty_node = node.child_by_field_name("type")?;
            let ty = clean_simple_type(node_text(ty_node, source));
            starts_uppercase(&ty).then_some(ty)
        }
        "unary_expression" => {
            let operand = node.child_by_field_name("operand")?;
            infer_go_rhs_type(operand, source)
        }
        "call_expression" => {
            let func = node.child_by_field_name("function")?;
            let raw = normalize_inline(node_text(func, source));
            let fn_name = raw.rsplit('.').next().unwrap_or(&raw);
            let candidate = fn_name.strip_prefix("New")?;
            (is_ident(candidate) && starts_uppercase(candidate)).then(|| candidate.to_owned())
        }
        _ => None,
    }
}

fn collect_calls(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    caller_id: &str,
    recv_var: Option<&str>,
    owner_type: Option<&str>,
    var_types: &BTreeMap<String, String>,
) {
    if node.kind() == "call_expression" {
        if let Some(func) = node.child_by_field_name("function") {
            if let Some(target) =
                extract_callee(func, builder.source, recv_var, owner_type, var_types)
            {
                builder.add_ref(caller_id, "calls", target);
            }
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_calls(builder, child, caller_id, recv_var, owner_type, var_types);
    }
}

fn extract_callee(
    func: Node<'_>,
    source: &str,
    recv_var: Option<&str>,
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
        "selector_expression" => {
            let operand = func.child_by_field_name("operand")?;
            let field = func.child_by_field_name("field")?;
            let op_text = normalize_inline(node_text(operand, source));
            let field_text = normalize_inline(node_text(field, source));
            if field_text.is_empty() {
                return None;
            }
            if recv_var.is_some_and(|rv| rv == op_text) {
                return Some(SymbolRefTarget {
                    name: field_text,
                    is_self_call: true,
                    is_method_call: true,
                    receiver_type_hint: owner_type.map(str::to_owned),
                    owner_type: owner_type.map(str::to_owned),
                });
            }
            if let Some(hint) = var_types.get(&op_text) {
                return Some(SymbolRefTarget {
                    name: field_text,
                    is_self_call: false,
                    is_method_call: true,
                    receiver_type_hint: Some(hint.clone()),
                    owner_type: owner_type.map(str::to_owned),
                });
            }
            // Package-qualified call `pkg.Helper()` -> allow resolving as plain function too.
            Some(SymbolRefTarget {
                name: field_text,
                is_self_call: false,
                is_method_call: false,
                receiver_type_hint: None,
                owner_type: owner_type.map(str::to_owned),
            })
        }
        _ => None,
    }
}

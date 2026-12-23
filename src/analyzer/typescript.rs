//! Tree-sitter based TypeScript, TSX, and JavaScript analyzers.

use crate::analyzer::common::{
    clean_simple_type, is_ident, node_name, node_text, normalize_inline, parse_tree, qualify,
    require_no_syntax_errors, starts_uppercase, strip_quotes, FileBuilder,
};
use crate::analyzer::LanguageAnalyzer;
use crate::error::Result;
use crate::model::{ExtractedFile, SymbolKind, SymbolRefTarget};
use std::collections::BTreeMap;
use tree_sitter::{Language, Node};

/// Extracts TypeScript (`.ts`, `.mts`, `.cts`) symbols and relations.
#[derive(Clone, Debug, Default)]
pub struct TypeScriptAnalyzer;

impl TypeScriptAnalyzer {
    /// Creates a new TypeScript analyzer.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl LanguageAnalyzer for TypeScriptAnalyzer {
    fn language_id(&self) -> &'static str {
        "typescript"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["ts", "mts", "cts"]
    }

    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        extract_js_ts(
            &tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            "typescript",
            rel_path,
            source,
        )
    }
}

/// Extracts TSX (`.tsx`) symbols and relations.
#[derive(Clone, Debug, Default)]
pub struct TsxAnalyzer;

impl TsxAnalyzer {
    /// Creates a new TSX analyzer.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl LanguageAnalyzer for TsxAnalyzer {
    fn language_id(&self) -> &'static str {
        "tsx"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["tsx"]
    }

    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        extract_js_ts(
            &tree_sitter_typescript::LANGUAGE_TSX.into(),
            "tsx",
            rel_path,
            source,
        )
    }
}

/// Extracts JavaScript (`.js`, `.jsx`, `.mjs`, `.cjs`) symbols and relations.
#[derive(Clone, Debug, Default)]
pub struct JavaScriptAnalyzer;

impl JavaScriptAnalyzer {
    /// Creates a new JavaScript analyzer.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl LanguageAnalyzer for JavaScriptAnalyzer {
    fn language_id(&self) -> &'static str {
        "javascript"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["js", "jsx", "mjs", "cjs"]
    }

    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        extract_js_ts(
            &tree_sitter_javascript::LANGUAGE.into(),
            "javascript",
            rel_path,
            source,
        )
    }
}

fn extract_js_ts(
    language: &Language,
    language_id: &'static str,
    rel_path: &str,
    source: &str,
) -> Result<ExtractedFile> {
    let tree = parse_tree(language, rel_path, source)?;
    let root = tree.root_node();
    require_no_syntax_errors(root, rel_path, source)?;

    let mut builder = FileBuilder::new(rel_path, language_id, source);
    let file_id = builder.file_id.clone();
    let file_is_test = builder.file_is_test;
    visit_items(&mut builder, root, &file_id, None, None, file_is_test, true);
    Ok(builder.finish())
}

fn visit_items(
    builder: &mut FileBuilder<'_>,
    parent: Node<'_>,
    owner_id: &str,
    scope_prefix: Option<&str>,
    owner_type: Option<&str>,
    in_test: bool,
    allow_const: bool,
) {
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor) {
        visit_node(
            builder,
            child,
            owner_id,
            scope_prefix,
            owner_type,
            in_test,
            allow_const,
        );
    }
}

fn visit_node(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    owner_id: &str,
    scope_prefix: Option<&str>,
    owner_type: Option<&str>,
    in_test: bool,
    allow_const: bool,
) {
    match node.kind() {
        "export_statement" => {
            if let Some(decl) = node.child_by_field_name("declaration") {
                visit_node(
                    builder,
                    decl,
                    owner_id,
                    scope_prefix,
                    owner_type,
                    in_test,
                    allow_const,
                );
            } else {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if matches!(
                        child.kind(),
                        "function_declaration"
                            | "class_declaration"
                            | "abstract_class_declaration"
                            | "interface_declaration"
                            | "type_alias_declaration"
                            | "enum_declaration"
                            | "lexical_declaration"
                            | "variable_declaration"
                    ) {
                        visit_node(
                            builder,
                            child,
                            owner_id,
                            scope_prefix,
                            owner_type,
                            in_test,
                            allow_const,
                        );
                    }
                }
            }
        }
        "function_declaration" | "generator_function_declaration" => {
            if let Some(name) = node_name(node, builder.source) {
                let kind = if scope_prefix.is_some() {
                    SymbolKind::Method
                } else {
                    SymbolKind::Function
                };
                let qualified = qualify(scope_prefix, &name);
                let sym_id = builder.add_symbol(node, owner_id, kind, name, qualified, in_test);
                scan_callable(builder, node, &sym_id, owner_type);
            }
        }
        "method_definition" => {
            if let Some(name) = node_name(node, builder.source) {
                let qualified = qualify(scope_prefix, &name);
                let sym_id = builder.add_symbol(
                    node,
                    owner_id,
                    SymbolKind::Method,
                    name,
                    qualified,
                    in_test,
                );
                scan_callable(builder, node, &sym_id, owner_type);
            }
        }
        "method_signature" => {
            if let Some(name) = node_name(node, builder.source) {
                let qualified = qualify(scope_prefix, &name);
                builder.add_symbol(node, owner_id, SymbolKind::Method, name, qualified, in_test);
            }
        }
        "class_declaration" | "abstract_class_declaration" => {
            if let Some(name) = node_name(node, builder.source) {
                let qualified = qualify(scope_prefix, &name);
                let class_id = builder.add_symbol(
                    node,
                    owner_id,
                    SymbolKind::Class,
                    name.clone(),
                    qualified.clone(),
                    in_test,
                );
                record_class_heritage(builder, node, &class_id);
                if let Some(body) = node.child_by_field_name("body") {
                    visit_items(
                        builder,
                        body,
                        &class_id,
                        Some(&qualified),
                        Some(&name),
                        in_test,
                        false,
                    );
                }
            }
        }
        "interface_declaration" => {
            if let Some(name) = node_name(node, builder.source) {
                let qualified = qualify(scope_prefix, &name);
                let iface_id = builder.add_symbol(
                    node,
                    owner_id,
                    SymbolKind::Interface,
                    name.clone(),
                    qualified.clone(),
                    in_test,
                );
                record_interface_extends(builder, node, &iface_id);
                if let Some(body) = node.child_by_field_name("body") {
                    visit_items(
                        builder,
                        body,
                        &iface_id,
                        Some(&qualified),
                        Some(&name),
                        in_test,
                        false,
                    );
                }
            }
        }
        "type_alias_declaration" => {
            if let Some(name) = node_name(node, builder.source) {
                let qualified = qualify(scope_prefix, &name);
                builder.add_symbol(
                    node,
                    owner_id,
                    SymbolKind::TypeAlias,
                    name,
                    qualified,
                    in_test,
                );
            }
        }
        "enum_declaration" => {
            if let Some(name) = node_name(node, builder.source) {
                let qualified = qualify(scope_prefix, &name);
                builder.add_symbol(node, owner_id, SymbolKind::Enum, name, qualified, in_test);
            }
        }
        "lexical_declaration" | "variable_declaration" => {
            let is_const = node.kind() == "lexical_declaration"
                && node
                    .child_by_field_name("kind")
                    .is_some_and(|k| node_text(k, builder.source) == "const");
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() != "variable_declarator" {
                    continue;
                }
                let Some(name_node) = child.child_by_field_name("name") else {
                    continue;
                };
                if name_node.kind() != "identifier" {
                    continue;
                }
                let name = normalize_inline(node_text(name_node, builder.source));
                if name.is_empty() {
                    continue;
                }
                if let Some(value) = child.child_by_field_name("value") {
                    if matches!(value.kind(), "arrow_function" | "function_expression") {
                        let qualified = qualify(scope_prefix, &name);
                        let sym_id = builder.add_symbol(
                            child,
                            owner_id,
                            SymbolKind::Function,
                            name,
                            qualified,
                            in_test,
                        );
                        scan_callable(builder, value, &sym_id, owner_type);
                        continue;
                    }
                }
                if allow_const && is_const {
                    let qualified = qualify(scope_prefix, &name);
                    builder.add_symbol(
                        child,
                        owner_id,
                        SymbolKind::Const,
                        name,
                        qualified,
                        in_test,
                    );
                }
            }
        }
        "import_statement" => {
            if let Some(src) = node.child_by_field_name("source") {
                let raw = strip_quotes(node_text(src, builder.source));
                builder.add_plain_ref(owner_id, "imports", raw.to_owned());
            }
        }
        _ => {}
    }
}

fn record_class_heritage(builder: &mut FileBuilder<'_>, node: Node<'_>, class_id: &str) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() != "class_heritage" {
            continue;
        }
        let mut h_cursor = child.walk();
        for clause in child.named_children(&mut h_cursor) {
            match clause.kind() {
                "extends_clause" => {
                    if let Some(val) = clause.child_by_field_name("value") {
                        let target = clean_simple_type(node_text(val, builder.source));
                        builder.add_plain_ref(class_id, "extends", target);
                    } else if let Some(first) = clause.named_child(0) {
                        let target = clean_simple_type(node_text(first, builder.source));
                        builder.add_plain_ref(class_id, "extends", target);
                    }
                }
                "implements_clause" => {
                    let mut i_cursor = clause.walk();
                    for item in clause.named_children(&mut i_cursor) {
                        let target = clean_simple_type(node_text(item, builder.source));
                        builder.add_plain_ref(class_id, "implements", target);
                    }
                }
                _ => {
                    // JavaScript `class Foo extends Bar` places the expression directly under class_heritage.
                    let target = clean_simple_type(node_text(clause, builder.source));
                    if starts_uppercase(&target) {
                        builder.add_plain_ref(class_id, "extends", target);
                    }
                }
            }
        }
    }
}

fn record_interface_extends(builder: &mut FileBuilder<'_>, node: Node<'_>, iface_id: &str) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() != "extends_type_clause" {
            continue;
        }
        let mut e_cursor = child.walk();
        for item in child.named_children(&mut e_cursor) {
            let target = clean_simple_type(node_text(item, builder.source));
            builder.add_plain_ref(iface_id, "extends", target);
        }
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
    collect_var_types(body, builder.source, &mut var_types);
    collect_calls(builder, body, caller_id, owner_type, &var_types);
}

fn collect_param_types(params: Node<'_>, source: &str, out: &mut BTreeMap<String, String>) {
    let mut cursor = params.walk();
    for child in params.named_children(&mut cursor) {
        if !matches!(child.kind(), "required_parameter" | "optional_parameter") {
            continue;
        }
        let name_node = child
            .child_by_field_name("pattern")
            .or_else(|| child.child_by_field_name("name"));
        let Some(name_node) = name_node else {
            continue;
        };
        let Some(type_node) = child.child_by_field_name("type") else {
            continue;
        };
        let var_name = normalize_inline(node_text(name_node, source));
        let ty_name = clean_simple_type(node_text(type_node, source));
        if is_ident(&var_name) && starts_uppercase(&ty_name) {
            out.insert(var_name, ty_name);
        }
    }
}

fn collect_var_types(node: Node<'_>, source: &str, out: &mut BTreeMap<String, String>) {
    if node.kind() == "variable_declarator" {
        if let Some(name_node) = node.child_by_field_name("name") {
            let var_name = normalize_inline(node_text(name_node, source));
            if is_ident(&var_name) {
                if let Some(type_node) = node.child_by_field_name("type") {
                    let ty_name = clean_simple_type(node_text(type_node, source));
                    if starts_uppercase(&ty_name) {
                        out.insert(var_name, ty_name);
                    }
                } else if let Some(val) = node.child_by_field_name("value") {
                    if let Some(ty_name) = infer_new_expr_type(val, source) {
                        out.insert(var_name, ty_name);
                    }
                }
            }
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_var_types(child, source, out);
    }
}

fn infer_new_expr_type(node: Node<'_>, source: &str) -> Option<String> {
    if node.kind() != "new_expression" {
        return None;
    }
    let ctor = node.child_by_field_name("constructor")?;
    let ty = clean_simple_type(node_text(ctor, source));
    starts_uppercase(&ty).then_some(ty)
}

fn collect_calls(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    caller_id: &str,
    owner_type: Option<&str>,
    var_types: &BTreeMap<String, String>,
) {
    if node.kind() == "call_expression" {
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
        "member_expression" => {
            let obj = func.child_by_field_name("object")?;
            let prop = func.child_by_field_name("property")?;
            let obj_text = normalize_inline(node_text(obj, source));
            let prop_text = normalize_inline(node_text(prop, source));
            if prop_text.is_empty() {
                return None;
            }
            if obj_text == "this" {
                return Some(SymbolRefTarget {
                    name: prop_text,
                    is_self_call: true,
                    is_method_call: true,
                    receiver_type_hint: owner_type.map(str::to_owned),
                    owner_type: owner_type.map(str::to_owned),
                });
            }
            if let Some(hint) = var_types.get(&obj_text) {
                return Some(SymbolRefTarget {
                    name: prop_text,
                    is_self_call: false,
                    is_method_call: true,
                    receiver_type_hint: Some(hint.clone()),
                    owner_type: owner_type.map(str::to_owned),
                });
            }
            if starts_uppercase(&obj_text) && is_ident(&obj_text) {
                return Some(SymbolRefTarget {
                    name: format!("{obj_text}::{prop_text}"),
                    is_self_call: false,
                    is_method_call: true,
                    receiver_type_hint: Some(obj_text),
                    owner_type: owner_type.map(str::to_owned),
                });
            }
            Some(SymbolRefTarget {
                name: prop_text,
                is_self_call: false,
                is_method_call: true,
                receiver_type_hint: None,
                owner_type: owner_type.map(str::to_owned),
            })
        }
        _ => None,
    }
}

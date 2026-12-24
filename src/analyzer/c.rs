//! Tree-sitter based C analyzer (`.c`, `.h`).

use crate::analyzer::common::{
    clean_simple_type, is_ident, node_text, normalize_inline, parse_tree, require_no_syntax_errors,
    strip_quotes, FileBuilder,
};
use crate::analyzer::LanguageAnalyzer;
use crate::error::Result;
use crate::model::{ExtractedFile, SymbolKind, SymbolRefTarget};
use std::collections::BTreeMap;
use tree_sitter::Node;

/// Extracts C (`.c`, `.h`) functions, prototypes, structs, unions, enums, typedefs, macros, and includes.
#[derive(Clone, Debug, Default)]
pub struct CAnalyzer;

impl CAnalyzer {
    /// Creates a new C analyzer.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl LanguageAnalyzer for CAnalyzer {
    fn language_id(&self) -> &'static str {
        "c"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["c", "h"]
    }

    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        let lang = tree_sitter_c::LANGUAGE.into();
        let tree = parse_tree(&lang, rel_path, source)?;
        let root = tree.root_node();
        require_no_syntax_errors(root, rel_path, source)?;

        let mut builder = FileBuilder::new(rel_path, "c", source);
        let file_id = builder.file_id.clone();
        let file_is_test = builder.file_is_test;
        visit_top_level(&mut builder, root, &file_id, file_is_test);
        Ok(builder.finish())
    }
}

fn is_c_test_name(name: &str) -> bool {
    name.starts_with("test_") || name.starts_with("Test")
}

fn visit_top_level(builder: &mut FileBuilder<'_>, parent: Node<'_>, owner_id: &str, in_test: bool) {
    let mut cursor = parent.walk();
    for child in parent.children(&mut cursor) {
        match child.kind() {
            "function_definition" => {
                let Some(name) = extract_declarator_name(
                    child.child_by_field_name("declarator"),
                    builder.source,
                ) else {
                    continue;
                };
                let is_test = in_test || is_c_test_name(&name);
                let sym_id = builder.add_symbol(
                    child,
                    owner_id,
                    SymbolKind::Function,
                    name.clone(),
                    name,
                    is_test,
                );
                scan_callable(builder, child, &sym_id);
            }
            "declaration" => {
                if let Some(decl) = child.child_by_field_name("declarator") {
                    if contains_function_declarator(decl) {
                        if let Some(name) = extract_declarator_name(Some(decl), builder.source) {
                            let is_test = in_test || is_c_test_name(&name);
                            builder.add_symbol(
                                child,
                                owner_id,
                                SymbolKind::Function,
                                name.clone(),
                                name,
                                is_test,
                            );
                        }
                    }
                }
            }
            "struct_specifier" | "union_specifier" | "enum_specifier" => {
                if child.child_by_field_name("body").is_none() {
                    continue;
                }
                if let Some(name_n) = child.child_by_field_name("name") {
                    let name = normalize_inline(node_text(name_n, builder.source));
                    if !name.is_empty() {
                        let kind = if child.kind() == "enum_specifier" {
                            SymbolKind::Enum
                        } else {
                            SymbolKind::Struct
                        };
                        builder.add_symbol(child, owner_id, kind, name.clone(), name, in_test);
                    }
                }
            }
            "type_definition" => {
                if let Some(ty_n) = child.child_by_field_name("type") {
                    if matches!(
                        ty_n.kind(),
                        "struct_specifier" | "union_specifier" | "enum_specifier"
                    ) && ty_n.child_by_field_name("body").is_some()
                    {
                        if let Some(sname_n) = ty_n.child_by_field_name("name") {
                            let sname = normalize_inline(node_text(sname_n, builder.source));
                            if !sname.is_empty() {
                                let kind = if ty_n.kind() == "enum_specifier" {
                                    SymbolKind::Enum
                                } else {
                                    SymbolKind::Struct
                                };
                                builder.add_symbol(
                                    ty_n,
                                    owner_id,
                                    kind,
                                    sname.clone(),
                                    sname,
                                    in_test,
                                );
                            }
                        }
                    }
                }
                if let Some(name) =
                    extract_declarator_name(child.child_by_field_name("declarator"), builder.source)
                {
                    builder.add_symbol(
                        child,
                        owner_id,
                        SymbolKind::TypeAlias,
                        name.clone(),
                        name,
                        in_test,
                    );
                }
            }
            "preproc_function_def" => {
                if let Some(name_n) = child.child_by_field_name("name") {
                    let name = normalize_inline(node_text(name_n, builder.source));
                    if !name.is_empty() {
                        builder.add_symbol(
                            child,
                            owner_id,
                            SymbolKind::Function,
                            name.clone(),
                            name,
                            in_test,
                        );
                    }
                }
            }
            "preproc_def" => {
                if let Some(name_n) = child.child_by_field_name("name") {
                    let name = normalize_inline(node_text(name_n, builder.source));
                    if !name.is_empty() {
                        builder.add_symbol(
                            child,
                            owner_id,
                            SymbolKind::Const,
                            name.clone(),
                            name,
                            in_test,
                        );
                    }
                }
            }
            "preproc_include" => {
                if let Some(path_n) = child.child_by_field_name("path") {
                    let raw = strip_quotes(node_text(path_n, builder.source))
                        .trim_start_matches('<')
                        .trim_end_matches('>')
                        .trim();
                    if !raw.is_empty() {
                        builder.add_plain_ref(owner_id, "imports", raw.replace('/', "::"));
                    }
                }
            }
            "preproc_ifdef" | "preproc_if" | "linkage_specification" => {
                visit_top_level(builder, child, owner_id, in_test);
            }
            _ => {}
        }
    }
}

fn contains_function_declarator(node: Node<'_>) -> bool {
    if node.kind() == "function_declarator" {
        return true;
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if contains_function_declarator(child) {
            return true;
        }
    }
    false
}

fn extract_declarator_name(opt_node: Option<Node<'_>>, source: &str) -> Option<String> {
    let mut cur = opt_node?;
    loop {
        match cur.kind() {
            "identifier" | "type_identifier" | "field_identifier" => {
                let text = normalize_inline(node_text(cur, source));
                return is_ident(&text).then_some(text);
            }
            "function_declarator"
            | "pointer_declarator"
            | "array_declarator"
            | "parenthesized_declarator" => {
                cur = cur.child_by_field_name("declarator")?;
            }
            _ => {
                cur = cur.child_by_field_name("declarator")?;
            }
        }
    }
}

fn scan_callable(builder: &mut FileBuilder<'_>, node: Node<'_>, caller_id: &str) {
    let Some(body) = node.child_by_field_name("body") else {
        return;
    };
    let mut var_types = BTreeMap::new();
    collect_var_types(node, builder.source, &mut var_types);
    collect_calls(builder, body, caller_id, &var_types);
}

fn collect_var_types(node: Node<'_>, source: &str, out: &mut BTreeMap<String, String>) {
    if node.kind() == "parameter_declaration" || node.kind() == "declaration" {
        if let Some(ty_n) = node.child_by_field_name("type") {
            let ty_raw = normalize_inline(node_text(ty_n, source));
            let ty_clean = clean_simple_type(
                ty_raw
                    .strip_prefix("struct ")
                    .or_else(|| ty_raw.strip_prefix("const struct "))
                    .or_else(|| ty_raw.strip_prefix("const "))
                    .unwrap_or(&ty_raw),
            );
            if !ty_clean.is_empty() && ty_clean != "int" && ty_clean != "void" && ty_clean != "char"
            {
                if let Some(var) =
                    extract_declarator_name(node.child_by_field_name("declarator"), source)
                {
                    out.insert(var, ty_clean);
                }
            }
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_var_types(child, source, out);
    }
}

fn collect_calls(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    caller_id: &str,
    var_types: &BTreeMap<String, String>,
) {
    if node.kind() == "call_expression" {
        if let Some(func) = node.child_by_field_name("function") {
            if let Some(target) = extract_callee(func, builder.source, var_types) {
                builder.add_ref(caller_id, "calls", target);
            }
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_calls(builder, child, caller_id, var_types);
    }
}

fn extract_callee(
    func: Node<'_>,
    source: &str,
    var_types: &BTreeMap<String, String>,
) -> Option<SymbolRefTarget> {
    match func.kind() {
        "identifier" => {
            let name = normalize_inline(node_text(func, source));
            is_ident(&name).then_some(SymbolRefTarget {
                name,
                is_self_call: false,
                is_method_call: false,
                receiver_type_hint: None,
                owner_type: None,
            })
        }
        "field_expression" => {
            let field_n = func.child_by_field_name("field")?;
            let arg_n = func.child_by_field_name("argument")?;
            let member = normalize_inline(node_text(field_n, source));
            let recv = normalize_inline(node_text(arg_n, source));
            if member.is_empty() {
                return None;
            }
            Some(SymbolRefTarget {
                name: member,
                is_self_call: false,
                is_method_call: true,
                receiver_type_hint: var_types.get(&recv).cloned(),
                owner_type: None,
            })
        }
        _ => None,
    }
}

//! Tree-sitter based C++ analyzer (`.cpp`, `.cc`, `.cxx`, `.hpp`, `.hh`, `.hxx`).

use crate::analyzer::common::{
    clean_simple_type, is_ident, node_text, normalize_inline, parse_tree, qualify,
    require_no_syntax_errors, strip_quotes, FileBuilder,
};
use crate::analyzer::LanguageAnalyzer;
use crate::error::Result;
use crate::model::{ExtractedFile, SymbolKind, SymbolRefTarget};
use std::collections::BTreeMap;
use tree_sitter::Node;

/// Extracts C++ namespaces, classes, structs, enums, functions, methods, aliases, and includes.
#[derive(Clone, Debug, Default)]
pub struct CppAnalyzer;

impl CppAnalyzer {
    /// Creates a new C++ analyzer.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl LanguageAnalyzer for CppAnalyzer {
    fn language_id(&self) -> &'static str {
        "cpp"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["cpp", "cc", "cxx", "hpp", "hh", "hxx"]
    }

    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        let lang = tree_sitter_cpp::LANGUAGE.into();
        let tree = parse_tree(&lang, rel_path, source)?;
        let root = tree.root_node();
        require_no_syntax_errors(root, rel_path, source)?;

        let mut builder = FileBuilder::new(rel_path, "cpp", source);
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
                    .map(|n| normalize_inline(node_text(n, builder.source)))
                    .filter(|s| !s.is_empty());
                let next_scope = match ns_name {
                    Some(ref ns) => Some(qualify(scope_prefix, ns)),
                    None => scope_prefix.map(str::to_owned),
                };
                if let Some(body) = child.child_by_field_name("body") {
                    visit_items(
                        builder,
                        body,
                        owner_id,
                        next_scope.as_deref(),
                        owner_type,
                        in_test,
                    );
                }
            }
            "class_specifier" | "struct_specifier" | "enum_specifier" => {
                let Some(body) = child.child_by_field_name("body") else {
                    continue;
                };
                let Some(name_n) = child.child_by_field_name("name") else {
                    continue;
                };
                let name = clean_simple_type(node_text(name_n, builder.source));
                if name.is_empty() {
                    continue;
                }
                let kind = match child.kind() {
                    "class_specifier" => SymbolKind::Class,
                    "enum_specifier" => SymbolKind::Enum,
                    _ => SymbolKind::Struct,
                };
                let qualified = qualify(scope_prefix, &name);
                let sym_id = builder.add_symbol(
                    child,
                    owner_id,
                    kind,
                    name.clone(),
                    qualified.clone(),
                    in_test,
                );
                record_base_classes(builder, child, &sym_id);
                if child.kind() != "enum_specifier" {
                    visit_items(
                        builder,
                        body,
                        &sym_id,
                        Some(&qualified),
                        Some(&name),
                        in_test,
                    );
                }
            }
            "template_declaration" | "linkage_specification" | "preproc_ifdef" | "preproc_if" => {
                visit_items(builder, child, owner_id, scope_prefix, owner_type, in_test);
            }
            "function_definition" => {
                if let Some(def) = try_extract_gtest_macro(child, builder.source) {
                    let qualified = qualify(scope_prefix, &def);
                    let sym_id = builder.add_symbol(
                        child,
                        owner_id,
                        SymbolKind::Function,
                        def,
                        qualified,
                        true,
                    );
                    scan_callable(builder, child, &sym_id, owner_type);
                    continue;
                }
                let Some((short, qualified, eff_owner)) = extract_fn_names(
                    child.child_by_field_name("declarator"),
                    builder.source,
                    scope_prefix,
                    owner_type,
                ) else {
                    continue;
                };
                let kind = if eff_owner.is_some() {
                    SymbolKind::Method
                } else {
                    SymbolKind::Function
                };
                let is_test = in_test || short.starts_with("test_") || short.starts_with("Test");
                let sym_id = builder.add_symbol(child, owner_id, kind, short, qualified, is_test);
                scan_callable(builder, child, &sym_id, eff_owner.as_deref());
            }
            "field_declaration" | "declaration" => {
                if let Some(decl) = child.child_by_field_name("declarator") {
                    if contains_function_declarator(decl) {
                        if let Some((short, qualified, eff_owner)) =
                            extract_fn_names(Some(decl), builder.source, scope_prefix, owner_type)
                        {
                            let kind = if eff_owner.is_some() {
                                SymbolKind::Method
                            } else {
                                SymbolKind::Function
                            };
                            builder.add_symbol(child, owner_id, kind, short, qualified, in_test);
                        }
                    }
                }
            }
            "alias_declaration" | "type_definition" => {
                let name_opt = child
                    .child_by_field_name("name")
                    .map(|n| normalize_inline(node_text(n, builder.source)))
                    .or_else(|| {
                        extract_fn_names(
                            child.child_by_field_name("declarator"),
                            builder.source,
                            None,
                            None,
                        )
                        .map(|(s, _, _)| s)
                    });
                if let Some(name) = name_opt.filter(|s| !s.is_empty()) {
                    let qualified = qualify(scope_prefix, &name);
                    builder.add_symbol(
                        child,
                        owner_id,
                        SymbolKind::TypeAlias,
                        name,
                        qualified,
                        in_test,
                    );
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
            _ => {}
        }
    }
}

fn try_extract_gtest_macro(node: Node<'_>, source: &str) -> Option<String> {
    let decl = node.child_by_field_name("declarator")?;
    let text = normalize_inline(node_text(decl, source));
    for prefix in ["TEST_F(", "TEST_P(", "TEST(", "TEST_CASE("] {
        if let Some(rest) = text.strip_prefix(prefix) {
            let inner = rest.split(')').next().unwrap_or(rest).trim();
            let cleaned = inner
                .replace(['"', ',', ' '], "_")
                .trim_matches('_')
                .to_owned();
            if !cleaned.is_empty() {
                return Some(format!("test_{cleaned}"));
            }
        }
    }
    None
}

fn record_base_classes(builder: &mut FileBuilder<'_>, node: Node<'_>, owner_id: &str) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() != "base_class_clause" {
            continue;
        }
        let mut bc = child.walk();
        for sub in child.named_children(&mut bc) {
            if sub.kind() == "type_identifier"
                || sub.kind() == "qualified_identifier"
                || sub.kind() == "template_type"
            {
                let name = clean_simple_type(node_text(sub, builder.source));
                if !name.is_empty() {
                    builder.add_plain_ref(owner_id, "implements", name);
                }
            }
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

fn extract_fn_names(
    opt_node: Option<Node<'_>>,
    source: &str,
    scope_prefix: Option<&str>,
    owner_type: Option<&str>,
) -> Option<(String, String, Option<String>)> {
    let mut cur = opt_node?;
    loop {
        match cur.kind() {
            "identifier" | "field_identifier" | "type_identifier" | "destructor_name" => {
                let short = normalize_inline(node_text(cur, source));
                if short.is_empty() {
                    return None;
                }
                let qual = qualify(scope_prefix, &short);
                return Some((short, qual, owner_type.map(str::to_owned)));
            }
            "qualified_identifier" => {
                let raw = normalize_inline(node_text(cur, source));
                let parts: Vec<&str> = raw.split("::").filter(|p| !p.is_empty()).collect();
                let short = (*parts.last()?).to_owned();
                let qual = if let Some(prefix) = scope_prefix {
                    format!("{prefix}::{}", parts.join("::"))
                } else {
                    parts.join("::")
                };
                let eff_owner = if parts.len() >= 2 {
                    Some(clean_simple_type(parts[parts.len() - 2]))
                } else {
                    owner_type.map(str::to_owned)
                };
                return Some((short, qual, eff_owner));
            }
            _ => {
                cur = cur.child_by_field_name("declarator")?;
            }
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
    collect_var_types(node, builder.source, &mut var_types);
    collect_calls(builder, body, caller_id, owner_type, &var_types);
}

fn collect_var_types(node: Node<'_>, source: &str, out: &mut BTreeMap<String, String>) {
    if node.kind() == "parameter_declaration" || node.kind() == "declaration" {
        if let Some(ty_n) = node.child_by_field_name("type") {
            let ty = clean_simple_type(node_text(ty_n, source));
            if !ty.is_empty() && ty != "int" && ty != "auto" && ty != "void" {
                if let Some((var, _, _)) =
                    extract_fn_names(node.child_by_field_name("declarator"), source, None, None)
                {
                    if is_ident(&var) {
                        out.insert(var, ty);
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
            is_ident(&name).then(|| SymbolRefTarget {
                name,
                is_self_call: false,
                is_method_call: false,
                receiver_type_hint: None,
                owner_type: owner_type.map(str::to_owned),
            })
        }
        "qualified_identifier" => {
            let raw = normalize_inline(node_text(func, source));
            let parts: Vec<&str> = raw.split("::").filter(|p| !p.is_empty()).collect();
            let last = parts.last()?;
            let hint = if parts.len() >= 2 {
                Some(clean_simple_type(parts[parts.len() - 2]))
            } else {
                None
            };
            Some(SymbolRefTarget {
                name: parts.join("::"),
                is_self_call: false,
                is_method_call: parts.len() >= 2 && !last.is_empty(),
                receiver_type_hint: hint,
                owner_type: owner_type.map(str::to_owned),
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
            let is_this = recv == "this";
            let hint = if is_this {
                owner_type.map(str::to_owned)
            } else {
                var_types.get(&recv).cloned()
            };
            Some(SymbolRefTarget {
                name: member,
                is_self_call: is_this,
                is_method_call: true,
                receiver_type_hint: hint,
                owner_type: owner_type.map(str::to_owned),
            })
        }
        _ => None,
    }
}

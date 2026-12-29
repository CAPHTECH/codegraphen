//! Lexical directives (`alias`, `import`, `require`, `use`), attributes, ExUnit tests,
//! and Elixir builtin tables.

use super::elixir::{ImportKindFilter, LexicalScope};
use super::elixir_ast::*;
use super::elixir_expr::*;
use super::elixir_patterns::*;
use crate::analyzer::common::{node_text, qualify, strip_quotes, FileBuilder};
use crate::analyzer::elixir_spec::{
    format_elixir_arity_name, format_exunit_test_name, normalize_elixir_module_name,
    RESERVED_ELIXIR_ATTRIBUTES,
};
use crate::model::SymbolKind;
use std::collections::BTreeSet;
use tree_sitter::Node;

pub(super) fn expand_module_targets(
    first: Node<'_>,
    source: &str,
    scope: &LexicalScope,
) -> (bool, Vec<(String, String)>) {
    // Grouped directive syntax: `alias|import|require A.B.{C, D}` parses as `dot` with `tuple`.
    if first.kind() == "dot" {
        if let (Some(left), Some(right)) = (
            first.child_by_field_name("left"),
            first.child_by_field_name("right"),
        ) {
            if right.kind() == "tuple" {
                let prefix = scope.resolve_module(node_text(left, source));
                let mut out = Vec::new();
                let mut cursor = right.walk();
                for item in right.named_children(&mut cursor) {
                    if item.kind() == "comment" {
                        continue;
                    }
                    let suffix = normalize_elixir_module_name(node_text(item, source));
                    if suffix.is_empty() {
                        continue;
                    }
                    let full = if prefix.is_empty() {
                        suffix.clone()
                    } else {
                        format!("{prefix}::{suffix}")
                    };
                    let short = suffix
                        .rsplit("::")
                        .next()
                        .unwrap_or(suffix.as_str())
                        .to_owned();
                    out.push((short, full));
                }
                return (true, out);
            }
        }
    }

    let resolved = scope.resolve_module(node_text(first, source));
    if resolved.is_empty() {
        return (false, Vec::new());
    }
    let short = resolved
        .rsplit("::")
        .next()
        .unwrap_or(resolved.as_str())
        .to_owned();
    (false, vec![(short, resolved)])
}

pub(super) fn apply_alias_to_scope(
    call_node: Node<'_>,
    source: &str,
    scope: &mut LexicalScope,
) -> Vec<String> {
    let mut imported = Vec::new();
    let args = call_positional_args(call_node);
    let Some(first) = args.first() else {
        return imported;
    };

    let (is_grouped, targets) = expand_module_targets(*first, source, scope);
    let as_override = (!is_grouped)
        .then(|| find_keyword_value(&args, source, "as"))
        .flatten()
        .map(|as_node| {
            let as_norm = normalize_elixir_module_name(node_text(as_node, source));
            as_norm
                .rsplit("::")
                .next()
                .unwrap_or(as_norm.as_str())
                .to_owned()
        });
    for (short, full) in targets {
        let alias_short = as_override.clone().unwrap_or(short);
        scope.add_alias(alias_short, full.clone());
        imported.push(full);
    }
    imported
}

pub(super) fn handle_alias(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    owner_id: &str,
    scope: &mut LexicalScope,
) {
    for full in apply_alias_to_scope(call_node, builder.source, scope) {
        builder.add_plain_ref(owner_id, "imports", full);
    }
}

pub(super) fn handle_import(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    owner_id: &str,
    scope: &mut LexicalScope,
) {
    let args = call_positional_args(call_node);
    let Some(first) = args.first() else {
        return;
    };
    let (_, targets) = expand_module_targets(*first, builder.source, scope);
    let only_node = find_keyword_value(&args, builder.source, "only");
    let except_node = find_keyword_value(&args, builder.source, "except");

    for (_, resolved) in targets {
        builder.add_plain_ref(owner_id, "imports", resolved.clone());

        if resolved == "Kernel" {
            if let Some(ex) = except_node.filter(|n| n.kind() == "list") {
                let pairs = parse_import_fn_arity_list(ex, builder.source);
                for pair in &pairs {
                    if let Some(only) = &mut scope.kernel_only {
                        only.remove(pair);
                    }
                    scope.excluded_kernel.insert(pair.clone());
                }
            } else if let Some(on) = only_node.filter(|n| n.kind() == "list") {
                let pairs: BTreeSet<(String, usize)> =
                    parse_import_fn_arity_list(on, builder.source)
                        .into_iter()
                        .collect();
                scope.imported_functions.retain(|_, m| m != "Kernel");
                scope.excluded_kernel.clear();
                scope.kernel_only = Some(pairs);
            } else {
                scope.excluded_kernel.clear();
                scope.kernel_only = None;
            }
            continue;
        }

        if let Some(on) = only_node {
            // Replacing a previous `import` of the same module clears stale `only:` / `except:` bindings.
            scope.imported_functions.retain(|_, m| m != &resolved);
            scope
                .unqualified_imports
                .retain(|imp| imp.module != resolved);
            if on.kind() == "list" {
                for (fn_name, arity) in parse_import_fn_arity_list(on, builder.source) {
                    scope
                        .imported_functions
                        .insert((fn_name, arity), resolved.clone());
                }
            } else {
                match extract_atom_name(on, builder.source).as_deref() {
                    Some("functions") => {
                        scope.add_unqualified_import(
                            resolved,
                            BTreeSet::new(),
                            ImportKindFilter::Functions,
                        );
                    }
                    Some("macros") => {
                        scope.add_unqualified_import(
                            resolved,
                            BTreeSet::new(),
                            ImportKindFilter::Macros,
                        );
                    }
                    Some("sigils") => {
                        scope.add_unqualified_import(
                            resolved,
                            BTreeSet::new(),
                            ImportKindFilter::Sigils,
                        );
                    }
                    _ => {}
                }
            }
            continue;
        }

        if let Some(ex) = except_node.filter(|n| n.kind() == "list") {
            let excluded: BTreeSet<(String, usize)> =
                parse_import_fn_arity_list(ex, builder.source)
                    .into_iter()
                    .collect();
            if scope.imported_functions.values().any(|m| m == &resolved) {
                scope
                    .imported_functions
                    .retain(|k, m| m != &resolved || !excluded.contains(k));
            } else if let Some(existing) = scope
                .unqualified_imports
                .iter_mut()
                .find(|imp| imp.module == resolved)
            {
                existing.excluded.extend(excluded);
            } else {
                scope.add_unqualified_import(resolved, excluded, ImportKindFilter::All);
            }
            continue;
        }

        // Unrestricted `import Mod` replaces any previous `only:` / `except:` bindings for `Mod`.
        scope.imported_functions.retain(|_, m| m != &resolved);
        scope
            .unqualified_imports
            .retain(|imp| imp.module != resolved);
        scope.add_unqualified_import(resolved, BTreeSet::new(), ImportKindFilter::All);
    }
}

pub(super) fn parse_import_fn_arity_list(
    list_node: Node<'_>,
    source: &str,
) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut cursor = list_node.walk();
    for item in list_node.named_children(&mut cursor) {
        if item.kind() == "keywords" {
            let mut kc = item.walk();
            for pair in item.named_children(&mut kc) {
                if pair.kind() == "pair" {
                    if let Some(entry) = parse_import_pair(pair, source) {
                        out.push(entry);
                    }
                }
            }
        } else if item.kind() == "pair" {
            if let Some(entry) = parse_import_pair(item, source) {
                out.push(entry);
            }
        }
    }
    out
}

pub(super) fn parse_import_pair(pair: Node<'_>, source: &str) -> Option<(String, usize)> {
    let (k, v) = (
        pair.child_by_field_name("key")?,
        pair.child_by_field_name("value")?,
    );
    let raw_key = node_text(k, source).trim().trim_end_matches(':').trim();
    let fn_name = strip_quotes(raw_key).trim().to_owned();
    let arity = node_text(v, source).trim().parse::<usize>().ok()?;
    (!fn_name.is_empty()).then_some((fn_name, arity))
}

pub(super) fn apply_require_to_scope(
    call_node: Node<'_>,
    source: &str,
    scope: &mut LexicalScope,
) -> Vec<String> {
    let mut imported = Vec::new();
    let args = call_positional_args(call_node);
    let Some(first) = args.first() else {
        return imported;
    };
    let (is_grouped, targets) = expand_module_targets(*first, source, scope);
    let as_override = (!is_grouped)
        .then(|| find_keyword_value(&args, source, "as"))
        .flatten()
        .map(|as_node| {
            let as_norm = normalize_elixir_module_name(node_text(as_node, source));
            as_norm
                .rsplit("::")
                .next()
                .unwrap_or(as_norm.as_str())
                .to_owned()
        })
        .filter(|s| !s.is_empty());
    for (_, resolved) in targets {
        if let Some(ref short) = as_override {
            scope.add_alias(short.clone(), resolved.clone());
        }
        imported.push(resolved);
    }
    imported
}

pub(super) fn handle_require(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    owner_id: &str,
    scope: &mut LexicalScope,
) {
    for resolved in apply_require_to_scope(call_node, builder.source, scope) {
        builder.add_plain_ref(owner_id, "imports", resolved);
    }
}

pub(super) fn handle_use(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    owner_id: &str,
    scope: &mut LexicalScope,
) {
    let args = call_positional_args(call_node);
    let Some(first) = args.first() else {
        return;
    };
    let resolved = scope.resolve_module(node_text(*first, builder.source));
    if resolved.is_empty() {
        return;
    }
    builder.add_plain_ref(owner_id, "imports", resolved);
}

pub(super) fn handle_module_attribute(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    owner_id: &str,
    scope: &mut LexicalScope,
) -> bool {
    let Some(op) = node.child_by_field_name("operator") else {
        return false;
    };
    if node_text(op, builder.source).trim() != "@" {
        return false;
    }
    let Some(operand) = node.child_by_field_name("operand") else {
        return false;
    };
    if operand.kind() != "call" {
        return false;
    }
    let Some(attr_name) = call_target_name(operand, builder.source) else {
        return false;
    };
    let args = call_positional_args(operand);

    match attr_name {
        "behaviour" => {
            if let Some(mod_node) = args.first() {
                let resolved = scope.resolve_module(node_text(*mod_node, builder.source));
                if !resolved.is_empty() {
                    builder.add_plain_ref(owner_id, "implements", resolved);
                }
            }
            true
        }
        "callback" | "macrocallback" => {
            if let Some(spec_node) = args.first() {
                if let Some((cb_name, arity)) = parse_spec_signature(*spec_node, builder.source) {
                    let name = format_elixir_arity_name(&cb_name, arity);
                    let qname = qualify(scope.enclosing_module.as_deref(), &name);
                    builder.add_symbol(
                        node,
                        owner_id,
                        SymbolKind::Method,
                        name,
                        qname,
                        scope.is_test,
                    );
                }
            }
            true
        }
        "type" | "typep" | "opaque" => {
            if let Some(spec_node) = args.first() {
                if let Some((type_name, _arity)) = parse_spec_signature(*spec_node, builder.source)
                {
                    let qname = qualify(scope.enclosing_module.as_deref(), &type_name);
                    builder.add_symbol(
                        node,
                        owner_id,
                        SymbolKind::TypeAlias,
                        type_name,
                        qname,
                        scope.is_test,
                    );
                }
            }
            true
        }
        other => {
            if !RESERVED_ELIXIR_ATTRIBUTES.contains(&other) && !other.is_empty() {
                if scope.emitted_consts.insert(other.to_owned()) {
                    let qname = qualify(scope.enclosing_module.as_deref(), other);
                    builder.add_symbol(
                        node,
                        owner_id,
                        SymbolKind::Const,
                        other.to_owned(),
                        qname,
                        scope.is_test,
                    );
                }
                for arg in args {
                    scan_expr(builder, arg, owner_id, scope, 0);
                }
            }
            true
        }
    }
}

pub(super) fn parse_spec_signature(spec_node: Node<'_>, source: &str) -> Option<(String, usize)> {
    let (without_when, _) = unwrap_when_head(spec_node, source);
    let lhs = if without_when.kind() == "binary_operator" {
        if let Some(op) = without_when.child_by_field_name("operator") {
            if node_text(op, source).trim() == "::" {
                without_when.child_by_field_name("left")?
            } else {
                without_when
            }
        } else {
            without_when
        }
    } else {
        without_when
    };
    match lhs.kind() {
        "identifier" => {
            let name = node_text(lhs, source).trim().to_owned();
            (!name.is_empty()).then_some((name, 0))
        }
        "call" => {
            let name = call_target_name(lhs, source)?.to_owned();
            let arity = call_positional_args(lhs).len();
            Some((name, arity))
        }
        _ => None,
    }
}

pub(super) fn handle_exunit_test(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    owner_id: &str,
    scope: &mut LexicalScope,
    describe: Option<&str>,
) {
    let args = call_positional_args(call_node);
    let Some(desc_node) = args.first() else {
        return;
    };
    let desc = strip_quotes(node_text(*desc_node, builder.source));
    let name = format_exunit_test_name(describe, desc);
    let qname = qualify(scope.enclosing_module.as_deref(), &name);
    let test_id = builder.add_symbol(call_node, owner_id, SymbolKind::Function, name, qname, true);

    let mut test_scope = scope.clone();
    test_scope.is_test = true;
    for pat in args.iter().skip(1) {
        if pat.kind() != "keywords" {
            scan_pattern_refs(builder, *pat, &test_id, &mut test_scope);
            collect_pattern_vars(*pat, builder.source, &mut test_scope.bound_vars);
        }
    }
    scan_call_body(builder, call_node, &test_id, &test_scope);
}

pub(super) fn is_special_form(name: &str) -> bool {
    matches!(
        name,
        "case"
            | "cond"
            | "with"
            | "for"
            | "try"
            | "receive"
            | "fn"
            | "quote"
            | "unquote"
            | "unquote_splicing"
            | "super"
            | "alias"
            | "import"
            | "require"
            | "use"
            | "when"
    )
}

pub(super) fn is_exunit_macro(name: &str) -> bool {
    matches!(
        name,
        "test"
            | "describe"
            | "setup"
            | "setup_all"
            | "assert"
            | "refute"
            | "assert_raise"
            | "assert_receive"
            | "assert_received"
            | "refute_receive"
            | "refute_received"
            | "assert_in_delta"
            | "refute_in_delta"
            | "catch_error"
            | "catch_exit"
            | "catch_throw"
            | "flunk"
            | "doctest"
    )
}

pub(super) fn is_kernel_builtin(name: &str, arity: usize) -> bool {
    matches!(
        (name, arity),
        (
            "if" | "unless"
                | "and"
                | "or"
                | "in"
                | "elem"
                | "div"
                | "rem"
                | "max"
                | "min"
                | "send"
                | "destructure"
                | "match?"
                | "tap"
                | "then"
                | "is_map_key"
                | "sigil_c"
                | "sigil_C"
                | "sigil_D"
                | "sigil_N"
                | "sigil_r"
                | "sigil_R"
                | "sigil_s"
                | "sigil_S"
                | "sigil_T"
                | "sigil_U"
                | "sigil_w"
                | "sigil_W",
            2
        ) | ("self" | "make_ref", 0)
            | ("node" | "binding", 0 | 1)
            | ("dbg", 0..=2)
            | (
                "throw"
                    | "exit"
                    | "defguard"
                    | "defguardp"
                    | "defstruct"
                    | "defexception"
                    | "not"
                    | "is_atom"
                    | "is_binary"
                    | "is_bitstring"
                    | "is_boolean"
                    | "is_float"
                    | "is_integer"
                    | "is_list"
                    | "is_map"
                    | "is_nil"
                    | "is_number"
                    | "is_pid"
                    | "is_port"
                    | "is_reference"
                    | "is_tuple"
                    | "is_non_struct_map"
                    | "length"
                    | "hd"
                    | "tl"
                    | "tuple_size"
                    | "map_size"
                    | "byte_size"
                    | "bit_size"
                    | "abs"
                    | "ceil"
                    | "floor"
                    | "round"
                    | "trunc"
                    | "to_string"
                    | "to_charlist",
                1
            )
            | (
                "raise"
                    | "def"
                    | "defp"
                    | "defmacro"
                    | "defmacrop"
                    | "defmodule"
                    | "defprotocol"
                    | "is_exception"
                    | "is_function"
                    | "is_struct"
                    | "inspect"
                    | "struct"
                    | "struct!"
                    | "var!"
                    | "get_in"
                    | "pop_in",
                1 | 2
            )
            | ("spawn" | "spawn_link" | "spawn_monitor", 1 | 3)
            | (
                "reraise"
                    | "defdelegate"
                    | "defimpl"
                    | "apply"
                    | "put_in"
                    | "update_in"
                    | "get_and_update_in",
                2 | 3
            )
            | (
                "put_elem" | "binary_part" | "function_exported?" | "macro_exported?",
                3
            )
    )
}

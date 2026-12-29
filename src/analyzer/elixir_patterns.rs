//! Pattern, bitstring, quoted-AST, control-flow block, and capture scanning
//! for the Elixir analyzer.

use super::elixir::LexicalScope;
use super::elixir_ast::*;
use super::elixir_expr::*;
use crate::analyzer::common::{node_text, FileBuilder};
use crate::analyzer::elixir_spec::format_elixir_arity_name;
use std::collections::BTreeSet;
use tree_sitter::Node;

pub(super) fn scan_bitstring_segment(
    builder: &mut FileBuilder<'_>,
    segment: Node<'_>,
    from_id: &str,
    scope: &mut LexicalScope,
) {
    if segment.kind() == "binary_operator" {
        if let Some(op) = segment.child_by_field_name("operator") {
            if node_text(op, builder.source).trim() == "::" {
                if let Some(left) = segment.child_by_field_name("left") {
                    scan_expr(builder, left, from_id, scope, 0);
                }
                if let Some(right) = segment.child_by_field_name("right") {
                    scan_bitstring_specifier(builder, right, from_id, scope);
                }
                return;
            }
        }
    }
    scan_expr(builder, segment, from_id, scope, 0);
}

pub(super) fn scan_bitstring_specifier(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    from_id: &str,
    scope: &mut LexicalScope,
) {
    match node.kind() {
        "comment" | "identifier" | "integer" | "atom" => {}
        "binary_operator" => {
            let op_text = node
                .child_by_field_name("operator")
                .map(|op| node_text(op, builder.source).trim())
                .unwrap_or("");
            if op_text == "-" {
                if let Some(left) = node.child_by_field_name("left") {
                    scan_bitstring_specifier(builder, left, from_id, scope);
                }
                if let Some(right) = node.child_by_field_name("right") {
                    scan_bitstring_specifier(builder, right, from_id, scope);
                }
            } else {
                if let Some(left) = node.child_by_field_name("left") {
                    scan_expr(builder, left, from_id, scope, 0);
                }
                if let Some(right) = node.child_by_field_name("right") {
                    scan_expr(builder, right, from_id, scope, 0);
                }
            }
        }
        "call" => {
            if matches!(
                call_target_name(node, builder.source),
                Some("size" | "unit")
            ) {
                for arg in call_positional_args(node) {
                    scan_expr(builder, arg, from_id, scope, 0);
                }
            } else {
                scan_expr(builder, node, from_id, scope, 0);
            }
        }
        "block" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                scan_bitstring_specifier(builder, child, from_id, scope);
            }
        }
        _ => scan_expr(builder, node, from_id, scope, 0),
    }
}

pub(super) fn scan_quoted_ast(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    from_id: &str,
    scope: &mut LexicalScope,
    quote_stack: &[bool],
) {
    if node.kind() == "call" {
        match call_target_name(node, builder.source) {
            Some("quote") => {
                let args = call_positional_args(node);
                let mut next_stack = quote_stack.to_vec();
                next_stack.push(quote_allows_unquote(&args, builder.source));
                for arg in args {
                    if arg.kind() == "keywords" {
                        let mut kc = arg.walk();
                        for pair in arg.named_children(&mut kc) {
                            if pair.kind() == "pair" {
                                let key = pair
                                    .child_by_field_name("key")
                                    .map(|k| {
                                        node_text(k, builder.source)
                                            .trim()
                                            .trim_end_matches(':')
                                            .trim()
                                    })
                                    .unwrap_or("");
                                if let Some(val) = pair.child_by_field_name("value") {
                                    let active_stack = if key == "do" {
                                        next_stack.as_slice()
                                    } else {
                                        quote_stack
                                    };
                                    scan_quoted_ast(builder, val, from_id, scope, active_stack);
                                }
                            }
                        }
                    } else {
                        scan_quoted_ast(builder, arg, from_id, scope, quote_stack);
                    }
                }
                if let Some(do_block) = find_do_block(node) {
                    scan_quoted_ast(builder, do_block, from_id, scope, &next_stack);
                }
                return;
            }
            Some("unquote" | "unquote_splicing") => {
                if let Some(idx) = quote_stack.iter().rposition(|&enabled| enabled) {
                    for arg in call_positional_args(node) {
                        if idx == 0 {
                            scan_expr(builder, arg, from_id, scope, 0);
                        } else {
                            scan_quoted_ast(builder, arg, from_id, scope, &quote_stack[..idx]);
                        }
                    }
                }
                return;
            }
            _ => {}
        }
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        scan_quoted_ast(builder, child, from_id, scope, quote_stack);
    }
}

pub(super) fn collect_pattern_vars(node: Node<'_>, source: &str, out: &mut BTreeSet<String>) {
    match node.kind() {
        "comment" => {}
        "identifier" => {
            let name = node_text(node, source).trim();
            if !name.is_empty()
                && !name.starts_with('_')
                && !matches!(name, "__MODULE__" | "__ENV__" | "__CALLER__" | "__DIR__")
            {
                out.insert(name.to_owned());
            }
        }
        "unary_operator" => {
            if let Some(op) = node.child_by_field_name("operator") {
                if matches!(node_text(op, source).trim(), "^" | "@") {
                    return;
                }
            }
            if let Some(operand) = node.child_by_field_name("operand") {
                collect_pattern_vars(operand, source, out);
            }
        }
        "binary_operator" => {
            let op_text = node
                .child_by_field_name("operator")
                .map(|op| node_text(op, source).trim())
                .unwrap_or("");
            if matches!(op_text, r"\\" | "when" | "in" | "::") {
                if let Some(left) = node.child_by_field_name("left") {
                    collect_pattern_vars(left, source, out);
                }
            } else if op_text == "=>" {
                if let Some(right) = node.child_by_field_name("right") {
                    collect_pattern_vars(right, source, out);
                }
            } else if matches!(op_text, "=" | "|" | "<>" | "++" | ".." | "//") {
                if let Some(left) = node.child_by_field_name("left") {
                    collect_pattern_vars(left, source, out);
                }
                if let Some(right) = node.child_by_field_name("right") {
                    collect_pattern_vars(right, source, out);
                }
            }
        }
        "pair" => {
            if let Some(val) = node.child_by_field_name("value") {
                collect_pattern_vars(val, source, out);
            }
        }
        "struct" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor).skip(1) {
                collect_pattern_vars(child, source, out);
            }
        }
        "block" | "map" | "map_content" | "tuple" | "list" | "bitstring" | "arguments"
        | "keywords" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                collect_pattern_vars(child, source, out);
            }
        }
        _ => {}
    }
}

pub(super) fn scan_pattern_refs(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    from_id: &str,
    scope: &mut LexicalScope,
) {
    match node.kind() {
        "comment" | "identifier" => {}
        "unary_operator" => {
            if let Some(op) = node.child_by_field_name("operator") {
                if matches!(node_text(op, builder.source).trim(), "^" | "@") {
                    return;
                }
            }
            if let Some(operand) = node.child_by_field_name("operand") {
                scan_pattern_refs(builder, operand, from_id, scope);
            }
        }
        "binary_operator" => {
            let op_text = node
                .child_by_field_name("operator")
                .map(|op| node_text(op, builder.source).trim())
                .unwrap_or("");
            if op_text == "when" {
                if let Some(left) = node.child_by_field_name("left") {
                    scan_pattern_refs(builder, left, from_id, scope);
                    collect_pattern_vars(left, builder.source, &mut scope.bound_vars);
                }
                if let Some(right) = node.child_by_field_name("right") {
                    scan_expr(builder, right, from_id, scope, 0);
                }
            } else if op_text == r"\\" {
                if let Some(left) = node.child_by_field_name("left") {
                    scan_pattern_refs(builder, left, from_id, scope);
                }
                if let Some(right) = node.child_by_field_name("right") {
                    scan_expr(builder, right, from_id, scope, 0);
                }
            } else if matches!(op_text, "in" | "::") {
                if let Some(left) = node.child_by_field_name("left") {
                    scan_pattern_refs(builder, left, from_id, scope);
                }
            } else if op_text == "=>" {
                if let Some(right) = node.child_by_field_name("right") {
                    scan_pattern_refs(builder, right, from_id, scope);
                }
            } else if matches!(op_text, "=" | "|" | "<>" | "++" | ".." | "//") {
                if let Some(left) = node.child_by_field_name("left") {
                    scan_pattern_refs(builder, left, from_id, scope);
                }
                if let Some(right) = node.child_by_field_name("right") {
                    scan_pattern_refs(builder, right, from_id, scope);
                }
            }
        }
        "struct" => {
            let mut cursor = node.walk();
            let mut first = true;
            for child in node.named_children(&mut cursor) {
                if child.kind() == "comment" {
                    continue;
                }
                if first && is_module_receiver(child, builder.source) {
                    let resolved = scope.resolve_module(node_text(child, builder.source));
                    if !resolved.is_empty() {
                        builder.add_plain_ref(from_id, "references", resolved);
                    }
                    first = false;
                    continue;
                }
                first = false;
                scan_pattern_refs(builder, child, from_id, scope);
            }
        }
        "pair" => {
            if let Some(val) = node.child_by_field_name("value") {
                scan_pattern_refs(builder, val, from_id, scope);
            }
        }
        "block" | "map" | "map_content" | "tuple" | "list" | "bitstring" | "arguments"
        | "keywords" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                scan_pattern_refs(builder, child, from_id, scope);
            }
        }
        _ => {}
    }
}

pub(super) fn scan_call_body(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    from_id: &str,
    outer_scope: &LexicalScope,
) {
    if let Some(do_block) = find_do_block(call_node) {
        scan_do_block(builder, do_block, from_id, outer_scope);
        return;
    }
    let args = call_positional_args(call_node);
    for kw in ["do", "rescue", "catch", "else", "after"] {
        if let Some(val) = find_keyword_value(&args, builder.source, kw) {
            let mut kw_scope = outer_scope.clone();
            scan_expr(builder, val, from_id, &mut kw_scope, 0);
        }
    }
}

pub(super) fn scan_cond_expr(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    from_id: &str,
    scope: &mut LexicalScope,
) {
    if node.kind() == "stab_clause" {
        let mut clause_scope = scope.clone();
        if let Some(left) = node.child_by_field_name("left") {
            scan_expr(builder, left, from_id, &mut clause_scope, 0);
        }
        if let Some(right) = node.child_by_field_name("right") {
            scan_expr(builder, right, from_id, &mut clause_scope, 0);
        }
        return;
    }
    if node.kind() == "block" {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            scan_cond_expr(builder, child, from_id, scope);
        }
        return;
    }
    scan_expr(builder, node, from_id, scope, 0);
}

pub(super) fn scan_do_block(
    builder: &mut FileBuilder<'_>,
    do_block: Node<'_>,
    from_id: &str,
    outer_scope: &LexicalScope,
) {
    scan_do_block_with_scopes(
        builder,
        do_block,
        from_id,
        outer_scope,
        outer_scope,
        false,
        false,
    );
}

pub(super) fn scan_do_block_with_scopes(
    builder: &mut FileBuilder<'_>,
    do_block: Node<'_>,
    from_id: &str,
    main_outer: &LexicalScope,
    alt_outer: &LexicalScope,
    is_cond: bool,
    is_receive: bool,
) {
    let mut main_scope = main_outer.clone();
    let mut cursor = do_block.walk();
    for child in do_block.named_children(&mut cursor) {
        if is_receive && child.kind() == "after_block" {
            let mut alt_scope = alt_outer.clone();
            let mut ac = child.walk();
            for after_child in child.named_children(&mut ac) {
                scan_cond_expr(builder, after_child, from_id, &mut alt_scope);
            }
        } else if matches!(
            child.kind(),
            "else_block" | "rescue_block" | "catch_block" | "after_block"
        ) {
            let mut alt_scope = alt_outer.clone();
            scan_expr(builder, child, from_id, &mut alt_scope, 0);
        } else if is_cond {
            scan_cond_expr(builder, child, from_id, &mut main_scope);
        } else {
            scan_expr(builder, child, from_id, &mut main_scope, 0);
        }
    }
}

pub(super) fn try_handle_function_capture(
    builder: &mut FileBuilder<'_>,
    operand: Node<'_>,
    from_id: &str,
    scope: &LexicalScope,
) -> bool {
    if operand.kind() != "binary_operator" {
        return false;
    }
    let (Some(op), Some(left), Some(right)) = (
        operand.child_by_field_name("operator"),
        operand.child_by_field_name("left"),
        operand.child_by_field_name("right"),
    ) else {
        return false;
    };
    if node_text(op, builder.source).trim() != "/" {
        return false;
    }
    let Ok(arity) = node_text(right, builder.source).trim().parse::<usize>() else {
        return false;
    };

    let target = if left.kind() == "call" && call_positional_args(left).is_empty() {
        left.child_by_field_name("target").unwrap_or(left)
    } else {
        left
    };

    match target.kind() {
        "dot" => {
            if let (Some(mod_node), Some(fn_node)) = (
                target.child_by_field_name("left"),
                target.child_by_field_name("right"),
            ) {
                if is_module_receiver(mod_node, builder.source)
                    && matches!(fn_node.kind(), "identifier" | "operator_identifier")
                {
                    let mod_name = scope.resolve_module(node_text(mod_node, builder.source));
                    let fn_name = node_text(fn_node, builder.source).trim();
                    if !mod_name.is_empty() && !fn_name.is_empty() {
                        builder.add_plain_ref(
                            from_id,
                            "references",
                            format!("{mod_name}::{}", format_elixir_arity_name(fn_name, arity)),
                        );
                        return true;
                    }
                }
            }
            false
        }
        "identifier" | "operator_identifier" => {
            let fn_name = node_text(target, builder.source).trim();
            if !fn_name.is_empty() {
                let resolved = scope.resolve_local_call(fn_name, arity, false);
                builder.add_ref(from_id, "references", resolved);
                return true;
            }
            false
        }
        _ => false,
    }
}

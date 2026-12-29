//! Expression scanning and quote/unquote tracking for the Elixir analyzer.

use super::elixir::LexicalScope;
use super::elixir_ast::*;
use super::elixir_directives::*;
use super::elixir_patterns::*;
use crate::analyzer::common::{node_text, FileBuilder};
use crate::analyzer::elixir_spec::format_elixir_arity_name;
use crate::model::SymbolRefTarget;
use tree_sitter::Node;

pub(super) fn emit_local_call(
    builder: &mut FileBuilder<'_>,
    from_id: &str,
    scope: &LexicalScope,
    fn_name: &str,
    arity: usize,
) {
    if !fn_name.is_empty()
        && (scope.is_local_or_explicit_import(fn_name, arity)
            || !scope.is_ignored_builtin(fn_name, arity))
    {
        let resolved = scope.resolve_local_call(fn_name, arity, true);
        builder.add_ref(from_id, "calls", resolved);
    }
}

pub(super) fn is_module_receiver(node: Node<'_>, source: &str) -> bool {
    match node.kind() {
        "alias" => true,
        "identifier" => node_text(node, source).trim() == "__MODULE__",
        "dot" => {
            if let Some(left) = node.child_by_field_name("left") {
                is_module_receiver(left, source)
            } else {
                false
            }
        }
        _ => false,
    }
}

pub(super) fn is_custom_elixir_binary_op(op: &str) -> bool {
    matches!(
        op,
        "~>" | "<~" | "~>>" | "<<~" | "<~>" | "<|>" | "+++" | "---"
    )
}

pub(super) fn is_bitwise_elixir_binary_op(op: &str) -> bool {
    matches!(op, "&&&" | "|||" | "^^^" | "<<<" | ">>>")
}

pub(super) fn quote_allows_unquote(args: &[Node<'_>], source: &str) -> bool {
    let mut explicit_unquote = None;
    let mut has_bind_quoted = false;
    for arg in args {
        match arg.kind() {
            "keywords" => {
                let mut kc = arg.walk();
                for pair in arg.named_children(&mut kc) {
                    if pair.kind() == "pair" {
                        update_quote_unquote_opts(
                            pair,
                            source,
                            &mut explicit_unquote,
                            &mut has_bind_quoted,
                        );
                    }
                }
            }
            "list" => {
                let mut lc = arg.walk();
                for item in arg.named_children(&mut lc) {
                    if item.kind() == "keywords" {
                        let mut kc = item.walk();
                        for pair in item.named_children(&mut kc) {
                            if pair.kind() == "pair" {
                                update_quote_unquote_opts(
                                    pair,
                                    source,
                                    &mut explicit_unquote,
                                    &mut has_bind_quoted,
                                );
                            }
                        }
                    } else if item.kind() == "pair" {
                        update_quote_unquote_opts(
                            item,
                            source,
                            &mut explicit_unquote,
                            &mut has_bind_quoted,
                        );
                    }
                }
            }
            _ => {}
        }
    }
    explicit_unquote.unwrap_or(!has_bind_quoted)
}

pub(super) fn update_quote_unquote_opts(
    pair: Node<'_>,
    source: &str,
    explicit_unquote: &mut Option<bool>,
    has_bind_quoted: &mut bool,
) {
    let key = pair
        .child_by_field_name("key")
        .map(|k| node_text(k, source).trim().trim_end_matches(':').trim())
        .unwrap_or("");
    if key == "bind_quoted" {
        *has_bind_quoted = true;
    } else if key == "unquote" {
        if let Some(val) = pair.child_by_field_name("value") {
            match node_text(val, source).trim() {
                "true" => *explicit_unquote = Some(true),
                "false" => *explicit_unquote = Some(false),
                _ => {}
            }
        }
    }
}

pub(super) fn scan_expr(
    builder: &mut FileBuilder<'_>,
    node: Node<'_>,
    from_id: &str,
    scope: &mut LexicalScope,
    piped_extra_arity: usize,
) {
    match node.kind() {
        "binary_operator" => {
            if let Some(op) = node.child_by_field_name("operator") {
                let op_text = node_text(op, builder.source).trim();
                if op_text == "|>" {
                    if let Some(left) = node.child_by_field_name("left") {
                        scan_expr(builder, left, from_id, scope, 0);
                    }
                    if let Some(right) = node.child_by_field_name("right") {
                        scan_expr(builder, right, from_id, scope, 1);
                    }
                    return;
                }
                if op_text == "=" || op_text == "<-" {
                    if let Some(right) = node.child_by_field_name("right") {
                        scan_expr(builder, right, from_id, scope, 0);
                    }
                    if let Some(left) = node.child_by_field_name("left") {
                        scan_pattern_refs(builder, left, from_id, scope);
                        collect_pattern_vars(left, builder.source, &mut scope.bound_vars);
                    }
                    return;
                }
                if !op_text.is_empty()
                    && (scope.is_local_or_explicit_import(op_text, 2)
                        || is_custom_elixir_binary_op(op_text)
                        || (is_bitwise_elixir_binary_op(op_text)
                            && scope
                                .single_eligible_unqualified_import(op_text, 2, true)
                                .is_some()))
                {
                    emit_local_call(builder, from_id, scope, op_text, 2);
                }
            }
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                scan_expr(builder, child, from_id, scope, 0);
            }
        }
        "unary_operator" => {
            if let (Some(op), Some(operand)) = (
                node.child_by_field_name("operator"),
                node.child_by_field_name("operand"),
            ) {
                let op_text = node_text(op, builder.source).trim();
                if op_text == "@" {
                    // Module attribute reads (`@name`) are not zero-arity function calls.
                    if operand.kind() == "call" {
                        for arg in call_positional_args(operand) {
                            scan_expr(builder, arg, from_id, scope, 0);
                        }
                    }
                    return;
                }
                if op_text == "&" {
                    if operand.kind() == "integer" {
                        // Positional capture placeholder like `&1`.
                        return;
                    }
                    if try_handle_function_capture(builder, operand, from_id, scope) {
                        return;
                    }
                    scan_expr(builder, operand, from_id, scope, 0);
                    return;
                }
                if op_text != "^"
                    && (scope.is_local_or_explicit_import(op_text, 1)
                        || (op_text == "~~~"
                            && scope
                                .single_eligible_unqualified_import(op_text, 1, true)
                                .is_some()))
                {
                    emit_local_call(builder, from_id, scope, op_text, 1);
                }
            }
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                scan_expr(builder, child, from_id, scope, 0);
            }
        }
        "struct" => {
            let mut cursor = node.walk();
            let mut first = true;
            for child in node.named_children(&mut cursor) {
                if first && is_module_receiver(child, builder.source) {
                    let resolved = scope.resolve_module(node_text(child, builder.source));
                    if !resolved.is_empty() {
                        builder.add_plain_ref(from_id, "references", resolved);
                    }
                    first = false;
                    continue;
                }
                first = false;
                scan_expr(builder, child, from_id, scope, 0);
            }
        }
        "call" => {
            if let Some(target) = node.child_by_field_name("target") {
                let args = call_positional_args(node);
                let do_block = find_do_block(node);
                let do_extra_arity = usize::from(do_block.is_some());
                let arity = args.len() + piped_extra_arity + do_extra_arity;

                let mut is_cond = false;
                let mut is_receive = false;
                let mut is_scoped_gen = false;
                match target.kind() {
                    "dot" => {
                        if let Some(left) = target.child_by_field_name("left") {
                            if let Some(right) = target.child_by_field_name("right") {
                                if is_module_receiver(left, builder.source)
                                    && matches!(right.kind(), "identifier" | "operator_identifier")
                                {
                                    let mod_name =
                                        scope.resolve_module(node_text(left, builder.source));
                                    let fn_name = node_text(right, builder.source).trim();
                                    if !mod_name.is_empty() && !fn_name.is_empty() {
                                        if mod_name == "Kernel"
                                            && fn_name == "match?"
                                            && piped_extra_arity == 0
                                            && args.len() == 2
                                        {
                                            scan_pattern_first_arg_call(
                                                builder, &args, from_id, scope, false,
                                            );
                                            return;
                                        }
                                        builder.add_plain_ref(
                                            from_id,
                                            "calls",
                                            format!(
                                                "{mod_name}::{}",
                                                format_elixir_arity_name(fn_name, arity)
                                            ),
                                        );
                                    }
                                } else {
                                    scan_expr(builder, left, from_id, scope, 0);
                                }
                            } else {
                                // Anonymous function invocation: `Factory.build().(value)`.
                                scan_expr(builder, left, from_id, scope, 0);
                            }
                        }
                    }
                    "identifier" => {
                        let fn_name = node_text(target, builder.source).trim();
                        is_cond = fn_name == "cond";
                        is_receive = fn_name == "receive";
                        is_scoped_gen = matches!(fn_name, "with" | "for");
                        match fn_name {
                            "alias" => {
                                handle_alias(builder, node, from_id, scope);
                                return;
                            }
                            "import" => {
                                handle_import(builder, node, from_id, scope);
                                return;
                            }
                            "require" => {
                                handle_require(builder, node, from_id, scope);
                                return;
                            }
                            "use" => {
                                handle_use(builder, node, from_id, scope);
                                return;
                            }
                            "quote" => {
                                let stack = [quote_allows_unquote(&args, builder.source)];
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
                                                if let Some(val) = pair.child_by_field_name("value")
                                                {
                                                    if key == "do" {
                                                        scan_quoted_ast(
                                                            builder, val, from_id, scope, &stack,
                                                        );
                                                    } else {
                                                        scan_expr(builder, val, from_id, scope, 0);
                                                    }
                                                }
                                            }
                                        }
                                    } else {
                                        scan_expr(builder, arg, from_id, scope, 0);
                                    }
                                }
                                if let Some(do_block) = do_block {
                                    scan_quoted_ast(builder, do_block, from_id, scope, &stack);
                                }
                                return;
                            }
                            "match?"
                                if piped_extra_arity == 0
                                    && args.len() == 2
                                    && !scope.is_local_or_explicit_import("match?", 2)
                                    && scope.is_ignored_builtin("match?", 2) =>
                            {
                                scan_pattern_first_arg_call(builder, &args, from_id, scope, false);
                                return;
                            }
                            "assert_receive" | "assert_received"
                                if scope.is_test
                                    && piped_extra_arity == 0
                                    && !args.is_empty()
                                    && !scope.is_local_or_explicit_import(fn_name, arity) =>
                            {
                                scan_pattern_first_arg_call(builder, &args, from_id, scope, true);
                                return;
                            }
                            "refute_receive" | "refute_received"
                                if scope.is_test
                                    && piped_extra_arity == 0
                                    && !args.is_empty()
                                    && !scope.is_local_or_explicit_import(fn_name, arity) =>
                            {
                                scan_pattern_first_arg_call(builder, &args, from_id, scope, false);
                                return;
                            }
                            _ => {}
                        }
                        emit_local_call(builder, from_id, scope, fn_name, arity);
                    }
                    _ => {
                        scan_expr(builder, target, from_id, scope, 0);
                    }
                }

                let mut gen_scope = is_scoped_gen.then(|| scope.clone());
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
                                    if matches!(key, "do" | "else" | "rescue" | "catch" | "after") {
                                        let mut branch_scope = match &gen_scope {
                                            Some(gs) if key == "do" => gs.clone(),
                                            _ => scope.clone(),
                                        };
                                        if (is_cond && key == "do")
                                            || (is_receive && key == "after")
                                        {
                                            scan_cond_expr(
                                                builder,
                                                val,
                                                from_id,
                                                &mut branch_scope,
                                            );
                                        } else {
                                            scan_expr(builder, val, from_id, &mut branch_scope, 0);
                                        }
                                    } else {
                                        let arg_scope = gen_scope.as_mut().unwrap_or(scope);
                                        scan_expr(builder, val, from_id, arg_scope, 0);
                                    }
                                }
                            } else {
                                let arg_scope = gen_scope.as_mut().unwrap_or(scope);
                                scan_expr(builder, pair, from_id, arg_scope, 0);
                            }
                        }
                    } else {
                        let arg_scope = gen_scope.as_mut().unwrap_or(scope);
                        scan_expr(builder, arg, from_id, arg_scope, 0);
                    }
                }
                if let Some(do_block) = do_block {
                    let main_base = gen_scope.as_ref().unwrap_or(scope);
                    scan_do_block_with_scopes(
                        builder, do_block, from_id, main_base, scope, is_cond, is_receive,
                    );
                }
            }
        }
        "do_block" => {
            scan_do_block(builder, node, from_id, scope);
        }
        "stab_clause" => {
            let mut block_scope = scope.clone();
            if let Some(left) = node.child_by_field_name("left") {
                collect_pattern_vars(left, builder.source, &mut block_scope.bound_vars);
                scan_pattern_refs(builder, left, from_id, &mut block_scope);
            }
            if let Some(right) = node.child_by_field_name("right") {
                scan_expr(builder, right, from_id, &mut block_scope, 0);
            }
        }
        "block" | "else_block" | "rescue_block" | "catch_block" | "after_block"
        | "anonymous_function" => {
            let mut block_scope = scope.clone();
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                scan_expr(builder, child, from_id, &mut block_scope, 0);
            }
        }
        "dot" => {
            if piped_extra_arity > 0 {
                if let (Some(left), Some(right)) = (
                    node.child_by_field_name("left"),
                    node.child_by_field_name("right"),
                ) {
                    if is_module_receiver(left, builder.source)
                        && matches!(right.kind(), "identifier" | "operator_identifier")
                    {
                        let mod_name = scope.resolve_module(node_text(left, builder.source));
                        let fn_name = node_text(right, builder.source).trim();
                        if !mod_name.is_empty() && !fn_name.is_empty() {
                            builder.add_plain_ref(
                                from_id,
                                "calls",
                                format!(
                                    "{mod_name}::{}",
                                    format_elixir_arity_name(fn_name, piped_extra_arity)
                                ),
                            );
                        }
                        return;
                    }
                }
            }
            if let Some(left) = node.child_by_field_name("left") {
                scan_expr(builder, left, from_id, scope, 0);
            }
        }
        "bitstring" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                scan_bitstring_segment(builder, child, from_id, scope);
            }
        }
        "sigil" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() == "sigil_name" {
                    let name = node_text(child, builder.source).trim();
                    if !name.is_empty() {
                        emit_local_call(builder, from_id, scope, &format!("sigil_{name}"), 2);
                    }
                } else {
                    scan_expr(builder, child, from_id, scope, 0);
                }
            }
        }
        "identifier" => {
            let fn_name = node_text(node, builder.source).trim();
            if piped_extra_arity > 0 {
                emit_local_call(builder, from_id, scope, fn_name, piped_extra_arity);
            } else if !fn_name.is_empty()
                && !fn_name.starts_with('_')
                && !matches!(fn_name, "__MODULE__" | "__ENV__" | "__CALLER__" | "__DIR__")
                && !scope.bound_vars.contains(fn_name)
            {
                if scope.is_local_or_explicit_import(fn_name, 0) {
                    let resolved = scope.resolve_local_call(fn_name, 0, true);
                    builder.add_ref(from_id, "calls", resolved);
                } else if !scope.is_ignored_builtin(fn_name, 0) {
                    if let Some((imp_mod, kind_filter)) =
                        scope.single_eligible_unqualified_import(fn_name, 0, true)
                    {
                        builder.add_ref(
                            from_id,
                            "calls",
                            SymbolRefTarget {
                                name: format!(
                                    "{imp_mod}::{}",
                                    format_elixir_arity_name(fn_name, 0)
                                ),
                                is_self_call: false,
                                is_method_call: false,
                                receiver_type_hint: None,
                                owner_type: kind_filter.owner_hint(),
                            },
                        );
                    }
                }
            }
        }
        _ => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                scan_expr(builder, child, from_id, scope, 0);
            }
        }
    }
}

pub(super) fn scan_pattern_first_arg_call(
    builder: &mut FileBuilder<'_>,
    args: &[Node<'_>],
    from_id: &str,
    scope: &mut LexicalScope,
    propagate_bindings: bool,
) {
    // Evaluate non-pattern arguments (e.g. `match?` target expression, `assert_receive` timeout/msg)
    // before binding variables from the pattern argument.
    for arg in args.iter().skip(1) {
        scan_expr(builder, *arg, from_id, scope, 0);
    }
    if let Some(pat) = args.first() {
        if propagate_bindings {
            collect_pattern_vars(*pat, builder.source, &mut scope.bound_vars);
            scan_pattern_refs(builder, *pat, from_id, scope);
        } else {
            let mut pat_scope = scope.clone();
            collect_pattern_vars(*pat, builder.source, &mut pat_scope.bound_vars);
            scan_pattern_refs(builder, *pat, from_id, &mut pat_scope);
        }
    }
}

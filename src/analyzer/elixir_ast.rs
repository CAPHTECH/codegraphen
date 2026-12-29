//! Low-level tree-sitter AST helpers for the Elixir analyzer.

use super::elixir::LexicalScope;
use super::elixir_decls::resolve_declared_module_name;
use super::elixir_directives::{apply_alias_to_scope, apply_require_to_scope};
use crate::analyzer::common::{node_text, strip_quotes};
use tree_sitter::Node;

pub(super) struct MergedClauseGroup<'tree> {
    pub(super) ident: String,
    pub(super) min_arity: usize,
    pub(super) max_arity: usize,
    pub(super) is_delegate: bool,
    pub(super) is_macro: bool,
    pub(super) is_private: bool,
    pub(super) clauses: Vec<Node<'tree>>,
    pub(super) first_node: Node<'tree>,
    pub(super) last_node: Node<'tree>,
    pub(super) delegate_target: Option<String>,
    pub(super) delegate_as: Option<String>,
}

pub(super) struct ImplContext {
    pub(super) proto_qname: String,
    pub(super) scope_prefix: String,
}

pub(super) fn call_target_name<'a>(node: Node<'a>, source: &'a str) -> Option<&'a str> {
    let target = node.child_by_field_name("target")?;
    if target.kind() == "identifier" {
        let text = node_text(target, source).trim();
        (!text.is_empty()).then_some(text)
    } else {
        None
    }
}

pub(super) fn call_positional_args<'tree>(node: Node<'tree>) -> Vec<Node<'tree>> {
    let mut args = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "arguments" {
            let mut ac = child.walk();
            for arg in child.named_children(&mut ac) {
                if arg.kind() != "comment" {
                    args.push(arg);
                }
            }
            break;
        }
    }
    args
}

pub(super) fn find_do_block<'tree>(node: Node<'tree>) -> Option<Node<'tree>> {
    let mut cursor = node.walk();
    let found = node.children(&mut cursor).find(|c| c.kind() == "do_block");
    found
}

pub(super) fn find_keyword_value<'tree>(
    args: &[Node<'tree>],
    source: &str,
    key_name: &str,
) -> Option<Node<'tree>> {
    for arg in args {
        if arg.kind() == "keywords" {
            let mut cursor = arg.walk();
            for pair in arg.named_children(&mut cursor) {
                if pair.kind() == "pair" {
                    if let (Some(k), Some(v)) = (
                        pair.child_by_field_name("key"),
                        pair.child_by_field_name("value"),
                    ) {
                        let ktext = node_text(k, source).trim().trim_end_matches(':').trim();
                        if ktext == key_name {
                            return Some(v);
                        }
                    }
                }
            }
        }
    }
    None
}

pub(super) fn collect_body_statements<'tree>(container: Node<'tree>) -> Vec<Node<'tree>> {
    let mut stmts = Vec::new();
    let mut cursor = container.walk();
    for child in container.named_children(&mut cursor) {
        if child.kind() != "comment" {
            stmts.push(child);
        }
    }
    stmts
}

pub(super) fn push_body_node<'tree>(node: Node<'tree>, out: &mut Vec<Node<'tree>>) {
    if node.kind() == "block" {
        for inner in collect_body_statements(node) {
            push_body_node(inner, out);
        }
    } else {
        out.push(node);
    }
}

pub(super) fn collect_call_body_nodes<'tree>(
    call_node: Node<'tree>,
    source: &str,
) -> Vec<Node<'tree>> {
    let mut nodes = Vec::new();
    if let Some(do_block) = find_do_block(call_node) {
        nodes.extend(collect_body_statements(do_block));
    }
    let args = call_positional_args(call_node);
    if let Some(do_val) = find_keyword_value(&args, source, "do") {
        push_body_node(do_val, &mut nodes);
    }
    nodes
}

pub(super) fn collect_module_statements<'tree>(
    call_node: Node<'tree>,
    source: &str,
) -> Vec<Node<'tree>> {
    collect_call_body_nodes(call_node, source)
}

pub(super) fn is_struct_or_exception_decl(stmts: &[Node<'_>], source: &str) -> bool {
    stmts.iter().any(|stmt| {
        stmt.kind() == "call"
            && matches!(
                call_target_name(*stmt, source),
                Some("defstruct" | "defexception")
            )
    })
}

pub(super) fn has_use_exunit_case(
    stmts: &[Node<'_>],
    source: &str,
    parent_scope: &LexicalScope,
    module_qname: &str,
) -> bool {
    let mut probe_scope = LexicalScope::child_container(
        parent_scope,
        Some(module_qname.to_owned()),
        parent_scope.is_test,
    );
    for stmt in stmts {
        if stmt.kind() != "call" {
            continue;
        }
        match call_target_name(*stmt, source) {
            Some("alias") => {
                let _ = apply_alias_to_scope(*stmt, source, &mut probe_scope);
            }
            Some("require") => {
                let _ = apply_require_to_scope(*stmt, source, &mut probe_scope);
            }
            Some("defmodule" | "defprotocol") => {
                if let Some(name_node) = call_positional_args(*stmt).first() {
                    if let Some(decl) = resolve_declared_module_name(
                        node_text(*name_node, source),
                        probe_scope.enclosing_module.as_deref(),
                    ) {
                        if let Some((alias_short, alias_full)) = decl.implicit_alias {
                            probe_scope.add_alias(alias_short, alias_full);
                        }
                    }
                }
            }
            Some("use") => {
                if let Some(first) = call_positional_args(*stmt).first() {
                    if probe_scope.resolve_module(node_text(*first, source)) == "ExUnit::Case" {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

pub(super) fn unwrap_when_head<'tree>(
    node: Node<'tree>,
    source: &str,
) -> (Node<'tree>, Option<Node<'tree>>) {
    if node.kind() == "binary_operator" {
        if let Some(op) = node.child_by_field_name("operator") {
            if node_text(op, source).trim() == "when" {
                if let (Some(left), Some(right)) = (
                    node.child_by_field_name("left"),
                    node.child_by_field_name("right"),
                ) {
                    return (left, Some(right));
                }
            }
        }
    }
    (node, None)
}

pub(super) fn is_default_arg(node: Node<'_>, source: &str) -> bool {
    if node.kind() == "binary_operator" {
        if let Some(op) = node.child_by_field_name("operator") {
            return node_text(op, source).trim() == r"\\";
        }
    }
    false
}

pub(super) struct ParsedDefHead<'tree> {
    pub(super) ident: String,
    pub(super) min_arity: usize,
    pub(super) max_arity: usize,
    pub(super) param_nodes: Vec<Node<'tree>>,
    pub(super) guard_node: Option<Node<'tree>>,
}

pub(super) fn parse_def_head<'tree>(
    call_node: Node<'tree>,
    source: &str,
) -> Option<ParsedDefHead<'tree>> {
    let args = call_positional_args(call_node);
    let first = *args.first()?;
    let (mut head, guard_node) = unwrap_when_head(first, source);
    if head.kind() == "block" {
        let mut cursor = head.walk();
        let found = head
            .named_children(&mut cursor)
            .find(|c| c.kind() != "comment");
        drop(cursor);
        if let Some(node) = found {
            head = node;
        }
    }
    match head.kind() {
        "identifier" => {
            let ident = node_text(head, source).trim().to_owned();
            if ident.is_empty() {
                return None;
            }
            Some(ParsedDefHead {
                ident,
                min_arity: 0,
                max_arity: 0,
                param_nodes: Vec::new(),
                guard_node,
            })
        }
        "call" => {
            let ident = call_target_name(head, source)?.to_owned();
            let raw_params = call_positional_args(head);
            // Exclude trailing keywords only when they belong to a single-line `do:`?
            // Wait: in `def foo(a, opts \\ [])`, `raw_params` are the parameters inside `(...)`.
            let max_arity = raw_params.len();
            let default_count = raw_params
                .iter()
                .filter(|p| is_default_arg(**p, source))
                .count();
            let min_arity = max_arity.saturating_sub(default_count);
            Some(ParsedDefHead {
                ident,
                min_arity,
                max_arity,
                param_nodes: raw_params,
                guard_node,
            })
        }
        "binary_operator" => {
            let op = head.child_by_field_name("operator")?;
            let ident = node_text(op, source).trim().to_owned();
            if ident.is_empty() {
                return None;
            }
            let mut param_nodes = Vec::with_capacity(2);
            if let Some(left) = head.child_by_field_name("left") {
                param_nodes.push(left);
            }
            if let Some(right) = head.child_by_field_name("right") {
                param_nodes.push(right);
            }
            let max_arity = param_nodes.len();
            let default_count = param_nodes
                .iter()
                .filter(|p| is_default_arg(**p, source))
                .count();
            let min_arity = max_arity.saturating_sub(default_count);
            Some(ParsedDefHead {
                ident,
                min_arity,
                max_arity,
                param_nodes,
                guard_node,
            })
        }
        "unary_operator" => {
            let op = head.child_by_field_name("operator")?;
            let ident = node_text(op, source).trim().to_owned();
            if ident.is_empty() {
                return None;
            }
            let mut param_nodes = Vec::with_capacity(1);
            if let Some(operand) = head.child_by_field_name("operand") {
                param_nodes.push(operand);
            }
            let max_arity = param_nodes.len();
            let default_count = param_nodes
                .iter()
                .filter(|p| is_default_arg(**p, source))
                .count();
            let min_arity = max_arity.saturating_sub(default_count);
            Some(ParsedDefHead {
                ident,
                min_arity,
                max_arity,
                param_nodes,
                guard_node,
            })
        }
        _ => None,
    }
}

pub(super) fn is_def_keyword(name: &str) -> bool {
    matches!(
        name,
        "def" | "defp" | "defmacro" | "defmacrop" | "defguard" | "defguardp" | "defdelegate"
    )
}

pub(super) fn extract_atom_name(node: Node<'_>, source: &str) -> Option<String> {
    let text = node_text(node, source).trim();
    if let Some(stripped) = text.strip_prefix(':') {
        let clean = strip_quotes(stripped).trim();
        if !clean.is_empty() {
            return Some(clean.to_owned());
        }
    }
    None
}

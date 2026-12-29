//! Container and declaration extraction for the Elixir analyzer.

use super::elixir::{ContainerKind, DirectiveSnapshot, LexicalScope};
use super::elixir_ast::*;
use super::elixir_directives::*;
use super::elixir_expr::scan_expr;
use super::elixir_patterns::*;
use crate::analyzer::common::{node_text, qualify, strip_quotes, truncate_snippet, FileBuilder};
use crate::analyzer::elixir_spec::{
    encode_elixir_macro_entry, encode_elixir_min_arity_entry, encode_elixir_private_entry,
    format_elixir_arity_name, normalize_elixir_module_name,
};
use crate::model::SymbolKind;
use std::collections::BTreeMap;
use std::rc::Rc;
use tree_sitter::Node;

pub(super) fn extract_container_body(
    builder: &mut FileBuilder<'_>,
    container: Node<'_>,
    owner_id: &str,
    kind: ContainerKind,
    scope: &mut LexicalScope,
    impl_ctx: Option<&ImplContext>,
) {
    let stmts = collect_body_statements(container);
    extract_statements(builder, &stmts, owner_id, kind, scope, impl_ctx, None);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn extract_statements(
    builder: &mut FileBuilder<'_>,
    stmts: &[Node<'_>],
    owner_id: &str,
    kind: ContainerKind,
    scope: &mut LexicalScope,
    impl_ctx: Option<&ImplContext>,
    describe: Option<&str>,
) {
    // Pass 1: register all local function/macro/guard/delegate definitions for forward refs & defaults.
    for stmt in stmts {
        if stmt.kind() == "call" {
            if let Some(kw) = call_target_name(*stmt, builder.source) {
                if is_def_keyword(kw) {
                    if let Some(head) = parse_def_head(*stmt, builder.source) {
                        scope.add_local_def(&head.ident, head.min_arity, head.max_arity);
                    }
                }
            }
        }
    }

    // Track clause groups in order of first appearance for multi-clause merging.
    let mut clause_groups: Vec<MergedClauseGroup<'_>> = Vec::new();
    let mut group_indices: BTreeMap<(String, usize), usize> = BTreeMap::new();

    // Snapshot only the mutable lexical directives per clause; `local_defs` is shared via `Rc`.
    let mut clause_scopes: Vec<(usize, Node<'_>, DirectiveSnapshot)> = Vec::new();

    for stmt in stmts {
        match stmt.kind() {
            "call" => {
                let kw = call_target_name(*stmt, builder.source).unwrap_or("");
                match kw {
                    "defmodule" => {
                        handle_defmodule(builder, *stmt, owner_id, scope);
                    }
                    "defprotocol" => {
                        handle_defprotocol(builder, *stmt, owner_id, scope);
                    }
                    "defimpl" => {
                        handle_defimpl(builder, *stmt, owner_id, scope);
                    }
                    "alias" => {
                        handle_alias(builder, *stmt, owner_id, scope);
                    }
                    "import" => {
                        handle_import(builder, *stmt, owner_id, scope);
                    }
                    "require" => {
                        handle_require(builder, *stmt, owner_id, scope);
                    }
                    "use" => {
                        handle_use(builder, *stmt, owner_id, scope);
                    }
                    "defstruct" | "defexception" => {
                        let args = call_positional_args(*stmt);
                        for arg in args {
                            scan_expr(builder, arg, owner_id, scope, 0);
                        }
                    }
                    "describe" if scope.is_test => {
                        let args = call_positional_args(*stmt);
                        let desc = args
                            .first()
                            .map(|n| strip_quotes(node_text(*n, builder.source)).to_owned());
                        let next_desc = desc.as_deref().or(describe);
                        let body = collect_call_body_nodes(*stmt, builder.source);
                        let mut describe_scope = scope.clone();
                        extract_statements(
                            builder,
                            &body,
                            owner_id,
                            kind,
                            &mut describe_scope,
                            impl_ctx,
                            next_desc,
                        );
                    }
                    "test" if scope.is_test => {
                        handle_exunit_test(builder, *stmt, owner_id, scope, describe);
                    }
                    "setup" | "setup_all" if scope.is_test => {
                        let mut setup_scope = scope.clone();
                        for pat in call_positional_args(*stmt) {
                            if pat.kind() != "keywords" {
                                scan_pattern_refs(builder, pat, owner_id, &mut setup_scope);
                                collect_pattern_vars(
                                    pat,
                                    builder.source,
                                    &mut setup_scope.bound_vars,
                                );
                            }
                        }
                        scan_call_body(builder, *stmt, owner_id, &setup_scope);
                    }
                    k if is_def_keyword(k) => {
                        if let Some(head) = parse_def_head(*stmt, builder.source) {
                            let key = (head.ident.clone(), head.max_arity);
                            let idx = match group_indices.get(&key) {
                                Some(&i) => i,
                                None => {
                                    let i = clause_groups.len();
                                    clause_groups.push(MergedClauseGroup {
                                        ident: head.ident,
                                        min_arity: head.min_arity,
                                        max_arity: head.max_arity,
                                        is_delegate: false,
                                        is_macro: matches!(
                                            k,
                                            "defmacro" | "defmacrop" | "defguard" | "defguardp"
                                        ),
                                        is_private: matches!(k, "defp" | "defmacrop" | "defguardp"),
                                        clauses: Vec::new(),
                                        first_node: *stmt,
                                        last_node: *stmt,
                                        delegate_target: None,
                                        delegate_as: None,
                                    });
                                    group_indices.insert(key, i);
                                    i
                                }
                            };
                            let group = &mut clause_groups[idx];
                            group.min_arity = group.min_arity.min(head.min_arity);
                            group.is_private =
                                group.is_private && matches!(k, "defp" | "defmacrop" | "defguardp");
                            if k == "defdelegate" {
                                let (delegate_target, delegate_as) =
                                    extract_delegate_target(*stmt, builder.source, scope);
                                group.is_delegate = true;
                                group.delegate_target = delegate_target;
                                group.delegate_as = delegate_as;
                            }
                            group.clauses.push(*stmt);
                            group.last_node = *stmt;
                            clause_scopes.push((idx, *stmt, scope.snapshot_directives()));
                        }
                    }
                    _ => {
                        scan_expr(builder, *stmt, owner_id, scope, 0);
                    }
                }
            }
            "unary_operator" => {
                if !handle_module_attribute(builder, *stmt, owner_id, scope) {
                    scan_expr(builder, *stmt, owner_id, scope, 0);
                }
            }
            _ => {
                scan_expr(builder, *stmt, owner_id, scope, 0);
            }
        }
    }

    // Emit one merged symbol per (ident, max_arity) group.
    let mut group_sym_ids: Vec<String> = Vec::with_capacity(clause_groups.len());
    let sym_kind = match kind {
        ContainerKind::Protocol | ContainerKind::Impl => SymbolKind::Method,
        ContainerKind::TopLevel | ContainerKind::Module => SymbolKind::Function,
    };

    for group in &clause_groups {
        let name = format_elixir_arity_name(&group.ident, group.max_arity);
        let qname = if let Some(ictx) = impl_ctx {
            format!("{}::{}", ictx.scope_prefix, name)
        } else {
            qualify(scope.enclosing_module.as_deref(), &name)
        };
        let sym_id = builder.add_symbol(
            group.first_node,
            owner_id,
            sym_kind,
            name.clone(),
            qname,
            scope.is_test,
        );

        // Merge span and snippet across first..=last clause (O(1) on newly appended symbol).
        if group.clauses.len() > 1 {
            let end_line = group.last_node.end_position().row + 1;
            let start_byte = group.first_node.start_byte();
            let end_byte = group.last_node.end_byte();
            if let Some(sym) = builder.symbols.last_mut().filter(|s| s.id == sym_id) {
                sym.end_line = end_line;
                if let Some(merged_slice) = builder.source.get(start_byte..end_byte) {
                    sym.snippet = truncate_snippet(merged_slice, 4000);
                }
            }
        }

        if let Some(ictx) = impl_ctx {
            let iface_method = format!("{}::{}", ictx.proto_qname, name);
            builder.add_plain_ref(&sym_id, "implements_method", iface_method);
        }

        if group.min_arity < group.max_arity {
            let (k, v) = encode_elixir_min_arity_entry(&sym_id, group.min_arity);
            builder.add_import_alias(k, v);
        }

        if group.is_macro {
            let (k, v) = encode_elixir_macro_entry(&sym_id);
            builder.add_import_alias(k, v);
        }

        if group.is_private {
            let (k, v) = encode_elixir_private_entry(&sym_id);
            builder.add_import_alias(k, v);
        }

        if group.is_delegate {
            if let Some(target_mod) = &group.delegate_target {
                let target_fn = group.delegate_as.as_deref().unwrap_or(&group.ident);
                let target = format!(
                    "{target_mod}::{}",
                    format_elixir_arity_name(target_fn, group.max_arity)
                );
                builder.add_plain_ref(&sym_id, "calls", target);
            }
        }

        group_sym_ids.push(sym_id);
    }

    // Scan every clause's parameter patterns, guards, and body using the merged symbol ID.
    let shared_local_defs = Rc::clone(&scope.local_defs);
    let enclosing_module = scope.enclosing_module.clone();
    for (group_idx, clause_node, directive_snap) in clause_scopes {
        let sym_id = &group_sym_ids[group_idx];
        let mut clause_scope = LexicalScope::from_snapshot(
            enclosing_module.clone(),
            Rc::clone(&shared_local_defs),
            directive_snap,
        );
        if let Some(head) = parse_def_head(clause_node, builder.source) {
            for param in head.param_nodes {
                scan_pattern_refs(builder, param, sym_id, &mut clause_scope);
                collect_pattern_vars(param, builder.source, &mut clause_scope.bound_vars);
            }
            if let Some(guard) = head.guard_node {
                scan_expr(builder, guard, sym_id, &mut clause_scope, 0);
            }
        }
        scan_call_body(builder, clause_node, sym_id, &clause_scope);
    }
}

pub(super) fn extract_delegate_target(
    call_node: Node<'_>,
    source: &str,
    scope: &LexicalScope,
) -> (Option<String>, Option<String>) {
    let args = call_positional_args(call_node);
    let target_mod = find_keyword_value(&args, source, "to")
        .map(|n| scope.resolve_module(node_text(n, source)))
        .filter(|s| !s.is_empty());
    let target_as =
        find_keyword_value(&args, source, "as").and_then(|n| extract_atom_name(n, source));
    (target_mod, target_as)
}

pub(super) struct DeclaredModuleName {
    pub(super) short_name: String,
    pub(super) qname: String,
    pub(super) implicit_alias: Option<(String, String)>,
}

pub(super) fn resolve_declared_module_name(
    raw_text: &str,
    parent_enclosing: Option<&str>,
) -> Option<DeclaredModuleName> {
    let trimmed = raw_text.trim();
    let is_absolute = trimmed.starts_with("Elixir.");
    let raw_name = normalize_elixir_module_name(trimmed);
    if raw_name.is_empty() {
        return None;
    }
    let last_seg = |s: &str| s.rsplit("::").next().unwrap_or(s).to_owned();
    if is_absolute {
        return Some(DeclaredModuleName {
            short_name: last_seg(&raw_name),
            qname: raw_name,
            implicit_alias: None,
        });
    }
    if let Some(suffix) = raw_name.strip_prefix("__MODULE__::") {
        let qname = qualify(parent_enclosing, suffix);
        return Some(DeclaredModuleName {
            short_name: last_seg(suffix),
            qname,
            implicit_alias: None,
        });
    }
    if raw_name == "__MODULE__" {
        let qname = parent_enclosing?.to_owned();
        if qname.is_empty() {
            return None;
        }
        return Some(DeclaredModuleName {
            short_name: last_seg(&qname),
            qname,
            implicit_alias: None,
        });
    }
    let qname = qualify(parent_enclosing, &raw_name);
    let implicit_alias = parent_enclosing.and_then(|parent_mod| {
        let first_seg = raw_name.split("::").next()?;
        (!first_seg.is_empty())
            .then(|| (first_seg.to_owned(), format!("{parent_mod}::{first_seg}")))
    });
    Some(DeclaredModuleName {
        short_name: last_seg(&raw_name),
        qname,
        implicit_alias,
    })
}

pub(super) fn handle_defmodule(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    owner_id: &str,
    parent_scope: &mut LexicalScope,
) {
    let args = call_positional_args(call_node);
    let Some(name_node) = args.first() else {
        return;
    };
    let raw_text = node_text(*name_node, builder.source);
    let Some(decl) =
        resolve_declared_module_name(raw_text, parent_scope.enclosing_module.as_deref())
    else {
        return;
    };
    if let Some((alias_short, alias_full)) = decl.implicit_alias {
        parent_scope.add_alias(alias_short, alias_full);
    }
    let short_name = decl.short_name;
    let qname = decl.qname;
    let body_stmts = collect_module_statements(call_node, builder.source);

    let sym_kind = if is_struct_or_exception_decl(&body_stmts, builder.source) {
        SymbolKind::Struct
    } else {
        SymbolKind::Module
    };
    let is_test = parent_scope.is_test
        || has_use_exunit_case(&body_stmts, builder.source, parent_scope, &qname);
    let mod_id = builder.add_symbol(
        call_node,
        owner_id,
        sym_kind,
        short_name,
        qname.clone(),
        is_test,
    );

    let mut mod_scope = LexicalScope::child_container(parent_scope, Some(qname), is_test);
    extract_statements(
        builder,
        &body_stmts,
        &mod_id,
        ContainerKind::Module,
        &mut mod_scope,
        None,
        None,
    );
}

pub(super) fn handle_defprotocol(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    owner_id: &str,
    parent_scope: &mut LexicalScope,
) {
    let args = call_positional_args(call_node);
    let Some(name_node) = args.first() else {
        return;
    };
    let raw_text = node_text(*name_node, builder.source);
    let Some(decl) =
        resolve_declared_module_name(raw_text, parent_scope.enclosing_module.as_deref())
    else {
        return;
    };
    if let Some((alias_short, alias_full)) = decl.implicit_alias {
        parent_scope.add_alias(alias_short, alias_full);
    }
    let short_name = decl.short_name;
    let qname = decl.qname;
    let body_stmts = collect_module_statements(call_node, builder.source);

    let proto_id = builder.add_symbol(
        call_node,
        owner_id,
        SymbolKind::Interface,
        short_name,
        qname.clone(),
        parent_scope.is_test,
    );
    let mut proto_scope =
        LexicalScope::child_container(parent_scope, Some(qname), parent_scope.is_test);
    extract_statements(
        builder,
        &body_stmts,
        &proto_id,
        ContainerKind::Protocol,
        &mut proto_scope,
        None,
        None,
    );
}

pub(super) fn handle_defimpl(
    builder: &mut FileBuilder<'_>,
    call_node: Node<'_>,
    owner_id: &str,
    parent_scope: &LexicalScope,
) {
    let args = call_positional_args(call_node);
    let Some(proto_node) = args.first() else {
        return;
    };
    let proto_qname = parent_scope.resolve_module(node_text(*proto_node, builder.source));
    if proto_qname.is_empty() {
        return;
    }
    builder.add_plain_ref(owner_id, "implements", proto_qname.clone());

    let mut targets = Vec::new();
    if let Some(for_node) = find_keyword_value(&args, builder.source, "for") {
        if for_node.kind() == "list" {
            let mut cursor = for_node.walk();
            for item in for_node.named_children(&mut cursor) {
                if item.kind() == "comment" {
                    continue;
                }
                let resolved = parent_scope.resolve_module(node_text(item, builder.source));
                if !resolved.is_empty() {
                    builder.add_plain_ref(owner_id, "references", resolved.clone());
                    targets.push(resolved);
                }
            }
        } else {
            let resolved = parent_scope.resolve_module(node_text(for_node, builder.source));
            if !resolved.is_empty() {
                builder.add_plain_ref(owner_id, "references", resolved.clone());
                targets.push(resolved);
            }
        }
    } else if let Some(enclosing) = &parent_scope.enclosing_module {
        targets.push(enclosing.clone());
    }

    let proto_dotted = proto_qname.replace("::", ".");
    let scope_prefix = format!("{}[{proto_dotted}]", targets.join(","));
    let impl_ctx = ImplContext {
        proto_qname,
        scope_prefix,
    };

    let body_stmts = collect_module_statements(call_node, builder.source);
    let mut impl_scope = LexicalScope::child_container(
        parent_scope,
        Some(impl_ctx.scope_prefix.clone()),
        parent_scope.is_test,
    );
    extract_statements(
        builder,
        &body_stmts,
        owner_id,
        ContainerKind::Impl,
        &mut impl_scope,
        Some(&impl_ctx),
        None,
    );
}

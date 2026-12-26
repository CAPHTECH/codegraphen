//! Rust `use`-declaration tree expansion into individual leaf import paths and aliases.

use crate::analyzer::common::{is_ident, node_text, normalize_inline, FileBuilder};
use std::collections::BTreeSet;
use tree_sitter::Node;

pub(crate) fn collect_use_aliases(
    node: Node<'_>,
    source: &str,
    prefix: &str,
    b: &mut FileBuilder<'_>,
    paths: &mut BTreeSet<String>,
) {
    let mut push = |p: String| {
        if !p.is_empty() {
            paths.insert(p);
        }
    };
    match node.kind() {
        "self" => {
            if let Some(last) = prefix
                .rsplit("::")
                .next()
                .filter(|l| is_ident(l) && !matches!(*l, "crate" | "self" | "super"))
            {
                b.add_import_alias(last.to_owned(), prefix.to_owned());
            }
            push(prefix.to_owned());
        }
        "identifier" => {
            let name = normalize_inline(node_text(node, source));
            let full = join_use_path(prefix, &name);
            if !name.is_empty() && !full.is_empty() {
                b.add_import_alias(name, full.clone());
            }
            push(full);
        }
        "scoped_identifier" => {
            let full = join_use_path(prefix, &normalize_inline(node_text(node, source)));
            if let Some(last) = full.rsplit("::").next().filter(|l| is_ident(l)) {
                b.add_import_alias(last.to_owned(), full.clone());
            }
            push(full);
        }
        "use_as_clause" => {
            if let (Some(pn), Some(an)) = (
                node.child_by_field_name("path"),
                node.child_by_field_name("alias"),
            ) {
                let (alias, full) = (
                    normalize_inline(node_text(an, source)),
                    join_use_path(prefix, &normalize_inline(node_text(pn, source))),
                );
                if is_ident(&alias) && !full.is_empty() {
                    b.add_import_alias(alias, full.clone());
                }
                push(full);
            }
        }
        "use_wildcard" => {
            let raw = normalize_inline(node_text(node, source));
            let full = join_use_path(prefix, raw.trim_end_matches('*').trim_end_matches(':'));
            push(full);
        }
        "scoped_use_list" => {
            let next = node
                .child_by_field_name("path")
                .map(|p| join_use_path(prefix, &normalize_inline(node_text(p, source))))
                .unwrap_or_else(|| prefix.to_owned());
            if let Some(list) = node.child_by_field_name("list") {
                collect_use_aliases(list, source, &next, b, paths);
            }
        }
        "use_list" => {
            let mut c = node.walk();
            for it in node.named_children(&mut c) {
                collect_use_aliases(it, source, prefix, b, paths);
            }
        }
        _ => {}
    }
}

fn join_use_path(prefix: &str, seg: &str) -> String {
    let seg = seg.trim();
    if seg.is_empty() || seg == "self" {
        prefix.to_owned()
    } else if prefix.is_empty() {
        seg.to_owned()
    } else {
        format!("{prefix}::{seg}")
    }
}

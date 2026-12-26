//! Rust `use`-declaration tree expansion into individual leaf import paths and aliases.

use crate::analyzer::common::{is_ident, node_text, normalize_inline, FileBuilder};
use crate::model::SymbolRefTarget;
use std::collections::{BTreeMap, BTreeSet};
use tree_sitter::Node;

pub(crate) fn collect_use_aliases(
    node: Node<'_>,
    source: &str,
    prefix: &str,
    b: &mut FileBuilder<'_>,
    paths: &mut BTreeSet<String>,
) {
    collect_use_aliases_into(node, source, prefix, &mut b.import_aliases, paths);
}

pub(crate) fn collect_use_aliases_into(
    node: Node<'_>,
    source: &str,
    prefix: &str,
    aliases: &mut BTreeMap<String, String>,
    paths: &mut BTreeSet<String>,
) {
    let insert = |aliases: &mut BTreeMap<String, String>, local: String, target: String| {
        let l = normalize_inline(&local);
        let t = normalize_inline(&target);
        if !l.is_empty() && !t.is_empty() {
            aliases.insert(l, t);
        }
    };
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
                insert(aliases, last.to_owned(), prefix.to_owned());
            }
            push(prefix.to_owned());
        }
        "identifier" => {
            let name = normalize_inline(node_text(node, source));
            let full = join_use_path(prefix, &name);
            if !name.is_empty() && !full.is_empty() {
                insert(aliases, name, full.clone());
            }
            push(full);
        }
        "scoped_identifier" => {
            let full = join_use_path(prefix, &normalize_inline(node_text(node, source)));
            if let Some(last) = full.rsplit("::").next().filter(|l| is_ident(l)) {
                insert(aliases, last.to_owned(), full.clone());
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
                    insert(aliases, alias, full.clone());
                }
                push(full);
            }
        }
        "use_wildcard" => {
            let raw = normalize_inline(node_text(node, source));
            let full = join_use_path(prefix, raw.trim_end_matches('*').trim_end_matches(':'));
            if !full.is_empty() {
                insert(aliases, format!("__glob__:{full}"), full.clone());
            }
            push(full);
        }
        "scoped_use_list" => {
            let next = node
                .child_by_field_name("path")
                .map(|p| join_use_path(prefix, &normalize_inline(node_text(p, source))))
                .unwrap_or_else(|| prefix.to_owned());
            if let Some(list) = node.child_by_field_name("list") {
                collect_use_aliases_into(list, source, &next, aliases, paths);
            }
        }
        "use_list" => {
            let mut c = node.walk();
            for it in node.named_children(&mut c) {
                collect_use_aliases_into(it, source, prefix, aliases, paths);
            }
        }
        _ => {}
    }
}

/// Expands a non-method, non-`self` target using block-local `use` aliases without
/// leaking those aliases into file-wide `import_aliases` (B1).
pub(crate) fn expand_local_alias(
    target: &mut SymbolRefTarget,
    local_aliases: &BTreeMap<String, String>,
) {
    if local_aliases.is_empty() || target.is_method_call || target.is_self_call {
        return;
    }
    if !target.name.contains("::") {
        if let Some(aliased) = local_aliases.get(&target.name) {
            target.name = aliased.clone();
        } else if let Some(glob_path) =
            crate::sync_sinks::glob_stdlib_canonical(&target.name, local_aliases)
        {
            target.name = glob_path;
        }
        return;
    }
    let trimmed = target.name.trim_start_matches("::");
    if let Some((head, rest)) = trimmed.split_once("::") {
        if let Some(aliased) = local_aliases.get(head) {
            target.name = format!("{aliased}::{rest}");
        }
    }
}

pub(crate) fn collect_block_local_aliases(
    block: Node<'_>,
    source: &str,
    parent: &BTreeMap<String, String>,
    builder: &mut FileBuilder<'_>,
    caller_id: &str,
) -> Option<BTreeMap<String, String>> {
    let mut cursor = block.walk();
    let mut scoped: Option<BTreeMap<String, String>> = None;
    for child in block.named_children(&mut cursor) {
        if child.kind() != "use_declaration" {
            continue;
        }
        if let Some(arg) = child.child_by_field_name("argument") {
            let map = scoped.get_or_insert_with(|| parent.clone());
            let mut paths = BTreeSet::new();
            collect_use_aliases_into(arg, source, "", map, &mut paths);
            for p in paths {
                builder.add_plain_ref(caller_id, "imports", p);
            }
        }
    }
    scoped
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

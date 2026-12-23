//! Shared ultra-compact text formatters for CLI and MCP tool responses.

use crate::model::{
    CallPathResult, HopNode, RelationEdge, SearchHit, SymbolBrief, SymbolContext, SymbolPayload,
};
use std::collections::BTreeMap;
use std::fmt::Write;

/// Formats a compact file outline listing every non-file symbol by line order.
#[must_use]
pub fn format_outline(rel_path: &str, items: &[SymbolPayload], signatures_only: bool) -> String {
    if items.is_empty() {
        return format!("{rel_path}: (no symbols)");
    }
    let mut out = format!("{rel_path} ({}):", items.len());
    for item in items {
        let range = if item.start_line == item.end_line {
            format!("{}", item.start_line)
        } else {
            format!("{}-{}", item.start_line, item.end_line)
        };
        let test_tag = if item.is_test { " [test]" } else { "" };
        if signatures_only {
            let _ = write!(out, "\n  {range} {}{test_tag}", item.signature);
        } else {
            let _ = write!(
                out,
                "\n  {range} [{}] {}{test_tag}",
                item.kind, item.qualified_name
            );
        }
    }
    out
}

/// Formats ranked search results compactly (with optional full cell IDs).
#[must_use]
pub fn format_search(hits: &[SearchHit], show_ids: bool) -> String {
    if hits.is_empty() {
        return "no matches".to_owned();
    }
    let mut out = String::new();
    for (idx, hit) in hits.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let loc = fmt_loc(hit.rel_path.as_deref(), hit.start_line);
        if show_ids {
            let _ = write!(out, "{} [{}] {} ({loc})", hit.id, hit.kind, hit.label);
        } else {
            let _ = write!(out, "{} [{}] ({loc})", hit.label, hit.kind);
        }
    }
    out
}

/// Formats a single symbol context with same-file path elision and relation grouping.
#[must_use]
pub fn format_context(ctx: &SymbolContext, signatures_only: bool) -> String {
    let mut out = String::new();
    let self_path = ctx.payload.as_ref().map(|p| p.rel_path.as_str());
    if let Some(p) = &ctx.payload {
        let _ = writeln!(
            out,
            "{} [{}] ({}:{}-{})",
            p.qualified_name, p.kind, p.rel_path, p.start_line, p.end_line
        );
        if signatures_only {
            out.push_str(&p.signature);
        } else {
            out.push_str(&p.snippet);
        }
    } else {
        let _ = write!(out, "{} ({})", ctx.id, ctx.cell_type);
    }

    append_grouped_edges(&mut out, "in", &ctx.incoming, self_path);
    append_grouped_edges(&mut out, "out", &ctx.outgoing, self_path);

    if ctx.tests_omitted > 0 || ctx.unresolved_omitted > 0 {
        let mut hidden = Vec::new();
        if ctx.tests_omitted > 0 {
            hidden.push(format!("+{} test", ctx.tests_omitted));
        }
        if ctx.unresolved_omitted > 0 {
            hidden.push(format!("+{} unresolved", ctx.unresolved_omitted));
        }
        let _ = write!(out, "\n({} hidden)", hidden.join(", "));
    }
    out
}

/// Formats a combined brief (context + d2+ reverse callers grouped by file).
#[must_use]
pub fn format_brief(brief: &SymbolBrief, signatures_only: bool) -> String {
    let mut out = format_context(&brief.context, signatures_only);
    let deep: Vec<HopNode> = brief
        .callers
        .iter()
        .filter(|node| node.depth > 1)
        .cloned()
        .collect();
    if !deep.is_empty() {
        out.push_str("\ncallers (d2+):\n");
        out.push_str(&format_hops_grouped(&deep));
    }
    out
}

/// Formats N-hop callers or callees grouped by file path to eliminate repetition.
#[must_use]
pub fn format_hops_grouped(nodes: &[HopNode]) -> String {
    if nodes.is_empty() {
        return "no related symbols found".to_owned();
    }
    let mut by_file: BTreeMap<String, Vec<&HopNode>> = BTreeMap::new();
    for node in nodes {
        let key = node
            .rel_path
            .clone()
            .unwrap_or_else(|| "unresolved".to_owned());
        by_file.entry(key).or_default().push(node);
    }
    let mut groups: Vec<(usize, String, Vec<&HopNode>)> = by_file
        .into_iter()
        .map(|(path, mut list)| {
            list.sort_by(|a, b| {
                a.depth
                    .cmp(&b.depth)
                    .then_with(|| a.start_line.cmp(&b.start_line))
                    .then_with(|| a.label.cmp(&b.label))
            });
            let min_depth = list.first().map_or(usize::MAX, |n| n.depth);
            (min_depth, path, list)
        })
        .collect();
    groups.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut out = String::new();
    for (g_idx, (_, path, list)) in groups.iter().enumerate() {
        if g_idx > 0 {
            out.push('\n');
        }
        let _ = write!(out, "{path}:");
        let mut by_depth: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        for node in list {
            let item = match node.start_line {
                Some(line) => format!("{}:{line}", node.label),
                None => node.label.clone(),
            };
            by_depth.entry(node.depth).or_default().push(item);
        }
        for (d_idx, (depth, items)) in by_depth.iter().enumerate() {
            if d_idx > 0 {
                out.push_str(" |");
            }
            let _ = write!(out, " d{depth} {}", items.join(", "));
        }
    }
    out
}

/// Formats a shortest path with consecutive same-file path elision.
#[must_use]
pub fn format_path(result: &CallPathResult) -> String {
    if !result.reachable {
        return "no path found".to_owned();
    }
    let mut prev_path: Option<&str> = None;
    let mut parts = Vec::with_capacity(result.nodes.len());
    for node in &result.nodes {
        let cur_path = node.rel_path.as_deref();
        let loc = match (cur_path, node.start_line) {
            (Some(p), Some(line)) if prev_path == Some(p) => format!(":{line}"),
            (Some(p), Some(line)) => format!("{p}:{line}"),
            _ => "unresolved".to_owned(),
        };
        parts.push(format!("{} ({loc})", node.label));
        prev_path = cur_path;
    }
    parts.join(" -> ")
}

fn append_grouped_edges(
    out: &mut String,
    dir_label: &str,
    edges: &[RelationEdge],
    self_path: Option<&str>,
) {
    if edges.is_empty() {
        return;
    }
    let mut by_rel: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for edge in edges {
        let loc = match (edge.peer_path.as_deref(), edge.peer_line) {
            (Some(p), Some(line)) if self_path == Some(p) => format!(":{line}"),
            (Some(p), Some(line)) => format!("{p}:{line}"),
            _ => "unresolved".to_owned(),
        };
        by_rel
            .entry(edge.relation_type.as_str())
            .or_default()
            .push(format!("{} ({loc})", edge.peer_label));
    }
    for (rel, items) in by_rel {
        let _ = write!(out, "\n{dir_label} {rel}: {}", items.join(", "));
    }
}

fn fmt_loc(path: Option<&str>, line: Option<usize>) -> String {
    match (path, line) {
        (Some(p), Some(l)) => format!("{p}:{l}"),
        _ => "unresolved".to_owned(),
    }
}

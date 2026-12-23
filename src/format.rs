//! Shared ultra-compact text formatters for CLI and MCP tool responses.

use crate::model::{
    AuditReport, CallPathResult, HopNode, ImpactReport, RelationEdge, SearchHit, SymbolBrief,
    SymbolContext, SymbolPayload, VerifyReport,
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

/// Formats N-hop callers or callees grouped by file path with an optional hidden-test notice.
#[must_use]
pub fn format_hops_grouped_with_note(nodes: &[HopNode], omitted_tests: usize) -> String {
    let mut out = format_hops_grouped(nodes);
    if omitted_tests > 0 {
        let _ = write!(
            out,
            "\n(+{omitted_tests} direct test caller(s) hidden; pass --include-tests or use `impact`)"
        );
    }
    out
}

/// Formats a HigherGraphen impact report clearly separating definite callers,
/// non-definite candidates, spec/doc links, obstructions, and closure status.
#[must_use]
pub fn format_impact(report: &ImpactReport) -> String {
    let mut out = String::new();
    let loc = fmt_loc(report.target_path.as_deref(), report.target_line);
    let _ = write!(
        out,
        "{} ({loc}) | status: {}",
        report.target_label, report.coverage_status
    );

    let _ = write!(
        out,
        "\nprod callers ({}):",
        report.definite_prod_callers.len()
    );
    if !report.definite_prod_callers.is_empty() {
        let _ = write!(
            out,
            "\n{}",
            format_hops_grouped(&report.definite_prod_callers)
        );
    }

    let _ = write!(
        out,
        "\ntest callers ({}):",
        report.definite_test_callers.len()
    );
    if !report.definite_test_callers.is_empty() {
        let _ = write!(
            out,
            "\n{}",
            format_hops_grouped(&report.definite_test_callers)
        );
    }

    if !report.candidate_callers.is_empty() {
        let _ = write!(
            out,
            "\ncandidates ({}, non-definite):",
            report.candidate_callers.len()
        );
        for cand in &report.candidate_callers {
            let cloc = fmt_loc(cand.rel_path.as_deref(), cand.start_line);
            let test_tag = if cand.is_test { " [test]" } else { "" };
            let _ = write!(
                out,
                "\n  {} ({cloc}) [{} {}%]{test_tag}",
                cand.label, cand.relation_type, cand.confidence_pct
            );
        }
    }

    if !report.spec_references.is_empty() {
        let _ = write!(out, "\nspec/doc links ({}):", report.spec_references.len());
        for link in &report.spec_references {
            let sloc = fmt_loc(link.rel_path.as_deref(), link.start_line);
            let _ = write!(out, "\n  {} [{}] ({sloc})", link.label, link.kind);
        }
    }

    if !report.obstructions.is_empty() {
        let _ = write!(out, "\nobstructions ({}):", report.obstructions.len());
        for obs in &report.obstructions {
            let _ = write!(
                out,
                "\n  [{:?}] {}: {}",
                obs.severity, obs.id, obs.explanation.summary
            );
            if let Some(ref details) = obs.explanation.details {
                let _ = write!(out, " ({details})");
            }
        }
    }

    if !report.completion_candidates.is_empty() {
        let _ = write!(
            out,
            "\ncompletions ({}):",
            report.completion_candidates.len()
        );
        for cand in &report.completion_candidates {
            let _ = write!(out, "\n  - {}", cand.suggested_structure.summary);
        }
    }
    out
}

/// Formats a HigherGraphen `ModelChecker` verification report.
#[must_use]
pub fn format_verify(report: &VerifyReport) -> String {
    let mut out = format!(
        "[{}] {} ({} states, {} edges)\n{}",
        report.mode,
        report.status.to_uppercase(),
        report.explored_states,
        report.explored_edges,
        report.message
    );
    if !report.witness_nodes.is_empty() {
        let dummy = CallPathResult {
            reachable: true,
            cell_ids: Vec::new(),
            nodes: report.witness_nodes.clone(),
            incidence_ids: Vec::new(),
        };
        let _ = write!(out, "\nwitness: {}", format_path(&dummy));
    }
    out
}

/// Formats a repository-wide HigherGraphen `IncidenceConsistencyEngine` audit report.
#[must_use]
pub fn format_audit(report: &AuditReport) -> String {
    let mut out = format!(
        "audit {} | cells: {} | incidences: {} | ambiguous_edges: {} | skipped_files: {} | obstructions: {}",
        report.space_id,
        report.checked_cells,
        report.checked_incidences,
        report.ambiguous_call_edges,
        report.skipped_files.len(),
        report.obstructions.len()
    );
    if !report.unindexed_extensions.is_empty() {
        let mut exts: Vec<(&String, &usize)> = report.unindexed_extensions.iter().collect();
        exts.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let summary: Vec<String> = exts
            .into_iter()
            .take(10)
            .map(|(ext, count)| format!(".{ext} ({count})"))
            .collect();
        let _ = write!(out, "\nunindexed: {}", summary.join(", "));
    }
    if !report.obstructions.is_empty() {
        out.push_str("\nobstructions:");
        for obs in report.obstructions.iter().take(20) {
            let _ = write!(
                out,
                "\n  [{:?}] {}: {}",
                obs.severity, obs.id, obs.explanation.summary
            );
        }
        if report.obstructions.len() > 20 {
            let _ = write!(out, "\n  ... (+{} more)", report.obstructions.len() - 20);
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

//! Shared ultra-compact text formatters for CLI and MCP tool responses.

use crate::model::{
    AuditReport, CallPathResult, CutReport, DiffImpactReport, HopNode, ImpactReport,
    OverviewReport, RelationEdge, ResolutionMutationResult, ResolutionRecord, SearchHit,
    SymbolBrief, SymbolContext, SymbolPayload, VerifyReport,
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
    format_hops_grouped_with_notes(nodes, omitted_tests, 0)
}

/// Formats N-hop callers grouped by file path with hidden test and omitted candidate notices.
#[must_use]
pub fn format_hops_grouped_with_notes(
    nodes: &[HopNode],
    omitted_tests: usize,
    omitted_candidates: usize,
) -> String {
    let mut out = format_hops_grouped(nodes);
    if omitted_tests > 0 && omitted_candidates > 0 {
        let _ = write!(
            out,
            "\n(+{omitted_tests} direct test caller(s), +{omitted_candidates} non-definite candidate caller(s) omitted; pass --include-tests or use `impact`)"
        );
    } else if omitted_tests > 0 {
        let _ = write!(
            out,
            "\n(+{omitted_tests} direct test caller(s) hidden; pass --include-tests or use `impact`)"
        );
    } else if omitted_candidates > 0 {
        let _ = write!(
            out,
            "\n(+{omitted_candidates} non-definite candidate caller(s) omitted; use `impact` to inspect)"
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

    if report.truncated_callers > 0 {
        let total_prod = report
            .total_prod_callers
            .max(report.definite_prod_callers.len());
        let total_test = report
            .total_test_callers
            .max(report.definite_test_callers.len());
        let _ = write!(
            out,
            "\nsummary: {total_prod} prod callers, {total_test} test callers ({} raw callers omitted)",
            report.truncated_callers
        );
        if !report.definite_prod_callers.is_empty()
            && report.definite_prod_callers.len() == total_prod
        {
            let _ = write!(out, "\nprod callers ({total_prod}):");
            let _ = write!(
                out,
                "\n{}",
                format_hops_grouped(&report.definite_prod_callers)
            );
        }
        if !report.dominator_summary.is_empty() {
            let _ = write!(out, "\ndominators ({}):", report.dominator_summary.len());
            for node in &report.dominator_summary {
                let dloc = fmt_loc(node.rel_path.as_deref(), node.start_line);
                let dom_tag = node
                    .via_relation
                    .strip_prefix("dominates:")
                    .map(|n| format!(" [dom {n}]"))
                    .unwrap_or_default();
                let _ = write!(out, "\n  {} ({dloc}) d{}{dom_tag}", node.label, node.depth);
            }
        }
        if !report.boundary_summary.is_empty() {
            let _ = write!(out, "\nboundary ({}):", report.boundary_summary.len());
            let _ = write!(out, "\n{}", format_hops_grouped(&report.boundary_summary));
        }
    } else {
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

    if !report.propagated_possible_callers.is_empty() {
        let _ = write!(
            out,
            "\npossible callers (multi-hop, {}):",
            report.propagated_possible_callers.len()
        );
        let _ = write!(
            out,
            "\n{}",
            format_hops_grouped(&report.propagated_possible_callers)
        );
    }

    if report.soundness_status == "unknown" || !report.loss_regions.is_empty() {
        let _ = write!(out, "\nsoundness: {}", report.soundness_status);
        if !report.loss_regions.is_empty() {
            let _ = write!(out, " ({})", report.loss_regions.join("; "));
        }
    }

    if !report.recommended_observations.is_empty() {
        let _ = write!(
            out,
            "\nnext best check ({}):",
            report.recommended_observations.len()
        );
        for rec in &report.recommended_observations {
            let rloc = fmt_loc(rec.rel_path.as_deref(), rec.start_line);
            let snip = rec
                .site_snippet
                .as_deref()
                .map(|s| format!(" | `{s}`"))
                .unwrap_or_default();
            let _ = write!(
                out,
                "\n  {} ({rloc}) [gain={:.3}, net={:.3}] {}{snip}",
                rec.label, rec.expected_information_gain, rec.net_value, rec.reason
            );
        }
    }

    if let Some(ref plan) = report.minimal_test_plan {
        if plan.total_reachable_tests > 0 || !plan.uncovered_targets.is_empty() {
            let targets_tag = if plan.direct_targets_total > 0 {
                format!(
                    ", targets {}/{}",
                    plan.direct_targets_covered, plan.direct_targets_total
                )
            } else {
                String::new()
            };
            let depth_tag = if plan.searched_depth > 0 {
                if plan.auto_deepened {
                    format!(", auto-depth<={}", plan.searched_depth)
                } else {
                    format!(", depth<={}", plan.searched_depth)
                }
            } else {
                String::new()
            };
            let _ = write!(
                out,
                "\nminimal tests ({}/{} reachable{targets_tag}{depth_tag}, weight {}/{}):",
                plan.selected_tests.len(),
                plan.total_reachable_tests,
                plan.covered_weight,
                plan.total_weight
            );
            for t in &plan.selected_tests {
                let tloc = fmt_loc(t.rel_path.as_deref(), t.start_line);
                let changed_tag = if t.co_changed { " [changed]" } else { "" };
                let _ = write!(
                    out,
                    "\n  {} ({tloc}) d{}{changed_tag} covers=[{}]",
                    t.label,
                    t.min_depth,
                    t.covers_labels.join(", ")
                );
            }
            for cmd in &plan.suggested_test_commands {
                let _ = write!(out, "\n  run: {cmd}");
            }
            if !plan.uncovered_targets.is_empty() {
                if plan.direct_targets_total == 0
                    || plan.direct_targets_covered < plan.direct_targets_total
                {
                    let next_depth = plan.searched_depth.max(6) + 4;
                    let _ = write!(
                        out,
                        "\n  uncovered: {} (pass --depth {next_depth} to search deeper)",
                        plan.uncovered_targets.join(", ")
                    );
                } else {
                    let _ = write!(out, "\n  uncovered: {}", plan.uncovered_targets.join(", "));
                }
            }
        }
    }

    if !report.behavioral_equiv_members.is_empty() {
        let _ = write!(
            out,
            "\nequiv class: {}",
            report.behavioral_equiv_members.join(", ")
        );
    }
    if !report.federated_callers.is_empty() {
        let _ = write!(
            out,
            "\ndownstream repos ({}):",
            report.federated_callers.len()
        );
        for fc in report.federated_callers.iter().take(8) {
            let loc = fmt_loc(fc.rel_path.as_deref(), fc.start_line);
            let _ = write!(
                out,
                "\n  [{}] {} ({loc}) [{}]",
                fc.repo_name, fc.label, fc.relation_type
            );
        }
    }
    if let Some(ref cert) = report.soundness_certificate {
        if cert.indirect_site_count > 0 {
            let _ = write!(
                out,
                "\nsoundness: direct={} | indirect_sites={}",
                cert.direct_status, cert.indirect_site_count
            );
            for site in cert.indirect_sites.iter().take(4) {
                let _ = write!(out, "\n  {site}");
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

/// Formats a unified change-set impact report (`diff-impact`).
#[must_use]
pub fn format_diff_impact(report: &DiffImpactReport) -> String {
    let target_summary = if report.targets.len() > 8 {
        let mut by_file: BTreeMap<&str, usize> = BTreeMap::new();
        for t in &report.targets {
            let key = t
                .rel_path
                .as_deref()
                .and_then(|p| p.rsplit('/').next())
                .unwrap_or("unknown");
            *by_file.entry(key).or_insert(0) += 1;
        }
        let mut counts: Vec<(&str, usize)> = by_file.into_iter().collect();
        counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        let summary: Vec<String> = counts
            .iter()
            .take(8)
            .map(|(f, n)| format!("{f} ({n})"))
            .collect();
        let more = counts.len().saturating_sub(8);
        if more > 0 {
            format!(
                "{} targets across {} files: {}, +{more} more",
                report.targets.len(),
                counts.len(),
                summary.join(", ")
            )
        } else {
            format!(
                "{} targets across {} files: {}",
                report.targets.len(),
                counts.len(),
                summary.join(", ")
            )
        }
    } else {
        let labels: Vec<&str> = report.targets.iter().map(|t| t.label.as_str()).collect();
        format!("{} targets: {}", report.targets.len(), labels.join(", "))
    };
    let mut out = format!(
        "diff-impact [{}] ({target_summary}) | soundness: {}",
        report.source, report.soundness_status
    );
    if !report.loss_regions.is_empty() {
        let _ = write!(out, " ({})", report.loss_regions.join("; "));
    }
    if let Some(ref cs) = report.commit_summary {
        let _ = write!(out, "\ncommit: {cs}");
    }
    if !report.impacted_crates.is_empty() {
        let _ = write!(
            out,
            "\nimpacted crates: {}",
            report.impacted_crates.join(", ")
        );
    }
    if !report.file_summaries.is_empty() {
        let _ = write!(out, "\nfile deltas ({}):", report.file_summaries.len());
        for line in report.file_summaries.iter().take(12) {
            let _ = write!(out, "\n  {line}");
        }
    }
    let _ = write!(out, "\nprod callers ({}):", report.prod_callers.len());
    if !report.prod_callers.is_empty() {
        if report.prod_callers.len() > 20 {
            let _ = write!(
                out,
                "\n{}\n  (+{} more prod callers)",
                format_hops_grouped(&report.prod_callers[..20]),
                report.prod_callers.len() - 20
            );
        } else {
            let _ = write!(out, "\n{}", format_hops_grouped(&report.prod_callers));
        }
    }
    if !report.articulation_points.is_empty() || report.bridge_count > 0 {
        let _ = write!(
            out,
            "\nbottlenecks: {} articulation point(s), {} bridge edge(s)",
            report.articulation_points.len(),
            report.bridge_count
        );
        if !report.articulation_points.is_empty() {
            let _ = write!(
                out,
                "\n{}",
                format_hops_grouped(&report.articulation_points)
            );
        }
    }
    let plan = &report.minimal_test_plan;
    let targets_tag = if plan.direct_targets_total > 0 {
        format!(
            ", targets {}/{}",
            plan.direct_targets_covered, plan.direct_targets_total
        )
    } else {
        String::new()
    };
    let depth_tag = if plan.searched_depth > 0 {
        if plan.auto_deepened {
            format!(", auto-depth<={}", plan.searched_depth)
        } else {
            format!(", depth<={}", plan.searched_depth)
        }
    } else {
        String::new()
    };
    let _ = write!(
        out,
        "\nminimal tests ({}/{} reachable{targets_tag}{depth_tag}, weight {}/{}):",
        plan.selected_tests.len(),
        plan.total_reachable_tests,
        plan.covered_weight,
        plan.total_weight
    );
    let mut seen_covered: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for t in &plan.selected_tests {
        let tloc = fmt_loc(t.rel_path.as_deref(), t.start_line);
        let changed_tag = if t.co_changed { " [changed]" } else { "" };
        let mut newly: Vec<&str> = Vec::new();
        for lbl in &t.covers_labels {
            if seen_covered.insert(lbl.as_str()) {
                newly.push(lbl.as_str());
            }
        }
        let covers_str = if !newly.is_empty() {
            if newly.len() > 5 {
                let extra = newly.len() - 5;
                format!("{} (+{extra} more)", newly[..5].join(", "))
            } else {
                let already = t.covers_labels.len().saturating_sub(newly.len());
                if already > 0 {
                    format!("{} (+{already} shared)", newly.join(", "))
                } else {
                    newly.join(", ")
                }
            }
        } else if t.covers_labels.len() > 5 {
            let extra = t.covers_labels.len() - 5;
            format!("{} (+{extra} more)", t.covers_labels[..5].join(", "))
        } else {
            t.covers_labels.join(", ")
        };
        let _ = write!(
            out,
            "\n  {} ({tloc}) d{}{changed_tag} covers=[{covers_str}]",
            t.label, t.min_depth
        );
    }
    for cmd in &plan.suggested_test_commands {
        let _ = write!(out, "\n  run: {cmd}");
    }
    if !plan.uncovered_targets.is_empty() {
        if plan.direct_targets_total == 0 || plan.direct_targets_covered < plan.direct_targets_total
        {
            let next_depth = plan.searched_depth.max(6) + 4;
            let _ = write!(
                out,
                "\n  uncovered: {} (pass --depth {next_depth} to search deeper)",
                plan.uncovered_targets.join(", ")
            );
        } else {
            let _ = write!(out, "\n  uncovered: {}", plan.uncovered_targets.join(", "));
        }
    }
    if !report.propagated_possible_callers.is_empty() {
        let _ = write!(
            out,
            "\npossible callers (multi-hop, {}):",
            report.propagated_possible_callers.len()
        );
        let _ = write!(
            out,
            "\n{}",
            format_hops_grouped(&report.propagated_possible_callers)
        );
    }
    if !report.recommended_observations.is_empty() {
        let _ = write!(
            out,
            "\nnext best check ({}):",
            report.recommended_observations.len()
        );
        for rec in &report.recommended_observations {
            let rloc = fmt_loc(rec.rel_path.as_deref(), rec.start_line);
            let snip = rec
                .site_snippet
                .as_deref()
                .map(|s| format!(" | `{s}`"))
                .unwrap_or_default();
            let _ = write!(
                out,
                "\n  {} ({rloc}) [gain={:.3}, net={:.3}] {}{snip}",
                rec.label, rec.expected_information_gain, rec.net_value, rec.reason
            );
        }
    }
    if !report.invariant_violations.is_empty() {
        let _ = write!(
            out,
            "\ninvariant violations ({}):",
            report.invariant_violations.len()
        );
        for v in &report.invariant_violations {
            let _ = write!(out, "\n  [{}] {}: {}", v.severity, v.rule_id, v.message);
            if !v.witness_nodes.is_empty() {
                let dummy = CallPathResult {
                    reachable: true,
                    cell_ids: Vec::new(),
                    nodes: v.witness_nodes.clone(),
                    incidence_ids: Vec::new(),
                    bottleneck_summary: None,
                };
                let _ = write!(out, " | witness: {}", format_path(&dummy));
            }
        }
    }
    if !report.spec_correspondences.is_empty() {
        let _ = write!(
            out,
            "\nspec correspondence ({}):",
            report.spec_correspondences.len()
        );
        for c in &report.spec_correspondences {
            let _ = write!(out, "\n  [{}] {}", c.polarity, c.summary);
        }
    }
    if !report.obstructions.is_empty() {
        let _ = write!(
            out,
            "\nobstructions ({}, {} unreviewed candidates):",
            report.obstructions.len(),
            report.completion_candidates.len()
        );
        for obs in report.obstructions.iter().take(12) {
            let _ = write!(
                out,
                "\n  [{:?}] {}: {}",
                obs.severity, obs.id, obs.explanation.summary
            );
        }
    }
    if let Some(ref note) = report.pareto_note {
        let _ = write!(out, "\ntest optimization: {note}");
    }
    if !report.why_chains.is_empty() {
        let _ = write!(out, "\nwhy:");
        for w in report.why_chains.iter().take(5) {
            let _ = write!(
                out,
                "\n  {} <= {}",
                w.target_label,
                w.path_labels.join(" | ")
            );
        }
    }
    if let Some(ref drift) = report.topology_drift {
        let _ = write!(out, "\ntopology: {}", drift.summary);
    }
    if !report.contract_deltas.is_empty() {
        let _ = write!(out, "\ncontract deltas ({}):", report.contract_deltas.len());
        for line in report.contract_deltas.iter().take(12) {
            let _ = write!(out, "\n  {line}");
        }
    }
    if !report.federated_callers.is_empty() {
        let _ = write!(
            out,
            "\ndownstream repos ({}):",
            report.federated_callers.len()
        );
        for fc in report.federated_callers.iter().take(8) {
            let loc = fmt_loc(fc.rel_path.as_deref(), fc.start_line);
            let _ = write!(
                out,
                "\n  [{}] {} ({loc}) [{}]",
                fc.repo_name, fc.label, fc.relation_type
            );
        }
    }
    out
}

/// Compact summary renderer for `diff-impact` (omits verbose `covers=[...]` lists,
/// keeping even 100-target commits under ~4 KB for low `cache_creation` token cost).
#[must_use]
pub fn format_diff_impact_compact(report: &DiffImpactReport) -> String {
    let mut out = format!(
        "diff-impact [{}] ({} targets) | soundness: {}",
        report.source,
        report.targets.len(),
        report.soundness_status
    );
    if let Some(ref cs) = report.commit_summary {
        let _ = write!(out, "\ncommit: {cs}");
    }
    if !report.impacted_crates.is_empty() {
        let _ = write!(
            out,
            "\nimpacted crates: {}",
            report.impacted_crates.join(", ")
        );
    }
    if !report.file_summaries.is_empty() {
        let _ = write!(out, "\nfile deltas ({}):", report.file_summaries.len());
        for line in report.file_summaries.iter().take(12) {
            let _ = write!(out, "\n  {line}");
        }
    }
    if !report.contract_deltas.is_empty() {
        let _ = write!(out, "\ncontract deltas ({}):", report.contract_deltas.len());
        for line in report.contract_deltas.iter().take(8) {
            let _ = write!(out, "\n  {line}");
        }
    }
    let _ = write!(out, "\nprod callers ({}):", report.prod_callers.len());
    if !report.prod_callers.is_empty() {
        let keep = report.prod_callers.len().min(10);
        let _ = write!(
            out,
            "\n{}",
            format_hops_grouped(&report.prod_callers[..keep])
        );
        if report.prod_callers.len() > keep {
            let _ = write!(out, "\n  (+{} more)", report.prod_callers.len() - keep);
        }
    }
    let plan = &report.minimal_test_plan;
    let _ = write!(
        out,
        "\nminimal tests ({}/{} reachable, targets {}/{}):",
        plan.selected_tests.len(),
        plan.total_reachable_tests,
        plan.direct_targets_covered,
        plan.direct_targets_total
    );
    for t in plan.selected_tests.iter().take(8) {
        let tloc = fmt_loc(t.rel_path.as_deref(), t.start_line);
        let tag = if t.co_changed { " [changed]" } else { "" };
        let _ = write!(out, "\n  {} ({tloc}) d{}{tag}", t.label, t.min_depth);
    }
    if plan.selected_tests.len() > 8 {
        let _ = write!(out, "\n  (+{} more tests)", plan.selected_tests.len() - 8);
    }
    for cmd in &plan.suggested_test_commands {
        let _ = write!(out, "\n  run: {cmd}");
    }
    if !report.propagated_possible_callers.is_empty() {
        let _ = write!(
            out,
            "\npossible callers (multi-hop): {}",
            report.propagated_possible_callers.len()
        );
    }
    if !report.recommended_observations.is_empty() {
        let _ = write!(out, "\nnext best check:");
        for rec in report.recommended_observations.iter().take(2) {
            let rloc = fmt_loc(rec.rel_path.as_deref(), rec.start_line);
            let _ = write!(
                out,
                "\n  {} ({rloc}) [gain={:.3}]",
                rec.label, rec.expected_information_gain
            );
        }
    }
    if !report.why_chains.is_empty() {
        let _ = write!(out, "\nwhy:");
        for w in report.why_chains.iter().take(3) {
            let _ = write!(
                out,
                "\n  {} <= {}",
                w.target_label,
                w.path_labels.join(" | ")
            );
        }
    }
    if !report.federated_callers.is_empty() {
        let _ = write!(
            out,
            "\ndownstream repos ({}):",
            report.federated_callers.len()
        );
        for fc in report.federated_callers.iter().take(6) {
            let loc = fmt_loc(fc.rel_path.as_deref(), fc.start_line);
            let _ = write!(out, "\n  [{}] {} ({loc})", fc.repo_name, fc.label);
        }
    }
    if !report.obstructions.is_empty() {
        let _ = write!(
            out,
            "\nobstructions ({}, {} unreviewed candidates):",
            report.obstructions.len(),
            report.completion_candidates.len()
        );
        for obs in report.obstructions.iter().take(8) {
            let _ = write!(
                out,
                "\n  [{:?}] {}: {}",
                obs.severity, obs.id, obs.explanation.summary
            );
        }
    }
    out
}

/// Formats a bounded two-endpoint min-cut report (`cut`).
#[must_use]
pub fn format_cut(report: &CutReport) -> String {
    let mut out = format!(
        "cut: {} -> {} | reachable: {} | subgraph: {} cells{} | bridges: {}",
        report.from.label,
        report.to.label,
        report.reachable,
        report.subgraph_cells,
        if report.truncated { " (truncated)" } else { "" },
        report.bridge_count
    );
    if let Some(ref ind) = report.indirect_cone_summary {
        let _ = write!(out, " | {ind}");
    }
    if !report.min_cut_sets.is_empty() {
        let mut label_counts: BTreeMap<&str, usize> = BTreeMap::new();
        for set in &report.min_cut_sets {
            for n in set {
                *label_counts.entry(n.label.as_str()).or_insert(0) += 1;
            }
        }
        let _ = write!(out, "\nmin cut sets ({}):", report.min_cut_sets.len());
        for set in &report.min_cut_sets {
            let parts: Vec<String> = set
                .iter()
                .map(|n| {
                    let is_dup = label_counts.get(n.label.as_str()).copied().unwrap_or(0) > 1;
                    format_qualified_node(n, is_dup)
                })
                .collect();
            let _ = write!(out, "\n  [{}]", parts.join(", "));
        }
    }
    if !report.condensed_dag.is_empty() {
        let _ = write!(out, "\ncondensed dag ({}):", report.condensed_dag.len());
        for line in report.condensed_dag.iter().take(10) {
            let _ = write!(out, "\n  {line}");
        }
    }
    if !report.direct_to_callers_in_cone.is_empty() {
        let _ = write!(
            out,
            "\nto callers in cone: [{}]",
            report.direct_to_callers_in_cone.join(", ")
        );
    }
    if !report.min_cut_snippets.is_empty() {
        let _ = write!(out, "\ncut defs:");
        for snip in &report.min_cut_snippets {
            let _ = write!(out, "\n  {snip}");
        }
    }
    if !report.articulation_points.is_empty() {
        let _ = write!(
            out,
            "\narticulation points ({}):",
            report.articulation_points.len()
        );
        let _ = write!(
            out,
            "\n{}",
            format_hops_grouped(&report.articulation_points)
        );
    }
    if let Some(ref cert) = report.soundness_certificate {
        if cert.indirect_site_count > 0 {
            let _ = write!(
                out,
                "\nsoundness: direct={} | indirect_sites={}",
                cert.direct_status, cert.indirect_site_count
            );
            for site in cert.indirect_sites.iter().take(4) {
                let _ = write!(out, "\n  {site}");
            }
        }
    }
    out
}

/// Formats a budgeted hierarchical overview ultra-compactly with explicit loss metrics.
#[must_use]
pub fn format_overview(report: &OverviewReport, signatures_only: bool) -> String {
    let scope = match (&report.seed_label, report.depth) {
        (Some(label), Some(depth)) => format!("seed: {label}, d<={depth}"),
        (Some(label), None) => format!("seed: {label}"),
        _ => "space".to_owned(),
    };
    let cov_pct = report.loss_metrics.coverage_ratio * 100.0;
    let level_tag = if report.level.is_empty() {
        String::new()
    } else {
        format!(", level: {}", report.level)
    };
    let mut out = format!(
        "overview [{scope}{level_tag}] | {}/{} ({cov_pct:.1}%, {} omitted)",
        report.loss_metrics.included, report.loss_metrics.total, report.loss_metrics.omitted_count
    );
    if !report.loss_metrics.information_loss.is_empty() {
        let _ = write!(
            out,
            "\nloss: {}",
            report.loss_metrics.information_loss.join("; ")
        );
    }
    if report.entries.is_empty() {
        out.push_str("\n(no symbols)");
        return out;
    }
    for entry in &report.entries {
        let loc = fmt_loc(entry.rel_path.as_deref(), entry.start_line);
        let mut tags = Vec::new();
        if entry.is_seed {
            tags.push("seed");
        }
        if entry.is_boundary {
            tags.push("bnd");
        }
        if entry.unresolved {
            tags.push("unres");
        }
        let tag_str = if tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", tags.join(","))
        };
        let depth_str = entry.depth.map(|d| format!(" d{d}")).unwrap_or_default();
        if signatures_only {
            let sig = entry.signature.as_deref().unwrap_or(&entry.label);
            let _ = write!(
                out,
                "\n  {}.{tag_str} ({loc}){depth_str} deg={} {sig}",
                entry.priority_rank + 1,
                entry.connectivity
            );
        } else {
            let _ = write!(
                out,
                "\n  {}.{tag_str} {} [{}] ({loc}){depth_str} deg={}",
                entry.priority_rank + 1,
                entry.label,
                entry.kind,
                entry.connectivity
            );
        }
    }
    out
}

/// Formats the result of accepting or removing a persistent resolution.
#[must_use]
pub fn format_resolution_mutation(res: &ResolutionMutationResult) -> String {
    if res.action == "accepted" {
        let mut out = if let Some(ref rec) = res.record {
            let fl = fmt_loc(rec.from_path.as_deref(), rec.from_line);
            let tl = fmt_loc(rec.target_path.as_deref(), rec.target_line);
            format!(
                "accepted [{}]: {} ({fl}) -> {} ({tl})",
                rec.relation_type, rec.from_label, rec.target_label
            )
        } else {
            format!("accepted: {}", res.resolution_key)
        };
        if res.cleared_possible_edges > 0 {
            let _ = write!(
                out,
                " | cleared {} possible_calls edge(s)",
                res.cleared_possible_edges
            );
        }
        if let Some(notes) = res.record.as_ref().and_then(|r| r.notes.as_deref()) {
            let _ = write!(out, "\nnotes: {notes}");
        }
        out
    } else if res.changed {
        format!("removed resolution: {}", res.resolution_key)
    } else {
        format!("resolution not found: {}", res.resolution_key)
    }
}

/// Formats the list of persistent accepted resolutions.
#[must_use]
pub fn format_resolutions(records: &[ResolutionRecord]) -> String {
    if records.is_empty() {
        return "no accepted resolutions".to_owned();
    }
    let mut out = format!("accepted resolutions ({}):", records.len());
    for rec in records {
        let fl = fmt_loc(rec.from_path.as_deref(), rec.from_line);
        let tl = fmt_loc(rec.target_path.as_deref(), rec.target_line);
        let _ = write!(
            out,
            "\n  [{}] {} ({fl}) -> {} ({tl}) | key={}",
            rec.relation_type, rec.from_label, rec.target_label, rec.resolution_key
        );
        if let Some(ref notes) = rec.notes {
            let _ = write!(out, " | notes: {notes}");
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
            bottleneck_summary: None,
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
    if !report.invariant_violations.is_empty() {
        let _ = write!(
            out,
            "\ninvariant violations ({}):",
            report.invariant_violations.len()
        );
        for v in &report.invariant_violations {
            let _ = write!(out, "\n  [{}] {}: {}", v.severity, v.rule_id, v.message);
            if !v.witness_nodes.is_empty() {
                let dummy = CallPathResult {
                    reachable: true,
                    cell_ids: Vec::new(),
                    nodes: v.witness_nodes.clone(),
                    incidence_ids: Vec::new(),
                    bottleneck_summary: None,
                };
                let _ = write!(out, " | witness: {}", format_path(&dummy));
            }
        }
    }
    if !report.spec_correspondences.is_empty() {
        let _ = write!(
            out,
            "\nspec correspondence ({}):",
            report.spec_correspondences.len()
        );
        for c in report.spec_correspondences.iter().take(10) {
            let _ = write!(out, "\n  [{}] {}", c.polarity, c.summary);
        }
    }
    if let Some(ref math) = report.math_summary {
        let _ = write!(out, "\nmath: hodge(grad={:.0}%, curl={:.0}%) | sheaf_h1={} | fca_groups={} | layer_violations={} | spec_links={} | evidence={}", math.hodge_gradient_ratio * 100.0, math.hodge_curl_ratio * 100.0, math.sheaf_h1_dimension, math.fca_clusters.len(), math.layer_order_violations, math.spec_pullback_matched, math.evidence_count);
        for c in math.fca_clusters.iter().take(3) {
            let _ = write!(out, "\n  {c}");
        }
    }
    if let Some(ref a) = report.assurance {
        let _ = write!(out, "\n{}", a.compact_line());
    }
    out
}

/// Formats an MDL overview summary compactly.
#[must_use]
pub fn format_mdl_overview(report: &crate::model::MdlOverviewReport) -> String {
    let mut out = format!(
        "mdl overview | cells={} | supernodes={} | super_edges={} | bits={:.1}->{:.1} (ratio={:.2}) | exc=+{}/-{}",
        report.cell_count,
        report.supernodes.len(),
        report.super_edges.len(),
        report.bits_before,
        report.bits_after,
        report.compression_ratio,
        report.positive_corrections,
        report.negative_corrections
    );
    for (id, members, internal) in &report.supernodes {
        let sample: Vec<&str> = members.iter().take(4).map(String::as_str).collect();
        let more = if members.len() > 4 {
            format!(" (+{})", members.len() - 4)
        } else {
            String::new()
        };
        let _ = write!(
            out,
            "\n  {id} ({} nodes, {internal} int): {}{more}",
            members.len(),
            sample.join(", ")
        );
    }
    out
}

/// Formats a `scenario` report compactly.
#[must_use]
pub fn format_scenario(report: &crate::model::ScenarioReport) -> String {
    let mut out = format!("[scenario:{}] {}", report.mode, report.summary);
    for f in report.findings.iter().take(12) {
        let _ = write!(out, "\n  - {f}");
    }
    if !report.affected_callers.is_empty() {
        let _ = write!(out, "\naffected: {}", report.affected_callers.join(", "));
    }
    out
}

/// Formats a `topology` report compactly.
#[must_use]
pub fn format_topology(report: &crate::model::TopologyReport) -> String {
    let mut out = format!("[topology:{}] {}", report.analysis, report.summary);
    for line in report.details.iter().take(20) {
        let _ = write!(out, "\n  {line}");
    }
    if report.truncated {
        out.push_str("\n(truncated at bound)");
    }
    out
}

/// Formats an `evidence` report compactly.
#[must_use]
pub fn format_evidence(report: &crate::model::EvidenceSummaryReport) -> String {
    let mut out = format!(
        "[evidence:{}] records={} distinct_symbols={}",
        report.action, report.record_count, report.distinct_symbols
    );
    if !report.by_kind.is_empty() {
        let parts: Vec<String> = report
            .by_kind
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        let _ = write!(out, " | {}", parts.join(", "));
    }
    if report.promoted_edges > 0 || report.cleared_possible_edges > 0 {
        let _ = write!(
            out,
            " | promoted={} cleared_possible={}",
            report.promoted_edges, report.cleared_possible_edges
        );
    }
    if let Some(ref a) = report.assurance {
        let _ = write!(out, "\n{}", a.counts.compact_line());
    }
    for h in report.hotspots.iter().take(15) {
        let _ = write!(out, "\n  {h}");
    }
    out
}

/// Formats a shortest path with basename-qualified same-file locations (never bare `:line`).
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
            (Some(p), Some(line)) if prev_path == Some(p) => {
                let base = p.rsplit('/').next().unwrap_or(p);
                format!("{base}:{line}")
            }
            (Some(p), Some(line)) => format!("{p}:{line}"),
            _ => "unresolved".to_owned(),
        };
        parts.push(format!("{} ({loc})", node.label));
        prev_path = cur_path;
    }
    let mut out = parts.join(" -> ");
    if let Some(ref b) = result.bottleneck_summary {
        let _ = write!(out, "\n{b}");
    }
    out
}

fn format_qualified_node(node: &HopNode, force_qualify: bool) -> String {
    let short = force_qualify || node.label.len() <= 3;
    match (node.rel_path.as_deref(), node.start_line) {
        (Some(p), Some(line)) if short => {
            let base = p.rsplit('/').next().unwrap_or(p);
            format!("{} ({base}:{line})", node.label)
        }
        (Some(p), Some(line)) => format!("{} ({p}:{line})", node.label),
        _ => format!("{} (unresolved)", node.label),
    }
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

//! Bounded s-t minimum vertex-cut sets, articulation points, and condensed DAGs.

use crate::error::Result;
use crate::hg_advanced::load_call_site_line;
use crate::hg_min_tests::build_soundness_certificate;
use crate::model::{CandidateCaller, CutReport};
use crate::storage::CodeGraphDb;
use higher_graphen_core::Id;
use higher_graphen_structure::space::{
    analyze_subgraph_in, reachable_in, ReachabilityQuery, SubgraphAnalyticsInput,
    TraversalDirection, TraversalOptions,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const CUT_MAX_CELLS: usize = 64;
const CUT_MAX_DEPTH: usize = 8;

/// Computes bounded minimum vertex-cut sets and articulation points separating `from` and `to`.
pub fn compute_cut(
    db: &CodeGraphDb,
    space_id: &Id,
    from: &str,
    to: &str,
    max_depth: usize,
) -> Result<CutReport> {
    compute_cut_with_options(db, space_id, from, to, max_depth, false)
}

/// Computes bounded minimum vertex-cut sets with optional indirect dispatch edges
/// (`possible_calls`, `implements_method`) and a closure/soundness certificate.
pub fn compute_cut_with_options(
    db: &CodeGraphDb,
    space_id: &Id,
    from: &str,
    to: &str,
    max_depth: usize,
    include_indirect: bool,
) -> Result<CutReport> {
    let from_id_str = db.resolve_target_cell(from)?;
    let to_id_str = db.resolve_target_cell(to)?;
    let from_id = Id::new(from_id_str.clone())?;
    let to_id = Id::new(to_id_str.clone())?;

    let mut reach_opts = TraversalOptions::new()
        .with_relation_type("calls")
        .with_max_depth(max_depth.max(CUT_MAX_DEPTH));
    if include_indirect {
        reach_opts = reach_opts
            .with_relation_type("possible_calls")
            .with_relation_type("implements_method");
    }
    let reach_query = ReachabilityQuery::new(space_id.clone(), from_id.clone(), to_id.clone())
        .with_options(reach_opts);
    let reachable = reachable_in(db.space_store(), &reach_query)?
        .shortest_path
        .is_some();

    let mut subgraph_input = SubgraphAnalyticsInput::new(space_id.clone())
        .with_seed_cell_ids([from_id, to_id])
        .with_relation_type("calls")?
        .in_direction(TraversalDirection::Outgoing)
        .with_excluded_cell_type("code.unresolved")?
        .with_max_depth(max_depth.max(CUT_MAX_DEPTH))
        .with_max_cells(CUT_MAX_CELLS)
        .with_between_seeds_only(true);
    if include_indirect {
        subgraph_input = subgraph_input
            .with_relation_type("possible_calls")?
            .with_relation_type("implements_method")?;
    }
    let subgraph = analyze_subgraph_in(db.space_store(), &subgraph_input)?;

    let mut min_cut_sets = Vec::new();
    for cut_set in &subgraph.min_cut_cell_sets {
        if cut_set.is_empty() {
            continue;
        }
        let mut nodes = Vec::with_capacity(cut_set.len());
        for cid in cut_set {
            nodes.push(db.load_hop_node_meta(cid.as_str(), 1, "min_cut".to_owned())?);
        }
        min_cut_sets.push(nodes);
    }

    let mut articulation_points = Vec::new();
    for aid in &subgraph.articulation_cell_ids {
        if aid.as_str() != from_id_str && aid.as_str() != to_id_str {
            articulation_points.push(db.load_hop_node_meta(
                aid.as_str(),
                1,
                "articulation".to_owned(),
            )?);
        }
    }

    let mut indirect_candidates = Vec::new();
    let mut seen_cand = BTreeSet::new();
    let mut cone_ids: BTreeSet<String> = subgraph
        .impact_cone_cell_ids
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    cone_ids.insert(from_id_str.clone());
    cone_ids.insert(to_id_str.clone());

    for node_id in &cone_ids {
        for (cid, _kind, label, rel, rel_path, start_line, conf, is_test, _ctx) in db
            .load_typed_incoming(
                node_id,
                &["possible_calls", "references", "implements_method"],
            )?
        {
            if seen_cand.insert((cid.clone(), rel.clone())) {
                indirect_candidates.push(CandidateCaller {
                    id: cid,
                    label,
                    rel_path,
                    start_line,
                    relation_type: rel,
                    confidence_pct: (conf.clamp(0.0, 1.0) * 100.0).round() as u8,
                    is_test,
                });
            }
        }
    }
    let indirect_cone_summary = if indirect_candidates.is_empty() {
        Some("indirect_in_cone: 0".to_owned())
    } else {
        let preview: Vec<String> = indirect_candidates
            .iter()
            .take(3)
            .map(|c| match (&c.rel_path, c.start_line) {
                (Some(p), Some(l)) => {
                    let b = p.rsplit('/').next().unwrap_or(p);
                    format!("{b}:{l}")
                }
                _ => c.label.clone(),
            })
            .collect();
        Some(format!(
            "indirect_in_cone: {} ({})",
            indirect_candidates.len(),
            preview.join(", ")
        ))
    };
    let soundness_certificate = if indirect_candidates.is_empty() {
        None
    } else {
        Some(build_soundness_certificate(db, &indirect_candidates, false))
    };
    let condensed_dag =
        build_condensed_st_dag(db, &from_id_str, &to_id_str, &cone_ids, include_indirect);

    let mut direct_to_callers_in_cone = Vec::new();
    let mut seen_to = BTreeSet::new();
    for (cid, _kind, label, _rel, rel_path, start_line, _conf, _is_test, _ctx) in
        db.load_typed_incoming(&to_id_str, &["calls"])?
    {
        if cid != to_id_str && cone_ids.contains(&cid) && seen_to.insert(cid) {
            let loc = match (rel_path.as_deref(), start_line) {
                (Some(p), Some(l)) => {
                    let b = p.rsplit('/').next().unwrap_or(p);
                    format!("{b}:{l}")
                }
                _ => "unresolved".to_owned(),
            };
            direct_to_callers_in_cone.push(format!("{label} ({loc})"));
        }
    }
    direct_to_callers_in_cone.sort();
    direct_to_callers_in_cone.truncate(8);

    let repo_root = db.load_repo_root().ok().flatten();
    let mut min_cut_snippets = Vec::new();
    let mut seen_cut_id = BTreeSet::new();
    for set in &min_cut_sets {
        for n in set {
            if min_cut_snippets.len() >= 4 || !seen_cut_id.insert(n.id.clone()) {
                continue;
            }
            let snip =
                load_call_site_line(repo_root.as_deref(), n.rel_path.as_deref(), n.start_line)
                    .or_else(|| db.load_payload(&n.id).ok().flatten().map(|p| p.signature));
            if let Some(s) = snip {
                let loc = match (n.rel_path.as_deref(), n.start_line) {
                    (Some(p), Some(l)) => {
                        let b = p.rsplit('/').next().unwrap_or(p);
                        format!("{b}:{l}")
                    }
                    _ => "unresolved".to_owned(),
                };
                min_cut_snippets.push(format!("{} ({loc}): {s}", n.label));
            }
        }
    }

    Ok(CutReport {
        from: db.load_hop_node_meta(&from_id_str, 0, "source".to_owned())?,
        to: db.load_hop_node_meta(&to_id_str, 0, "target".to_owned())?,
        reachable,
        min_cut_sets,
        articulation_points,
        bridge_count: subgraph.bridge_incidence_ids.len(),
        subgraph_cells: subgraph.impact_cone_cell_ids.len(),
        truncated: subgraph.truncated,
        soundness_certificate,
        condensed_dag,
        indirect_cone_summary,
        min_cut_snippets,
        direct_to_callers_in_cone,
    })
}

fn build_condensed_st_dag(
    db: &CodeGraphDb,
    from_id: &str,
    to_id: &str,
    cone_ids: &BTreeSet<String>,
    include_indirect: bool,
) -> Vec<String> {
    if cone_ids.len() < 2 {
        return Vec::new();
    }
    let rels: &[&str] = if include_indirect {
        &["calls", "possible_calls", "implements_method"]
    } else {
        &["calls"]
    };
    let Ok(all_edges) = db.load_typed_edges_by_types(rels) else {
        return Vec::new();
    };
    let mut adj: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (u, v, _, _) in all_edges {
        if u != v && cone_ids.contains(&u) && cone_ids.contains(&v) {
            adj.entry(u).or_default().push(v);
        }
    }
    for list in adj.values_mut() {
        list.sort();
        list.dedup();
    }
    let label_of = |id: &str| -> String {
        if let Ok(m) = db.load_hop_node_meta(id, 0, "dag".to_owned()) {
            match (m.rel_path.as_deref(), m.start_line) {
                (Some(p), Some(line)) if m.label.len() <= 3 => {
                    let base = p.rsplit('/').next().unwrap_or(p);
                    format!("{} ({base}:{line})", m.label)
                }
                _ => m.label,
            }
        } else {
            id.to_owned()
        }
    };
    let mut paths: Vec<Vec<String>> = Vec::new();
    let mut queue: VecDeque<Vec<String>> = VecDeque::from([vec![from_id.to_owned()]]);
    let mut seen_states: BTreeSet<String> = BTreeSet::new();
    while let Some(path) = queue.pop_front() {
        if paths.len() >= 10 || path.len() > 10 {
            continue;
        }
        let Some(cur) = path.last() else {
            continue;
        };
        if cur == to_id {
            paths.push(path);
            continue;
        }
        let Some(nexts) = adj.get(cur) else {
            continue;
        };
        for nx in nexts.iter().take(4) {
            if path.contains(nx) {
                continue;
            }
            let key = format!("{cur}->{nx}:{}", path.len());
            if seen_states.insert(key) {
                let mut np = path.clone();
                np.push(nx.clone());
                queue.push_back(np);
            }
        }
    }
    paths
        .into_iter()
        .map(|p| {
            p.iter()
                .map(|id| label_of(id))
                .collect::<Vec<_>>()
                .join(" -> ")
        })
        .collect()
}

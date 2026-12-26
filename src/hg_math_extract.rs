//! Bounded k-hop subgraph extraction and DBSP reachability helpers for `hg_math_cmd`.

use crate::error::Result;
use crate::storage::CodeGraphDb;
use higher_graphen_core::Id;
use higher_graphen_structure::space::{
    extract_k_hop_store_in, IncrementalTransitiveClosure, SpaceReader, SubgraphExtractInput,
    TraversalDirection, ZSet,
};

/// Result of extracting a bounded k-hop `"calls"` neighborhood around a target or hub set.
pub(crate) struct CallSubgraph {
    pub(crate) edges: Vec<(String, String)>,
    pub(crate) truncated: bool,
    pub(crate) seed_ids: Vec<String>,
}

/// Bounds controlling [`extract_call_edges`].
pub(crate) struct CallExtractSpec {
    pub(crate) top_n: usize,
    pub(crate) dir_top: TraversalDirection,
    pub(crate) depth_target: usize,
    pub(crate) depth_top: usize,
    pub(crate) cap: usize,
    pub(crate) fallback: bool,
}

/// Extracts a bounded k-hop induced `"calls"` subgraph using `extract_k_hop_store_in`.
pub(crate) fn extract_call_edges(
    db: &CodeGraphDb,
    space_id: &Id,
    target: Option<&str>,
    spec: CallExtractSpec,
) -> Result<CallSubgraph> {
    let (seeds, seed_ids, dir, depth) = if let Some(sym) = target {
        let s = db.resolve_target_cell(sym)?;
        (
            vec![Id::new(s.clone())?],
            vec![s],
            TraversalDirection::Both,
            spec.depth_target,
        )
    } else {
        let top = db.load_top_symbol_metrics(spec.top_n)?;
        let cids: Vec<String> = top.iter().map(|r| r.0.clone()).collect();
        let ids: Vec<Id> = top.into_iter().filter_map(|r| Id::new(r.0).ok()).collect();
        (ids, cids, spec.dir_top, spec.depth_top)
    };
    if seeds.is_empty() {
        return Ok(CallSubgraph {
            edges: Vec::new(),
            truncated: false,
            seed_ids,
        });
    }
    let input = SubgraphExtractInput::new(space_id.clone())
        .with_seed_cell_ids(seeds)
        .with_relation_types(["calls"])?
        .in_direction(dir)
        .with_max_depth(depth)
        .with_max_cells(spec.cap.max(1))
        .with_excluded_cell_types(["code.unresolved"])?;
    let ext = extract_k_hop_store_in(db.space_store(), &input)?;
    let mut edges: Vec<(String, String)> = ext
        .store
        .list_incidences_in_space(space_id)?
        .into_iter()
        .filter(|i| i.relation_type == "calls" && i.from_cell_id != i.to_cell_id)
        .map(|i| {
            (
                i.from_cell_id.as_str().to_owned(),
                i.to_cell_id.as_str().to_owned(),
            )
        })
        .collect();
    let truncated = if edges.is_empty() && spec.fallback {
        edges = db
            .load_typed_edges_by_types(&["calls"])?
            .into_iter()
            .filter(|(f, t, _, _)| {
                !f.starts_with("unresolved:") && !t.starts_with("unresolved:") && f != t
            })
            .map(|(f, t, _, _)| (f, t))
            .collect();
        false
    } else {
        ext.truncated
    };
    Ok(CallSubgraph {
        edges,
        truncated,
        seed_ids,
    })
}

pub(crate) type DbspSummary = (usize, usize, usize, usize, bool, Vec<String>, bool);

/// Runs an incremental DBSP transitive-closure parity check over a bounded k-hop neighborhood.
pub(crate) fn build_dbsp_report(
    db: &CodeGraphDb,
    space_id: &Id,
    target: Option<&str>,
    max_edges: usize,
) -> Result<DbspSummary> {
    let sub = extract_call_edges(
        db,
        space_id,
        target,
        CallExtractSpec {
            top_n: 8,
            dir_top: TraversalDirection::Both,
            depth_target: 3,
            depth_top: 2,
            cap: max_edges.clamp(16, 128),
            fallback: target.is_none(),
        },
    )?;
    let mut sample_edges = Vec::new();
    for (from, to) in sub.edges {
        if from.starts_with("unresolved:") || to.starts_with("unresolved:") || from == to {
            continue;
        }
        if let (Ok(fid), Ok(tid)) = (Id::new(from), Id::new(to)) {
            sample_edges.push((fid, tid));
            if sample_edges.len() >= max_edges {
                break;
            }
        }
    }
    if sample_edges.is_empty() {
        return Ok((0, 0, 0, 0, true, Vec::new(), sub.truncated));
    }
    let edges_cnt = sample_edges.len();
    let split = edges_cnt.saturating_sub(1).max(1);
    let base_edges = &sample_edges[..split];
    let probe_edge = sample_edges.last().cloned();
    let mut tc = IncrementalTransitiveClosure::from_edges(3, base_edges.iter().cloned());
    let mut delta_added = 0usize;
    let mut delta_removed = 0usize;
    let mut parity_ok = true;
    let mut details = Vec::new();
    if let Some(edge) = probe_edge {
        let mut ins = ZSet::empty();
        ins.add_weight(edge.clone(), 1);
        delta_added = tc.apply_edge_delta(&ins).len();
        let full_with = IncrementalTransitiveClosure::from_edges(3, sample_edges.iter().cloned());
        parity_ok = tc.reach_counts == full_with.reach_counts;
        if edges_cnt > 1 {
            let mut del = ZSet::empty();
            del.add_weight(edge.clone(), -1);
            delta_removed = tc.apply_edge_delta(&del).len();
            let full_without =
                IncrementalTransitiveClosure::from_edges(3, base_edges.iter().cloned());
            parity_ok = parity_ok && (tc.reach_counts == full_without.reach_counts);
            let _ = tc.apply_edge_delta(&ins);
        }
        details.push(format!(
            "probe={} -> {} (insert_delta={delta_added}, delete_delta={delta_removed}, parity={parity_ok})",
            edge.0, edge.1
        ));
    }
    let reach_cnt = tc.reach_counts.len();
    Ok((
        edges_cnt,
        reach_cnt,
        delta_added,
        delta_removed,
        parity_ok,
        details,
        sub.truncated || edges_cnt >= max_edges,
    ))
}

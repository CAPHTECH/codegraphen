//! Minimal test selection and soundness certificates.

use crate::error::Result;
use crate::hg_advanced::{load_call_site_line, ReverseCallGraph};
use crate::model::{CandidateCaller, MinimalTestPlan, SelectedTest, SoundnessCertificate};
use crate::storage::CodeGraphDb;
use higher_graphen_core::Id;
use higher_graphen_structure::space::{
    CoverageCandidate, WeightedCoverageSelector, WeightedUniverseElement,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

#[derive(Clone, Copy, Debug)]
struct ReachInfo {
    min_hops: usize,
    min_cost: usize,
    has_definite: bool,
}

fn bfs_reach_tests(
    uid: &str,
    rev_adj: &HashMap<String, Vec<(String, bool)>>,
    test_ids: &BTreeSet<String>,
    max_d: usize,
    max_nodes: usize,
) -> BTreeMap<String, ReachInfo> {
    let mut best: HashMap<String, (usize, usize, bool)> = HashMap::new();
    best.insert(uid.to_owned(), (0, 0, true));
    let mut queue: VecDeque<(String, usize, usize, bool)> =
        VecDeque::from([(uid.to_owned(), 0, 0, true)]);
    let mut reached: BTreeMap<String, ReachInfo> = BTreeMap::new();

    while let Some((cur, hops, cost, is_def)) = queue.pop_front() {
        if hops >= max_d {
            continue;
        }
        let Some(callers) = rev_adj.get(&cur) else {
            continue;
        };
        for (caller, edge_def) in callers {
            let next_hops = hops + 1;
            let next_cost = cost + if *edge_def { 1 } else { 3 };
            let next_def = is_def && *edge_def;
            if test_ids.contains(caller) {
                reached
                    .entry(caller.clone())
                    .and_modify(|info| {
                        info.min_hops = info.min_hops.min(next_hops);
                        info.min_cost = info.min_cost.min(next_cost);
                        info.has_definite = info.has_definite || next_def;
                    })
                    .or_insert(ReachInfo {
                        min_hops: next_hops,
                        min_cost: next_cost,
                        has_definite: next_def,
                    });
            }
            match best.get_mut(caller) {
                Some((ph, pc, pd)) => {
                    let improves = next_hops < *ph || next_cost < *pc || (next_def && !*pd);
                    if improves {
                        *ph = (*ph).min(next_hops);
                        *pc = (*pc).min(next_cost);
                        *pd = *pd || next_def;
                        queue.push_back((caller.clone(), next_hops, next_cost, next_def));
                    }
                }
                None => {
                    if best.len() < max_nodes {
                        best.insert(caller.clone(), (next_hops, next_cost, next_def));
                        queue.push_back((caller.clone(), next_hops, next_cost, next_def));
                    }
                }
            }
        }
    }
    reached
}

/// Computes a minimal test set covering `target_ids` (weight 10) and up to 30 of their
/// depth-1 production callers (weight 2) using HigherGraphen's [`WeightedCoverageSelector`].
pub fn select_minimal_tests(
    db: &CodeGraphDb,
    target_ids: &[String],
    max_depth: usize,
    budget: Option<usize>,
) -> Result<MinimalTestPlan> {
    select_minimal_tests_with_changed(db, target_ids, &BTreeSet::new(), max_depth, budget)
}

/// Computes a minimal test set with adaptive deepening and monotonic distance-tiered
/// selection that prioritizes `co_changed_test_ids` and close focused tests over distant
/// catch-all tests.
pub fn select_minimal_tests_with_changed(
    db: &CodeGraphDb,
    target_ids: &[String],
    co_changed_test_ids: &BTreeSet<String>,
    max_depth: usize,
    budget: Option<usize>,
) -> Result<MinimalTestPlan> {
    let rev_graph = ReverseCallGraph::load(db)?;
    select_minimal_tests_with_graph(
        db,
        &rev_graph,
        target_ids,
        co_changed_test_ids,
        max_depth,
        budget,
    )
}

/// Variant of [`select_minimal_tests_with_changed`] reusing a preloaded [`ReverseCallGraph`].
pub fn select_minimal_tests_with_graph(
    db: &CodeGraphDb,
    rev_graph: &ReverseCallGraph,
    target_ids: &[String],
    co_changed_test_ids: &BTreeSet<String>,
    max_depth: usize,
    budget: Option<usize>,
) -> Result<MinimalTestPlan> {
    select_minimal_tests_fast(
        db,
        Some(rev_graph),
        target_ids,
        co_changed_test_ids,
        max_depth,
        budget,
    )
}

/// Fast variant of [`select_minimal_tests_with_graph`] that avoids loading the
/// full repository [`ReverseCallGraph`] or full `test_ids` set when `hg_mat_reach`
/// covers all direct targets, lazily loading them only on cache-miss or adaptive deepening.
pub(crate) fn select_minimal_tests_fast(
    db: &CodeGraphDb,
    preloaded_rev_graph: Option<&ReverseCallGraph>,
    target_ids: &[String],
    co_changed_test_ids: &BTreeSet<String>,
    max_depth: usize,
    budget: Option<usize>,
) -> Result<MinimalTestPlan> {
    let mut universe_weights: BTreeMap<String, u32> = BTreeMap::new();
    let mut universe_labels: BTreeMap<String, String> = BTreeMap::new();
    let mut direct_target_ids: BTreeSet<String> = BTreeSet::new();
    let mut extra_callers: Vec<(String, String)> = Vec::new();

    for tid in target_ids {
        if let Some(info) = db.load_cell_info(tid)? {
            if !info.is_test {
                universe_weights.insert(tid.clone(), 10);
                universe_labels.insert(tid.clone(), info.label);
                direct_target_ids.insert(tid.clone());
            }
        }
        for caller in db.load_neighbors_for_hops(tid, true, "calls", 1, false, false)? {
            extra_callers.push((caller.id, caller.label));
        }
    }
    extra_callers.sort_by(|a, b| a.0.cmp(&b.0));
    extra_callers.dedup_by(|a, b| a.0 == b.0);
    let mut added_extra = 0usize;
    for (cid, clabel) in extra_callers {
        if added_extra >= 30 {
            break;
        }
        if !universe_weights.contains_key(&cid) {
            universe_weights.insert(cid.clone(), 2);
            universe_labels.insert(cid, clabel);
            added_extra += 1;
        }
    }

    if universe_weights.is_empty() {
        return Ok(MinimalTestPlan {
            selected_tests: Vec::new(),
            total_reachable_tests: 0,
            covered_targets: Vec::new(),
            uncovered_targets: Vec::new(),
            covered_weight: 0,
            total_weight: 0,
            direct_targets_covered: 0,
            direct_targets_total: 0,
            searched_depth: 0,
            auto_deepened: false,
            suggested_test_commands: Vec::new(),
        });
    }

    let initial_depth = max_depth.max(6);
    let adaptive_cap = max_depth.max(12);
    let max_nodes = 4_000usize;
    let mut test_reach: BTreeMap<String, BTreeMap<String, ReachInfo>> = BTreeMap::new();
    let mut covered_at_initial: BTreeSet<String> = BTreeSet::new();
    let mut owned_rev_graph: Option<ReverseCallGraph> = None;
    let mut cached_test_ids: Option<BTreeSet<String>> = None;

    let universe_keys: Vec<String> = universe_weights.keys().cloned().collect();
    if let Some(cached) = db.load_cached_test_reach(&universe_keys, initial_depth)? {
        for (tid, tmap) in cached {
            for (uid, (hops, is_def)) in tmap {
                covered_at_initial.insert(uid.clone());
                test_reach.entry(tid.clone()).or_default().insert(
                    uid,
                    ReachInfo {
                        min_hops: hops,
                        min_cost: hops,
                        has_definite: is_def,
                    },
                );
            }
        }
    } else {
        let test_ids = match cached_test_ids.as_ref() {
            Some(ids) => ids,
            None => {
                cached_test_ids = Some(db.load_test_cell_ids()?);
                cached_test_ids.as_ref().ok_or_else(|| {
                    crate::error::CodeGraphenError::InvalidInput("test_ids".into())
                })?
            }
        };
        let rev_adj = match preloaded_rev_graph {
            Some(g) => &g.rev_calls,
            None => {
                owned_rev_graph = Some(ReverseCallGraph::load(db)?);
                &owned_rev_graph
                    .as_ref()
                    .ok_or_else(|| {
                        crate::error::CodeGraphenError::InvalidInput("rev_graph".into())
                    })?
                    .rev_calls
            }
        };
        for uid in &universe_keys {
            let reached = bfs_reach_tests(uid, rev_adj, test_ids, initial_depth, max_nodes);
            if !reached.is_empty() {
                covered_at_initial.insert(uid.clone());
            }
            for (tid, info) in reached {
                test_reach
                    .entry(tid)
                    .or_default()
                    .entry(uid.clone())
                    .and_modify(|cur| {
                        cur.min_hops = cur.min_hops.min(info.min_hops);
                        cur.min_cost = cur.min_cost.min(info.min_cost);
                        cur.has_definite = cur.has_definite || info.has_definite;
                    })
                    .or_insert(info);
            }
        }
    }

    if db.count_evidence_records()? > 0 {
        let test_ids = match cached_test_ids.as_ref() {
            Some(ids) => ids,
            None => {
                cached_test_ids = Some(db.load_test_cell_ids()?);
                cached_test_ids.as_ref().ok_or_else(|| {
                    crate::error::CodeGraphenError::InvalidInput("test_ids".into())
                })?
            }
        };
        for (tid, uid) in
            crate::dynamic_evidence::load_dynamic_test_hits(db, &universe_keys, test_ids)?
        {
            covered_at_initial.insert(uid.clone());
            test_reach
                .entry(tid)
                .or_default()
                .entry(uid)
                .and_modify(|cur| {
                    cur.min_hops = cur.min_hops.min(1);
                    cur.min_cost = cur.min_cost.min(1);
                    cur.has_definite = true;
                })
                .or_insert(ReachInfo {
                    min_hops: 1,
                    min_cost: 1,
                    has_definite: true,
                });
        }
    }

    let uncovered_after_initial: Vec<String> = direct_target_ids
        .iter()
        .filter(|uid| !covered_at_initial.contains(*uid))
        .cloned()
        .collect();

    let (searched_depth, auto_deepened) =
        if !uncovered_after_initial.is_empty() && initial_depth < adaptive_cap {
            let test_ids = match cached_test_ids.as_ref() {
                Some(ids) => ids,
                None => {
                    cached_test_ids = Some(db.load_test_cell_ids()?);
                    cached_test_ids.as_ref().ok_or_else(|| {
                        crate::error::CodeGraphenError::InvalidInput("test_ids".into())
                    })?
                }
            };
            let rev_adj = match preloaded_rev_graph {
                Some(g) => &g.rev_calls,
                None => {
                    if owned_rev_graph.is_none() {
                        owned_rev_graph = Some(ReverseCallGraph::load(db)?);
                    }
                    &owned_rev_graph
                        .as_ref()
                        .ok_or_else(|| {
                            crate::error::CodeGraphenError::InvalidInput("rev_graph".into())
                        })?
                        .rev_calls
                }
            };
            for uid in &uncovered_after_initial {
                let reached = bfs_reach_tests(uid, rev_adj, test_ids, adaptive_cap, max_nodes);
                for (tid, info) in reached {
                    test_reach
                        .entry(tid)
                        .or_default()
                        .entry(uid.clone())
                        .and_modify(|cur| {
                            cur.min_hops = cur.min_hops.min(info.min_hops);
                            cur.min_cost = cur.min_cost.min(info.min_cost);
                            cur.has_definite = cur.has_definite || info.has_definite;
                        })
                        .or_insert(info);
                }
            }
            (adaptive_cap, true)
        } else {
            (initial_depth, false)
        };

    // Test helpers (functions in `context:test` called by another test) are deprioritized
    // behind runnable test entrypoints so `minimal tests` selects `#[test]` functions rather
    // than internal helpers like `call_fix()` or `setup()`.
    let candidate_tests: BTreeSet<String> = test_reach
        .keys()
        .chain(co_changed_test_ids.iter())
        .cloned()
        .collect();
    let test_helper_ids: BTreeSet<String> = db.load_test_helper_ids_for(&candidate_tests)?;

    let mut remaining_universe: BTreeMap<String, u32> = universe_weights.clone();
    let mut selected_order: Vec<String> = Vec::new();
    let mut selected_set: BTreeSet<String> = BTreeSet::new();
    let mut co_changed_selected: BTreeSet<String> = BTreeSet::new();

    let run_tier = |eligible: &dyn Fn(&str, &ReachInfo) -> bool,
                    remaining: &mut BTreeMap<String, u32>,
                    order: &mut Vec<String>,
                    selected: &mut BTreeSet<String>| {
        // Prune any universe element already satisfied by an earlier-selected test at this tier.
        let already_covered: Vec<String> = remaining
            .keys()
            .filter(|uid| {
                selected.iter().any(|tid| {
                    test_reach
                        .get(tid)
                        .and_then(|m| m.get(*uid))
                        .is_some_and(|info| eligible(tid, info))
                })
            })
            .cloned()
            .collect();
        for uid in already_covered {
            remaining.remove(&uid);
        }

        if remaining.is_empty() || budget.is_some_and(|cap| order.len() >= cap) {
            return;
        }

        let mut candidates = Vec::new();
        for (test_id, reach_map) in &test_reach {
            if selected.contains(test_id) {
                continue;
            }
            let mut cover_ids = Vec::new();
            let mut min_hops = usize::MAX;
            let mut min_cost = usize::MAX;
            let mut direct_hits = 0u32;
            for uid in remaining.keys() {
                let Some(info) = reach_map.get(uid) else {
                    continue;
                };
                if !eligible(test_id, info) {
                    continue;
                }
                if let Ok(id) = Id::new(uid.clone()) {
                    cover_ids.push(id);
                    min_hops = min_hops.min(info.min_hops);
                    min_cost = min_cost.min(info.min_cost);
                    if direct_target_ids.contains(uid) {
                        direct_hits += 1;
                    }
                }
            }
            if cover_ids.is_empty() {
                continue;
            }
            let Ok(cid) = Id::new(test_id.clone()) else {
                continue;
            };
            let closeness = 64u32.saturating_sub(min_hops.min(63) as u32);
            let priority = direct_hits.saturating_mul(100).saturating_add(closeness);
            candidates.push(
                CoverageCandidate::new(cid, cover_ids)
                    .with_priority(priority)
                    .with_cost(min_cost.max(1) as u32),
            );
        }
        if candidates.is_empty() {
            return;
        }

        let universe_elems: Vec<WeightedUniverseElement> = remaining
            .iter()
            .filter_map(|(uid, w)| {
                Id::new(uid.clone())
                    .ok()
                    .map(|id| WeightedUniverseElement::new(id, *w))
            })
            .collect();
        let mut selector =
            WeightedCoverageSelector::new(universe_elems).with_candidates(candidates);
        if let Some(cap) = budget {
            selector = selector.with_budget(cap - order.len());
        }
        let selection = selector.select();
        for sid in &selection.selected_ids {
            let s_str = sid.as_str().to_owned();
            if selected.insert(s_str.clone()) {
                order.push(s_str);
            }
        }
        for covered_id in &selection.covered_ids {
            remaining.remove(covered_id.as_str());
        }
    };

    // Tier 0: co-changed runnable test entrypoints in the same git diff (any depth <= searched_depth).
    if !co_changed_test_ids.is_empty() {
        run_tier(
            &|tid, _info| !test_helper_ids.contains(tid) && co_changed_test_ids.contains(tid),
            &mut remaining_universe,
            &mut selected_order,
            &mut selected_set,
        );
        // Fallback: if co-changed tests weren't statically linked (e.g. CLI/fixture tests),
        // retain up to 3 sorted co-changed tests (entrypoints first, then helpers) so regression
        // tests are never dropped.
        if selected_order.is_empty() {
            let max_fallback = budget
                .map(|cap| cap.saturating_sub(selected_order.len()))
                .unwrap_or(3)
                .min(3);
            for tid in co_changed_test_ids
                .iter()
                .filter(|tid| !test_helper_ids.contains(*tid))
            {
                if co_changed_selected.len() >= max_fallback {
                    break;
                }
                if db.load_cell_info(tid)?.is_some() && selected_set.insert(tid.clone()) {
                    selected_order.push(tid.clone());
                    co_changed_selected.insert(tid.clone());
                }
            }
            if co_changed_selected.is_empty() {
                for tid in co_changed_test_ids
                    .iter()
                    .filter(|tid| test_helper_ids.contains(*tid))
                {
                    if co_changed_selected.len() >= max_fallback {
                        break;
                    }
                    if db.load_cell_info(tid)?.is_some() && selected_set.insert(tid.clone()) {
                        selected_order.push(tid.clone());
                        co_changed_selected.insert(tid.clone());
                    }
                }
            }
        }
    }

    // Tier 1: close definite test entrypoints (d <= 2, definite `calls` path).
    run_tier(
        &|tid, info| !test_helper_ids.contains(tid) && info.min_hops <= 2 && info.has_definite,
        &mut remaining_universe,
        &mut selected_order,
        &mut selected_set,
    );
    // Tier 2: near test entrypoints (d <= 4, definite or possible).
    run_tier(
        &|tid, info| !test_helper_ids.contains(tid) && info.min_hops <= 4,
        &mut remaining_universe,
        &mut selected_order,
        &mut selected_set,
    );
    // Tier 3: medium test entrypoints (d <= 6, definite or possible).
    run_tier(
        &|tid, info| !test_helper_ids.contains(tid) && info.min_hops <= 6,
        &mut remaining_universe,
        &mut selected_order,
        &mut selected_set,
    );
    // Deep fallback (d > 6) and helper fallback only chase remaining direct targets,
    // so distant E2E catch-all tests are never pulled in solely for indirect depth-1 callers.
    remaining_universe.retain(|uid, _| direct_target_ids.contains(uid));
    // Tier 4: deep test-entrypoint fallback (d <= searched_depth) only for targets still uncovered.
    run_tier(
        &|tid, info| !test_helper_ids.contains(tid) && info.min_hops <= searched_depth,
        &mut remaining_universe,
        &mut selected_order,
        &mut selected_set,
    );
    // Tier 5: helper fallback (d <= searched_depth) if no runnable test entrypoint covered the item.
    run_tier(
        &|tid, info| test_helper_ids.contains(tid) && info.min_hops <= searched_depth,
        &mut remaining_universe,
        &mut selected_order,
        &mut selected_set,
    );

    let fallback_not_in_reach = co_changed_selected
        .iter()
        .filter(|tid| !test_reach.contains_key(*tid))
        .count();
    let total_reachable_tests = test_reach.len() + fallback_not_in_reach;

    let mut final_covered_ids: BTreeSet<String> = BTreeSet::new();
    let mut selected_tests = Vec::with_capacity(selected_order.len());
    for s_str in &selected_order {
        let meta = db.load_hop_node_meta(s_str, 1, "test".to_owned())?;
        let (covers_labels, min_depth) = if let Some(reach_map) = test_reach.get(s_str) {
            let mut labels = Vec::new();
            let mut md = usize::MAX;
            for (uid, info) in reach_map {
                if let Some(label) = universe_labels.get(uid) {
                    labels.push(label.clone());
                    md = md.min(info.min_hops);
                    final_covered_ids.insert(uid.clone());
                }
            }
            labels.sort();
            if labels.is_empty() && co_changed_selected.contains(s_str) {
                (vec!["(co-changed test)".to_owned()], 0)
            } else {
                (labels, if md == usize::MAX { 1 } else { md })
            }
        } else if co_changed_selected.contains(s_str) {
            (vec!["(co-changed test)".to_owned()], 0)
        } else {
            (Vec::new(), 1)
        };
        selected_tests.push(SelectedTest {
            id: s_str.clone(),
            label: meta.label,
            rel_path: meta.rel_path,
            start_line: meta.start_line,
            covers_labels,
            min_depth,
            co_changed: co_changed_test_ids.contains(s_str),
        });
    }

    let direct_targets_total = direct_target_ids.len();
    let direct_targets_covered = final_covered_ids
        .iter()
        .filter(|id| direct_target_ids.contains(*id))
        .count();
    let mut covered_weight = 0u32;
    let mut total_weight = 0u32;
    let mut covered_targets = Vec::new();
    let mut uncovered_targets = Vec::new();
    for (uid, w) in &universe_weights {
        total_weight = total_weight.saturating_add(*w);
        let label = universe_labels.get(uid).cloned().unwrap_or_default();
        if final_covered_ids.contains(uid) {
            covered_weight = covered_weight.saturating_add(*w);
            covered_targets.push(label);
        } else {
            uncovered_targets.push(label);
        }
    }
    covered_targets.sort();
    uncovered_targets.sort();

    let suggested_test_commands = crate::test_cmd::build_suggested_test_commands(&selected_tests);
    Ok(MinimalTestPlan {
        selected_tests,
        total_reachable_tests,
        covered_targets,
        uncovered_targets,
        covered_weight,
        total_weight,
        direct_targets_covered,
        direct_targets_total,
        searched_depth,
        auto_deepened,
        suggested_test_commands,
    })
}

/// Builds a compact closure/soundness certificate enumerating top indirect dispatch sites.
pub fn build_soundness_certificate(
    db: &CodeGraphDb,
    candidates: &[CandidateCaller],
    direct_closed: bool,
) -> SoundnessCertificate {
    let repo_root = db.load_repo_root().ok().flatten();
    let indirect_sites: Vec<String> = candidates
        .iter()
        .take(6)
        .map(|c| {
            let loc = match (&c.rel_path, c.start_line) {
                (Some(p), Some(l)) => format!("{p}:{l}"),
                (Some(p), None) => p.clone(),
                _ => "-".to_owned(),
            };
            let snippet =
                load_call_site_line(repo_root.as_deref(), c.rel_path.as_deref(), c.start_line);
            match snippet {
                Some(s) => format!("{} ({loc}) [{}] | {s}", c.label, c.relation_type),
                None => format!("{} ({loc}) [{}]", c.label, c.relation_type),
            }
        })
        .collect();
    SoundnessCertificate {
        direct_status: if direct_closed {
            "closed".to_owned()
        } else {
            "open".to_owned()
        },
        indirect_site_count: candidates.len(),
        indirect_sites,
    }
}

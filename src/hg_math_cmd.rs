//! Higher-order HigherGraphen v0.13.0 mathematical workflows for `codegraphen`:
//! - Local PPR ranking & Effective Resistance coupling
//! - Submodular knapsack + Pareto frontier minimal test selection
//! - Semiring `WhyProvenance` minimal witness chains
//! - MDL graph summarization (`overview --mode mdl`, `topology mdl`)
//! - Discrete Hodge 1-chain flow decomposition (`audit`, `topology hodge`)
//! - Formal Concept Analysis (`audit`, `topology fca`)
//! - Cellular sheaf `H^0`/`H^1` cohomology (`audit`, `topology sheaf`)
//! - Homology & persistence drift (`diff-impact --topology`, `topology homology`)
//! - Backward slicing & noninterference (`impact --slice`/`--taint-to`, `topology slice`)
//! - Z-set incremental delta preview (`topology zset`)
//! - DPO what-if & concurrent Critical Pair conflict checks (`scenario`)
//! - Evidence ingestion & Bayesian summary (`evidence`)

use crate::error::{CodeGraphenError, Result};
use crate::hg_math_extract::{build_dbsp_report, extract_call_edges, CallExtractSpec};
use crate::model::{
    AuditMathSummary, EvidenceRecord, EvidenceSummaryReport, MdlOverviewReport, ScenarioReport,
    TopologyDriftSummary, TopologyReport, WhyChain,
};
use crate::storage::CodeGraphDb;
use higher_graphen_core::Id;
use higher_graphen_reasoning::optimization::{
    solve_pareto_optimization, solve_submodular_knapsack, Objective, ObjectiveDirection,
    OptimizationCandidate, OptimizationProblem, SubmodularCandidate, SubmodularProblem,
};
use higher_graphen_reasoning::sheaf::{
    analyze_sheaf_cohomology, analyze_typed_effect_sheaf, CellularSheaf, EdgeRestriction,
    EffectLayerSheafInput, TypedCallEdge, TypedNodeStalk, EFFECT_PANIC, EFFECT_UNSAFE,
};
pub(crate) use higher_graphen_reasoning::sheaf::{EFFECT_DB, EFFECT_IO};
use higher_graphen_structure::morphism::{
    check_parallel_independence, evaluate_dpo_rule_in, DpoRule,
};
use higher_graphen_structure::space::{
    analyze_cochange_hypergraph, check_noninterference_in, compute_backward_slice_in,
    compute_concept_lattice, compute_quotient_from_signatures, effective_resistance_in,
    hodge_decompose_1_chains, local_ppr_in, solve_semiring_paths_in, summarize_graph_mdl_in, Cell,
    CochangeInput, CommitHyperedge, Complex, ComplexType, EffectiveResistanceInput,
    FiniteOrderRelationSet, FormalContext, HodgeDecompositionInput, InMemorySpaceStore,
    LocalPprInput, MdlSummaryInput, OrderRelation, OrientedEdge, OrientedFace, SemiringPathInput,
    Space, SpaceReader, TraversalDirection, WhyProvenance, ZSet,
};
use higher_graphen_structure::topology::{
    analyze_dowker_complex, persistence_distance, summarize_filtration, DowkerInput,
    FiltrationStage, PersistenceDistanceRequest,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Computes Local PPR scores anchored at `seed_ids` (incoming callers), scaled to `u64`
/// micro-units (`1_000_000 = 1.0`) for injection into `BudgetedProjectionInput::custom_scores`.
pub fn compute_ppr_scores_u64(
    db: &CodeGraphDb,
    space_id: &Id,
    seed_ids: &[Id],
    max_pushes: usize,
) -> Result<BTreeMap<Id, u64>> {
    if seed_ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let input = LocalPprInput::new(space_id.clone(), seed_ids.iter().cloned())
        .in_direction(TraversalDirection::Incoming)
        .with_relation_types(["calls".to_owned()])
        .with_params(0.15, 1e-3)
        .with_max_pushes(max_pushes);
    let rep = local_ppr_in(db.space_store(), &input)?;
    Ok(rep
        .scores
        .into_iter()
        .map(|s| (s.cell_id, (s.score * 1_000_000.0).round() as u64))
        .collect())
}

/// Computes bounded effective resistance coupling from `seed_ids` to `target_ids`.
pub fn compute_resistance_map(
    db: &CodeGraphDb,
    space_id: &Id,
    seed_ids: &[Id],
    target_ids: &[Id],
) -> Result<BTreeMap<(String, String), f64>> {
    if seed_ids.is_empty() || target_ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let input = EffectiveResistanceInput::new(
        space_id.clone(),
        seed_ids.iter().take(4).cloned(),
        target_ids.iter().take(12).cloned(),
    )
    .with_relation_types(["calls".to_owned()])
    .with_max_cells(96);
    let rep = effective_resistance_in(db.space_store(), &input)?;
    Ok(rep
        .pair_resistances
        .into_iter()
        .filter(|p| p.connected)
        .map(|p| {
            (
                (
                    p.source_cell_id.as_str().to_owned(),
                    p.target_cell_id.as_str().to_owned(),
                ),
                p.resistance,
            )
        })
        .collect())
}

/// Computes compact why-provenance chains explaining why `caller_ids` reach `target_ids`.
pub fn compute_why_chains(
    db: &CodeGraphDb,
    space_id: &Id,
    target_ids: &[String],
    caller_ids: &[String],
    limit: usize,
) -> Result<Vec<WhyChain>> {
    if target_ids.is_empty() || caller_ids.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let seeds: Vec<Id> = target_ids
        .iter()
        .filter_map(|s| Id::new(s.clone()).ok())
        .collect();
    if seeds.is_empty() {
        return Ok(Vec::new());
    }
    let rep = solve_semiring_paths_in(
        db.space_store(),
        &SemiringPathInput {
            space_id: space_id.clone(),
            seed_cell_ids: seeds,
            relation_types: vec!["calls".to_owned()],
            direction: TraversalDirection::Incoming,
            max_depth: 3,
            max_cells: 96,
        },
        |inc| WhyProvenance::witness(inc.id.clone()),
    )?;
    let mut chains = Vec::new();
    for cid_str in caller_ids {
        if chains.len() >= limit {
            break;
        }
        let Ok(cid) = Id::new(cid_str.clone()) else {
            continue;
        };
        let Some(why) = rep.values.get(&cid) else {
            continue;
        };
        let Some(monomial) = why.monomials.first() else {
            continue;
        };
        if monomial.is_empty() {
            continue;
        }
        let mut labels = Vec::new();
        for inc_id in monomial.iter().take(4) {
            if let Some(inc) = db.space_store().get_incidence(inc_id)? {
                let f = db
                    .load_hop_node_meta(inc.from_cell_id.as_str(), 0, "calls".into())?
                    .label;
                let t = db
                    .load_hop_node_meta(inc.to_cell_id.as_str(), 0, "calls".into())?
                    .label;
                labels.push(format!("{f}->{t}"));
            }
        }
        if !labels.is_empty() {
            let target_label = db.load_hop_node_meta(cid_str, 0, "calls".into())?.label;
            chains.push(WhyChain {
                target_label,
                path_labels: labels,
            });
        }
    }
    Ok(chains)
}

/// Runs HG submodular knapsack + Pareto frontier analysis over candidate tests and returns
/// `(selected_ids, pareto_note)`.
pub fn select_tests_with_pareto(
    test_covers: &[(String, String, BTreeMap<String, f64>, f64)], // (id, file, covers_weights, cost)
    budget: f64,
    max_items: usize,
) -> Result<(Vec<String>, String)> {
    if test_covers.is_empty() {
        return Ok((Vec::new(), "no candidate tests".to_owned()));
    }
    let mut group_caps: BTreeMap<String, usize> = BTreeMap::new();
    let mut sub_cands = Vec::with_capacity(test_covers.len());
    let mut opt_cands = Vec::with_capacity(test_covers.len());
    for (tid, file, cov, cost) in test_covers {
        let Ok(id) = Id::new(tid.clone()) else {
            continue;
        };
        let mut cov_map = BTreeMap::new();
        let mut cov_sum = 0.0;
        for (target, &w) in cov {
            if let Ok(t_id) = Id::new(target.clone()) {
                cov_map.insert(t_id, w);
                cov_sum += w;
            }
        }
        group_caps.entry(file.clone()).or_insert(2);
        sub_cands.push(SubmodularCandidate {
            id: id.clone(),
            covers: cov_map,
            cost: (*cost).max(0.5),
            group: Some(file.clone()),
        });
        opt_cands.push(OptimizationCandidate {
            id,
            scores: BTreeMap::from([
                (Id::new("obj:cov")?, cov_sum),
                (Id::new("obj:cost")?, (*cost).max(0.5)),
            ]),
            violated_hard_constraints: Vec::new(),
        });
    }
    let sub_rep = solve_submodular_knapsack(&SubmodularProblem {
        candidates: sub_cands,
        budget: budget.max(1.0),
        max_items: Some(max_items.max(1)),
        group_caps,
    })?;
    let pareto_rep = solve_pareto_optimization(&OptimizationProblem {
        id: Id::new("opt:tests")?,
        objectives: vec![
            Objective {
                id: Id::new("obj:cov")?,
                direction: ObjectiveDirection::Maximize,
                weight: 1.0,
                priority: 0,
            },
            Objective {
                id: Id::new("obj:cost")?,
                direction: ObjectiveDirection::Minimize,
                weight: 0.25,
                priority: 1,
            },
        ],
        candidates: opt_cands,
        max_selected: Some(max_items.max(1)),
    })?;
    let note = format!(
        "submodular(gain={:.1}, approx>={:.2}) pareto_frontier={}/{}",
        sub_rep.total_gain,
        sub_rep.approximation_guarantee,
        pareto_rep.pareto_frontier.len(),
        test_covers.len()
    );
    Ok((
        sub_rep
            .selected_ids
            .into_iter()
            .map(|id| id.as_str().to_owned())
            .collect(),
        note,
    ))
}

/// Computes MDL graph summarization around `seed` (or highest-degree hub if `None`).
pub fn compute_mdl_overview(
    db: &CodeGraphDb,
    space_id: &Id,
    seed: Option<&str>,
    max_cells: usize,
) -> Result<MdlOverviewReport> {
    let seed_id = match seed {
        Some(s) => Id::new(db.resolve_target_cell(s)?)?,
        None => {
            let top = db.load_top_symbol_metrics(1)?;
            let first =
                top.into_iter().next().map(|r| r.0).ok_or_else(|| {
                    CodeGraphenError::InvalidInput("graph has no symbols".to_owned())
                })?;
            Id::new(first)?
        }
    };
    let rep = summarize_graph_mdl_in(
        db.space_store(),
        &MdlSummaryInput {
            space_id: space_id.clone(),
            seed_cell_ids: vec![seed_id],
            relation_types: vec!["calls".to_owned()],
            max_cells: max_cells.clamp(6, 48),
            max_supernodes: 8,
            max_merges: 24,
        },
    )?;
    let cell_count = rep.supernodes.iter().map(|s| s.member_cell_ids.len()).sum();
    let supernodes = rep
        .supernodes
        .into_iter()
        .map(|s| {
            let members = s
                .member_cell_ids
                .into_iter()
                .map(|m| {
                    db.load_hop_node_meta(m.as_str(), 0, "mdl".into())
                        .map(|n| n.label)
                        .unwrap_or_else(|_| m.as_str().to_owned())
                })
                .collect();
            (s.id.as_str().to_owned(), members, s.internal_edge_count)
        })
        .collect();
    let super_edges = rep
        .super_edges
        .into_iter()
        .map(|e| {
            (
                e.from_supernode.as_str().to_owned(),
                e.to_supernode.as_str().to_owned(),
                e.density_bps,
            )
        })
        .collect();
    Ok(MdlOverviewReport {
        cell_count,
        supernodes,
        super_edges,
        positive_corrections: rep.positive_corrections.len(),
        negative_corrections: rep.negative_corrections.len(),
        bits_before: rep.bits_before,
        bits_after: rep.bits_after,
        compression_ratio: rep.compression_ratio,
        exact_reconstruction: rep.exact_reconstruction,
        truncated: rep.truncated,
    })
}

fn build_crate_hodge(
    db: &CodeGraphDb,
    space_id: &Id,
) -> Result<(f64, f64, Vec<String>, usize, usize, usize)> {
    let edges = db.load_typed_edges_by_types(&["depends_on"])?;
    let mut crate_edges = Vec::new();
    for (from, to, _, _) in edges {
        if from.starts_with("crate:") && to.starts_with("crate:") && from != to {
            crate_edges.push((from, to));
        }
    }
    let _ = space_id;
    build_crate_hodge_from_edges(&crate_edges)
}

fn build_crate_hodge_from_edges(
    crate_edges: &[(String, String)],
) -> Result<(f64, f64, Vec<String>, usize, usize, usize)> {
    let mut vertices = BTreeSet::new();
    for (from, to) in crate_edges {
        if from != to {
            vertices.insert(from.clone());
            vertices.insert(to.clone());
        }
    }
    if crate_edges.is_empty() {
        return Ok((1.0, 0.0, Vec::new(), vertices.len(), 0, 0));
    }
    let vlist: Vec<Id> = vertices
        .into_iter()
        .filter_map(|s| Id::new(s).ok())
        .collect();
    let vidx: BTreeMap<Id, usize> = vlist
        .iter()
        .cloned()
        .enumerate()
        .map(|(i, id)| (id, i))
        .collect();
    let mut edges_1 = Vec::new();
    let mut flow = Vec::new();
    let mut edge_lookup: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    for (idx, (from, to)) in crate_edges.iter().enumerate() {
        let (Ok(fid), Ok(tid)) = (Id::new(from.clone()), Id::new(to.clone())) else {
            continue;
        };
        let (Some(&fi), Some(&ti)) = (vidx.get(&fid), vidx.get(&tid)) else {
            continue;
        };
        let ei = edges_1.len();
        edges_1.push(OrientedEdge {
            edge_id: Id::new(format!("e:{idx}:{from}->{to}"))?,
            from_idx: fi,
            to_idx: ti,
        });
        flow.push(1.0);
        edge_lookup.insert((fi, ti), ei);
    }
    let mut faces_2 = Vec::new();
    let mut f_idx = 0usize;
    for &(a, b) in edge_lookup.keys() {
        for &(b2, c) in edge_lookup.keys() {
            if b2 != b || c == a {
                continue;
            }
            if let (Some(&e1), Some(&e2), Some(&e3)) = (
                edge_lookup.get(&(a, b)),
                edge_lookup.get(&(b, c)),
                edge_lookup.get(&(c, a)),
            ) {
                faces_2.push(OrientedFace {
                    face_id: Id::new(format!("f:tri:{f_idx}"))?,
                    boundary_edges: vec![(e1, 1), (e2, 1), (e3, 1)],
                });
                f_idx += 1;
                if f_idx >= 32 {
                    break;
                }
            }
        }
        if f_idx >= 32 {
            break;
        }
    }
    let rep = hodge_decompose_1_chains(&HodgeDecompositionInput {
        cell_ids_0: vlist.clone(),
        edges_1: edges_1.clone(),
        faces_2: faces_2.clone(),
        edge_flow: flow,
        max_iterations: 120,
        tolerance: 1e-6,
    })?;
    let top_curl = rep
        .top_curl_edges
        .into_iter()
        .take(5)
        .map(|w| format!("{} ({:.2})", w.edge_id, w.curl_value))
        .collect();
    Ok((
        rep.gradient_ratio,
        rep.curl_ratio,
        top_curl,
        vlist.len(),
        edges_1.len(),
        faces_2.len(),
    ))
}

fn build_crate_sheaf(db: &CodeGraphDb, space_id: &Id) -> Result<(usize, Vec<String>)> {
    let crate_edges: Vec<(String, String)> = db
        .load_typed_edges_by_types(&["depends_on"])?
        .into_iter()
        .filter(|(from, to, _, _)| {
            from.starts_with("crate:") && to.starts_with("crate:") && from != to
        })
        .map(|(from, to, _, _)| (from, to))
        .collect();
    build_crate_sheaf_from_edges(space_id, &crate_edges)
}

fn build_crate_sheaf_from_edges(
    space_id: &Id,
    crate_edges: &[(String, String)],
) -> Result<(usize, Vec<String>)> {
    let mut vdims = BTreeMap::new();
    let mut edims = BTreeMap::new();
    let mut restrictions = Vec::new();
    for (idx, (from, to)) in crate_edges.iter().enumerate() {
        if from == to {
            continue;
        }
        if restrictions.len() >= 64 {
            break;
        }
        let (Ok(fv), Ok(tv)) = (Id::new(from.clone()), Id::new(to.clone())) else {
            continue;
        };
        let eid = Id::new(format!("sheaf:e:{idx}"))?;
        vdims.insert(fv.clone(), 1);
        vdims.insert(tv.clone(), 1);
        edims.insert(eid.clone(), 1);
        restrictions.push(EdgeRestriction {
            edge_id: eid,
            from_vertex: fv,
            to_vertex: tv,
            from_matrix: vec![vec![1]],
            to_matrix: vec![vec![1]],
        });
    }
    if restrictions.is_empty() {
        return Ok((0, Vec::new()));
    }
    let rep = analyze_sheaf_cohomology(&CellularSheaf {
        space_id: space_id.clone(),
        vertex_stalk_dims: vdims,
        edge_stalk_dims: edims,
        restrictions,
    })?;
    let witnesses = rep
        .inconsistent_edge_witnesses
        .into_iter()
        .take(8)
        .map(|id| id.as_str().to_owned())
        .collect();
    Ok((rep.h1_dimension, witnesses))
}

fn build_fca_clusters(db: &CodeGraphDb, limit: usize) -> Result<Vec<String>> {
    let top = db.load_top_symbol_metrics(24)?;
    let mut map: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
    let top_set: BTreeSet<String> = top.into_iter().map(|r| r.0).collect();
    for (from, to, _, _) in db.load_typed_edges_by_types(&["calls"])? {
        if top_set.contains(&from) && !to.starts_with("unresolved:") && from != to {
            if let (Ok(f), Ok(t)) = (Id::new(from), Id::new(to)) {
                map.entry(f).or_default().insert(t);
            }
        }
    }
    if map.is_empty() {
        return Ok(Vec::new());
    }
    let ctx = FormalContext::new(map);
    let rep = compute_concept_lattice(&ctx, 64)?;
    let mut out = Vec::new();
    for grp in rep.object_equivalence_groups.into_iter().take(limit) {
        let names: Vec<String> = grp
            .members
            .iter()
            .map(|id| {
                db.load_hop_node_meta(id.as_str(), 0, "fca".into())
                    .map(|n| n.label)
                    .unwrap_or_else(|_| id.as_str().to_owned())
            })
            .collect();
        out.push(format!(
            "equiv[{}] ({} shared callees)",
            names.join(", "),
            grp.shared_signature.len()
        ));
    }
    Ok(out)
}

fn compute_layer_order_violations(db: &CodeGraphDb, space_id: &Id) -> Result<usize> {
    let mut set =
        FiniteOrderRelationSet::new(space_id.clone(), space_id.clone(), "depends_on", [])?;
    let mut elems = BTreeSet::new();
    for (idx, (from, to, _, _)) in db
        .load_typed_edges_by_types(&["depends_on"])?
        .into_iter()
        .enumerate()
    {
        if !(from.starts_with("crate:") && to.starts_with("crate:") && from != to) {
            continue;
        }
        let (Ok(fid), Ok(tid)) = (Id::new(from), Id::new(to)) else {
            continue;
        };
        elems.insert(fid.clone());
        elems.insert(tid.clone());
        set = set.with_relation(OrderRelation::new(
            Id::new(format!("ord:{idx}"))?,
            space_id.clone(),
            "depends_on",
            fid,
            tid,
        )?);
    }
    if elems.is_empty() {
        return Ok(0);
    }
    set.element_ids = elems.into_iter().collect();
    Ok(set.analyze()?.obstructions.len())
}

/// Computes compact mathematical health metrics included inside `audit`.
pub fn compute_audit_math_summary(db: &CodeGraphDb, space_id: &Id) -> Result<AuditMathSummary> {
    let (grad_r, curl_r, top_curl, _, _, _) = build_crate_hodge(db, space_id)?;
    let (sheaf_h1, _) = build_crate_sheaf(db, space_id)?;
    let fca_clusters = build_fca_clusters(db, 5)?;
    let layer_order_violations = compute_layer_order_violations(db, space_id)?;
    let spec_cells = db.load_spec_cell_ids()?;
    let spec_pullback_matched = db
        .load_typed_edges_by_types(&["corresponds_to", "references"])?
        .into_iter()
        .filter(|(f, _, _, _)| spec_cells.contains(f))
        .count();
    let evidence_count = db.count_evidence_records()?;
    Ok(AuditMathSummary {
        hodge_gradient_ratio: grad_r,
        hodge_curl_ratio: curl_r,
        top_curl_edges: top_curl,
        fca_clusters,
        sheaf_h1_dimension: sheaf_h1,
        spec_pullback_matched,
        layer_order_violations,
        evidence_count,
    })
}

fn build_fca_clusters_scoped(
    db: &CodeGraphDb,
    limit: usize,
    in_scope_cells: &BTreeSet<String>,
) -> Result<Vec<String>> {
    if in_scope_cells.is_empty() {
        return Ok(Vec::new());
    }
    let mut scoped_top: BTreeSet<String> = db
        .load_top_symbol_metrics(256)?
        .into_iter()
        .map(|r| r.0)
        .filter(|cid| in_scope_cells.contains(cid))
        .take(24)
        .collect();
    if scoped_top.is_empty() {
        scoped_top = in_scope_cells.iter().take(24).cloned().collect();
    }
    let mut map: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
    for (from, to, _, _) in db.load_typed_edges_by_types(&["calls"])? {
        if scoped_top.contains(&from) && !to.starts_with("unresolved:") && from != to {
            if let (Ok(f), Ok(t)) = (Id::new(from), Id::new(to)) {
                map.entry(f).or_default().insert(t);
            }
        }
    }
    if map.is_empty() {
        return Ok(Vec::new());
    }
    let ctx = FormalContext::new(map);
    let rep = compute_concept_lattice(&ctx, 64)?;
    let mut out = Vec::new();
    for grp in rep.object_equivalence_groups.into_iter().take(limit) {
        let names: Vec<String> = grp
            .members
            .iter()
            .map(|id| {
                db.load_hop_node_meta(id.as_str(), 0, "fca".into())
                    .map(|n| n.label)
                    .unwrap_or_else(|_| id.as_str().to_owned())
            })
            .collect();
        out.push(format!(
            "equiv[{}] ({} shared callees)",
            names.join(", "),
            grp.shared_signature.len()
        ));
    }
    Ok(out)
}

/// Computes compact mathematical health metrics scoped to `in_scope_files` / `in_scope_cells`
/// using [`crate::scope_impl::DefaultScopedLayerOrderEngine`] (`[Q4]` Option A1).
pub fn compute_audit_math_summary_scoped(
    db: &CodeGraphDb,
    space_id: &Id,
    in_scope_files: &BTreeSet<String>,
    in_scope_cells: &BTreeSet<String>,
    mode: crate::scope_spec::CycleScopeMode,
) -> Result<AuditMathSummary> {
    use crate::scope_impl::DefaultScopedLayerOrderEngine;
    use crate::scope_spec::{CrateDepEvidence, ScopedLayerOrderEngine, ScopedLayerOrderInput};

    let mut file_to_crate: BTreeMap<String, String> = BTreeMap::new();
    for (crate_id, rel_path) in db.load_crate_file_memberships()? {
        file_to_crate.insert(rel_path, crate_id);
    }

    let mut evidences = Vec::new();
    for (from, to, _, _) in db.load_typed_edges_by_types(&["depends_on"])? {
        let (Some(from_file), Some(to_file)) =
            (from.strip_prefix("file:"), to.strip_prefix("file:"))
        else {
            continue;
        };
        if let (Some(from_crate), Some(to_crate)) =
            (file_to_crate.get(from_file), file_to_crate.get(to_file))
        {
            if from_crate != to_crate {
                evidences.push(CrateDepEvidence {
                    from_file: from_file.to_owned(),
                    to_file: to_file.to_owned(),
                    from_crate: from_crate.clone(),
                    to_crate: to_crate.clone(),
                });
            }
        }
    }

    let layer_res = DefaultScopedLayerOrderEngine.compute_scoped_layer_violations(
        &ScopedLayerOrderInput {
            evidences,
            in_scope_files: in_scope_files.clone(),
            mode,
        },
    );
    let (grad_r, curl_r, top_curl, _, _, _) =
        build_crate_hodge_from_edges(&layer_res.scoped_crate_edges)?;
    let (sheaf_h1, _) = build_crate_sheaf_from_edges(space_id, &layer_res.scoped_crate_edges)?;
    let fca_clusters = build_fca_clusters_scoped(db, 5, in_scope_cells)?;
    let spec_cells = db.load_spec_cell_ids()?;
    let spec_pullback_matched = db
        .load_typed_edges_by_types(&["corresponds_to", "references"])?
        .into_iter()
        .filter(|(f, t, _, _)| {
            spec_cells.contains(f) && (in_scope_cells.contains(f) || in_scope_cells.contains(t))
        })
        .count();
    let evidence_count = db.count_evidence_records_for_cells(in_scope_cells)?;
    Ok(AuditMathSummary {
        hodge_gradient_ratio: grad_r,
        hodge_curl_ratio: curl_r,
        top_curl_edges: top_curl,
        fca_clusters,
        sheaf_h1_dimension: sheaf_h1,
        spec_pullback_matched,
        layer_order_violations: layer_res.violation_count,
        evidence_count,
    })
}

/// Computes finite homology + optional persistence drift over the crate-level complex.
pub fn compute_topology_drift(
    db: &CodeGraphDb,
    space_id: &Id,
    base_ref: Option<&str>,
) -> Result<TopologyDriftSummary> {
    let (mem, complex_id, stage_base_cells, stage_full_cells) = build_crate_complex(db, space_id)?;
    let stage_ids = vec![Id::new("stage:base")?, Id::new("stage:full")?];
    let stages = vec![
        FiltrationStage::new(stage_ids[0].clone(), stage_base_cells.clone()),
        FiltrationStage::new(stage_ids[1].clone(), stage_full_cells.clone()),
    ];
    let pers = summarize_filtration(&mem, &complex_id, &stages)?;
    let last_topo = pers.stages.last().map(|s| &s.topology);
    let b0 = last_topo.map_or(0, |t| t.homology.betti_number(0));
    let b1 = last_topo.map_or(0, |t| t.homology.betti_number(1));
    let b2 = last_topo.map_or(0, |t| t.homology.betti_number(2));
    let euler = last_topo.map_or(0, |t| t.homology.euler_characteristic);
    let (c0, c1, c2) = count_dims(&mem, &stage_full_cells);

    let (bottleneck, wasserstein) = if base_ref.is_some() && !pers.intervals.is_empty() {
        let base_intervals: Vec<_> = pers
            .intervals
            .iter()
            .filter(|i| i.birth_stage_index == 0)
            .cloned()
            .collect();
        let req =
            PersistenceDistanceRequest::new(stage_ids, base_intervals, pers.intervals.clone());
        match persistence_distance(&req) {
            Ok(d) => {
                let bn = d
                    .dimensions
                    .iter()
                    .map(|x| x.bottleneck_doubled)
                    .max()
                    .unwrap_or(0) as f64
                    / 2.0;
                let ws = d.dimensions.iter().map(|x| x.wasserstein(1)).sum::<f64>();
                (bn, ws)
            }
            Err(_) => (0.0, 0.0),
        }
    } else {
        (0.0, 0.0)
    };
    let summary = format!("complex=[{c0},{c1},{c2}] betti=[{b0},{b1},{b2}] euler={euler} bn={bottleneck:.2} w1={wasserstein:.2}");
    Ok(TopologyDriftSummary {
        base_ref: base_ref.map(str::to_owned),
        cell_counts: [c0, c1, c2],
        betti: [b0, b1, b2],
        euler_characteristic: euler,
        bottleneck_distance: bottleneck,
        wasserstein_distance: wasserstein,
        summary,
    })
}

fn count_dims(store: &InMemorySpaceStore, cells: &[Id]) -> (usize, usize, usize) {
    let (mut c0, mut c1, mut c2) = (0, 0, 0);
    for id in cells {
        if let Ok(Some(c)) = store.get_cell(id) {
            match c.dimension {
                0 => c0 += 1,
                1 => c1 += 1,
                _ => c2 += 1,
            }
        }
    }
    (c0, c1, c2)
}

fn build_crate_complex(
    db: &CodeGraphDb,
    space_id: &Id,
) -> Result<(InMemorySpaceStore, Id, Vec<Id>, Vec<Id>)> {
    let mut mem = InMemorySpaceStore::new();
    mem.insert_space(Space::new(space_id.clone(), "crate_topology"))?;
    let edges = db.load_typed_edges_by_types(&["depends_on"])?;
    let mut vset = BTreeSet::new();
    let mut eset = Vec::new();
    for (f, t, _, _) in edges {
        if f.starts_with("crate:") && t.starts_with("crate:") && f != t {
            vset.insert(f.clone());
            vset.insert(t.clone());
            eset.push((f, t));
        }
    }
    let mut base_cells = Vec::new();
    let mut full_cells = Vec::new();
    for v in &vset {
        let vid = Id::new(v.clone())?;
        mem.insert_cell(Cell::new(vid.clone(), space_id.clone(), 0, "crate.vertex"))?;
        base_cells.push(vid.clone());
        full_cells.push(vid);
    }
    let mut edge_ids = Vec::new();
    for (idx, (f, t)) in eset.iter().enumerate() {
        let eid = Id::new(format!("edge:dep:{idx}"))?;
        let fid = Id::new(f.clone())?;
        let tid = Id::new(t.clone())?;
        let c = Cell::new(eid.clone(), space_id.clone(), 1, "crate.edge")
            .with_boundary_cell(fid)
            .with_boundary_cell(tid);
        mem.insert_cell(c)?;
        full_cells.push(eid.clone());
        edge_ids.push(eid);
    }
    let complex_id = Id::new("complex:crates")?;
    let mut complex = Complex::new(
        complex_id.clone(),
        space_id.clone(),
        "crates",
        ComplexType::CellComplex,
    );
    complex.cell_ids = full_cells.clone();
    mem.insert_complex(complex)?;
    Ok((mem, complex_id, base_cells, full_cells))
}

/// Runs `codegraphen scenario` (`what-if` DPO gluing check or `conflicts` critical pairs).
pub fn compute_scenario(
    db: &CodeGraphDb,
    space_id: &Id,
    mode: &str,
    target: Option<&str>,
    ref_a: Option<&str>,
    ref_b: Option<&str>,
    repo_root: Option<&Path>,
) -> Result<ScenarioReport> {
    match mode {
        "what-if" | "what_if" => {
            let tgt = target.ok_or_else(|| {
                CodeGraphenError::InvalidInput(
                    "`target` is required for scenario what-if".to_owned(),
                )
            })?;
            let cell_id_str = db.resolve_target_cell(tgt)?;
            let cell_id = Id::new(cell_id_str.clone())?;
            let rule = DpoRule {
                id: Id::new("dpo:what_if_delete")?,
                space_id: space_id.clone(),
                delete_cell_ids: vec![cell_id],
                preserve_cell_ids: Vec::new(),
                add_cells: Vec::new(),
                delete_incidence_ids: Vec::new(),
                preserve_incidence_ids: Vec::new(),
                add_incidences: Vec::new(),
            };
            let rep = evaluate_dpo_rule_in(db.space_store(), &rule)?;
            let mut findings = Vec::new();
            let mut affected = BTreeSet::new();
            for obs in &rep.obstructions {
                findings.push(format!("{:?}: {}", obs.kind, obs.reason));
                if let Some(inc) = db.space_store().get_incidence(&obs.element_id)? {
                    let other = if inc.from_cell_id.as_str() == cell_id_str {
                        inc.to_cell_id.as_str()
                    } else {
                        inc.from_cell_id.as_str()
                    };
                    if let Ok(meta) = db.load_hop_node_meta(other, 1, inc.relation_type) {
                        affected.insert(meta.label);
                    }
                }
            }
            let summary = if rep.applicable {
                format!("safe: deleting {tgt} leaves 0 dangling incidences")
            } else {
                format!(
                    "unsafe: deleting {tgt} breaks {} incident edges",
                    rep.obstructions.len()
                )
            };
            Ok(ScenarioReport {
                mode: "what_if".to_owned(),
                safe: rep.applicable,
                summary,
                findings,
                affected_callers: affected.into_iter().collect(),
            })
        }
        "conflicts" => {
            let root = repo_root.ok_or_else(|| {
                CodeGraphenError::InvalidInput(
                    "`repo` is required for scenario conflicts".to_owned(),
                )
            })?;
            let a = ref_a.unwrap_or("HEAD~1");
            let b = ref_b.unwrap_or("HEAD");
            let cells_a = git_changed_symbols(db, root, a)?;
            let cells_b = git_changed_symbols(db, root, b)?;
            let rule_a = DpoRule {
                id: Id::new("dpo:branch_a")?,
                space_id: space_id.clone(),
                delete_cell_ids: cells_a.clone(),
                preserve_cell_ids: Vec::new(),
                add_cells: Vec::new(),
                delete_incidence_ids: Vec::new(),
                preserve_incidence_ids: Vec::new(),
                add_incidences: Vec::new(),
            };
            let rule_b = DpoRule {
                id: Id::new("dpo:branch_b")?,
                space_id: space_id.clone(),
                delete_cell_ids: cells_b.clone(),
                preserve_cell_ids: cells_b.clone(),
                add_cells: Vec::new(),
                delete_incidence_ids: Vec::new(),
                preserve_incidence_ids: Vec::new(),
                add_incidences: Vec::new(),
            };
            // Evaluate structural overlap via DPO parallel independence.
            let mut clean_b = rule_b;
            let set_b: BTreeSet<Id> = cells_b.iter().cloned().collect();
            clean_b.delete_cell_ids = Vec::new();
            clean_b.preserve_cell_ids = set_b.into_iter().collect();
            let pi = check_parallel_independence(&rule_a, &clean_b);
            let findings: Vec<String> = pi
                .conflicts
                .into_iter()
                .map(|c| format!("{:?}: {} ({})", c.kind, c.element_id, c.reason))
                .collect();
            let summary = if pi.parallel_independent {
                format!(
                    "parallel_independent: {a} ({} syms) vs {b} ({} syms) have 0 conflicts",
                    cells_a.len(),
                    cells_b.len()
                )
            } else {
                format!(
                    "conflict: {} critical pairs between {a} and {b}",
                    findings.len()
                )
            };
            Ok(ScenarioReport {
                mode: "conflicts".to_owned(),
                safe: pi.parallel_independent,
                summary,
                findings,
                affected_callers: Vec::new(),
            })
        }
        other => Err(CodeGraphenError::InvalidInput(format!(
            "unknown scenario mode {other:?}: expected what-if or conflicts"
        ))),
    }
}

fn git_changed_symbols(db: &CodeGraphDb, repo_root: &Path, git_ref: &str) -> Result<Vec<Id>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["diff", "--name-only", git_ref])
        .output()?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut ids = BTreeSet::new();
    for line in text.lines() {
        let rel = line.trim();
        if rel.is_empty() {
            continue;
        }
        for cid in db.load_symbols_in_line_ranges(rel, &[])? {
            if let Ok(id) = Id::new(cid) {
                ids.insert(id);
            }
        }
    }
    Ok(ids.into_iter().collect())
}

/// Runs `codegraphen topology` across 7 mathematical modes.
#[allow(clippy::too_many_arguments)]
pub fn compute_topology(
    db: &CodeGraphDb,
    space_id: &Id,
    analysis: &str,
    target: Option<&str>,
    base_ref: Option<&str>,
    high_sources: &[String],
    low_sinks: &[String],
    sanitizers: &[String],
    limit: usize,
) -> Result<TopologyReport> {
    match analysis {
        "homology" => {
            let drift = compute_topology_drift(db, space_id, base_ref)?;
            Ok(TopologyReport {
                analysis: "homology".to_owned(),
                summary: drift.summary,
                details: vec![
                    format!(
                        "cells=[{},{},{}]",
                        drift.cell_counts[0], drift.cell_counts[1], drift.cell_counts[2]
                    ),
                    format!(
                        "betti=[{},{},{}] euler={}",
                        drift.betti[0], drift.betti[1], drift.betti[2], drift.euler_characteristic
                    ),
                    format!(
                        "distance: bottleneck={:.2} wasserstein_1={:.2}",
                        drift.bottleneck_distance, drift.wasserstein_distance
                    ),
                ],
                truncated: false,
            })
        }
        "hodge" => {
            let (grad, curl, top, nv, ne, nf) = build_crate_hodge(db, space_id)?;
            Ok(TopologyReport {
                analysis: "hodge".to_owned(),
                summary: format!(
                    "gradient={:.1}% curl={:.1}% ({nv}v/{ne}e/{nf}f)",
                    grad * 100.0,
                    curl * 100.0
                ),
                details: top,
                truncated: nf >= 32,
            })
        }
        "sheaf" => {
            let (h0, h1, viol_count, lock_cycles, details, truncated) =
                build_typed_sheaf(db, space_id, target, limit.clamp(16, 80))?;
            Ok(TopologyReport {
                analysis: "sheaf".to_owned(),
                summary: format!(
                    "typed sheaf H^0={h0} H^1={h1} violations={viol_count} lock_cycles={lock_cycles}"
                ),
                details,
                truncated,
            })
        }
        "dowker" => {
            let max_objs = limit.clamp(8, 32);
            let (b0, b1, b2, euler, nv, ne, nt, details, truncated) =
                build_dowker_report(db, space_id, target, max_objs)?;
            Ok(TopologyReport {
                analysis: "dowker".to_owned(),
                summary: format!(
                    "dowker betti=[{b0},{b1},{b2}] euler={euler} ({nv}v/{ne}e/{nt}t)"
                ),
                details,
                truncated,
            })
        }
        "egraph" => {
            let max_cells = limit.clamp(8, 64);
            let (orig, quot, collapsed, details, truncated) =
                build_egraph_report(db, space_id, target, max_cells)?;
            Ok(TopologyReport {
                analysis: "egraph".to_owned(),
                summary: format!(
                    "egraph quotient {orig}->{quot} cells ({collapsed} collapsed)"
                ),
                details,
                truncated,
            })
        }
        "cochange" => {
            let max_pairs = limit.clamp(5, 30);
            let (commits, hyperedges, hidden, static_cnt, caveat, details, truncated) =
                build_cochange_report(db, max_pairs)?;
            Ok(TopologyReport {
                analysis: "cochange".to_owned(),
                summary: format!(
                    "cochange commits={commits} hyperedges={hyperedges} hidden={hidden} static={static_cnt} | {caveat}"
                ),
                details,
                truncated,
            })
        }
        "dbsp" => {
            let max_edges = limit.clamp(16, 200);
            let (edges_cnt, reach_cnt, delta_added, delta_removed, parity_ok, details, truncated) =
                build_dbsp_report(db, space_id, target, max_edges)?;
            Ok(TopologyReport {
                analysis: "dbsp".to_owned(),
                summary: format!(
                    "dbsp edges={edges_cnt} reach={reach_cnt} delta(+{delta_added}/-{delta_removed}) parity={parity_ok}"
                ),
                details,
                truncated,
            })
        }
        "fca" => {
            let clusters = build_fca_clusters(db, limit.max(1))?;
            Ok(TopologyReport {
                analysis: "fca".to_owned(),
                summary: format!(
                    "{} duplicate-responsibility equivalence groups",
                    clusters.len()
                ),
                details: clusters,
                truncated: false,
            })
        }
        "mdl" => {
            let mdl = compute_mdl_overview(db, space_id, target, limit.clamp(6, 48))?;
            let details: Vec<String> = mdl
                .supernodes
                .iter()
                .map(|(id, members, internal)| {
                    format!(
                        "{id} ({} nodes, {internal} internal): {}",
                        members.len(),
                        members
                            .iter()
                            .take(4)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                })
                .collect();
            Ok(TopologyReport {
                analysis: "mdl".to_owned(),
                summary: format!(
                    "{} supernodes, {} super-edges, ratio={:.2} ({:.1}->{:.1} bits, +{} -{} exc)",
                    mdl.supernodes.len(),
                    mdl.super_edges.len(),
                    mdl.compression_ratio,
                    mdl.bits_before,
                    mdl.bits_after,
                    mdl.positive_corrections,
                    mdl.negative_corrections
                ),
                details,
                truncated: mdl.truncated,
            })
        }
        "slice" => {
            if !high_sources.is_empty() && !low_sinks.is_empty() {
                let hs: Vec<Id> = high_sources
                    .iter()
                    .filter_map(|s| db.resolve_target_cell(s).ok().and_then(|c| Id::new(c).ok()))
                    .collect();
                let ls: Vec<Id> = low_sinks
                    .iter()
                    .filter_map(|s| db.resolve_target_cell(s).ok().and_then(|c| Id::new(c).ok()))
                    .collect();
                let san: Vec<Id> = sanitizers
                    .iter()
                    .filter_map(|s| db.resolve_target_cell(s).ok().and_then(|c| Id::new(c).ok()))
                    .collect();
                let ni = check_noninterference_in(
                    db.space_store(),
                    space_id,
                    &hs,
                    &ls,
                    &san,
                    &["calls".to_owned()],
                    160,
                )?;
                let details: Vec<String> = ni
                    .witness_paths
                    .iter()
                    .map(|p| {
                        p.iter()
                            .map(|id| id.as_str())
                            .collect::<Vec<_>>()
                            .join(" -> ")
                    })
                    .collect();
                return Ok(TopologyReport {
                    analysis: "slice".to_owned(),
                    summary: format!(
                        "noninterference={:?} paths={}",
                        ni.status,
                        ni.witness_paths.len()
                    ),
                    details,
                    truncated: ni.truncated,
                });
            }
            let tgt = target.ok_or_else(|| {
                CodeGraphenError::InvalidInput("`target` required for topology slice".to_owned())
            })?;
            let tid = Id::new(db.resolve_target_cell(tgt)?)?;
            let sl = compute_backward_slice_in(
                db.space_store(),
                space_id,
                &[tid],
                &["calls".to_owned()],
                120,
            )?;
            let details: Vec<String> = sl
                .slice_cell_ids
                .iter()
                .take(limit.max(1))
                .filter_map(|id| {
                    db.load_hop_node_meta(id.as_str(), 0, "slice".into())
                        .ok()
                        .map(|n| n.label)
                })
                .collect();
            Ok(TopologyReport {
                analysis: "slice".to_owned(),
                summary: format!(
                    "slice={} (data={}, ctrl={})",
                    sl.slice_cell_ids.len(),
                    sl.data_dependent_cell_ids.len(),
                    sl.control_dependent_cell_ids.len()
                ),
                details,
                truncated: sl.truncated,
            })
        }
        "zset" => {
            let top = db.load_top_symbol_metrics(limit.max(1))?;
            let mut z = ZSet::empty();
            let mut details = Vec::new();
            for (cid, ind, outd, two) in top {
                z.add_weight(cid.clone(), ind);
                let label = db
                    .load_hop_node_meta(&cid, 0, "zset".into())
                    .map(|n| n.label)
                    .unwrap_or(cid);
                details.push(format!("{label}: in={ind} out={outd} 2hop_in={two}"));
            }
            Ok(TopologyReport {
                analysis: "zset".to_owned(),
                summary: format!("zset support={} cached symbol metrics", z.distinct()),
                details,
                truncated: false,
            })
        }
        other => Err(CodeGraphenError::InvalidInput(format!(
            "unknown topology analysis {other:?}: expected homology|hodge|sheaf|fca|mdl|slice|zset|dowker|egraph|cochange|dbsp"
        ))),
    }
}

pub(crate) fn infer_effect_bits(db: &CodeGraphDb, cell_id: &str) -> u32 {
    infer_effect_and_locks(db, cell_id).0
}

fn infer_effect_and_locks(db: &CodeGraphDb, cell_id: &str) -> (u32, Vec<u32>, u32) {
    let mut effects = 0u32;
    let mut locks = Vec::new();
    let mut layer_rank = 1u32;
    if let Ok(Some(payload)) = db.load_payload(cell_id) {
        let text = format!("{}\n{}", payload.signature, payload.snippet);
        if text.contains("std::fs") || text.contains("File::") || text.contains("read_to_string") {
            effects |= EFFECT_IO;
        }
        if text.contains("rusqlite") || text.contains(".execute(") || text.contains(".query_row(") {
            effects |= EFFECT_DB;
        }
        if text.contains("unsafe ") || text.contains("unsafe{") {
            effects |= EFFECT_UNSAFE;
        }
        if text.contains("panic!") || text.contains(".unwrap(") || text.contains(".expect(") {
            effects |= EFFECT_PANIC;
        }
        if text.contains("Mutex") {
            locks.push(1);
        }
        if text.contains("RwLock") {
            locks.push(2);
        }
        let path = payload.rel_path.as_str();
        layer_rank = if path.contains("main.rs") || path.contains("cli") {
            0
        } else if path.contains("mcp") || path.contains("query") {
            1
        } else if path.contains("storage") || path.contains("store") || path.contains("core") {
            3
        } else {
            2
        };
    }
    (effects, locks, layer_rank)
}

type TypedSheafSummary = (usize, usize, usize, usize, Vec<String>, bool);

fn build_typed_sheaf(
    db: &CodeGraphDb,
    space_id: &Id,
    target: Option<&str>,
    max_edges: usize,
) -> Result<TypedSheafSummary> {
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
    let (all_edges, sub_trunc) = (sub.edges, sub.truncated);
    let mut selected = Vec::new();
    let mut node_ids = BTreeSet::new();
    for (from, to) in all_edges {
        if from.starts_with("unresolved:") || to.starts_with("unresolved:") || from == to {
            continue;
        }
        node_ids.insert(from.clone());
        node_ids.insert(to.clone());
        selected.push((from, to));
        if selected.len() >= max_edges {
            break;
        }
    }
    let truncated = sub_trunc || selected.len() >= max_edges;
    if selected.is_empty() {
        return Ok((0, 0, 0, 0, Vec::new(), false));
    }

    let mut nodes = Vec::new();
    let mut effects_by_id: BTreeMap<String, u32> = BTreeMap::new();
    let mut layers_by_id: BTreeMap<String, u32> = BTreeMap::new();
    for nid in &node_ids {
        let Ok(id) = Id::new(nid.clone()) else {
            continue;
        };
        let (eff, locks, layer) = infer_effect_and_locks(db, nid);
        effects_by_id.insert(nid.clone(), eff);
        layers_by_id.insert(nid.clone(), layer);
        nodes.push(TypedNodeStalk {
            id,
            layer_rank: layer,
            effect_bits: eff,
            lock_ranks: locks,
        });
    }

    let mut edges = Vec::new();
    for (idx, (from, to)) in selected.into_iter().enumerate() {
        let (Ok(fid), Ok(tid)) = (Id::new(from.clone()), Id::new(to.clone())) else {
            continue;
        };
        let src_eff = effects_by_id.get(&from).copied().unwrap_or(0);
        let src_layer = layers_by_id.get(&from).copied().unwrap_or(2);
        let dst_layer = layers_by_id.get(&to).copied().unwrap_or(2);
        let allowed_effect_mask = if src_layer == 0 {
            src_eff | EFFECT_IO | EFFECT_DB
        } else {
            src_eff
        };
        edges.push(TypedCallEdge {
            edge_id: Id::new(format!("tsheaf:e:{idx}"))?,
            from: fid,
            to: tid,
            allowed_effect_mask,
            requires_monotone_layer: src_layer != dst_layer,
        });
    }

    let rep = analyze_typed_effect_sheaf(&EffectLayerSheafInput {
        space_id: space_id.clone(),
        nodes,
        edges,
    })?;
    let mut details: Vec<String> = rep
        .violations
        .iter()
        .take(12)
        .map(|v| format!("[{:?}] {} -> {}: {}", v.kind, v.from_id, v.to_id, v.detail))
        .collect();
    if details.is_empty() && rep.h1_dimension > 0 {
        details.push(format!(
            "non-zero sheaf obstruction H^1={}",
            rep.h1_dimension
        ));
    }
    Ok((
        rep.h0_dimension,
        rep.h1_dimension,
        rep.violations.len(),
        rep.lock_order_cycles.len(),
        details,
        truncated,
    ))
}

type DowkerSummary = (
    usize,
    usize,
    usize,
    i64,
    usize,
    usize,
    usize,
    Vec<String>,
    bool,
);

fn build_dowker_report(
    db: &CodeGraphDb,
    space_id: &Id,
    target: Option<&str>,
    max_objects: usize,
) -> Result<DowkerSummary> {
    let cap = if target.is_some() {
        max_objects.saturating_mul(6).clamp(32, 256)
    } else {
        max_objects.saturating_mul(12).clamp(64, 512)
    };
    let sub = extract_call_edges(
        db,
        space_id,
        target,
        CallExtractSpec {
            top_n: max_objects,
            dir_top: TraversalDirection::Outgoing,
            depth_target: 2,
            depth_top: 1,
            cap,
            fallback: false,
        },
    )?;
    let (edges, sub_trunc, seeds) = (sub.edges, sub.truncated, sub.seed_ids);
    let top_set: Option<BTreeSet<String>> = target.is_none().then(|| seeds.into_iter().collect());
    let mut map: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
    for (from, to) in edges {
        let keep = top_set.as_ref().is_none_or(|s| s.contains(&from));
        if keep && !to.starts_with("unresolved:") && from != to {
            if let (Ok(f), Ok(t)) = (Id::new(from), Id::new(to)) {
                map.entry(f).or_default().insert(t);
            }
        }
    }
    if map.is_empty() {
        return Ok((0, 0, 0, 0, 0, 0, 0, Vec::new(), sub_trunc));
    }
    let rep = analyze_dowker_complex(&DowkerInput {
        context: FormalContext::new(map),
        max_objects,
        max_simplices: 256,
    })?;
    let details: Vec<String> = rep
        .leaky_cycle_witnesses
        .iter()
        .take(8)
        .map(|tri| {
            let names: Vec<String> = tri
                .iter()
                .map(|id| {
                    db.load_hop_node_meta(id.as_str(), 0, "dowker".into())
                        .map(|n| n.label)
                        .unwrap_or_else(|_| id.as_str().to_owned())
                })
                .collect();
            format!("leaky_3ring[{}]", names.join(", "))
        })
        .collect();
    Ok((
        rep.betti_0,
        rep.betti_1,
        rep.betti_2,
        rep.euler_characteristic,
        rep.vertex_count,
        rep.edge_count,
        rep.triangle_count,
        details,
        rep.truncated || sub_trunc,
    ))
}

fn build_egraph_report(
    db: &CodeGraphDb,
    space_id: &Id,
    target: Option<&str>,
    max_cells: usize,
) -> Result<(usize, usize, usize, Vec<String>, bool)> {
    let cap = if target.is_some() {
        max_cells.saturating_mul(6).clamp(32, 256)
    } else {
        max_cells.saturating_mul(12).clamp(64, 512)
    };
    let sub = extract_call_edges(
        db,
        space_id,
        target,
        CallExtractSpec {
            top_n: max_cells,
            dir_top: TraversalDirection::Outgoing,
            depth_target: 2,
            depth_top: 1,
            cap,
            fallback: false,
        },
    )?;
    let (edges, sub_trunc, seed_ids) = (sub.edges, sub.truncated, sub.seed_ids);
    let cell_ids: Vec<String> = if target.is_some() {
        let mut nodes: BTreeSet<String> = seed_ids.into_iter().collect();
        for (f, t) in &edges {
            nodes.insert(f.clone());
            nodes.insert(t.clone());
        }
        nodes.into_iter().take(max_cells).collect()
    } else {
        seed_ids
    };
    let cell_set: BTreeSet<String> = cell_ids.iter().cloned().collect();
    let mut callees_by_sym: BTreeMap<String, Vec<Id>> = BTreeMap::new();
    for (from, to) in edges {
        if cell_set.contains(&from) && !to.starts_with("unresolved:") && from != to {
            if let Ok(tid) = Id::new(to) {
                callees_by_sym.entry(from).or_default().push(tid);
            }
        }
    }
    let mut signatures: BTreeMap<Id, (String, Vec<Id>)> = BTreeMap::new();
    for cid in cell_ids {
        let Ok(id) = Id::new(cid.clone()) else {
            continue;
        };
        let kind = db
            .load_payload(&cid)?
            .map(|p| p.kind)
            .unwrap_or_else(|| "symbol".to_owned());
        let mut children = callees_by_sym.remove(&cid).unwrap_or_default();
        children.sort();
        children.dedup();
        signatures.insert(id, (kind, children));
    }
    if signatures.is_empty() {
        return Ok((0, 0, 0, Vec::new(), sub_trunc));
    }
    let rep = compute_quotient_from_signatures(&signatures, &[]);
    let details: Vec<String> = rep
        .clone_groups
        .iter()
        .take(10)
        .map(|grp| {
            let names: Vec<String> = grp
                .iter()
                .map(|id| {
                    db.load_hop_node_meta(id.as_str(), 0, "egraph".into())
                        .map(|n| n.label)
                        .unwrap_or_else(|_| id.as_str().to_owned())
                })
                .collect();
            format!("equiv[{}]", names.join(", "))
        })
        .collect();
    Ok((
        rep.original_cell_count,
        rep.quotient_cell_count,
        rep.collapsed_cell_count,
        details,
        sub_trunc || rep.original_cell_count >= max_cells,
    ))
}

type CochangeSummary = (usize, usize, usize, usize, String, Vec<String>, bool);

fn build_cochange_report(db: &CodeGraphDb, max_pairs: usize) -> Result<CochangeSummary> {
    let Some(repo_root) = db.load_repo_root()? else {
        return Ok((
            0,
            0,
            0,
            0,
            "association-only (Unreviewed): no repo_root stored".to_owned(),
            Vec::new(),
            false,
        ));
    };
    let output = Command::new("git")
        .arg("-C")
        .arg(&repo_root)
        .args([
            "log",
            "-n",
            "100",
            "--name-only",
            "--pretty=format:COMMIT:%H",
        ])
        .output()?;
    if !output.status.success() {
        return Ok((
            0,
            0,
            0,
            0,
            "association-only (Unreviewed): git log unavailable".to_owned(),
            Vec::new(),
            false,
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut commits = Vec::new();
    let mut cur_sha: Option<String> = None;
    let mut cur_members: Vec<Id> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(sha) = trimmed.strip_prefix("COMMIT:") {
            if let Some(prev) = cur_sha.take() {
                if !cur_members.is_empty() {
                    commits.push(CommitHyperedge {
                        commit_id: prev,
                        member_ids: std::mem::take(&mut cur_members),
                    });
                }
            }
            cur_sha = Some(sha.to_owned());
        } else if !trimmed.is_empty() {
            let norm = trimmed.replace('\\', "/");
            if let Ok(id) = Id::new(format!("file:{norm}")) {
                cur_members.push(id);
            }
        }
    }
    if let Some(prev) = cur_sha.take() {
        if !cur_members.is_empty() {
            commits.push(CommitHyperedge {
                commit_id: prev,
                member_ids: cur_members,
            });
        }
    }
    let mut static_edges = BTreeSet::new();
    for (from, to, _, _) in db.load_typed_edges_by_types(&["depends_on"])? {
        if from.starts_with("file:") && to.starts_with("file:") && from != to {
            if let (Ok(fid), Ok(tid)) = (Id::new(from), Id::new(to)) {
                static_edges.insert((fid, tid));
            }
        }
    }
    let rep = analyze_cochange_hypergraph(&CochangeInput {
        commits,
        static_edges,
        min_cochange_count: 2,
        max_pairs,
    });
    let details: Vec<String> = rep
        .hidden_couplings
        .iter()
        .take(max_pairs)
        .map(|c| {
            let tag = if c.has_static_edge {
                "static"
            } else {
                "hidden"
            };
            format!(
                "[{tag}|Unreviewed] {} <-> {} (n={}, pmi={:.2}, P={:.2}/{:.2})",
                c.left_id,
                c.right_id,
                c.cochange_count,
                c.pmi,
                c.conditional_prob_ab,
                c.conditional_prob_ba
            )
        })
        .collect();
    Ok((
        rep.total_commits,
        rep.total_hyperedges,
        rep.hidden_couplings
            .iter()
            .filter(|c| !c.has_static_edge)
            .count(),
        rep.static_confirmed_pairs,
        rep.caveat,
        details,
        rep.truncated,
    ))
}

/// Ingests LCOV, SCIP/LSP JSON, binary SCIP (`index.scip`), or generic witness JSON into
/// `evidence_records`, promoting high-confidence SCIP edges into primary `hg_incidences`.
pub fn run_evidence(
    db: &CodeGraphDb,
    action: &str,
    format: Option<&str>,
    file_path: Option<&Path>,
    limit: usize,
) -> Result<EvidenceSummaryReport> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if action == "ingest" {
        let records = load_and_store_evidence(db, format, file_path, now)?;
        return build_evidence_summary(db, "ingest", records.len(), limit, 0, 0);
    }
    if action == "summary" {
        let count = db.count_evidence_records()?;
        return build_evidence_summary(db, "summary", count, limit, 0, 0);
    }
    Err(CodeGraphenError::InvalidInput(format!(
        "unknown evidence action {action:?}: expected ingest|summary"
    )))
}

/// Mutable variant of [`run_evidence`] that also promotes high-confidence SCIP edges into
/// primary `hg_incidences` (clearing redundant `possible_calls` while keeping `Unreviewed`).
pub fn run_evidence_mut(
    db: &mut CodeGraphDb,
    space_id: &Id,
    action: &str,
    format: Option<&str>,
    file_path: Option<&Path>,
    limit: usize,
) -> Result<EvidenceSummaryReport> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if action == "ingest" {
        let records = load_and_store_evidence(db, format, file_path, now)?;
        let (promoted, cleared) = if format == Some("scip") {
            db.promote_scip_edges(space_id, &records)?
        } else {
            (0, 0)
        };
        return build_evidence_summary(db, "ingest", records.len(), limit, promoted, cleared);
    }
    run_evidence(db, action, format, file_path, limit)
}

fn load_and_store_evidence(
    db: &CodeGraphDb,
    format: Option<&str>,
    file_path: Option<&Path>,
    now: i64,
) -> Result<Vec<EvidenceRecord>> {
    let path = file_path.ok_or_else(|| {
        CodeGraphenError::InvalidInput("`path` is required for evidence ingest".to_owned())
    })?;
    let fmt = format.unwrap_or("witness");
    let uri = path.to_string_lossy().to_string();
    let records = if fmt == "scip" {
        let bytes = std::fs::read(path)?;
        let index = crate::scip::decode_scip_index(&bytes)?;
        crate::scip::scip_index_to_evidence(db, &index, &uri, now)?
    } else {
        let raw = std::fs::read_to_string(path)?;
        match fmt {
            "lcov" => crate::dynamic_evidence::parse_lcov_evidence(db, &raw, &uri, now)?,
            "trace" => crate::dynamic_evidence::parse_trace_evidence(db, &raw, &uri, now)?,
            "scip-json" | "lsp-calls" | "witness" => parse_json_evidence(db, &raw, fmt, &uri, now)?,
            "xiryu" => crate::xiryu::parse_xiryu_evidence(db, &raw, &uri, now)?,
            other => {
                return Err(CodeGraphenError::InvalidInput(format!(
                    "unsupported evidence format {other:?}: expected lcov|trace|scip|scip-json|lsp-calls|witness|xiryu"
                )));
            }
        }
    };
    for rec in &records {
        db.upsert_evidence_record(rec)?;
    }
    Ok(records)
}

fn parse_json_evidence(
    db: &CodeGraphDb,
    raw: &str,
    fmt: &str,
    uri: &str,
    now: i64,
) -> Result<Vec<EvidenceRecord>> {
    let val: Value = serde_json::from_str(raw)
        .map_err(|e| CodeGraphenError::InvalidInput(format!("invalid evidence JSON: {e}")))?;
    let items = val
        .as_array()
        .cloned()
        .or_else(|| val.get("records").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    let mut out = Vec::new();
    let uri_hash = {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(uri.as_bytes());
        format!(
            "{:02x}{:02x}{:02x}{:02x}",
            digest[0], digest[1], digest[2], digest[3]
        )
    };
    for (idx, item) in items.iter().enumerate() {
        let Some(subj_raw) = item
            .get("subject")
            .or_else(|| item.get("from"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let subject_cell_id = db
            .resolve_target_cell(subj_raw)
            .unwrap_or_else(|_| subj_raw.to_owned());
        let target_cell_id = item
            .get("target")
            .or_else(|| item.get("to"))
            .and_then(Value::as_str)
            .map(|t| db.resolve_target_cell(t).unwrap_or_else(|_| t.to_owned()));
        let confidence = item
            .get("confidence")
            .and_then(Value::as_f64)
            .unwrap_or(0.85)
            .clamp(0.0, 1.0);
        out.push(EvidenceRecord {
            evidence_id: format!("ev:{fmt}:{uri_hash}:{idx}:{subject_cell_id}"),
            kind: fmt.to_owned(),
            subject_cell_id,
            target_cell_id,
            confidence,
            source_uri: uri.to_owned(),
            witness_json: serde_json::to_string(item).unwrap_or_else(|_| "{}".to_owned()),
            recorded_at: now,
        });
    }
    Ok(out)
}

use crate::assurance::build_evidence_summary;

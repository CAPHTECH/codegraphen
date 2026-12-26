//! Thin BoDD Phase C host adapter wiring `CodeGraphDb` dependency snapshots into
//! [`crate::hg_curvature::DefaultCurvatureAnalyzer`] and
//! [`crate::hg_tropical::DefaultTropicalAnalyzer`].
//!
//! Keeps all SQLite I/O outside the pure Phase B analyzer modules while formatting
//! concise human-readable `summary` + `<= 20` `details` lines for [`TopologyReport`].

use crate::error::Result;
use crate::hg_curvature::DefaultCurvatureAnalyzer;
use crate::hg_tropical::DefaultTropicalAnalyzer;
use crate::model::TopologyReport;
use crate::storage::CodeGraphDb;
use crate::topo_v018_spec::{
    CurvatureAnalyzer, CurvatureEdgeMetric, CurvatureMethod, CurvatureRequest,
    CurvatureTopologyData, DependencyGraphSnapshot, TopoGranularity, TropicalAnalyzer,
    TropicalRequest, TropicalTopologyData, TropicalWeightMode, WeightedDepEdge,
    DEFAULT_OLLIVIER_MAX_NODES,
};
use std::collections::{BTreeMap, BTreeSet};

/// Options controlling `codegraphen topology` execution across all 13 modes.
#[derive(Clone, Debug, Default)]
pub struct TopologyOptions {
    /// Analysis mode (`homology|hodge|sheaf|fca|mdl|slice|zset|dowker|egraph|cochange|dbsp|curvature|tropical`).
    pub analysis: String,
    /// Optional target symbol, crate, or file.
    pub target: Option<String>,
    /// Optional base git ref (for `homology` drift).
    pub base_ref: Option<String>,
    /// High-sensitivity sources (for `slice` noninterference).
    pub high_sources: Vec<String>,
    /// Low-sensitivity sinks (for `slice` noninterference).
    pub low_sinks: Vec<String>,
    /// Sanitizer symbols (for `slice` noninterference).
    pub sanitizers: Vec<String>,
    /// Maximum output items / subgraph cap.
    pub limit: usize,
    /// Optional curvature method (`forman`, `ollivier`, `both`).
    pub method: Option<String>,
    /// Optional granularity level (`auto`, `crates`, `files`).
    pub level: Option<String>,
    /// Optional tropical edge weight mode (`coupling`, `unit`).
    pub weight: Option<String>,
    /// Optional Ollivier-Ricci max nodes cap (clamped `4..=64`, default `64`).
    pub max_nodes: Option<usize>,
}

/// Computes `topology curvature` by projecting `CodeGraphDb` dependencies into
/// [`DependencyGraphSnapshot`] and delegating to [`DefaultCurvatureAnalyzer`].
pub fn compute_curvature_report(
    db: &CodeGraphDb,
    opts: &TopologyOptions,
) -> Result<TopologyReport> {
    let level = parse_level(opts.level.as_deref())?;
    let method = match opts.method.as_deref() {
        Some(raw) => raw.parse::<CurvatureMethod>()?,
        None => CurvatureMethod::Forman,
    };
    let snapshot = build_dependency_snapshot(db, level, opts.target.as_deref())?;
    let req = CurvatureRequest {
        snapshot,
        method,
        max_ollivier_nodes: opts.max_nodes.unwrap_or(DEFAULT_OLLIVIER_MAX_NODES),
        limit: opts.limit,
    };
    let data = DefaultCurvatureAnalyzer.analyze_curvature(&req)?;
    let summary = format_curvature_summary(&data);
    let details = format_curvature_details(&data);
    let truncated = data.truncated;
    Ok(TopologyReport {
        analysis: "curvature".to_owned(),
        summary,
        details,
        truncated,
        curvature: Some(data),
        tropical: None,
    })
}

/// Computes `topology tropical` by projecting `CodeGraphDb` dependencies into
/// [`DependencyGraphSnapshot`] and delegating to [`DefaultTropicalAnalyzer`].
pub fn compute_tropical_report(db: &CodeGraphDb, opts: &TopologyOptions) -> Result<TopologyReport> {
    let level = parse_level(opts.level.as_deref())?;
    let weight_mode = match opts.weight.as_deref() {
        Some(raw) => raw.parse::<TropicalWeightMode>()?,
        None => TropicalWeightMode::Coupling,
    };
    let snapshot = build_dependency_snapshot(db, level, opts.target.as_deref())?;
    let req = TropicalRequest {
        snapshot,
        weight_mode,
        limit: opts.limit,
    };
    let data = DefaultTropicalAnalyzer.analyze_tropical(&req)?;
    let summary = format_tropical_summary(&data);
    let details = format_tropical_details(&data);
    let truncated = data.truncated;
    Ok(TopologyReport {
        analysis: "tropical".to_owned(),
        summary,
        details,
        truncated,
        curvature: None,
        tropical: Some(data),
    })
}

fn parse_level(raw: Option<&str>) -> Result<TopoGranularity> {
    match raw {
        Some(s) => Ok(s.parse::<TopoGranularity>()?),
        None => Ok(TopoGranularity::Auto),
    }
}

fn build_dependency_snapshot(
    db: &CodeGraphDb,
    level: TopoGranularity,
    target: Option<&str>,
) -> Result<DependencyGraphSnapshot> {
    let dep_edges = db.load_typed_edges_by_types(&["depends_on"])?;
    let mut crate_pairs: BTreeSet<(String, String)> = BTreeSet::new();
    let mut file_pairs: BTreeSet<(String, String)> = BTreeSet::new();
    for (from, to, _, _) in dep_edges {
        if from == to {
            continue;
        }
        if from.starts_with("crate:") && to.starts_with("crate:") {
            crate_pairs.insert((from, to));
        } else if from.starts_with("file:") && to.starts_with("file:") {
            file_pairs.insert((from, to));
        }
    }

    let use_crates = match level {
        TopoGranularity::Crates => true,
        TopoGranularity::Files => false,
        TopoGranularity::Auto => !crate_pairs.is_empty(),
    };

    let sym_to_file: BTreeMap<String, String> = db.load_all_symbol_paths()?.into_iter().collect();
    let all_calls = db.load_typed_edges_by_types(&["calls"])?;

    if use_crates {
        let mut file_to_crate: BTreeMap<String, String> = BTreeMap::new();
        let mut vertices_set: BTreeSet<String> = BTreeSet::new();
        for (crate_id, rel_path) in db.load_crate_file_memberships()? {
            vertices_set.insert(crate_id.clone());
            file_to_crate.insert(rel_path, crate_id);
        }
        let edges = aggregate_weighted_edges(
            &crate_pairs,
            &all_calls,
            &sym_to_file,
            &mut vertices_set,
            |f| file_to_crate.get(f).cloned(),
        );
        let target_vertex = target
            .map(|t| resolve_crate_target(db, t, &vertices_set, &sym_to_file, &file_to_crate));
        Ok(DependencyGraphSnapshot {
            granularity: "crates".to_owned(),
            vertices: vertices_set.into_iter().collect(),
            edges,
            target_vertex,
        })
    } else {
        let mut vertices_set: BTreeSet<String> = db
            .load_indexed_files()?
            .into_keys()
            .map(|p| format!("file:{p}"))
            .collect();
        let edges = aggregate_weighted_edges(
            &file_pairs,
            &all_calls,
            &sym_to_file,
            &mut vertices_set,
            |f| Some(format!("file:{f}")),
        );
        let target_vertex = target.map(|t| resolve_file_target(db, t, &vertices_set, &sym_to_file));
        Ok(DependencyGraphSnapshot {
            granularity: "files".to_owned(),
            vertices: vertices_set.into_iter().collect(),
            edges,
            target_vertex,
        })
    }
}

fn aggregate_weighted_edges<F>(
    dep_pairs: &BTreeSet<(String, String)>,
    all_calls: &[(String, String, String, f64)],
    sym_to_file: &BTreeMap<String, String>,
    vertices: &mut BTreeSet<String>,
    file_to_vertex: F,
) -> Vec<WeightedDepEdge>
where
    F: Fn(&str) -> Option<String>,
{
    for (u, v) in dep_pairs {
        vertices.insert(u.clone());
        vertices.insert(v.clone());
    }
    let mut pair_calls: BTreeMap<(String, String), BTreeSet<(&str, &str)>> = BTreeMap::new();
    for (from_s, to_s, _, _) in all_calls {
        if from_s == to_s || to_s.starts_with("unresolved:") {
            continue;
        }
        if let (Some(f_src), Some(f_dst)) = (sym_to_file.get(from_s), sym_to_file.get(to_s)) {
            if let (Some(v_src), Some(v_dst)) = (file_to_vertex(f_src), file_to_vertex(f_dst)) {
                if v_src != v_dst {
                    pair_calls
                        .entry((v_src, v_dst))
                        .or_default()
                        .insert((from_s.as_str(), to_s.as_str()));
                }
            }
        }
    }
    dep_pairs
        .iter()
        .map(|(from, to)| WeightedDepEdge {
            from: from.clone(),
            to: to.clone(),
            call_count: pair_calls
                .get(&(from.clone(), to.clone()))
                .map_or(1, |s| s.len().max(1) as u64),
        })
        .collect()
}

fn resolve_crate_target(
    db: &CodeGraphDb,
    raw: &str,
    vertices: &BTreeSet<String>,
    sym_to_file: &BTreeMap<String, String>,
    file_to_crate: &BTreeMap<String, String>,
) -> String {
    let trimmed = raw.trim();
    if vertices.contains(trimmed) {
        return trimmed.to_owned();
    }
    let prefixed = format!("crate:{trimmed}");
    if vertices.contains(&prefixed) {
        return prefixed;
    }
    let rel = trimmed
        .strip_prefix("file:")
        .unwrap_or(trimmed)
        .trim_start_matches("./");
    if let Some(cid) = file_to_crate.get(rel) {
        return cid.clone();
    }
    if let Ok(cell_id) = db.resolve_target_cell(trimmed) {
        if let Some(f) = sym_to_file.get(&cell_id) {
            if let Some(cid) = file_to_crate.get(f) {
                return cid.clone();
            }
        }
    }
    trimmed.to_owned()
}

fn resolve_file_target(
    db: &CodeGraphDb,
    raw: &str,
    vertices: &BTreeSet<String>,
    sym_to_file: &BTreeMap<String, String>,
) -> String {
    let trimmed = raw.trim();
    if vertices.contains(trimmed) {
        return trimmed.to_owned();
    }
    let rel = trimmed
        .strip_prefix("file:")
        .unwrap_or(trimmed)
        .trim_start_matches("./");
    let prefixed = format!("file:{rel}");
    if vertices.contains(&prefixed) {
        return prefixed;
    }
    let suffix = format!("/{rel}");
    let suffix_matches: Vec<&String> = vertices
        .iter()
        .filter(|v| v.ends_with(&suffix) || v.as_str() == prefixed)
        .collect();
    if suffix_matches.len() == 1 {
        return suffix_matches[0].clone();
    }
    if let Ok(cell_id) = db.resolve_target_cell(trimmed) {
        if let Some(f) = sym_to_file.get(&cell_id) {
            return format!("file:{f}");
        }
    }
    trimmed.to_owned()
}

fn format_curvature_summary(data: &CurvatureTopologyData) -> String {
    if data.edge_count == 0 {
        return format!(
            "curvature({}, {}) {}v/0e/0f (no dependency edges)",
            data.method, data.granularity, data.vertex_count
        );
    }
    let mut out = format!(
        "curvature({}, {}) {}v/{}e/{}f | neg={} pos={}",
        data.method,
        data.granularity,
        data.vertex_count,
        data.edge_count,
        data.face_count,
        data.negative_bottlenecks.len(),
        data.positive_cores.len()
    );
    if let (Some(mn), Some(mx)) = (data.forman_min, data.forman_max) {
        out.push_str(&format!(" | F=[{mn:.2}..{mx:.2}]"));
    }
    if data.ollivier_computed {
        if let (Some(mn), Some(mx)) = (data.ollivier_min, data.ollivier_max) {
            out.push_str(&format!(
                " | OR({}/{}v)=[{mn:.2}..{mx:.2}]",
                data.ollivier_nodes, data.ollivier_max_nodes
            ));
        }
    }
    out
}

fn format_curvature_edge_line(tag: &str, edge: &CurvatureEdgeMetric) -> String {
    let mut parts = Vec::new();
    if let Some(f) = edge.forman {
        parts.push(format!("F={f:.2}"));
    }
    if let Some(o) = edge.ollivier {
        parts.push(format!("OR={o:.2}"));
    }
    parts.push(format!("tri={}", edge.triangles));
    format!(
        "{tag}: {} <-> {} ({})",
        edge.from,
        edge.to,
        parts.join(", ")
    )
}

fn format_curvature_details(data: &CurvatureTopologyData) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(ref note) = data.ollivier_note {
        lines.push(format!("note: {note}"));
    }
    for e in data.negative_bottlenecks.iter().take(10) {
        if lines.len() >= 20 {
            break;
        }
        lines.push(format_curvature_edge_line("bottleneck", e));
    }
    for e in data.positive_cores.iter().take(10) {
        if lines.len() >= 20 {
            break;
        }
        lines.push(format_curvature_edge_line("core", e));
    }
    lines
}

fn format_tropical_summary(data: &TropicalTopologyData) -> String {
    if data.edge_count == 0 {
        return format!(
            "tropical({}, {}) empty ({}v/0e)",
            data.granularity, data.weight_mode, data.vertex_count
        );
    }
    if data.acyclic {
        let mk = data.makespan.unwrap_or(0);
        format!(
            "tropical({}, {}) acyclic | makespan={mk} | crit_len={} | sole_bottlenecks={} | {}v/{}e",
            data.granularity,
            data.weight_mode,
            data.critical_path_vertices.len(),
            data.sole_bottlenecks.len(),
            data.vertex_count,
            data.edge_count
        )
    } else {
        let mean_str = match (
            data.lambda_max_numerator,
            data.lambda_max_denominator,
            data.lambda_max_f64,
        ) {
            (Some(n), Some(d), Some(f)) => format!("{n}/{d} ({f:.2})"),
            _ => "n/a".to_owned(),
        };
        format!(
            "tropical({}, {}) cyclic ({} SCCs) | critical path unavailable | lambda_max={mean_str}",
            data.granularity,
            data.weight_mode,
            data.scc_max_cycle_means.len()
        )
    }
}

fn format_tropical_details(data: &TropicalTopologyData) -> Vec<String> {
    let mut lines = Vec::new();
    if data.acyclic {
        if !data.critical_path_vertices.is_empty() {
            let mk = data.makespan.unwrap_or(0);
            lines.push(format!(
                "critical_path: {} (makespan={mk})",
                data.critical_path_vertices.join(" -> ")
            ));
        }
        for sb in data.sole_bottlenecks.iter().take(10) {
            if lines.len() >= 20 {
                break;
            }
            lines.push(format!(
                "sole_bottleneck: {} -> {} (w={}, float={}/{}, delta={})",
                sb.from,
                sb.to,
                sb.weight,
                sb.total_float,
                sb.free_float,
                sb.decrease_by_one_makespan_delta
            ));
        }
        for node in data.node_slacks.iter().take(10) {
            if lines.len() >= 20 {
                break;
            }
            let tag = if node.is_critical { " [crit]" } else { "" };
            lines.push(format!(
                "slack: {} (es={}, lf={}, float={}){tag}",
                node.node_id, node.earliest_start, node.latest_finish, node.total_float
            ));
        }
    } else {
        if let Some(ref reason) = data.cyclic_reason {
            lines.push(format!("note: {reason}"));
        }
        for (idx, scc) in data.scc_max_cycle_means.iter().enumerate() {
            if lines.len() >= 20 {
                break;
            }
            let mut cycle = scc.witness_cycle_nodes.join(" -> ");
            if let Some(first) = scc.witness_cycle_nodes.first() {
                cycle.push_str(" -> ");
                cycle.push_str(first);
            }
            lines.push(format!(
                "scc#{} ({}v, mean={}/{}={:.2}): {cycle}",
                idx + 1,
                scc.component_nodes.len(),
                scc.numerator,
                scc.denominator,
                scc.mean_f64
            ));
        }
    }
    lines
}

//! Disposable BoDD Phase B implementation of [`crate::topo_v018_spec::CurvatureAnalyzer`].
//!
//! Computes unweighted Forman-Ricci curvature over a 2-complex (with bounded triangle
//! 2-faces) and bounded Ollivier-Ricci curvature over a freshly constructed
//! [`InMemorySpaceStore`] using `higher-graphen-structure 0.18.0`.

use crate::topo_v018_spec::{
    CurvatureAnalyzer, CurvatureEdgeMetric, CurvatureMethod, CurvatureRequest,
    CurvatureTopologyData, TopoV018Error, CURVATURE_EPSILON, MAX_FORMAN_FACES,
    MAX_OLLIVIER_MAX_NODES, MIN_OLLIVIER_MAX_NODES,
};
use higher_graphen_core::Id;
use higher_graphen_structure::space::curvature::{
    forman_ricci_curvature, ollivier_ricci_curvature, FormanRicciInput, OllivierRicciInput,
};
use higher_graphen_structure::space::{
    Cell, InMemorySpaceStore, Incidence, IncidenceOrientation, OrientedEdge, OrientedFace, Space,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Default Forman-Ricci and bounded Ollivier-Ricci curvature analyzer.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultCurvatureAnalyzer;

struct ScopedComplex {
    vertices: Vec<String>,
    edges: Vec<(usize, usize)>,
    adj: Vec<Vec<usize>>,
    target_idx: Option<usize>,
}

struct TriangleComplex {
    faces: Vec<OrientedFace>,
    edge_triangle_counts: Vec<usize>,
    truncated: bool,
}

struct FormanOutcome {
    scores: Vec<Option<f64>>,
    min: Option<f64>,
    max: Option<f64>,
    mean: Option<f64>,
}

struct OllivierOutcome {
    scores: Vec<Option<f64>>,
    computed: bool,
    nodes: usize,
    min: Option<f64>,
    max: Option<f64>,
    mean: Option<f64>,
    all_converged: Option<bool>,
    max_marginal_error: Option<f64>,
    note: Option<String>,
    truncated: bool,
}

impl CurvatureAnalyzer for DefaultCurvatureAnalyzer {
    fn analyze_curvature(
        &self,
        req: &CurvatureRequest,
    ) -> Result<CurvatureTopologyData, TopoV018Error> {
        let ollivier_max_nodes = req
            .max_ollivier_nodes
            .clamp(MIN_OLLIVIER_MAX_NODES, MAX_OLLIVIER_MAX_NODES);
        let complex = build_scoped_complex(req)?;
        let vertex_count = complex.vertices.len();
        let edge_count = complex.edges.len();

        if edge_count == 0 {
            return Ok(CurvatureTopologyData {
                method: req.method,
                granularity: req.snapshot.granularity.clone(),
                vertex_count,
                edge_count: 0,
                face_count: 0,
                forman_min: None,
                forman_max: None,
                forman_mean: None,
                ollivier_computed: false,
                ollivier_nodes: 0,
                ollivier_max_nodes,
                ollivier_min: None,
                ollivier_max: None,
                ollivier_mean: None,
                ollivier_all_converged: None,
                ollivier_max_marginal_error: None,
                ollivier_note: None,
                negative_edge_count: 0,
                positive_edge_count: 0,
                negative_bottlenecks: Vec::new(),
                positive_cores: Vec::new(),
                truncated: false,
            });
        }

        let triangles = enumerate_triangles(&complex)?;
        let face_count = triangles.faces.len();

        let forman = match req.method {
            CurvatureMethod::Forman | CurvatureMethod::Both => {
                run_forman(&complex, triangles.faces)?
            }
            CurvatureMethod::Ollivier => FormanOutcome {
                scores: vec![None; edge_count],
                min: None,
                max: None,
                mean: None,
            },
        };

        let ollivier = match req.method {
            CurvatureMethod::Ollivier | CurvatureMethod::Both => {
                run_bounded_ollivier(&complex, ollivier_max_nodes)?
            }
            CurvatureMethod::Forman => OllivierOutcome {
                scores: vec![None; edge_count],
                computed: false,
                nodes: 0,
                min: None,
                max: None,
                mean: None,
                all_converged: None,
                max_marginal_error: None,
                note: None,
                truncated: false,
            },
        };

        let ranked = rank_edges(
            &complex,
            req.method,
            &forman.scores,
            &ollivier.scores,
            &triangles.edge_triangle_counts,
            req.limit,
        );

        let truncated = triangles.truncated || ollivier.truncated;

        Ok(CurvatureTopologyData {
            method: req.method,
            granularity: req.snapshot.granularity.clone(),
            vertex_count,
            edge_count,
            face_count,
            forman_min: forman.min,
            forman_max: forman.max,
            forman_mean: forman.mean,
            ollivier_computed: ollivier.computed,
            ollivier_nodes: ollivier.nodes,
            ollivier_max_nodes,
            ollivier_min: ollivier.min,
            ollivier_max: ollivier.max,
            ollivier_mean: ollivier.mean,
            ollivier_all_converged: ollivier.all_converged,
            ollivier_max_marginal_error: ollivier.max_marginal_error,
            ollivier_note: ollivier.note,
            negative_edge_count: ranked.negative_count,
            positive_edge_count: ranked.positive_count,
            negative_bottlenecks: ranked.negative,
            positive_cores: ranked.positive,
            truncated,
        })
    }
}

fn make_id(context: &str, raw: String) -> Result<Id, TopoV018Error> {
    Id::new(raw).map_err(|err| TopoV018Error::MathEngine {
        context: context.to_owned(),
        reason: err.to_string(),
    })
}

fn vertex_id(context: &str, idx: usize) -> Result<Id, TopoV018Error> {
    make_id(context, format!("v:{idx:08}"))
}

fn edge_id(context: &str, idx: usize) -> Result<Id, TopoV018Error> {
    make_id(context, format!("e:{idx:08}"))
}

fn face_id(context: &str, idx: usize) -> Result<Id, TopoV018Error> {
    make_id(context, format!("f:{idx:08}"))
}

fn build_scoped_complex(req: &CurvatureRequest) -> Result<ScopedComplex, TopoV018Error> {
    let mut all_vertices: BTreeSet<String> = req.snapshot.vertices.iter().cloned().collect();
    let mut all_edges: BTreeSet<(String, String)> = BTreeSet::new();

    for edge in &req.snapshot.edges {
        if edge.from == edge.to {
            continue;
        }
        all_vertices.insert(edge.from.clone());
        all_vertices.insert(edge.to.clone());
        if edge.from < edge.to {
            all_edges.insert((edge.from.clone(), edge.to.clone()));
        } else {
            all_edges.insert((edge.to.clone(), edge.from.clone()));
        }
    }

    let vertices: Vec<String> = if let Some(ref target) = req.snapshot.target_vertex {
        if !all_vertices.contains(target) {
            return Err(TopoV018Error::TargetNotFound {
                target: target.clone(),
            });
        }
        two_hop_neighborhood(&all_vertices, &all_edges, target)
    } else {
        all_vertices.into_iter().collect()
    };

    let idx_map: BTreeMap<&str, usize> = vertices
        .iter()
        .enumerate()
        .map(|(i, v)| (v.as_str(), i))
        .collect();

    let mut edges = Vec::new();
    let mut adj = vec![Vec::new(); vertices.len()];
    for (a, b) in &all_edges {
        if let (Some(&u), Some(&v)) = (idx_map.get(a.as_str()), idx_map.get(b.as_str())) {
            edges.push((u, v));
            adj[u].push(v);
            adj[v].push(u);
        }
    }
    for neighbors in &mut adj {
        neighbors.sort_unstable();
    }

    let target_idx = req
        .snapshot
        .target_vertex
        .as_deref()
        .and_then(|t| idx_map.get(t).copied());

    Ok(ScopedComplex {
        vertices,
        edges,
        adj,
        target_idx,
    })
}

fn two_hop_neighborhood(
    all_vertices: &BTreeSet<String>,
    all_edges: &BTreeSet<(String, String)>,
    target: &str,
) -> Vec<String> {
    let verts: Vec<&str> = all_vertices.iter().map(String::as_str).collect();
    let idx_map: BTreeMap<&str, usize> = verts.iter().enumerate().map(|(i, &v)| (v, i)).collect();
    let mut adj = vec![Vec::new(); verts.len()];
    for (a, b) in all_edges {
        if let (Some(&u), Some(&v)) = (idx_map.get(a.as_str()), idx_map.get(b.as_str())) {
            adj[u].push(v);
            adj[v].push(u);
        }
    }

    let mut visited = vec![false; verts.len()];
    let mut queue = VecDeque::new();
    if let Some(&start) = idx_map.get(target) {
        visited[start] = true;
        queue.push_back((start, 0usize));
    }

    while let Some((u, dist)) = queue.pop_front() {
        if dist >= 2 {
            continue;
        }
        for &v in &adj[u] {
            if !visited[v] {
                visited[v] = true;
                queue.push_back((v, dist + 1));
            }
        }
    }

    verts
        .into_iter()
        .enumerate()
        .filter(|&(i, _)| visited[i])
        .map(|(_, v)| v.to_owned())
        .collect()
}

fn enumerate_triangles(complex: &ScopedComplex) -> Result<TriangleComplex, TopoV018Error> {
    let n = complex.vertices.len();
    let m = complex.edges.len();
    let mut edge_index: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    let mut fwd_adj = vec![Vec::new(); n];
    for (idx, &(u, v)) in complex.edges.iter().enumerate() {
        edge_index.insert((u, v), idx);
        fwd_adj[u].push(v);
    }

    let mut faces = Vec::new();
    let mut edge_triangle_counts = vec![0usize; m];
    let mut truncated = false;

    'outer: for u in 0..n {
        for &v in &fwd_adj[u] {
            for &w in &fwd_adj[v] {
                if let Some(&e_uw) = edge_index.get(&(u, w)) {
                    if faces.len() >= MAX_FORMAN_FACES {
                        truncated = true;
                        break 'outer;
                    }
                    if let (Some(&e_uv), Some(&e_vw)) =
                        (edge_index.get(&(u, v)), edge_index.get(&(v, w)))
                    {
                        let fid = face_id("forman", faces.len())?;
                        faces.push(OrientedFace {
                            face_id: fid,
                            boundary_edges: vec![(e_uv, 1), (e_vw, 1), (e_uw, -1)],
                        });
                        edge_triangle_counts[e_uv] += 1;
                        edge_triangle_counts[e_vw] += 1;
                        edge_triangle_counts[e_uw] += 1;
                    }
                }
            }
        }
    }

    Ok(TriangleComplex {
        faces,
        edge_triangle_counts,
        truncated,
    })
}

fn run_forman(
    complex: &ScopedComplex,
    faces: Vec<OrientedFace>,
) -> Result<FormanOutcome, TopoV018Error> {
    let mut cell_ids_0 = Vec::with_capacity(complex.vertices.len());
    for i in 0..complex.vertices.len() {
        cell_ids_0.push(vertex_id("forman", i)?);
    }

    let mut edges_1 = Vec::with_capacity(complex.edges.len());
    let mut edge_ids = Vec::with_capacity(complex.edges.len());
    for (idx, &(u, v)) in complex.edges.iter().enumerate() {
        let eid = edge_id("forman", idx)?;
        edges_1.push(OrientedEdge {
            edge_id: eid.clone(),
            from_idx: u,
            to_idx: v,
        });
        edge_ids.push(eid);
    }

    let input = FormanRicciInput::new(cell_ids_0, edges_1, faces);
    let report = forman_ricci_curvature(&input).map_err(|err| TopoV018Error::MathEngine {
        context: "forman".to_owned(),
        reason: err.to_string(),
    })?;

    let scores = edge_ids
        .iter()
        .map(|eid| report.edge_curvatures.get(eid).copied())
        .collect();

    Ok(FormanOutcome {
        scores,
        min: Some(report.min_curvature),
        max: Some(report.max_curvature),
        mean: Some(report.mean_curvature),
    })
}

fn select_ollivier_vertices(complex: &ScopedComplex, cap: usize) -> (Vec<usize>, bool) {
    let n = complex.vertices.len();
    if n <= cap {
        return ((0..n).collect(), false);
    }

    let mut selected = Vec::with_capacity(cap);
    if let Some(start) = complex.target_idx {
        let mut visited = vec![false; n];
        let mut queue = VecDeque::new();
        visited[start] = true;
        queue.push_back(start);
        while let Some(u) = queue.pop_front() {
            selected.push(u);
            if selected.len() == cap {
                break;
            }
            for &v in &complex.adj[u] {
                if !visited[v] {
                    visited[v] = true;
                    queue.push_back(v);
                }
            }
        }
        if selected.len() < cap {
            for (i, &seen) in visited.iter().enumerate() {
                if !seen {
                    selected.push(i);
                    if selected.len() == cap {
                        break;
                    }
                }
            }
        }
    } else {
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by(|&a, &b| {
            complex.adj[b]
                .len()
                .cmp(&complex.adj[a].len())
                .then(a.cmp(&b))
        });
        selected.extend(order.into_iter().take(cap));
    }

    selected.sort_unstable();
    (selected, true)
}

fn run_bounded_ollivier(
    complex: &ScopedComplex,
    cap: usize,
) -> Result<OllivierOutcome, TopoV018Error> {
    let n = complex.vertices.len();
    let m = complex.edges.len();
    let (selected, truncated) = select_ollivier_vertices(complex, cap);
    let mut in_selected = vec![false; n];
    for &u in &selected {
        in_selected[u] = true;
    }

    let induced: Vec<(usize, usize, usize)> = complex
        .edges
        .iter()
        .enumerate()
        .filter_map(|(idx, &(u, v))| (in_selected[u] && in_selected[v]).then_some((idx, u, v)))
        .collect();

    if induced.is_empty() {
        return Ok(OllivierOutcome {
            scores: vec![None; m],
            computed: false,
            nodes: selected.len(),
            min: None,
            max: None,
            mean: None,
            all_converged: None,
            max_marginal_error: None,
            note: Some(format!(
                "Ollivier-Ricci skipped: 0 induced edges among {} selected nodes (cap {cap} of {n})",
                selected.len()
            )),
            truncated,
        });
    }

    let mut store = InMemorySpaceStore::new();
    let space_id = make_id("ollivier", "space:curvature".to_owned())?;
    store
        .insert_space(Space::new(space_id.clone(), "curvature"))
        .map_err(|err| TopoV018Error::MathEngine {
            context: "ollivier".to_owned(),
            reason: err.to_string(),
        })?;

    for &u in &selected {
        let cid = vertex_id("ollivier", u)?;
        store
            .insert_cell(Cell::new(cid, space_id.clone(), 0, "topo.vertex"))
            .map_err(|err| TopoV018Error::MathEngine {
                context: "ollivier".to_owned(),
                reason: err.to_string(),
            })?;
    }

    let mut induced_ids = Vec::with_capacity(induced.len());
    for &(idx, u, v) in &induced {
        let eid = edge_id("ollivier", idx)?;
        let from_id = vertex_id("ollivier", u)?;
        let to_id = vertex_id("ollivier", v)?;
        let inc = Incidence::new(
            eid.clone(),
            space_id.clone(),
            from_id,
            to_id,
            "depends_on",
            IncidenceOrientation::Undirected,
        );
        store
            .insert_incidence(inc)
            .map_err(|err| TopoV018Error::MathEngine {
                context: "ollivier".to_owned(),
                reason: err.to_string(),
            })?;
        induced_ids.push((idx, eid));
    }

    let input = OllivierRicciInput::new(space_id);
    let report =
        ollivier_ricci_curvature(&store, &input).map_err(|err| TopoV018Error::MathEngine {
            context: "ollivier".to_owned(),
            reason: err.to_string(),
        })?;

    let mut scores = vec![None; m];
    for (idx, eid) in induced_ids {
        scores[idx] = report.edge_curvatures.get(&eid).copied();
    }

    let note = truncated.then(|| {
        format!(
            "Ollivier-Ricci bounded to {} of {n} nodes (cap {cap})",
            selected.len()
        )
    });

    Ok(OllivierOutcome {
        scores,
        computed: true,
        nodes: selected.len(),
        min: Some(report.min_curvature),
        max: Some(report.max_curvature),
        mean: Some(report.mean_curvature),
        all_converged: Some(report.all_converged),
        max_marginal_error: Some(report.max_marginal_error),
        note,
        truncated,
    })
}

struct RankedCurvatureEdges {
    negative_count: usize,
    positive_count: usize,
    negative: Vec<CurvatureEdgeMetric>,
    positive: Vec<CurvatureEdgeMetric>,
}

fn rank_edges(
    complex: &ScopedComplex,
    method: CurvatureMethod,
    forman_scores: &[Option<f64>],
    ollivier_scores: &[Option<f64>],
    triangle_counts: &[usize],
    limit: usize,
) -> RankedCurvatureEdges {
    let mut neg: Vec<(f64, CurvatureEdgeMetric)> = Vec::new();
    let mut pos: Vec<(f64, CurvatureEdgeMetric)> = Vec::new();

    for (idx, &(u, v)) in complex.edges.iter().enumerate() {
        let metric = CurvatureEdgeMetric {
            from: complex.vertices[u].clone(),
            to: complex.vertices[v].clone(),
            forman: forman_scores[idx],
            ollivier: ollivier_scores[idx],
            triangles: triangle_counts[idx],
        };
        let primary = match method {
            CurvatureMethod::Ollivier => metric.ollivier,
            CurvatureMethod::Forman | CurvatureMethod::Both => metric.forman,
        };
        if let Some(score) = primary {
            if score < -CURVATURE_EPSILON {
                neg.push((score, metric));
            } else if score > CURVATURE_EPSILON {
                pos.push((score, metric));
            }
        }
    }

    let negative_count = neg.len();
    neg.sort_by(|a, b| {
        a.0.total_cmp(&b.0)
            .then_with(|| a.1.from.cmp(&b.1.from))
            .then_with(|| a.1.to.cmp(&b.1.to))
    });
    neg.truncate(limit);

    let positive_count = pos.len();
    pos.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.from.cmp(&b.1.from))
            .then_with(|| a.1.to.cmp(&b.1.to))
    });
    pos.truncate(limit);

    RankedCurvatureEdges {
        negative_count,
        positive_count,
        negative: neg.into_iter().map(|(_, m)| m).collect(),
        positive: pos.into_iter().map(|(_, m)| m).collect(),
    }
}

//! Persistent BoDD Phase A boundary specification for `higher-graphen 0.18.0`
//! `topology curvature` (Forman-Ricci + bounded Ollivier-Ricci) and
//! `topology tropical` (DAG critical path + `is_sole_bottleneck` + cyclic
//! `karp_max_cycle_mean`).
//!
//! This module contains only pure domain types, error types, constants, and
//! contract traits. It performs no SQLite, filesystem, git, or network I/O.

use crate::error::CodeGraphenError;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Default maximum node count extracted into an `InMemorySpaceStore` for
/// bounded Ollivier-Ricci curvature (`[Q2]`).
pub const DEFAULT_OLLIVIER_MAX_NODES: usize = 64;

/// Minimum allowed node cap for bounded Ollivier-Ricci curvature (`[Q2]`).
pub const MIN_OLLIVIER_MAX_NODES: usize = 4;

/// Hard upper bound on nodes extracted for Ollivier-Ricci curvature (`[Q2]`).
pub const MAX_OLLIVIER_MAX_NODES: usize = 64;

/// Maximum number of undirected triangle 2-faces built for Forman-Ricci (`[Q3]`).
pub const MAX_FORMAN_FACES: usize = 256;

/// Tolerance threshold matching `higher_graphen_structure::space::curvature::DEFAULT_WITNESS_TOLERANCE`
/// separating negative bottlenecks (`< -CURVATURE_EPSILON`) and positive cores (`> CURVATURE_EPSILON`).
pub const CURVATURE_EPSILON: f64 = 1e-9;

/// Granularity selector for crate/file dependency topology analyses (`[Q4]`).
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TopoGranularity {
    /// Use crate dependencies when at least one `crate:* -> crate:*` edge exists,
    /// otherwise fall back automatically to file dependencies (`file:* -> file:*`).
    #[default]
    Auto,
    /// Restrict strictly to workspace crate dependencies (`crate:* -> crate:*`).
    Crates,
    /// Restrict strictly to file dependencies (`file:* -> file:*`).
    Files,
}

impl fmt::Display for TopoGranularity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Crates => f.write_str("crates"),
            Self::Files => f.write_str("files"),
        }
    }
}

impl FromStr for TopoGranularity {
    type Err = TopoV018Error;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "crates" | "crate" => Ok(Self::Crates),
            "files" | "file" => Ok(Self::Files),
            _ => Err(TopoV018Error::InvalidGranularity {
                raw: raw.to_owned(),
            }),
        }
    }
}

/// Curvature estimator mode for `topology curvature` (`[Q2]`).
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CurvatureMethod {
    /// Combinatorial Forman-Ricci curvature over the 2-complex (fast, unbounded).
    #[default]
    Forman,
    /// Bounded Ollivier-Ricci curvature over an extracted `InMemorySpaceStore`.
    Ollivier,
    /// Both Forman-Ricci (full scoped complex) and bounded Ollivier-Ricci (`<= max_ollivier_nodes`).
    Both,
}

impl fmt::Display for CurvatureMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Forman => f.write_str("forman"),
            Self::Ollivier => f.write_str("ollivier"),
            Self::Both => f.write_str("both"),
        }
    }
}

impl FromStr for CurvatureMethod {
    type Err = TopoV018Error;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "forman" => Ok(Self::Forman),
            "ollivier" => Ok(Self::Ollivier),
            "both" => Ok(Self::Both),
            _ => Err(TopoV018Error::InvalidMethod {
                raw: raw.to_owned(),
            }),
        }
    }
}

/// Edge weighting strategy for `topology tropical` (`[Q5]`).
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TropicalWeightMode {
    /// Positive integer count (`>= 1`) of distinct cross-module `calls` edges.
    #[default]
    Coupling,
    /// Uniform unit weight (`1`) per dependency edge (topological hop depth).
    Unit,
}

impl fmt::Display for TropicalWeightMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Coupling => f.write_str("coupling"),
            Self::Unit => f.write_str("unit"),
        }
    }
}

impl FromStr for TropicalWeightMode {
    type Err = TopoV018Error;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "coupling" => Ok(Self::Coupling),
            "unit" => Ok(Self::Unit),
            _ => Err(TopoV018Error::InvalidWeightMode {
                raw: raw.to_owned(),
            }),
        }
    }
}

/// Domain errors for `topology curvature` and `topology tropical`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TopoV018Error {
    /// Unrecognized `--level` / `level` granularity string.
    InvalidGranularity {
        /// Original caller-supplied value.
        raw: String,
    },
    /// Unrecognized `--method` / `method` curvature method string.
    InvalidMethod {
        /// Original caller-supplied value.
        raw: String,
    },
    /// Unrecognized `--weight` / `weight` tropical weighting string.
    InvalidWeightMode {
        /// Original caller-supplied value.
        raw: String,
    },
    /// Requested target vertex is absent from the dependency snapshot.
    TargetNotFound {
        /// Unmatched target vertex identifier.
        target: String,
    },
    /// Underlying `higher-graphen-structure` math engine returned an unexpected error.
    MathEngine {
        /// Short operation label (`"forman"`, `"ollivier"`, `"tropical"`).
        context: String,
        /// Underlying failure explanation.
        reason: String,
    },
}

impl fmt::Display for TopoV018Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidGranularity { raw } => {
                write!(
                    f,
                    "invalid topology level {raw:?}: expected \"auto\", \"crates\", or \"files\""
                )
            }
            Self::InvalidMethod { raw } => {
                write!(
                    f,
                    "invalid curvature method {raw:?}: expected \"forman\", \"ollivier\", or \"both\""
                )
            }
            Self::InvalidWeightMode { raw } => {
                write!(
                    f,
                    "invalid tropical weight mode {raw:?}: expected \"coupling\" or \"unit\""
                )
            }
            Self::TargetNotFound { target } => {
                write!(f, "target vertex not found in dependency graph: {target}")
            }
            Self::MathEngine { context, reason } => {
                write!(f, "topology {context} engine failed: {reason}")
            }
        }
    }
}

impl std::error::Error for TopoV018Error {}

impl From<TopoV018Error> for CodeGraphenError {
    fn from(value: TopoV018Error) -> Self {
        Self::InvalidInput(value.to_string())
    }
}

/// Directed dependency edge with positive cross-boundary symbol coupling count.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct WeightedDepEdge {
    /// Dependent vertex ID (e.g., `"crate:cli"` or `"file:src/main.rs"`).
    pub from: String,
    /// Dependency vertex ID (e.g., `"crate:core"` or `"file:src/storage.rs"`).
    pub to: String,
    /// Distinct symbol-level `calls` count backing this edge (`0` is clamped to `1`).
    pub call_count: u64,
}

/// Pure in-memory dependency graph snapshot projected from storage by the host adapter.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DependencyGraphSnapshot {
    /// Resolved granularity label (`"crates"` or `"files"`).
    pub granularity: String,
    /// Known vertex identifiers in the snapshot (may include isolated vertices).
    pub vertices: Vec<String>,
    /// Directed dependency edges (`from` depends on `to`).
    pub edges: Vec<WeightedDepEdge>,
    /// Optional target vertex identifier scoping the analysis neighborhood / cone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_vertex: Option<String>,
}

/// Pure input request for [`CurvatureAnalyzer::analyze_curvature`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CurvatureRequest {
    /// Dependency graph snapshot to analyze.
    pub snapshot: DependencyGraphSnapshot,
    /// Curvature estimator mode (`forman`, `ollivier`, or `both`).
    pub method: CurvatureMethod,
    /// Requested node cap for Ollivier-Ricci (clamped internally to `4..=64`).
    pub max_ollivier_nodes: usize,
    /// Maximum ranked items per section (`negative_bottlenecks` and `positive_cores`).
    pub limit: usize,
}

/// Pure input request for [`TropicalAnalyzer::analyze_tropical`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TropicalRequest {
    /// Dependency graph snapshot to analyze.
    pub snapshot: DependencyGraphSnapshot,
    /// Edge weighting mode (`coupling` or `unit`).
    pub weight_mode: TropicalWeightMode,
    /// Maximum ranked items for `node_slacks`, `sole_bottlenecks`, and `scc_max_cycle_means`.
    pub limit: usize,
}

/// Per-edge discrete curvature metric over a canonical undirected pair (`from < to`).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CurvatureEdgeMetric {
    /// Lexicographically smaller endpoint vertex ID.
    pub from: String,
    /// Lexicographically larger endpoint vertex ID.
    pub to: String,
    /// Forman-Ricci curvature when Forman ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forman: Option<f64>,
    /// Bounded Ollivier-Ricci curvature when Ollivier ran and covered this edge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ollivier: Option<f64>,
    /// Count of included undirected triangle 2-faces incident to `(from, to)`.
    pub triangles: usize,
}

/// Structured output attached to `TopologyReport.curvature` (`[Q2]`, `[Q3]`, `[Q7]`).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CurvatureTopologyData {
    /// Executed curvature method (`"forman"`, `"ollivier"`, or `"both"`).
    pub method: CurvatureMethod,
    /// Resolved granularity (`"crates"` or `"files"`).
    pub granularity: String,
    /// Vertex count in the scoped dependency complex.
    pub vertex_count: usize,
    /// Unique undirected edge count in the scoped dependency complex.
    pub edge_count: usize,
    /// Included undirected triangle 2-face count (`<= MAX_FORMAN_FACES`).
    pub face_count: usize,
    /// Minimum Forman-Ricci edge curvature when Forman ran on `>= 1` edge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forman_min: Option<f64>,
    /// Maximum Forman-Ricci edge curvature when Forman ran on `>= 1` edge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forman_max: Option<f64>,
    /// Mean Forman-Ricci edge curvature when Forman ran on `>= 1` edge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forman_mean: Option<f64>,
    /// True when bounded Ollivier-Ricci was computed on an extracted `InMemorySpaceStore`.
    pub ollivier_computed: bool,
    /// Number of vertices placed into the bounded Ollivier `InMemorySpaceStore` (`<= ollivier_max_nodes`).
    pub ollivier_nodes: usize,
    /// Effective clamped Ollivier node cap (`4..=64`).
    pub ollivier_max_nodes: usize,
    /// Minimum Ollivier-Ricci edge curvature when computed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ollivier_min: Option<f64>,
    /// Maximum Ollivier-Ricci edge curvature when computed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ollivier_max: Option<f64>,
    /// Mean Ollivier-Ricci edge curvature when computed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ollivier_mean: Option<f64>,
    /// Whether all Sinkhorn optimal-transport subproblems converged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ollivier_all_converged: Option<bool>,
    /// Worst Sinkhorn marginal error across computed Ollivier edges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ollivier_max_marginal_error: Option<f64>,
    /// Optional note explaining Ollivier cap truncation or skip status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ollivier_note: Option<String>,
    /// Total count of edges with `primary < -CURVATURE_EPSILON` before `limit` truncation.
    pub negative_edge_count: usize,
    /// Total count of edges with `primary > CURVATURE_EPSILON` before `limit` truncation.
    pub positive_edge_count: usize,
    /// Ranked negative-curvature bottleneck edges (`primary < -CURVATURE_EPSILON`, ascending).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub negative_bottlenecks: Vec<CurvatureEdgeMetric>,
    /// Ranked positive-curvature cohesive core edges (`primary > CURVATURE_EPSILON`, descending).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub positive_cores: Vec<CurvatureEdgeMetric>,
    /// True when triangle enumeration (`> MAX_FORMAN_FACES`) or Ollivier node extraction (`> cap`) was truncated.
    pub truncated: bool,
}

/// Per-node DAG critical-path schedule from `higher_graphen_structure::space::tropical::NodeSchedule`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TropicalNodeSlack {
    /// Vertex identifier.
    pub node_id: String,
    /// Earliest start time in max-plus units.
    pub earliest_start: i64,
    /// Latest finish time without increasing makespan.
    pub latest_finish: i64,
    /// Total float (`latest_finish - earliest_start`).
    pub total_float: i64,
    /// True when this node lies on a critical path (`total_float == 0`).
    pub is_critical: bool,
}

/// Per-edge DAG schedule and bottleneck sensitivity from `EdgeSchedule` + `BottleneckSensitivity`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TropicalEdgeSchedule {
    /// Source vertex identifier.
    pub from: String,
    /// Target vertex identifier.
    pub to: String,
    /// Positive integer max-plus edge weight.
    pub weight: i64,
    /// Earliest start time of this edge.
    pub earliest_start: i64,
    /// Earliest finish time (`earliest_start + weight`).
    pub earliest_finish: i64,
    /// Latest start time without increasing makespan.
    pub latest_start: i64,
    /// Latest finish time without increasing makespan.
    pub latest_finish: i64,
    /// Total float of this edge.
    pub total_float: i64,
    /// Free float of this edge.
    pub free_float: i64,
    /// True when this edge lies on at least one critical path.
    pub is_critical: bool,
    /// True when decreasing this edge strictly reduces the overall DAG makespan.
    pub is_sole_bottleneck: bool,
    /// Maximum weight increase tolerated before overall makespan increases.
    pub max_delay_without_makespan_increase: i64,
    /// Change in overall makespan when decreasing this edge weight by 1.
    pub decrease_by_one_makespan_delta: i64,
}

/// Exact Karp maximum cycle mean witness for one cyclic strongly connected component (`[Q6]`).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TropicalCycleMeanEntry {
    /// Sorted member vertex identifiers of this cyclic SCC.
    pub component_nodes: Vec<String>,
    /// Reduced exact rational numerator of `lambda_max`.
    pub numerator: i128,
    /// Reduced exact rational denominator of `lambda_max` (`> 0`).
    pub denominator: u64,
    /// Floating-point approximation `numerator as f64 / denominator as f64`.
    pub mean_f64: f64,
    /// Ordered witness cycle vertices (canonically rotated so the smallest vertex is first).
    pub witness_cycle_nodes: Vec<String>,
    /// Exact total weight around `witness_cycle_nodes`.
    pub total_weight: i128,
    /// Number of edges around `witness_cycle_nodes`.
    pub edge_count: u64,
}

/// Structured output attached to `TopologyReport.tropical` (`[Q5]`, `[Q6]`, `[Q7]`).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TropicalTopologyData {
    /// Resolved granularity (`"crates"` or `"files"`).
    pub granularity: String,
    /// Edge weighting strategy applied (`coupling` or `unit`).
    pub weight_mode: TropicalWeightMode,
    /// Vertex count in the scoped directed dependency graph.
    pub vertex_count: usize,
    /// Merged directed edge count (self-loops removed, parallel edges summed).
    pub edge_count: usize,
    /// True when the scoped graph is a DAG and critical-path analysis succeeded.
    pub acyclic: bool,
    /// Exact max-plus makespan when `acyclic == true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub makespan: Option<i64>,
    /// One deterministic critical path vertex sequence (`len == critical_path_edges.len() + 1` when non-empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub critical_path_vertices: Vec<String>,
    /// Ordered edges along `critical_path_vertices` whose weights sum to `makespan`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub critical_path_edges: Vec<TropicalEdgeSchedule>,
    /// Total count of sole-bottleneck edges before `limit` truncation (`0` when cyclic or empty).
    pub sole_bottleneck_count: usize,
    /// Critical edges where `is_sole_bottleneck == true`, sorted by `(earliest_start, from, to)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sole_bottlenecks: Vec<TropicalEdgeSchedule>,
    /// Per-node slack entries sorted by `(total_float asc, !is_critical, node_id asc)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub node_slacks: Vec<TropicalNodeSlack>,
    /// Human-readable explanation when `acyclic == false` and critical path is unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cyclic_reason: Option<String>,
    /// Overall maximum cycle mean numerator when `acyclic == false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lambda_max_numerator: Option<i128>,
    /// Overall maximum cycle mean denominator when `acyclic == false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lambda_max_denominator: Option<u64>,
    /// Overall maximum cycle mean as `f64` when `acyclic == false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lambda_max_f64: Option<f64>,
    /// Canonically rotated witness cycle for the overall maximum cycle mean.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bottleneck_cycle_nodes: Vec<String>,
    /// Total count of cyclic strongly connected components before `limit` truncation (`0` when acyclic).
    pub cyclic_scc_count: usize,
    /// Per-SCC Karp max cycle mean witnesses sorted by exact `RationalMean` descending.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scc_max_cycle_means: Vec<TropicalCycleMeanEntry>,
    /// True when `limit` truncated `node_slacks`, `sole_bottlenecks`, or `scc_max_cycle_means`.
    pub truncated: bool,
}

/// Pure discrete curvature analyzer over a projected dependency graph snapshot.
///
/// # Contract (`[Q2]`, `[Q3]`)
/// - **Normalization & Deduplication**:
///   - Ignore self-loops (`from == to`).
///   - Build the canonical sorted vertex set by deduplicating `req.snapshot.vertices` and
///     unioning both endpoints of every non-self-loop edge in `req.snapshot.edges` BEFORE
///     target lookup and scoping.
///   - If `req.snapshot.target_vertex` is `Some(tgt)` and `tgt` is absent from that vertex
///     set, return `Err(TopoV018Error::TargetNotFound { target: tgt })`.
///   - When `target_vertex` is present, restrict the complex to vertices within undirected
///     graph distance `<= 2` of `tgt` and all edges induced between them.
///   - Collapse parallel and anti-parallel edges into canonical undirected 1-cells `(a, b)` with `a < b`.
/// - **2-Faces (`[Q3]`)**:
///   - Enumerate all undirected triangles `(u, v, w)` (`u < v < w`) whose 3 undirected edges
///     exist (covering both transitive DAG triangles and cyclic 3-triangles), oriented as
///     `[(e_uv, +1), (e_vw, +1), (e_uw, -1)]`, capped deterministically at [`MAX_FORMAN_FACES`]
///     in lexicographic `(u, v, w)` order (`truncated = true` when capped).
/// - **Forman-Ricci**:
///   - Runs for `CurvatureMethod::Forman` and `CurvatureMethod::Both` via
///     `higher_graphen_structure::space::curvature::forman_ricci_curvature` using unweighted
///     unit weights (`FormanRicciInput::new`, all vertex/edge/face weights default to `1.0`).
/// - **Bounded Ollivier-Ricci (`[Q2]`)**:
///   - `ollivier_max_nodes` is ALWAYS `req.max_ollivier_nodes.clamp(MIN_OLLIVIER_MAX_NODES, MAX_OLLIVIER_MAX_NODES)`
///     (even for `CurvatureMethod::Forman` or 0-edge graphs).
///   - Runs for `CurvatureMethod::Ollivier` and `CurvatureMethod::Both` strictly over a freshly
///     built `InMemorySpaceStore` (never a live SQLite store) using unweighted incidences
///     (`weight: None` / unit weight `1.0`) and `OllivierRicciInput::new(space_id)` defaults
///     (`alpha = 0.5`, `epsilon = 0.1`, `max_iter = 2000`, `tolerance = 1e-7`).
///   - If scoped `vertex_count > cap`, select `cap` vertices deterministically (undirected BFS
///     order from `target_vertex` iterating neighbors in lexicographic vertex-ID order when
///     present; else descending undirected degree tie-broken lexicographically by vertex ID),
///     retain induced edges, set `truncated = true`, and populate `ollivier_note = Some(...)`.
///   - If 0 induced edges remain after Ollivier node-cap truncation, do NOT error: set
///     `ollivier_computed = false`, `ollivier_nodes = selected.len()`,
///     `ollivier_{min,max,mean,all_converged,max_marginal_error} = None`, `truncated = true`,
///     and `ollivier_note = Some(...)` (while preserving Forman results in `CurvatureMethod::Both`).
///   - On `CurvatureMethod::Forman` or on any 0-edge graph: `ollivier_computed = false`,
///     `ollivier_nodes = 0`, and `ollivier_{min,max,mean,all_converged,max_marginal_error} = None`.
///     On `CurvatureMethod::Forman`, `truncated` reflects ONLY triangle-cap (`> MAX_FORMAN_FACES`).
/// - **Ranking & Determinism**:
///   - Primary score is `ollivier` for `CurvatureMethod::Ollivier`, else `forman`.
///   - `negative_edge_count` and `positive_edge_count` record pre-truncation totals.
///   - `negative_bottlenecks`: edges with `primary < -CURVATURE_EPSILON`, sorted ascending by
///     `(primary, from, to)`, truncated to `req.limit`.
///   - `positive_cores`: edges with `primary > CURVATURE_EPSILON`, sorted descending by
///     `primary` then ascending `(from, to)`, truncated to `req.limit`.
///   - Output MUST be invariant to input ordering of `snapshot.vertices` and `snapshot.edges`.
///   - On 0-edge graphs, return `Ok` with `edge_count == 0`, empty lists, and `None` stats.
pub trait CurvatureAnalyzer {
    /// Computes Forman-Ricci and/or bounded Ollivier-Ricci curvature over `req`.
    fn analyze_curvature(
        &self,
        req: &CurvatureRequest,
    ) -> Result<CurvatureTopologyData, TopoV018Error>;
}

/// Pure max-plus tropical dependency analyzer over a projected dependency graph snapshot.
///
/// # Contract (`[Q5]`, `[Q6]`)
/// - **Normalization & Weighting**:
///   - Ignore self-loops (`from == to`).
///   - Build the canonical sorted vertex set by deduplicating `req.snapshot.vertices` and
///     unioning both endpoints of every non-self-loop edge BEFORE target lookup and scoping.
///   - Merge duplicate directed edges `(from, to)` by saturating sum of `call_count`.
///   - Edge weight: `call_count.max(1).min(i64::MAX as u64) as i64` for
///     `TropicalWeightMode::Coupling`; `1` for `TropicalWeightMode::Unit`.
///   - If `req.snapshot.target_vertex` is `Some(tgt)` and `tgt` is absent from that vertex
///     set, return `Err(TopoV018Error::TargetNotFound { target: tgt })`.
///   - When `target_vertex` is present, restrict the graph to the reachability cone of `tgt`
///     (all vertices reaching `tgt` or reachable from `tgt`, plus induced directed edges).
/// - **Empty / 0-edge graph**:
///   - Return `Ok` with `acyclic = true`, `makespan = Some(0)`, and empty lists.
/// - **Acyclic case (`solve_dag_critical_path`)**:
///   - `acyclic = true`, `makespan = Some(dag.makespan)`, `cyclic_reason = None`.
///   - Extract one deterministic critical path `(critical_path_vertices, critical_path_edges)`
///     whose edge weights sum exactly to `makespan`, with lexicographic tie-breaking.
///   - Populate `sole_bottleneck_count` with the total count before truncation and
///     `sole_bottlenecks` with all edges where `BottleneckSensitivity::is_sole_bottleneck`
///     is `true`, sorted by `(earliest_start, from, to)`, truncated to `req.limit` (`truncated = true`
///     when truncated).
///   - Populate `node_slacks` sorted by `(total_float asc, !is_critical, node_id asc)`,
///     truncated to `req.limit` (`truncated = true` when truncated).
/// - **Cyclic fallback (`[Q6]`, `karp_max_cycle_mean`)**:
///   - Never return `Err` merely because the dependency graph contains cycles.
///   - Set `acyclic = false`, `makespan = None`, `cyclic_reason = Some(...)`,
///     exact `lambda_max_{numerator,denominator,f64}`, canonically rotated `bottleneck_cycle_nodes`,
///     pre-truncation `cyclic_scc_count`, and per-SCC `scc_max_cycle_means` sorted by exact
///     `RationalMean` descending (tie-broken by descending SCC size then lexicographic
///     `component_nodes`), truncated to `req.limit` (`truncated = true` when truncated).
/// - **Determinism**:
///   - Output MUST be invariant to input ordering of `snapshot.vertices` and `snapshot.edges`.
pub trait TropicalAnalyzer {
    /// Computes DAG critical path + sole bottlenecks, or cyclic Karp max cycle means over `req`.
    fn analyze_tropical(
        &self,
        req: &TropicalRequest,
    ) -> Result<TropicalTopologyData, TopoV018Error>;
}

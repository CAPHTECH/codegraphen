//! Persistent BoDD Phase A boundary specification for Issue #26:
//! path/slice scoping for `cycles` and `audit` (CLI and MCP).
//!
//! This module contains only pure domain types, error types, and contract traits.
//! It performs no filesystem, SQLite, git, or network I/O.

use crate::error::CodeGraphenError;
use crate::model::CycleWitness;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

/// Controls whether scoped cycle and dependency analysis includes cross-boundary
/// paths touching the slice or restricts strictly to the induced subgraph.
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CycleScopeMode {
    /// Include any cycle or cross-crate dependency edge touching at least one
    /// in-scope vertex or file (`>= 1` endpoint in scope).
    #[default]
    Intersecting,
    /// Restrict strictly to cycles where every vertex (or dependency edges where
    /// both endpoints) lie inside the scope.
    #[serde(rename = "closed", alias = "closed_subgraph")]
    ClosedSubgraph,
}

impl fmt::Display for CycleScopeMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Intersecting => f.write_str("intersecting"),
            Self::ClosedSubgraph => f.write_str("closed"),
        }
    }
}

impl FromStr for CycleScopeMode {
    type Err = ScopeError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "intersecting" => Ok(Self::Intersecting),
            "closed" | "closed_subgraph" => Ok(Self::ClosedSubgraph),
            _ => Err(ScopeError::InvalidScopeMode {
                raw: raw.to_owned(),
            }),
        }
    }
}

/// Errors produced when compiling or applying path scope specifications.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScopeError {
    /// A caller-supplied `--path` / `paths` pattern was empty or whitespace-only.
    EmptyPattern,
    /// A glob pattern failed syntax validation or compilation.
    InvalidGlob {
        /// Original caller-supplied pattern string.
        pattern: String,
        /// Human-readable compilation failure reason.
        reason: String,
    },
    /// Non-empty scope patterns matched zero indexed repository paths.
    NoMatchedFiles {
        /// Patterns whose union matched zero paths.
        patterns: Vec<String>,
    },
    /// Unrecognized `--scope-mode` / `scope_mode` value.
    InvalidScopeMode {
        /// Original caller-supplied mode string.
        raw: String,
    },
}

impl fmt::Display for ScopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPattern => f.write_str("scope path pattern must not be empty"),
            Self::InvalidGlob { pattern, reason } => {
                write!(f, "invalid scope glob pattern {pattern:?}: {reason}")
            }
            Self::NoMatchedFiles { patterns } => {
                write!(
                    f,
                    "scope path pattern(s) matched 0 indexed files: {}",
                    patterns.join(", ")
                )
            }
            Self::InvalidScopeMode { raw } => {
                write!(
                    f,
                    "invalid scope mode {raw:?}: expected \"intersecting\" or \"closed\""
                )
            }
        }
    }
}

impl std::error::Error for ScopeError {}

impl From<ScopeError> for CodeGraphenError {
    fn from(value: ScopeError) -> Self {
        Self::InvalidInput(value.to_string())
    }
}

/// Optional scope metadata attached to `AuditReport` when `--path` / `paths` scoping is active.
///
/// Backward-compatibility contract (`[Q6]`):
/// - Omitted (`None`) on unscoped `audit` runs so unscoped JSON output stays byte-for-byte identical.
/// - Contains no key named `layer_order_violations` so `verify_boundary.sh` regex matching
///   on `math_summary.layer_order_violations` remains unambiguous.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AuditScopeInfo {
    /// Caller-supplied path/glob scope patterns.
    pub paths: Vec<String>,
    /// Scope mode applied to edge and layer-order aggregation.
    pub mode: CycleScopeMode,
    /// Count of indexed files matching the union of `paths`.
    pub matched_files: usize,
    /// Count of indexed cells belonging to matched files.
    pub matched_cells: usize,
}

/// A single directed graph edge in an in-memory snapshot for cycle enumeration.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct GraphEdge {
    /// Stable incidence identifier.
    pub id: String,
    /// Source cell identifier.
    pub from: String,
    /// Target cell identifier.
    pub to: String,
}

/// Pure input snapshot for [`ScopedCycleEngine::find_scoped_cycles`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScopedCycleInput {
    /// Directed edges for the queried relation type.
    pub edges: Vec<GraphEdge>,
    /// Cell identifiers resolved to lie within the active path scope.
    pub in_scope_vertices: BTreeSet<String>,
    /// Intersecting (`>= 1` vertex in scope) vs closed-subgraph (all vertices in scope).
    pub mode: CycleScopeMode,
    /// Upper bound on the number of elementary cycles returned (`0` yields empty output).
    pub max_cycles: usize,
}

/// File-level witness backing a cross-crate dependency edge.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct CrateDepEvidence {
    /// Repository-relative POSIX path of the calling/source file.
    pub from_file: String,
    /// Repository-relative POSIX path of the called/target file.
    pub to_file: String,
    /// Canonical source crate cell ID (e.g. `"crate:slice_impl"`).
    pub from_crate: String,
    /// Canonical target crate cell ID (e.g. `"crate:slice_spec"`).
    pub to_crate: String,
}

/// Pure input snapshot for [`ScopedLayerOrderEngine::compute_scoped_layer_violations`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScopedLayerOrderInput {
    /// File-witnessed cross-crate dependencies extracted from indexed `calls` edges.
    pub evidences: Vec<CrateDepEvidence>,
    /// Repository-relative POSIX paths matching the active scope union.
    pub in_scope_files: BTreeSet<String>,
    /// Intersecting (`from_file` or `to_file` in scope) vs closed (`from_file` and `to_file` in scope).
    pub mode: CycleScopeMode,
}

/// Deterministic output of [`ScopedLayerOrderEngine::compute_scoped_layer_violations`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScopedLayerOrderResult {
    /// Deduplicated, lexicographically sorted `(from_crate, to_crate)` pairs attributed
    /// to the active slice (reusable by scoped Hodge and Sheaf audit calculations).
    pub scoped_crate_edges: Vec<(String, String)>,
    /// Count of order-monotonicity obstructions reported by `FiniteOrderRelationSet::analyze()`
    /// over `scoped_crate_edges`.
    pub violation_count: usize,
}

/// Pure cell record projected from the audit snapshot for slice filtering.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct AuditCellRecord {
    /// HigherGraphen cell identifier.
    pub cell_id: String,
    /// HigherGraphen cell type (e.g. `"code.function"`, `"code.method"`).
    pub cell_type: String,
    /// Primary HigherGraphen context ID (e.g. `"context:code"`, `"context:test"`).
    pub context_id: String,
    /// Whether this cell is an unresolved placeholder.
    pub is_unresolved: bool,
    /// Whether this cell belongs to test code.
    pub is_test: bool,
    /// Repository-relative POSIX path when defined on a file/symbol cell.
    pub rel_path: Option<String>,
}

/// Pure incidence edge record projected from the audit snapshot for slice filtering.
#[derive(Clone, Debug, PartialEq)]
pub struct AuditEdgeRecord {
    /// Incidence identifier.
    pub inc_id: String,
    /// Source cell identifier.
    pub from_id: String,
    /// Target cell identifier.
    pub to_id: String,
    /// Relation type (`"calls"` or `"possible_calls"`).
    pub relation_type: String,
    /// Edge confidence in `0.0..=1.0`.
    pub confidence: f64,
}

/// Pure input snapshot for [`ScopedAuditFilter::filter_audit_slice`].
#[derive(Clone, Debug, PartialEq)]
pub struct ScopedAuditFilterInput {
    /// All candidate defined cells from the repository audit snapshot.
    pub cells: Vec<AuditCellRecord>,
    /// All candidate `calls` / `possible_calls` edges from the repository audit snapshot.
    pub edges: Vec<AuditEdgeRecord>,
    /// Repository-relative paths skipped during the most recent `--lenient` sync.
    pub skipped_files: Vec<String>,
    /// Repository-relative POSIX paths matching the active scope union.
    pub in_scope_files: BTreeSet<String>,
    /// Intersecting (`>= 1` endpoint in scope) vs closed (both endpoints in scope).
    pub mode: CycleScopeMode,
}

/// Filtered audit snapshot ready for `IncidenceConsistencyEngine` and downstream slice checks.
#[derive(Clone, Debug, PartialEq)]
pub struct ScopedAuditFilterResult {
    /// Exact set of cell IDs whose `rel_path` lies in `in_scope_files`.
    pub in_scope_cell_ids: BTreeSet<String>,
    /// Cells required for `IncidenceConsistencyEngine`: all `in_scope_cell_ids` plus
    /// (in `Intersecting` mode) any peer endpoint cell referenced by a kept edge so
    /// cross-boundary `code -> test` mismatches remain detectable.
    pub cells: Vec<AuditCellRecord>,
    /// Edges retained under `mode` (`Intersecting`: either endpoint in `in_scope_cell_ids`;
    /// `ClosedSubgraph`: both endpoints in `in_scope_cell_ids`), preserving only edges
    /// whose endpoints both exist in `input.cells`.
    pub edges: Vec<AuditEdgeRecord>,
    /// Subset of `input.skipped_files` matching the compiled `ScopePathMatcher`
    /// (matched directly against the glob matcher because skipped files are absent from
    /// `indexed_files`).
    pub skipped_files: Vec<String>,
}

/// Compiles caller-supplied `--path` / `paths` globs and matches normalized POSIX repo paths.
///
/// # Contract (`[Q2]`)
/// - **Normalization** (applied to both patterns and candidate paths):
///   - Replace `\` with `/`.
///   - Strip leading `./` (repeatedly) and leading `/`.
/// - **Pattern expansion**:
///   - Empty, whitespace-only, or patterns that normalize to empty after stripping leading
///     `./` and `/` (such as `"/"` or `"./"`) -> `Err(ScopeError::EmptyPattern)`.
///   - Trailing `/` (e.g. `crates/*-spec/`, `Sources/Dict/`) matches every file beneath that
///     directory prefix (`<pat>**`), NOT sibling prefixes like `crates/foo-spec2/...`.
///   - Pattern without trailing `/` and without glob metacharacters (`*`, `?`, `[`, `{`)
///     matches BOTH the exact path (`<pat>`) AND any descendant (`<pat>/**`), e.g.
///     `Sources/Dict` matches `Sources/Dict/Policy.swift` but NOT `Sources/Dictionary/Foo.swift`.
///   - Standard glob syntax (`*`, `**`, `?`, `[...]`, `{a,b}`) is supported:
///     - `*` and `?` match within a single path segment and MUST NOT cross `/`
///       (e.g. `globset::GlobBuilder::literal_separator(true)`).
///     - `**/` matches zero or more directory segments (`src/**/spec.ts` matches `src/spec.ts`
///       and `src/a/b/spec.ts`).
///   - Invalid glob syntax -> `Err(ScopeError::InvalidGlob { .. })`.
/// - **Zero-match policy** (`filter_paths`):
///   - If `patterns` is empty (compiled from `&[]`), returns `Err(ScopeError::EmptyPattern)` on
///     `compile` (unscoped callers bypass `ScopePathMatcher`).
///   - If the union of compiled patterns matches zero paths in `indexed_paths`, returns
///     `Err(ScopeError::NoMatchedFiles { .. })`.
///   - Matching at least one path overall succeeds even if an individual pattern in the list
///     matched zero paths.
pub trait ScopePathMatcher {
    /// Compiles a non-empty list of glob/prefix patterns into a reusable matcher.
    fn compile(patterns: &[String]) -> Result<Self, ScopeError>
    where
        Self: Sized;

    /// Returns `true` iff `rel_path` (normalized to POSIX without leading `./` or `/`)
    /// matches at least one compiled pattern.
    fn is_match(&self, rel_path: &str) -> bool;

    /// Filters `indexed_paths` to the sorted set of matching normalized paths, failing
    /// closed with [`ScopeError::NoMatchedFiles`] when the union matches zero paths.
    fn filter_paths(&self, indexed_paths: &[String]) -> Result<BTreeSet<String>, ScopeError>;
}

/// Pure scoped elementary directed cycle enumerator.
///
/// # Contract (`[Q3]`)
/// - **Preconditions**: `input.edges` may be in any order and may contain self-loops or
///   parallel edges.
/// - **Self-loops**: Edges with `edge.from == edge.to` are ignored (`[Q3]`).
/// - **Parallel edges**: Multiple edges between the same `(from, to)` pair are collapsed
///   deterministically to the lexicographically smallest `edge.id`, so each elementary
///   vertex cycle is emitted at most once.
/// - **Witness format**: Each returned [`CycleWitness`] has:
///   - `vertex_cell_ids = [v_0, v_1, ..., v_{k-1}]` (`k >= 2`, all vertices distinct,
///     start vertex NOT repeated at end), canonically rotated so `v_0` is lexicographically
///     smallest in the cycle.
///   - `edge_ids = [e_0, e_1, ..., e_{k-1}]` of length `k`, where `e_i` connects
///     `v_i -> v_{(i + 1) % k}`.
/// - **Scope modes**:
///   - `CycleScopeMode::Intersecting`: every returned cycle has `>= 1` vertex in
///     `input.in_scope_vertices`; intermediate hops may leave `in_scope_vertices`.
///   - `CycleScopeMode::ClosedSubgraph`: every vertex of every returned cycle lies in
///     `input.in_scope_vertices`.
/// - **No legacy-truncation false negatives**: Disjoint legacy SCCs or pure-legacy cycles
///   inside a shared SCC MUST NEVER consume `max_cycles` budget or hide scoped cycles.
/// - **Determinism & bounds**:
///   - `returned.len() <= input.max_cycles`.
///   - No duplicate cycles; output is invariant to the ordering of `input.edges`.
///   - When all scoped cycles fit within `input.max_cycles`, output is sorted lexicographically
///     by `vertex_cell_ids`.
pub trait ScopedCycleEngine {
    /// Enumerates up to `input.max_cycles` elementary directed cycles matching `input.mode`.
    fn find_scoped_cycles(&self, input: &ScopedCycleInput) -> Vec<CycleWitness>;
}

/// Pure scoped crate-layer order violation calculator.
///
/// # Contract (`[Q4]` Option A1)
/// - Considers only cross-crate evidences (`from_crate != to_crate`) whose crate IDs are
///   non-empty (canonical `"crate:<group>"`).
/// - Retains an evidence iff:
///   - `CycleScopeMode::Intersecting`: normalized `from_file` OR `to_file` is in `in_scope_files`.
///   - `CycleScopeMode::ClosedSubgraph`: BOTH normalized `from_file` AND `to_file` are in `in_scope_files`.
/// - Deduplicates retained `(from_crate, to_crate)` pairs into lexicographically sorted
///   `scoped_crate_edges`.
/// - Evaluates `violation_count` using `higher_graphen_structure::space::FiniteOrderRelationSet`
///   over `scoped_crate_edges` (0 when `scoped_crate_edges` is empty), guaranteeing exact parity
///   with repo-wide `audit` when `in_scope_files` covers all files.
pub trait ScopedLayerOrderEngine {
    /// Computes scoped cross-crate dependency edges and their `FiniteOrderRelationSet`
    /// layer-order violation count.
    fn compute_scoped_layer_violations(
        &self,
        input: &ScopedLayerOrderInput,
    ) -> ScopedLayerOrderResult;
}

/// Pure audit snapshot slice filter.
///
/// # Contract (`[Q5]`)
/// - Identifies `in_scope_cell_ids`: all cells in `input.cells` whose `rel_path` (normalized)
///   belongs to `input.in_scope_files`.
/// - Retains edges in `input.edges` whose endpoints both exist in `input.cells` and satisfy:
///   - `CycleScopeMode::Intersecting`: `from_id ∈ in_scope_cell_ids || to_id ∈ in_scope_cell_ids`.
///   - `CycleScopeMode::ClosedSubgraph`: `from_id ∈ in_scope_cell_ids && to_id ∈ in_scope_cell_ids`.
/// - Sorts retained edges lexicographically by `inc_id` (deduplicated by `inc_id`).
/// - Retains `cells`: every cell in `in_scope_cell_ids` plus every peer cell referenced by a
///   retained edge, preserving deterministic `cell_id` ordering without duplicates.
/// - Filters `skipped_files` using `matcher.is_match(path)` (sorted, deduplicated).
pub trait ScopedAuditFilter {
    /// Filters an audit snapshot down to the active path scope.
    fn filter_audit_slice<M: ScopePathMatcher>(
        &self,
        matcher: &M,
        input: &ScopedAuditFilterInput,
    ) -> ScopedAuditFilterResult;
}

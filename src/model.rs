//! Domain data model for extracted code symbols, relations, and sync reports.

use higher_graphen_reasoning::completion::CompletionCandidate;
use higher_graphen_reasoning::obstruction::Obstruction;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Category of an extracted code symbol.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    /// Source file node.
    File,
    /// Module declaration.
    Module,
    /// Free function or associated method.
    Function,
    /// Method inside an `impl` or `trait` block.
    Method,
    /// Struct definition.
    Struct,
    /// Class definition.
    Class,
    /// Interface or protocol definition.
    Interface,
    /// Enum definition.
    Enum,
    /// Trait definition.
    Trait,
    /// Type alias.
    TypeAlias,
    /// Constant item.
    Const,
    /// Documentation or specification section (e.g. Markdown heading).
    SpecSection,
    /// Specification or DSL declaration item (e.g. `.xry`, `.fsl`).
    SpecItem,
}

impl SymbolKind {
    /// Returns true when this symbol belongs to documentation or specification artifacts.
    #[must_use]
    pub fn is_spec(self) -> bool {
        matches!(self, Self::SpecSection | Self::SpecItem)
    }

    /// Stable HigherGraphen `cell_type` string for this symbol kind.
    #[must_use]
    pub fn cell_type(self) -> &'static str {
        match self {
            Self::File => "code.file",
            Self::Module => "code.module",
            Self::Function => "code.function",
            Self::Method => "code.method",
            Self::Struct => "code.struct",
            Self::Class => "code.class",
            Self::Interface => "code.interface",
            Self::Enum => "code.enum",
            Self::Trait => "code.trait",
            Self::TypeAlias => "code.type_alias",
            Self::Const => "code.const",
            Self::SpecSection => "code.spec_section",
            Self::SpecItem => "code.spec_item",
        }
    }

    /// Stable string label for display and SQLite storage.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Module => "module",
            Self::Function => "function",
            Self::Method => "method",
            Self::Struct => "struct",
            Self::Class => "class",
            Self::Interface => "interface",
            Self::Enum => "enum",
            Self::Trait => "trait",
            Self::TypeAlias => "type_alias",
            Self::Const => "const",
            Self::SpecSection => "spec_section",
            Self::SpecItem => "spec_item",
        }
    }
}

/// Verbatim symbol metadata and source snippet persisted alongside the graph.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SymbolPayload {
    /// Corresponding HigherGraphen `Cell` identifier.
    pub id: String,
    /// Repository-relative file path.
    pub rel_path: String,
    /// Analyzer language identifier (for example `"rust"`).
    pub language: String,
    /// Symbol kind string.
    pub kind: String,
    /// Unqualified symbol name.
    pub name: String,
    /// Qualified symbol name within its file/container.
    pub qualified_name: String,
    /// 1-based starting line number.
    pub start_line: usize,
    /// 1-based ending line number.
    pub end_line: usize,
    /// Compact signature line.
    pub signature: String,
    /// Verbatim source snippet.
    pub snippet: String,
    /// Whether this symbol lives in a test file, `#[cfg(test)]` module, or `#[test]` fn.
    #[serde(default)]
    pub is_test: bool,
}

/// One symbol extracted by a [`crate::analyzer::LanguageAnalyzer`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtractedSymbol {
    /// Deterministic cell identifier for this symbol.
    pub id: String,
    /// Symbol category.
    pub kind: SymbolKind,
    /// Unqualified name.
    pub name: String,
    /// File-local qualified name.
    pub qualified_name: String,
    /// 1-based start line.
    pub start_line: usize,
    /// 1-based end line.
    pub end_line: usize,
    /// Compact signature line.
    pub signature: String,
    /// Verbatim source text.
    pub snippet: String,
    /// Whether this symbol belongs to test code.
    pub is_test: bool,
    /// Conditional compilation / higher-order context IDs (e.g. `context:cfg:feature:foo`).
    pub cfg_contexts: Vec<String>,
}

/// Target of an extracted relation edge.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RelationTarget {
    /// Known cell ID extracted within the same file.
    LocalCell(String),
    /// Symbolic reference name and call-site hints to resolve across the repository.
    SymbolRef(SymbolRefTarget),
}

/// Symbolic reference target enriched with lightweight receiver/owner hints.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SymbolRefTarget {
    /// Normalized target symbol name or path.
    pub name: String,
    /// True for `self.method(...)` or `Self::assoc(...)` calls.
    pub is_self_call: bool,
    /// True for method-call syntax (`recv.method(...)`).
    pub is_method_call: bool,
    /// Inferred receiver type name (for example `InMemorySpaceStore`).
    pub receiver_type_hint: Option<String>,
    /// Enclosing `impl` type name when inside an `impl` block.
    pub owner_type: Option<String>,
}

impl SymbolRefTarget {
    /// Creates a plain symbolic reference without receiver or owner hints.
    #[must_use]
    pub fn plain(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            is_self_call: false,
            is_method_call: false,
            receiver_type_hint: None,
            owner_type: None,
        }
    }
}

/// One relation extracted from a source file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtractedRelation {
    /// Source cell identifier (defined in the same file).
    pub from_id: String,
    /// Relation type (`"contains"`, `"calls"`, `"imports"`, `"implements"`).
    pub relation_type: String,
    /// Local or cross-file symbolic target.
    pub target: RelationTarget,
}

/// Full extraction output for a single source file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtractedFile {
    /// Repository-relative POSIX path.
    pub rel_path: String,
    /// Analyzer language identifier.
    pub language: String,
    /// Extracted symbols (including the `code.file` root symbol).
    pub symbols: Vec<ExtractedSymbol>,
    /// Extracted intra-file and cross-file relations.
    pub relations: Vec<ExtractedRelation>,
    /// File-local import alias map (`local_name -> canonical :: path`).
    pub import_aliases: BTreeMap<String, String>,
}

/// Non-fatal parse failure recorded when syncing in `--lenient` mode.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ParseWarning {
    /// Repository-relative path of the skipped file.
    pub rel_path: String,
    /// Parser error summary.
    pub reason: String,
}

/// Deterministic summary returned by `index` and `sync`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct SyncReport {
    /// Number of newly added files parsed and indexed.
    pub files_added: usize,
    /// Number of modified files re-parsed and updated.
    pub files_modified: usize,
    /// Number of deleted files removed from the index.
    pub files_deleted: usize,
    /// Number of unchanged files skipped.
    pub files_unchanged: usize,
    /// Number of files skipped due to parse errors in lenient mode.
    #[serde(default)]
    pub files_skipped: usize,
    /// Whether this sync initialized the DB by seeding from the main git worktree.
    #[serde(default)]
    pub seeded_from_main: bool,
    /// Whether this sync performed a full rebuild due to an extractor version upgrade.
    #[serde(default)]
    pub reindexed: bool,
    /// Non-fatal parse warnings collected in lenient mode.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parse_warnings: Vec<ParseWarning>,
    /// Number of cells newly added to the graph.
    pub cells_added: usize,
    /// Number of existing cells updated in the graph.
    pub cells_updated: usize,
    /// Number of cells removed from the graph.
    pub cells_removed: usize,
    /// Number of incidences newly added to the graph.
    pub incidences_added: usize,
    /// Number of existing incidences updated in the graph.
    pub incidences_updated: usize,
    /// Number of incidences removed from the graph.
    pub incidences_removed: usize,
    /// Number of unresolved placeholder cells remaining in the graph.
    pub unresolved_cells: usize,
}

/// High-level repository graph statistics.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GraphStats {
    /// Number of indexed source files.
    pub files: usize,
    /// Number of defined symbol cells (including file cells).
    pub defined_cells: usize,
    /// Number of unresolved placeholder cells.
    pub unresolved_cells: usize,
    /// Number of incidences in the space.
    pub incidences: usize,
    /// Number of stored payload rows in SQLite.
    pub payloads: usize,
}

/// Metadata entry returned by `search`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SearchHit {
    /// HigherGraphen cell identifier.
    pub id: String,
    /// Symbol kind (or `"unresolved"`).
    pub kind: String,
    /// Display label / qualified name.
    pub label: String,
    /// Repository-relative file path when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
    /// 1-based start line when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    /// 1-based end line when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
}

/// Neighbor relation returned by `context`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RelationEdge {
    /// Incidence identifier.
    pub incidence_id: String,
    /// Relation type.
    pub relation_type: String,
    /// Counterpart cell identifier.
    pub peer_id: String,
    /// Counterpart label.
    pub peer_label: String,
    /// Counterpart repository-relative path when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_path: Option<String>,
    /// Counterpart 1-based starting line when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_line: Option<usize>,
    /// Whether the counterpart is an unresolved placeholder cell.
    pub peer_unresolved: bool,
    /// Whether the counterpart belongs to test code.
    #[serde(default)]
    pub peer_is_test: bool,
}

/// Verbatim source snippet and neighboring relations returned by `context`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SymbolContext {
    /// Cell identifier.
    pub id: String,
    /// HigherGraphen cell type.
    pub cell_type: String,
    /// Symbol payload when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<SymbolPayload>,
    /// Incoming relations targeting this cell.
    pub incoming: Vec<RelationEdge>,
    /// Outgoing relations originating from this cell.
    pub outgoing: Vec<RelationEdge>,
    /// Number of unresolved neighbor edges omitted from this view.
    pub unresolved_omitted: usize,
    /// Number of test caller edges omitted from this view.
    #[serde(default)]
    pub tests_omitted: usize,
}

/// One node along a shortest path returned by `path`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PathStepNode {
    /// HigherGraphen cell identifier.
    pub id: String,
    /// Display label.
    pub label: String,
    /// Repository-relative file path when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
    /// 1-based starting line when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
}

/// Combined snippet, direct neighbors, and multi-hop callers returned by `brief`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SymbolBrief {
    /// Direct symbol context (snippet + immediate relations).
    pub context: SymbolContext,
    /// Multi-hop reverse callers beyond depth 0.
    pub callers: Vec<HopNode>,
}

/// One node discovered during an N-hop `callers` or `callees` traversal.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HopNode {
    /// HigherGraphen cell identifier.
    pub id: String,
    /// Symbol kind (or `"unresolved"`).
    pub kind: String,
    /// Display label / qualified name.
    pub label: String,
    /// Repository-relative file path when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
    /// 1-based starting line when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    /// 1-based ending line when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    /// Shortest hop distance from the queried root symbol.
    pub depth: usize,
    /// Relation type traversed to reach this node.
    pub via_relation: String,
    /// Whether this node is an unresolved placeholder cell.
    pub unresolved: bool,
}

/// Shortest path witness returned by `path`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CallPathResult {
    /// Whether a path was found.
    pub reachable: bool,
    /// Ordered cell identifiers along the shortest path.
    pub cell_ids: Vec<String>,
    /// Enriched node metadata along the shortest path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<PathStepNode>,
    /// Ordered incidence identifiers along the shortest path.
    pub incidence_ids: Vec<String>,
    /// Optional 1-line min-cut / articulation summary computed when reachable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bottleneck_summary: Option<String>,
}

/// Cycle witness returned by `cycles`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CycleWitness {
    /// Ordered vertex cell identifiers forming the cycle.
    pub vertex_cell_ids: Vec<String>,
    /// Ordered incidence identifiers forming the cycle.
    pub edge_ids: Vec<String>,
}

/// Non-definite caller candidate (ambiguous call, function reference, or trait dispatch).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CandidateCaller {
    /// HigherGraphen cell identifier.
    pub id: String,
    /// Display label.
    pub label: String,
    /// Repository-relative file path when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
    /// 1-based start line when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    /// Relation kind (`"possible_calls"`, `"references"`, `"implements_method"`).
    pub relation_type: String,
    /// Confidence percentage (0..=100).
    pub confidence_pct: u8,
    /// Whether this candidate lives in test code.
    pub is_test: bool,
}

/// Link between a code symbol and a specification/documentation item.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SpecLink {
    /// HigherGraphen cell identifier of the spec/doc item.
    pub id: String,
    /// Symbol kind (`"spec_section"`, `"spec_item"`, `"file"`).
    pub kind: String,
    /// Heading or declaration label.
    pub label: String,
    /// Repository-relative file path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
    /// 1-based start line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    /// Relation type (`"corresponds_to"`).
    pub relation_type: String,
}

/// Guaranteed impact report powered by HigherGraphen obstructions and completions.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ImpactReport {
    /// Resolved target cell identifier.
    pub target_id: String,
    /// Target symbol label.
    pub target_label: String,
    /// Target repository-relative path when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
    /// Target 1-based start line when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_line: Option<usize>,
    /// `"closed"` when zero blocking obstructions remain, otherwise `"open_with_obstructions"`.
    pub coverage_status: String,
    /// Definite reverse production callers.
    pub definite_prod_callers: Vec<HopNode>,
    /// Definite reverse test callers (always included in impact reports).
    pub definite_test_callers: Vec<HopNode>,
    /// Top dominator callers computed via `analyze_subgraph_in` when summarizing hub symbols.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dominator_summary: Vec<HopNode>,
    /// Top boundary/frontier callers computed via `analyze_subgraph_in` when summarizing hub symbols.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boundary_summary: Vec<HopNode>,
    /// Number of definite callers omitted when summarizing or truncating high-fanin hub symbols.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub truncated_callers: usize,
    /// Total definite production callers before summarization/truncation (set when summarized).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub total_prod_callers: usize,
    /// Total definite test callers before summarization/truncation (set when summarized).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub total_test_callers: usize,
    /// Non-definite caller candidates (`possible_calls`, `references`, trait dispatch).
    pub candidate_callers: Vec<CandidateCaller>,
    /// Linked specification and documentation items (`context:spec`).
    pub spec_references: Vec<SpecLink>,
    /// Structured HigherGraphen obstructions explaining every remaining gap.
    pub obstructions: Vec<Obstruction>,
    /// Reviewable HigherGraphen completion candidates derived from obstructions.
    pub completion_candidates: Vec<CompletionCandidate>,
    /// Multi-hop callers reachable only via non-definite edges (abstract interpretation may-minus-must).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub propagated_possible_callers: Vec<HopNode>,
    /// Abstract-interpretation soundness status (`"sound"` or `"unknown"`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub soundness_status: String,
    /// Precision-loss regions reported by abstract interpretation or incomplete indexing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loss_regions: Vec<String>,
    /// Top value-of-information (VOI) observation targets to check next.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recommended_observations: Vec<RecommendedObservation>,
    /// Optional minimal test plan selected via weighted set cover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimal_test_plan: Option<MinimalTestPlan>,
    /// Compact closure/soundness certificate listing exact indirect dispatch sites.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soundness_certificate: Option<SoundnessCertificate>,
    /// E-Graph behavioral equivalence class members (trait methods & thin wrappers).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub behavioral_equiv_members: Vec<String>,
    /// Downstream callers found in linked repositories via federated `Morphism`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub federated_callers: Vec<FederatedCaller>,
}

/// Caller discovered across a linked repository index via a HigherGraphen `Morphism`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FederatedCaller {
    /// Linked repository display name.
    pub repo_name: String,
    /// Calling symbol label.
    pub label: String,
    /// Repository-relative file path inside the linked repository.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
    /// 1-based starting line inside the linked repository.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    /// Observed cross-repo relation tag (e.g. `"federated_ref:apply_patch"`).
    pub relation_type: String,
}

/// Compact closure certificate enumerating indirect dispatch sites so agents skip full file reads.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SoundnessCertificate {
    /// Direct static call-graph closure status (`"closed"` or `"open"`).
    pub direct_status: String,
    /// Total indirect/trait/FromStr/closure sites touching this target.
    pub indirect_site_count: usize,
    /// Compact `file:line | snippet` entries for top indirect sites.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub indirect_sites: Vec<String>,
}

/// One prioritized symbol entry returned by `overview` / `codegraph_overview`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct OverviewEntry {
    /// Zero-based priority rank within the budgeted projection.
    pub priority_rank: usize,
    /// HigherGraphen cell identifier.
    pub id: String,
    /// Symbol kind (or `"unresolved"`).
    pub kind: String,
    /// Display label / qualified name.
    pub label: String,
    /// Repository-relative file path when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
    /// 1-based starting line when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    /// 1-based ending line when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    /// Compact signature line when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// True when this symbol was supplied as a seed.
    pub is_seed: bool,
    /// True when this symbol sits on the scope or depth boundary.
    pub is_boundary: bool,
    /// Connectivity score combining selected incidences and structural boundary links.
    pub connectivity: usize,
    /// BFS depth from seed when seed-scoped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depth: Option<usize>,
    /// Whether this entry is an unresolved placeholder cell.
    pub unresolved: bool,
    /// Structural cell dimension (`0` = symbol, `1` = file, `2` = crate/group).
    #[serde(default)]
    pub dimension: u32,
}

/// Explicit projection loss accounting surfaced by `overview` / `codegraph_overview`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct OverviewLossMetrics {
    /// Number of cells included in the budgeted view.
    pub included: usize,
    /// Total eligible cells in the scoped universe before budgeting.
    pub total: usize,
    /// Fraction of scoped cells retained (`included / total`, or `1.0` when empty).
    pub coverage_ratio: f64,
    /// Number of scoped cells omitted under `budget`.
    pub omitted_count: usize,
    /// True when at least one scoped cell was omitted.
    pub truncated: bool,
    /// Explicit HigherGraphen information-loss descriptions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub information_loss: Vec<String>,
}

/// Budgeted hierarchical overview report powered by `higher-graphen-projection`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct OverviewReport {
    /// HigherGraphen space identifier.
    pub space_id: String,
    /// Optional resolved seed symbol cell ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed_id: Option<String>,
    /// Optional seed symbol label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed_label: Option<String>,
    /// Depth limit used when seed-scoped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depth: Option<usize>,
    /// Requested item budget.
    pub budget: usize,
    /// Hierarchy zoom level (`"symbols"`, `"files"`, `"crates"`, or `"auto"`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub level: String,
    /// Prioritized symbol entries within `budget`.
    pub entries: Vec<OverviewEntry>,
    /// Explicit projection loss metrics from `project_budgeted_in`.
    pub loss_metrics: OverviewLossMetrics,
}

/// Enriched persistent accepted resolution record stored in `hg_accepted_resolutions`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ResolutionRecord {
    /// Stable resolution key within `space:codegraphen`.
    pub resolution_key: String,
    /// Caller cell identifier.
    pub from_cell_id: String,
    /// Caller display label.
    pub from_label: String,
    /// Caller repository-relative path when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_path: Option<String>,
    /// Caller 1-based line when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_line: Option<usize>,
    /// Resolved callee cell identifier.
    pub target_cell_id: String,
    /// Resolved callee display label.
    pub target_label: String,
    /// Resolved callee repository-relative path when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
    /// Resolved callee 1-based line when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_line: Option<usize>,
    /// Resolved relation type (for example `"calls"`).
    pub relation_type: String,
    /// Confidence score (`0.0..=1.0`).
    pub confidence: f64,
    /// Review status string (for example `"accepted"`).
    pub review_status: String,
    /// Optional human/workflow notes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// RFC-3339 UTC timestamp of the last update.
    pub updated_at: String,
}

/// Result returned when accepting or removing a persistent resolution.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ResolutionMutationResult {
    /// Action performed (`"accepted"` or `"removed"`).
    pub action: String,
    /// Stable resolution key.
    pub resolution_key: String,
    /// Whether an existing entry was removed (for `"removed"`) or upserted (for `"accepted"`).
    pub changed: bool,
    /// Number of matching `possible_calls` edges cleared on acceptance.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cleared_possible_edges: usize,
    /// Enriched resolution record when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<ResolutionRecord>,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// Reachability or ordering verification report powered by HigherGraphen `ModelChecker`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct VerifyReport {
    /// Verification mode (`"always_before"` or `"forbidden"`).
    pub mode: String,
    /// Outcome (`"satisfied"`, `"violated"`, `"safe"`, `"unsafe"`, or `"unknown"`).
    pub status: String,
    /// Entry symbol cell ID.
    pub from_id: String,
    /// Checked target / sink cell IDs.
    pub checked_target_ids: Vec<String>,
    /// Required guard cell IDs (`always_before` mode).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guard_ids: Vec<String>,
    /// Witness / counterexample path nodes when present.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub witness_nodes: Vec<PathStepNode>,
    /// Number of graph states explored by the model checker.
    pub explored_states: usize,
    /// Number of graph edges explored by the model checker.
    pub explored_edges: usize,
    /// Concise summary message.
    pub message: String,
}

/// Repository-wide structural audit powered by HigherGraphen `IncidenceConsistencyEngine`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AuditReport {
    /// HigherGraphen space ID.
    pub space_id: String,
    /// Number of defined cells checked.
    pub checked_cells: usize,
    /// Number of incidences checked.
    pub checked_incidences: usize,
    /// Structured HigherGraphen obstructions.
    pub obstructions: Vec<Obstruction>,
    /// Reviewable completion candidates derived from obstructions.
    pub completion_candidates: Vec<CompletionCandidate>,
    /// Counts of files whose extensions are not currently indexed.
    pub unindexed_extensions: BTreeMap<String, usize>,
    /// Files skipped during the last `--lenient` sync.
    pub skipped_files: Vec<String>,
    /// Count of `possible_calls` edges representing unresolved ambiguity.
    pub ambiguous_call_edges: usize,
    /// Violations from `.codegraphen.toml` `[[invariants]]` rules.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invariant_violations: Vec<InvariantViolation>,
    /// Structural spec/code/test correspondence findings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spec_correspondences: Vec<CorrespondenceFinding>,
    /// Mathematical health summary (Hodge, FCA, Sheaf H^1, Pullback, order monotonicity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub math_summary: Option<AuditMathSummary>,
}

/// Top value-of-information observation recommended to resolve uncertainty fastest.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RecommendedObservation {
    /// Candidate caller cell identifier.
    pub cell_id: String,
    /// Display label.
    pub label: String,
    /// Repository-relative path when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
    /// 1-based start line when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    /// Relation category (`possible_calls`, `references`, `trait_dispatch`, `unresolved_call:...`).
    pub relation_type: String,
    /// Expected entropy reduction from verifying this call site.
    pub expected_information_gain: f64,
    /// Net value after subtracting normalized reading cost.
    pub net_value: f64,
    /// Estimated downstream caller fan-in unlocked by resolving this site.
    pub downstream_impact: usize,
    /// Short explanation.
    pub reason: String,
    /// Compact 1-line source snippet at the call site loaded lazily from disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_snippet: Option<String>,
}

/// One selected test returned by weighted set-cover minimization.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SelectedTest {
    /// Test cell identifier.
    pub id: String,
    /// Display label.
    pub label: String,
    /// Repository-relative file path when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
    /// 1-based start line when defined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    /// Target symbol labels covered by this test.
    pub covers_labels: Vec<String>,
    /// Shortest hop depth from this test to any covered target.
    pub min_depth: usize,
    /// True when this test (or its dedicated test file) was modified/added in the same git diff.
    #[serde(default)]
    pub co_changed: bool,
}

/// Minimal test set covering changed/target symbols via HigherGraphen weighted set cover.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MinimalTestPlan {
    /// Greedily selected tests in priority order.
    pub selected_tests: Vec<SelectedTest>,
    /// Total distinct test callers reachable before minimization.
    pub total_reachable_tests: usize,
    /// Universe labels covered by `selected_tests`.
    pub covered_targets: Vec<String>,
    /// Universe labels left uncovered by any indexed test.
    pub uncovered_targets: Vec<String>,
    /// Total weight covered by `selected_tests`.
    pub covered_weight: u32,
    /// Total universe weight.
    pub total_weight: u32,
    /// Count of directly changed/target production symbols covered by `selected_tests`.
    #[serde(default)]
    pub direct_targets_covered: usize,
    /// Total directly changed/target production symbols in the universe.
    #[serde(default)]
    pub direct_targets_total: usize,
    /// Maximum reverse call-graph depth actually searched to build this plan.
    #[serde(default)]
    pub searched_depth: usize,
    /// True when uncovered targets triggered automatic deepening past the initial depth.
    #[serde(default)]
    pub auto_deepened: bool,
    /// Runnable `cargo test` commands covering the selected minimal tests.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggested_test_commands: Vec<String>,
}

/// Architecture invariant violation from `.codegraphen.toml` `[[invariants]]`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct InvariantViolation {
    /// Rule identifier.
    pub rule_id: String,
    /// Rule kind (`"forbidden"`, `"always_before"`, `"acyclic"`).
    pub kind: String,
    /// Severity string.
    pub severity: String,
    /// Human-readable summary.
    pub message: String,
    /// Counterexample / witness path nodes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub witness_nodes: Vec<PathStepNode>,
}

/// Structural correspondence / drift finding between code, spec, and tests.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CorrespondenceFinding {
    /// Correspondence candidate identifier.
    pub id: String,
    /// Polarity (`"supporting"`, `"diverging"`, etc.).
    pub polarity: String,
    /// Confidence score (`0.0..=1.0`).
    pub confidence: f64,
    /// Participating labels.
    pub participants: Vec<String>,
    /// Summary of overlap/difference witnesses.
    pub summary: String,
    /// Difference/drift messages when any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub differences: Vec<String>,
}

/// Unified change-set impact report integrating all five HigherGraphen engines.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct DiffImpactReport {
    /// Seed target symbols analyzed.
    pub targets: Vec<HopNode>,
    /// Source of targets (`"explicit"` or `"git_diff"`).
    pub source: String,
    /// Definite production callers across all targets (deduplicated).
    pub prod_callers: Vec<HopNode>,
    /// Structural articulation points in the combined incoming subgraph.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub articulation_points: Vec<HopNode>,
    /// Count of bridge edges in the combined incoming subgraph.
    pub bridge_count: usize,
    /// Minimal test plan covering changed targets and direct prod callers.
    pub minimal_test_plan: MinimalTestPlan,
    /// Direct non-definite caller candidates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_callers: Vec<CandidateCaller>,
    /// Multi-hop possible-only callers from abstract interpretation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub propagated_possible_callers: Vec<HopNode>,
    /// Soundness status (`"sound"` or `"unknown"`).
    pub soundness_status: String,
    /// Precision-loss regions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loss_regions: Vec<String>,
    /// Top VOI observation targets to inspect next.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recommended_observations: Vec<RecommendedObservation>,
    /// Architecture invariant violations affecting the diff.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invariant_violations: Vec<InvariantViolation>,
    /// Structural spec/code/test correspondence findings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spec_correspondences: Vec<CorrespondenceFinding>,
    /// Compact why-provenance chains explaining top impacted production callers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub why_chains: Vec<WhyChain>,
    /// Pareto / submodular test-selection tradeoff note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pareto_note: Option<String>,
    /// Optional persistence homology drift summary (`--topology`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology_drift: Option<TopologyDriftSummary>,
    /// Compact inline contract delta lines (signatures, structs, DDL) extracted from git diff.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contract_deltas: Vec<String>,
    /// Per-file structural symbol delta summaries (`+added ~sig ~body -removed`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_summaries: Vec<String>,
    /// Changed crates and 1-hop reverse workspace dependents.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub impacted_crates: Vec<String>,
    /// Downstream callers found in linked repositories via federated `Morphism`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub federated_callers: Vec<FederatedCaller>,
    /// Concise commit subject/body summary when analyzing `--commit <SHA>` or `A..B`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_summary: Option<String>,
    /// Verification/boundary obstructions affecting changed targets (stale xiryu evidence, violations, unmodeled boundaries).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub obstructions: Vec<Obstruction>,
    /// Reviewable (`Unreviewed`) completion candidates derived from `obstructions`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub completion_candidates: Vec<CompletionCandidate>,
}

/// Two-endpoint bounded min-cut & bottleneck report powered by `analyze_subgraph_in`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CutReport {
    /// Source symbol.
    pub from: HopNode,
    /// Target symbol.
    pub to: HopNode,
    /// Whether `to` is reachable from `from` along `calls`.
    pub reachable: bool,
    /// Minimum vertex-cut sets separating `from` from `to` (up to size 3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub min_cut_sets: Vec<Vec<HopNode>>,
    /// Articulation points inside the bounded forward subgraph.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub articulation_points: Vec<HopNode>,
    /// Count of bridge edges in the bounded forward subgraph.
    pub bridge_count: usize,
    /// Number of cells inspected in the bounded subgraph.
    pub subgraph_cells: usize,
    /// True when this symbol belongs to a test file, `#[cfg(test)]` module, or `#[test]` fn.
    #[serde(default)]
    pub truncated: bool,
    /// Optional closure/soundness certificate listing indirect sites touching the cone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soundness_certificate: Option<SoundnessCertificate>,
    /// Compressed `s-t` DAG chains collapsing degree-2 pass-through nodes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub condensed_dag: Vec<String>,
    /// Summary of indirect edges touching the `s-t` cone even when `include_indirect = false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indirect_cone_summary: Option<String>,
    /// 1-line definition snippets for unique vertices in `min_cut_sets`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub min_cut_snippets: Vec<String>,
    /// Direct `calls` callers of `to` lying inside the `s-t` cone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct_to_callers_in_cone: Vec<String>,
}

/// Compact why-provenance witness chain explaining why a caller is impacted.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WhyChain {
    /// Target symbol label being explained.
    pub target_label: String,
    /// Minimal ordered incidence/symbol witness labels (`a -> b -> c`).
    pub path_labels: Vec<String>,
}

/// Structural homology persistence drift summary between base and current graph.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TopologyDriftSummary {
    /// Base git ref compared against (if supplied).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    /// Number of 0-cells / 1-cells / 2-cells in the current complex.
    pub cell_counts: [usize; 3],
    /// Betti numbers `[b0, b1, b2]` over `Z_2`.
    pub betti: [usize; 3],
    /// Euler characteristic.
    pub euler_characteristic: i64,
    /// Bottleneck persistence distance against base (`0.0` if no base).
    pub bottleneck_distance: f64,
    /// Wasserstein-1 persistence distance against base (`0.0` if no base).
    pub wasserstein_distance: f64,
    /// Human-readable drift note.
    pub summary: String,
}

/// Compact mathematical health summary emitted inside `audit`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AuditMathSummary {
    /// Hodge gradient flow ratio (`0.0..=1.0`, acyclic layered share).
    pub hodge_gradient_ratio: f64,
    /// Hodge curl flow ratio (`0.0..=1.0`, local cycle share).
    pub hodge_curl_ratio: f64,
    /// Top curl edge labels when curl > 0.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub top_curl_edges: Vec<String>,
    /// FCA duplicate-responsibility or redundant-test equivalence groups.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fca_clusters: Vec<String>,
    /// Cellular sheaf `H^1` inconsistency dimension.
    pub sheaf_h1_dimension: usize,
    /// Spec <-> Code pullback matched count when `context:spec` exists.
    pub spec_pullback_matched: usize,
    /// Order monotonicity violations across crate layers.
    pub layer_order_violations: usize,
    /// Persisted evidence record count.
    pub evidence_count: usize,
}

/// MDL graph summarization report backing `overview --mode mdl` and `topology mdl`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct MdlOverviewReport {
    /// Total cells summarized.
    pub cell_count: usize,
    /// Resulting supernodes (members + internal edges).
    pub supernodes: Vec<(String, Vec<String>, usize)>,
    /// Dense super-edges `(from, to, density_bps)`.
    pub super_edges: Vec<(String, String, u32)>,
    /// Positive exception edge count.
    pub positive_corrections: usize,
    /// Negative exception edge count.
    pub negative_corrections: usize,
    /// Bits before summarization.
    pub bits_before: f64,
    /// Bits after summarization.
    pub bits_after: f64,
    /// Compression ratio (`bits_after / bits_before`).
    pub compression_ratio: f64,
    /// True when corrections reconstruct the bounded subgraph exactly.
    pub exact_reconstruction: bool,
    /// True when bounded caps truncated expansion.
    pub truncated: bool,
}

/// Result of `codegraphen scenario` (`what-if` DPO check or `conflicts` critical pairs).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ScenarioReport {
    /// Mode (`"what_if"` or `"conflicts"`).
    pub mode: String,
    /// True when safe / conflict-free.
    pub safe: bool,
    /// Concise summary line.
    pub summary: String,
    /// Dangling edge / conflict witnesses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<String>,
    /// Affected caller labels (for `what_if`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub affected_callers: Vec<String>,
}

/// Result of `codegraphen topology` across 7 mathematical modes.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TopologyReport {
    /// Analysis mode (`homology`, `hodge`, `sheaf`, `fca`, `mdl`, `slice`, `zset`).
    pub analysis: String,
    /// Concise headline summary.
    pub summary: String,
    /// Structured lines for compact text rendering.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<String>,
    /// True if bounded limits truncated the computation.
    pub truncated: bool,
}

/// One persisted evidence record ingested from LCOV, SCIP/LSP JSON, or witness JSON.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct EvidenceRecord {
    /// Stable evidence identifier.
    pub evidence_id: String,
    /// Kind (`"lcov"`, `"scip"`, `"lsp_call"`, `"witness"`).
    pub kind: String,
    /// Primary subject cell ID.
    pub subject_cell_id: String,
    /// Optional target cell ID for edge evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_cell_id: Option<String>,
    /// Evidence confidence (`0.0..=1.0`).
    pub confidence: f64,
    /// Origin URI / file path.
    pub source_uri: String,
    /// Compact witness payload JSON.
    pub witness_json: String,
    /// Unix epoch seconds when recorded.
    pub recorded_at: i64,
}

/// Summary returned by `codegraphen evidence`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct EvidenceSummaryReport {
    /// Action (`"ingest"` or `"summary"`).
    pub action: String,
    /// Count of records ingested or currently stored.
    pub record_count: usize,
    /// Count of distinct covered symbols.
    pub distinct_symbols: usize,
    /// Breakdown by evidence kind.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_kind: BTreeMap<String, usize>,
    /// Top causal/evidence hotspot lines.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hotspots: Vec<String>,
    /// Count of verified SCIP edges promoted into primary `hg_incidences`.
    #[serde(default)]
    pub promoted_edges: usize,
    /// Count of ambiguous `possible_calls` edges cleared by SCIP promotion.
    #[serde(default)]
    pub cleared_possible_edges: usize,
}

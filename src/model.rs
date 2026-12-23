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
    /// Non-definite caller candidates (`possible_calls`, `references`, trait dispatch).
    pub candidate_callers: Vec<CandidateCaller>,
    /// Linked specification and documentation items (`context:spec`).
    pub spec_references: Vec<SpecLink>,
    /// Structured HigherGraphen obstructions explaining every remaining gap.
    pub obstructions: Vec<Obstruction>,
    /// Reviewable HigherGraphen completion candidates derived from obstructions.
    pub completion_candidates: Vec<CompletionCandidate>,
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
}

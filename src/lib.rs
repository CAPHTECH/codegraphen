//! Incremental multi-language code graph indexer, query engine, and MCP server
//! built on HigherGraphen.

pub mod analyzer;
pub mod assurance;
pub mod boundary;
pub(crate) mod boundary_sql;
pub mod config;
pub mod dynamic_evidence;
pub(crate) mod dynamic_parse;
pub mod error;
pub mod federation;
pub(crate) mod federation_discover;
pub(crate) mod federation_manifest;
pub mod format;
pub mod hg_advanced;
pub mod hg_curvature;
pub(crate) mod hg_cut;
pub(crate) mod hg_cut_invariants;
pub(crate) mod hg_diff_git;
pub(crate) mod hg_diff_impact;
pub(crate) mod hg_dual_cycles;
pub(crate) mod hg_dual_graph;
pub mod hg_math_cmd;
pub(crate) mod hg_math_evidence;
pub(crate) mod hg_math_extract;
pub(crate) mod hg_min_tests;
pub mod hg_tropical;
pub mod hook;
pub mod lsp;
pub(crate) mod lsp_util;
pub mod mcp;
pub(crate) mod mcp_schema;
pub mod model;
pub mod model_evidence;
pub mod query;
pub(crate) mod query_scoped;
pub mod reasoning;
pub(crate) mod reasoning_scoped;
pub mod scip;
pub mod scope_conformance;
pub(crate) mod scope_conformance_audit;
pub mod scope_impl;
pub(crate) mod scope_impl_cycles;
pub mod scope_spec;
pub mod storage;
pub(crate) mod storage_evidence;
pub(crate) mod storage_fast;
pub mod storage_open;
pub(crate) mod storage_query;
pub(crate) mod storage_scope;
pub(crate) mod storage_sync;
pub(crate) mod storage_uri;
pub(crate) mod subgraph_fast;
pub mod sync;
pub(crate) mod sync_auto;
pub(crate) mod sync_elixir_meta;
pub(crate) mod sync_index_build;
pub(crate) mod sync_phases;
pub(crate) mod sync_qualified;
pub(crate) mod sync_rebind;
pub(crate) mod sync_resolve;
pub(crate) mod sync_resolve_elixir;
#[cfg(test)]
mod sync_resolve_tests;
pub(crate) mod sync_rules;
pub(crate) mod sync_sinks;
pub(crate) mod sync_workspace;
pub(crate) mod test_cmd;
pub mod topo_v018_conformance;
pub mod topo_v018_host;
pub mod topo_v018_spec;
pub mod verify;
pub mod worktree;
pub mod xiryu;
pub(crate) mod xiryu_contract;
pub mod xiryu_diff;
pub(crate) mod xiryu_symhash;

pub use analyzer::{AnalyzerRegistry, LanguageAnalyzer};
pub use config::{InvariantRuleConfig, RepoConfig};
pub use error::{CodeGraphenError, Result};
pub use model::{
    AuditMathSummary, AuditReport, CallPathResult, CandidateCaller, CorrespondenceFinding,
    CurvatureTopologyData, CutReport, CycleWitness, DiffImpactReport, EvidenceRecord,
    EvidenceSummaryReport, ExtractedFile, ExtractedRelation, ExtractedSymbol, FederatedCaller,
    GraphStats, HopNode, ImpactReport, InvariantViolation, MdlOverviewReport, MinimalTestPlan,
    OverviewEntry, OverviewLossMetrics, OverviewReport, ParseWarning, PathStepNode,
    RecommendedObservation, RelationEdge, RelationTarget, ResolutionMutationResult,
    ResolutionRecord, ScenarioReport, SearchHit, SelectedTest, SoundnessCertificate, SpecLink,
    SymbolBrief, SymbolContext, SymbolKind, SymbolPayload, SymbolRefTarget, SyncReport,
    TopologyDriftSummary, TopologyReport, TropicalTopologyData, VerifyReport, WhyChain,
};
pub use query::CodeGraphQuery;
pub use reasoning::DEFAULT_IMPACT_MAX_CALLERS;
pub use storage::CodeGraphDb;
pub use sync::{
    sync_repository, sync_repository_with_options, SyncOptions, CODE_SPACE_ID, EXTRACTOR_VERSION,
    UNRESOLVED_SOURCE_URI,
};
pub use topo_v018_host::TopologyOptions;

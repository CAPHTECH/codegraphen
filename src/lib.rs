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
pub(crate) mod federation_manifest;
pub mod format;
pub mod hg_advanced;
pub mod hg_math_cmd;
pub(crate) mod hg_math_extract;
pub mod lsp;
pub(crate) mod lsp_util;
pub mod mcp;
pub mod model;
pub mod model_evidence;
pub mod query;
pub mod reasoning;
pub mod scip;
pub mod storage;
pub mod sync;
pub(crate) mod sync_rebind;
pub(crate) mod test_cmd;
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
    CutReport, CycleWitness, DiffImpactReport, EvidenceRecord, EvidenceSummaryReport,
    ExtractedFile, ExtractedRelation, ExtractedSymbol, FederatedCaller, GraphStats, HopNode,
    ImpactReport, InvariantViolation, MdlOverviewReport, MinimalTestPlan, OverviewEntry,
    OverviewLossMetrics, OverviewReport, ParseWarning, PathStepNode, RecommendedObservation,
    RelationEdge, RelationTarget, ResolutionMutationResult, ResolutionRecord, ScenarioReport,
    SearchHit, SelectedTest, SoundnessCertificate, SpecLink, SymbolBrief, SymbolContext,
    SymbolKind, SymbolPayload, SymbolRefTarget, SyncReport, TopologyDriftSummary, TopologyReport,
    VerifyReport, WhyChain,
};
pub use query::CodeGraphQuery;
pub use reasoning::DEFAULT_IMPACT_MAX_CALLERS;
pub use storage::CodeGraphDb;
pub use sync::{
    sync_repository, sync_repository_with_options, SyncOptions, CODE_SPACE_ID, EXTRACTOR_VERSION,
    UNRESOLVED_SOURCE_URI,
};

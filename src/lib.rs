//! Incremental multi-language code graph indexer, query engine, and MCP server
//! built on HigherGraphen.

pub mod analyzer;
pub mod config;
pub mod error;
pub mod format;
pub mod mcp;
pub mod model;
pub mod query;
pub mod reasoning;
pub mod storage;
pub mod sync;
pub mod worktree;

pub use analyzer::{AnalyzerRegistry, LanguageAnalyzer};
pub use config::RepoConfig;
pub use error::{CodeGraphenError, Result};
pub use model::{
    AuditReport, CallPathResult, CandidateCaller, CycleWitness, ExtractedFile, ExtractedRelation,
    ExtractedSymbol, GraphStats, HopNode, ImpactReport, ParseWarning, PathStepNode, RelationEdge,
    RelationTarget, SearchHit, SpecLink, SymbolBrief, SymbolContext, SymbolKind, SymbolPayload,
    SymbolRefTarget, SyncReport, VerifyReport,
};
pub use query::CodeGraphQuery;
pub use storage::CodeGraphDb;
pub use sync::{
    sync_repository, sync_repository_with_options, SyncOptions, CODE_SPACE_ID, EXTRACTOR_VERSION,
    UNRESOLVED_SOURCE_URI,
};

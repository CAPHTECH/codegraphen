//! Incremental multi-language code graph indexer, query engine, and MCP server
//! built on HigherGraphen.

pub mod analyzer;
pub mod error;
pub mod format;
pub mod mcp;
pub mod model;
pub mod query;
pub mod storage;
pub mod sync;
pub mod worktree;

pub use analyzer::{AnalyzerRegistry, LanguageAnalyzer};
pub use error::{CodeGraphenError, Result};
pub use model::{
    CallPathResult, CycleWitness, ExtractedFile, ExtractedRelation, ExtractedSymbol, GraphStats,
    HopNode, ParseWarning, PathStepNode, RelationEdge, RelationTarget, SearchHit, SymbolBrief,
    SymbolContext, SymbolKind, SymbolPayload, SymbolRefTarget, SyncReport,
};
pub use query::CodeGraphQuery;
pub use storage::CodeGraphDb;
pub use sync::{
    sync_repository, sync_repository_with_options, SyncOptions, CODE_SPACE_ID,
    UNRESOLVED_SOURCE_URI,
};

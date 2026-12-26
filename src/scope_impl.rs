//! Disposable BoDD Phase B implementation for [`crate::scope_spec`].
//!
//! Phase A Hole stubs only: contains zero business logic. Phase B regenerates this
//! module from scratch against the frozen boundary in `src/scope_spec.rs` and
//! `src/scope_conformance.rs`.

use crate::model::CycleWitness;
use crate::scope_spec::{
    ScopeError, ScopePathMatcher, ScopedAuditFilter, ScopedAuditFilterInput,
    ScopedAuditFilterResult, ScopedCycleEngine, ScopedCycleInput, ScopedLayerOrderEngine,
    ScopedLayerOrderInput, ScopedLayerOrderResult,
};
use std::collections::BTreeSet;

/// Default glob/path matcher implementation (Phase B volatile implementation).
#[derive(Debug)]
pub struct DefaultScopePathMatcher {
    _placeholder: (),
}

impl ScopePathMatcher for DefaultScopePathMatcher {
    fn compile(_patterns: &[String]) -> Result<Self, ScopeError> {
        todo!("PHASE_B_HOLE: compile normalized path/glob patterns per ScopePathMatcher contract [Q2]")
    }

    fn is_match(&self, _rel_path: &str) -> bool {
        todo!("PHASE_B_HOLE: match normalized POSIX path against compiled patterns [Q2]")
    }

    fn filter_paths(&self, _indexed_paths: &[String]) -> Result<BTreeSet<String>, ScopeError> {
        todo!("PHASE_B_HOLE: filter indexed paths and enforce union zero-match policy [Q2]")
    }
}

/// Default SCC-pruned scoped cycle enumerator (Phase B volatile implementation).
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultScopedCycleEngine;

impl ScopedCycleEngine for DefaultScopedCycleEngine {
    fn find_scoped_cycles(&self, _input: &ScopedCycleInput) -> Vec<CycleWitness> {
        todo!("PHASE_B_HOLE: enumerate scoped elementary cycles via SCC-pruned Johnson algorithm [Q3]")
    }
}

/// Default scoped crate-layer order violation engine (Phase B volatile implementation).
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultScopedLayerOrderEngine;

impl ScopedLayerOrderEngine for DefaultScopedLayerOrderEngine {
    fn compute_scoped_layer_violations(
        &self,
        _input: &ScopedLayerOrderInput,
    ) -> ScopedLayerOrderResult {
        todo!("PHASE_B_HOLE: project file-witnessed crate edges and evaluate FiniteOrderRelationSet [Q4]")
    }
}

/// Default audit snapshot slice filter (Phase B volatile implementation).
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultScopedAuditFilter;

impl ScopedAuditFilter for DefaultScopedAuditFilter {
    fn filter_audit_slice<M: ScopePathMatcher>(
        &self,
        _matcher: &M,
        _input: &ScopedAuditFilterInput,
    ) -> ScopedAuditFilterResult {
        todo!("PHASE_B_HOLE: filter audit cells, edges, and skipped files for active scope [Q5]")
    }
}

//! Disposable BoDD Phase B implementation for [`crate::scope_spec`].
//!
//! Pure in-memory implementations of path/glob scope matching, Tarjan SCC-pruned
//! Johnson scoped elementary cycle enumeration, scoped crate-layer order analysis,
//! and audit snapshot slice filtering. Performs zero filesystem, environment, time,
//! network, or database I/O.

use crate::model::CycleWitness;
use crate::scope_spec::{
    AuditCellRecord, AuditEdgeRecord, CycleScopeMode, ScopeError, ScopePathMatcher,
    ScopedAuditFilter, ScopedAuditFilterInput, ScopedAuditFilterResult, ScopedCycleEngine,
    ScopedCycleInput, ScopedLayerOrderEngine, ScopedLayerOrderInput, ScopedLayerOrderResult,
};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use higher_graphen_core::Id;
use higher_graphen_structure::space::{FiniteOrderRelationSet, OrderRelation};
use std::collections::{BTreeMap, BTreeSet};

/// Normalizes a repository-relative path or pattern to POSIX separators with
/// leading `./` and `/` segments removed.
fn normalize_rel_path(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let mut s = replaced.as_str();
    loop {
        if let Some(rest) = s.strip_prefix("./") {
            s = rest;
        } else if let Some(rest) = s.strip_prefix('/') {
            s = rest;
        } else {
            break;
        }
    }
    s.to_owned()
}

/// Returns `true` if `pattern` contains glob metacharacters (`*`, `?`, `[`, `{`).
fn has_glob_meta(pattern: &str) -> bool {
    pattern.contains(['*', '?', '[', '{'])
}

/// Default glob/path matcher implementation (Phase B volatile implementation).
#[derive(Clone, Debug)]
pub struct DefaultScopePathMatcher {
    patterns: Vec<String>,
    glob_set: GlobSet,
}

impl ScopePathMatcher for DefaultScopePathMatcher {
    fn compile(patterns: &[String]) -> Result<Self, ScopeError> {
        if patterns.is_empty() {
            return Err(ScopeError::EmptyPattern);
        }

        let mut builder = GlobSetBuilder::new();
        for original in patterns {
            if original.trim().is_empty() {
                return Err(ScopeError::EmptyPattern);
            }
            let normalized = normalize_rel_path(original);
            if normalized.is_empty() {
                return Err(ScopeError::EmptyPattern);
            }

            if normalized.ends_with('/') {
                let dir_prefix = normalized.trim_end_matches('/');
                if dir_prefix.is_empty() {
                    return Err(ScopeError::EmptyPattern);
                }
                let expanded = format!("{dir_prefix}/**");
                let glob = GlobBuilder::new(&expanded)
                    .literal_separator(true)
                    .build()
                    .map_err(|err| ScopeError::InvalidGlob {
                        pattern: original.clone(),
                        reason: err.to_string(),
                    })?;
                builder.add(glob);
            } else if has_glob_meta(&normalized) {
                let glob = GlobBuilder::new(&normalized)
                    .literal_separator(true)
                    .build()
                    .map_err(|err| ScopeError::InvalidGlob {
                        pattern: original.clone(),
                        reason: err.to_string(),
                    })?;
                builder.add(glob);
            } else {
                let exact = GlobBuilder::new(&normalized)
                    .literal_separator(true)
                    .build()
                    .map_err(|err| ScopeError::InvalidGlob {
                        pattern: original.clone(),
                        reason: err.to_string(),
                    })?;
                let descendant = GlobBuilder::new(&format!("{normalized}/**"))
                    .literal_separator(true)
                    .build()
                    .map_err(|err| ScopeError::InvalidGlob {
                        pattern: original.clone(),
                        reason: err.to_string(),
                    })?;
                builder.add(exact);
                builder.add(descendant);
            }
        }

        let glob_set = builder.build().map_err(|err| ScopeError::InvalidGlob {
            pattern: patterns.join(", "),
            reason: err.to_string(),
        })?;

        Ok(Self {
            patterns: patterns.to_vec(),
            glob_set,
        })
    }

    fn is_match(&self, rel_path: &str) -> bool {
        let normalized = normalize_rel_path(rel_path);
        if normalized.is_empty() {
            return false;
        }
        self.glob_set.is_match(&normalized)
    }

    fn filter_paths(&self, indexed_paths: &[String]) -> Result<BTreeSet<String>, ScopeError> {
        let mut matched = BTreeSet::new();
        for path in indexed_paths {
            let normalized = normalize_rel_path(path);
            if !normalized.is_empty() && self.glob_set.is_match(&normalized) {
                matched.insert(normalized);
            }
        }
        if matched.is_empty() {
            Err(ScopeError::NoMatchedFiles {
                patterns: self.patterns.clone(),
            })
        } else {
            Ok(matched)
        }
    }
}

/// Default SCC-pruned scoped cycle enumerator (Phase B volatile implementation).
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultScopedCycleEngine;

impl ScopedCycleEngine for DefaultScopedCycleEngine {
    fn find_scoped_cycles(&self, input: &ScopedCycleInput) -> Vec<CycleWitness> {
        crate::scope_impl_cycles::find_scoped_cycles_impl(input)
    }
}

/// Filters cross-crate file evidences under `(in_scope_files, mode)` into a
/// deduplicated, lexicographically sorted list of `(from_crate, to_crate)` edges
/// without running full `FiniteOrderRelationSet` order analysis.
pub(crate) fn filter_scoped_crate_edges(
    evidences: &[crate::scope_spec::CrateDepEvidence],
    in_scope_files: &BTreeSet<String>,
    mode: CycleScopeMode,
) -> Vec<(String, String)> {
    let normalized_scope: BTreeSet<String> = in_scope_files
        .iter()
        .map(|p| normalize_rel_path(p))
        .collect();

    let mut scoped_edges_set: BTreeSet<(String, String)> = BTreeSet::new();
    for ev in evidences {
        if ev.from_crate == ev.to_crate || ev.from_crate.is_empty() || ev.to_crate.is_empty() {
            continue;
        }
        let from_in = normalized_scope.contains(&normalize_rel_path(&ev.from_file));
        let to_in = normalized_scope.contains(&normalize_rel_path(&ev.to_file));
        let keep = match mode {
            CycleScopeMode::Intersecting => from_in || to_in,
            CycleScopeMode::ClosedSubgraph => from_in && to_in,
        };
        if keep {
            scoped_edges_set.insert((ev.from_crate.clone(), ev.to_crate.clone()));
        }
    }

    scoped_edges_set.into_iter().collect()
}

/// Default scoped crate-layer order violation engine (Phase B volatile implementation).
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultScopedLayerOrderEngine;

impl ScopedLayerOrderEngine for DefaultScopedLayerOrderEngine {
    fn compute_scoped_layer_violations(
        &self,
        input: &ScopedLayerOrderInput,
    ) -> ScopedLayerOrderResult {
        let scoped_crate_edges =
            filter_scoped_crate_edges(&input.evidences, &input.in_scope_files, input.mode);
        let violation_count = evaluate_finite_order_violations(&scoped_crate_edges);

        ScopedLayerOrderResult {
            scoped_crate_edges,
            violation_count,
        }
    }
}

/// Evaluates crate-layer monotonicity obstructions via `FiniteOrderRelationSet::analyze()`.
fn evaluate_finite_order_violations(crate_edges: &[(String, String)]) -> usize {
    if crate_edges.is_empty() {
        return 0;
    }
    let Ok(space_id) = Id::new("space:codegraphen") else {
        return 0;
    };
    let Ok(mut set) = FiniteOrderRelationSet::new(
        space_id.clone(),
        space_id.clone(),
        "depends_on",
        Vec::<Id>::new(),
    ) else {
        return 0;
    };

    let mut elems: BTreeSet<Id> = BTreeSet::new();
    for (idx, (from, to)) in crate_edges.iter().enumerate() {
        let (Ok(fid), Ok(tid), Ok(rel_id)) = (
            Id::new(from.clone()),
            Id::new(to.clone()),
            Id::new(format!("ord:{idx}")),
        ) else {
            continue;
        };
        let Ok(relation) = OrderRelation::new(
            rel_id,
            space_id.clone(),
            "depends_on",
            fid.clone(),
            tid.clone(),
        ) else {
            continue;
        };
        elems.insert(fid);
        elems.insert(tid);
        set = set.with_relation(relation);
    }

    if elems.is_empty() {
        return 0;
    }
    set.element_ids = elems.into_iter().collect();
    set.analyze()
        .map(|analysis| analysis.obstructions.len())
        .unwrap_or(0)
}

/// Default audit snapshot slice filter (Phase B volatile implementation).
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultScopedAuditFilter;

impl ScopedAuditFilter for DefaultScopedAuditFilter {
    fn filter_audit_slice<M: ScopePathMatcher>(
        &self,
        matcher: &M,
        input: &ScopedAuditFilterInput,
    ) -> ScopedAuditFilterResult {
        let normalized_scope: BTreeSet<String> = input
            .in_scope_files
            .iter()
            .map(|p| normalize_rel_path(p))
            .collect();

        let mut cells_by_id: BTreeMap<String, AuditCellRecord> = BTreeMap::new();
        let mut in_scope_cell_ids: BTreeSet<String> = BTreeSet::new();
        for cell in &input.cells {
            if let Some(rel_path) = cell.rel_path.as_deref() {
                if normalized_scope.contains(&normalize_rel_path(rel_path)) {
                    in_scope_cell_ids.insert(cell.cell_id.clone());
                }
            }
            cells_by_id
                .entry(cell.cell_id.clone())
                .or_insert_with(|| cell.clone());
        }

        let mut retained_edges_by_id: BTreeMap<String, AuditEdgeRecord> = BTreeMap::new();
        for edge in &input.edges {
            if !cells_by_id.contains_key(&edge.from_id) || !cells_by_id.contains_key(&edge.to_id) {
                continue;
            }
            let from_in = in_scope_cell_ids.contains(&edge.from_id);
            let to_in = in_scope_cell_ids.contains(&edge.to_id);
            let keep = match input.mode {
                CycleScopeMode::Intersecting => from_in || to_in,
                CycleScopeMode::ClosedSubgraph => from_in && to_in,
            };
            if keep {
                retained_edges_by_id
                    .entry(edge.inc_id.clone())
                    .or_insert_with(|| edge.clone());
            }
        }

        let mut retained_cell_ids = in_scope_cell_ids.clone();
        for edge in retained_edges_by_id.values() {
            retained_cell_ids.insert(edge.from_id.clone());
            retained_cell_ids.insert(edge.to_id.clone());
        }

        let cells: Vec<AuditCellRecord> = retained_cell_ids
            .iter()
            .filter_map(|id| cells_by_id.get(id).cloned())
            .collect();
        let edges: Vec<AuditEdgeRecord> = retained_edges_by_id.into_values().collect();

        let mut skipped_set: BTreeSet<String> = BTreeSet::new();
        for path in &input.skipped_files {
            let normalized = normalize_rel_path(path);
            if !normalized.is_empty() && matcher.is_match(&normalized) {
                skipped_set.insert(normalized);
            }
        }
        let skipped_files: Vec<String> = skipped_set.into_iter().collect();

        ScopedAuditFilterResult {
            in_scope_cell_ids,
            cells,
            edges,
            skipped_files,
        }
    }
}

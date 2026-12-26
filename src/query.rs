//! Fast SpannerCG-style query operations backed by indexed SQLite tables,
//! bidirectional shortest-path BFS, and HigherGraphen cycle analysis.

use crate::config::RepoConfig;
use crate::error::{CodeGraphenError, Result};
use crate::hg_advanced;
use crate::model::{
    AuditReport, CallPathResult, CutReport, CycleWitness, DiffImpactReport, GraphStats, HopNode,
    ImpactReport, OverviewReport, ResolutionMutationResult, ResolutionRecord, SearchHit,
    SymbolBrief, SymbolContext, SymbolPayload, VerifyReport,
};
use crate::reasoning;
use crate::storage::CodeGraphDb;
use crate::sync::CODE_SPACE_ID;
use higher_graphen_core::Id;
use higher_graphen_structure::space::{
    find_simple_cycles_in, reachable_in, CycleSearchOptions, ReachabilityQuery, TraversalOptions,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

/// Read-only query handle using indexed SQLite tables without eager full-graph loading.
pub struct CodeGraphQuery {
    db: CodeGraphDb,
    space_id: Id,
}

impl CodeGraphQuery {
    /// Opens a database at `db_path`.
    pub fn open(db_path: &Path) -> Result<Self> {
        let db = CodeGraphDb::open(db_path)?;
        let space_id = Id::new(CODE_SPACE_ID)?;
        Ok(Self { db, space_id })
    }

    /// Ranked substring search with optional kind, path, context, and unresolved filters.
    pub fn search(
        &self,
        pattern: &str,
        kind_filter: Option<&str>,
        path_filter: Option<&str>,
        include_unresolved: bool,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        self.search_in_context(
            pattern,
            kind_filter,
            path_filter,
            None,
            include_unresolved,
            limit,
        )
    }

    /// Ranked substring search optionally scoped to a HigherGraphen context (`code`, `test`, `spec`).
    pub fn search_in_context(
        &self,
        pattern: &str,
        kind_filter: Option<&str>,
        path_filter: Option<&str>,
        context_filter: Option<&str>,
        include_unresolved: bool,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        self.db.search_cells_in_context(
            pattern,
            kind_filter,
            path_filter,
            context_filter,
            include_unresolved,
            limit,
        )
    }

    /// Returns the verbatim snippet and neighboring relations for a cell ID or short symbol name.
    pub fn context(
        &self,
        target: &str,
        include_unresolved: bool,
        include_tests: bool,
    ) -> Result<SymbolContext> {
        let cell_id = self.db.resolve_target_cell(target)?;
        let info = self
            .db
            .load_cell_info(&cell_id)?
            .ok_or_else(|| CodeGraphenError::InvalidInput(format!("cell not found: {cell_id}")))?;
        let payload = self.db.load_payload(&cell_id)?;
        let (incoming, omitted_in, tests_in) = self.db.load_neighbors(
            &cell_id,
            true,
            None,
            include_unresolved,
            include_tests,
            true,
        )?;
        let (outgoing, omitted_out, tests_out) = self.db.load_neighbors(
            &cell_id,
            false,
            None,
            include_unresolved,
            include_tests,
            false,
        )?;
        Ok(SymbolContext {
            id: info.id,
            cell_type: info.cell_type,
            payload,
            incoming,
            outgoing,
            unresolved_omitted: omitted_in + omitted_out,
            tests_omitted: tests_in + tests_out,
        })
    }

    /// Fetches multiple symbol contexts in a single call.
    pub fn context_many(
        &self,
        targets: &[String],
        include_unresolved: bool,
        include_tests: bool,
    ) -> Result<Vec<SymbolContext>> {
        targets
            .iter()
            .map(|target| self.context(target, include_unresolved, include_tests))
            .collect()
    }

    /// Returns snippet, immediate neighbors, and multi-hop reverse callers in one call.
    pub fn brief(
        &self,
        target: &str,
        caller_depth: usize,
        include_tests: bool,
    ) -> Result<SymbolBrief> {
        let context = self.context(target, false, include_tests)?;
        let callers = self.expand_hops(
            &context.id,
            true,
            "calls",
            caller_depth,
            false,
            include_tests,
        )?;
        Ok(SymbolBrief { context, callers })
    }

    /// Expands up to `max_depth` hops of reverse callers for `target`.
    pub fn callers(
        &self,
        target: &str,
        relation_type: &str,
        max_depth: usize,
        include_tests: bool,
    ) -> Result<Vec<HopNode>> {
        let (nodes, _) =
            self.callers_with_omitted(target, relation_type, max_depth, include_tests)?;
        Ok(nodes)
    }

    /// Expands reverse callers and also returns the count of direct test callers hidden
    /// when `include_tests` is `false`.
    pub fn callers_with_omitted(
        &self,
        target: &str,
        relation_type: &str,
        max_depth: usize,
        include_tests: bool,
    ) -> Result<(Vec<HopNode>, usize)> {
        let (nodes, omitted_tests, _) =
            self.callers_with_notes(target, relation_type, max_depth, include_tests)?;
        Ok((nodes, omitted_tests))
    }

    /// Expands reverse callers and also returns counts of hidden direct test callers and
    /// omitted non-definite candidate callers (when `relation_type == "calls"`).
    pub fn callers_with_notes(
        &self,
        target: &str,
        relation_type: &str,
        max_depth: usize,
        include_tests: bool,
    ) -> Result<(Vec<HopNode>, usize, usize)> {
        let root_id = self.db.resolve_target_cell(target)?;
        let nodes = self.expand_hops(
            &root_id,
            true,
            relation_type,
            max_depth,
            false,
            include_tests,
        )?;
        let omitted_tests = if include_tests {
            0
        } else {
            self.db.count_direct_test_callers(&root_id, relation_type)?
        };
        let omitted_candidates = if relation_type == "calls" {
            self.db
                .count_direct_candidate_callers(&self.space_id, &root_id)?
        } else {
            0
        };
        Ok((nodes, omitted_tests, omitted_candidates))
    }

    /// Computes a guaranteed HigherGraphen impact report (definite prod/test callers,
    /// ambiguous/reference/trait candidates, spec links, obstructions, and completions).
    pub fn impact(&self, target: &str, max_depth: usize) -> Result<ImpactReport> {
        reasoning::compute_impact(&self.db, &self.space_id, target, max_depth)
    }

    /// Computes a guaranteed HigherGraphen impact report with optional hub-symbol dominator
    /// summarization (`max_callers` cap and/or `--summary` mode).
    pub fn impact_with_options(
        &self,
        target: &str,
        max_depth: usize,
        max_callers: Option<usize>,
        summary: bool,
    ) -> Result<ImpactReport> {
        reasoning::compute_impact_full(
            &self.db,
            &self.space_id,
            target,
            max_depth,
            max_callers,
            summary,
            false,
        )
    }

    /// Computes a guaranteed HigherGraphen impact report with optional forced minimal test set cover.
    pub fn impact_full(
        &self,
        target: &str,
        max_depth: usize,
        max_callers: Option<usize>,
        summary: bool,
        tests_minimal: bool,
    ) -> Result<ImpactReport> {
        reasoning::compute_impact_full(
            &self.db,
            &self.space_id,
            target,
            max_depth,
            max_callers,
            summary,
            tests_minimal,
        )
    }

    /// Variant of [`Self::impact_full`] merging extra `--link-repo` federated repositories
    /// and optional `path_filter` target disambiguation.
    #[allow(clippy::too_many_arguments)]
    pub fn impact_with_federation(
        &self,
        target: &str,
        max_depth: usize,
        max_callers: Option<usize>,
        summary: bool,
        tests_minimal: bool,
        repo_root: Option<&Path>,
        extra_linked_repos: &[String],
    ) -> Result<ImpactReport> {
        self.impact_filtered(
            target,
            None,
            max_depth,
            max_callers,
            summary,
            tests_minimal,
            repo_root,
            extra_linked_repos,
        )
    }

    /// Full `impact` entry point with optional `path_filter` disambiguation and federation.
    #[allow(clippy::too_many_arguments)]
    pub fn impact_filtered(
        &self,
        target: &str,
        path_filter: Option<&str>,
        max_depth: usize,
        max_callers: Option<usize>,
        summary: bool,
        tests_minimal: bool,
        repo_root: Option<&Path>,
        extra_linked_repos: &[String],
    ) -> Result<ImpactReport> {
        let resolved = self.db.resolve_target_cell_in_path(target, path_filter)?;
        let mut rep =
            self.impact_full(&resolved, max_depth, max_callers, summary, tests_minimal)?;
        if !extra_linked_repos.is_empty() {
            let crate_hints: Vec<String> = rep
                .target_path
                .as_deref()
                .and_then(|p| p.strip_prefix("crates/"))
                .and_then(|r| r.split('/').next())
                .map(|c| vec![c.to_owned()])
                .unwrap_or_default();
            let extra = crate::federation::find_federated_callers(
                &self.space_id,
                repo_root,
                extra_linked_repos,
                std::slice::from_ref(&rep.target_label),
                &crate_hints,
            );
            for fc in extra {
                if !rep.federated_callers.contains(&fc) {
                    rep.federated_callers.push(fc);
                }
            }
        }
        Ok(rep)
    }

    /// Computes a budgeted hierarchical overview via `higher_graphen_projection::project_budgeted_in`.
    pub fn overview(
        &self,
        seed: Option<&str>,
        depth: usize,
        budget: usize,
    ) -> Result<OverviewReport> {
        reasoning::compute_overview_with_level(&self.db, &self.space_id, seed, depth, budget, None)
    }

    /// Computes a budgeted hierarchical overview at an explicit zoom level (`symbols`, `files`, `crates`, `auto`).
    pub fn overview_with_level(
        &self,
        seed: Option<&str>,
        depth: usize,
        budget: usize,
        level: Option<&str>,
    ) -> Result<OverviewReport> {
        reasoning::compute_overview_with_level(&self.db, &self.space_id, seed, depth, budget, level)
    }

    /// Computes unified change-set impact (explicit targets or `git diff`) across all five HigherGraphen engines.
    pub fn diff_impact(
        &self,
        repo_root: Option<&Path>,
        targets: &[String],
        git_ref: Option<&str>,
        max_depth: usize,
        max_tests: Option<usize>,
    ) -> Result<DiffImpactReport> {
        let invariants = repo_root
            .map(|root| RepoConfig::load(root, &[]).invariants)
            .unwrap_or_default();
        hg_advanced::compute_diff_impact(
            &self.db,
            &self.space_id,
            repo_root,
            targets,
            git_ref,
            max_depth,
            max_tests,
            &invariants,
        )
    }

    /// Computes bounded minimum vertex-cut sets separating `from` from `to`.
    pub fn cut(&self, from: &str, to: &str, max_depth: usize) -> Result<CutReport> {
        hg_advanced::compute_cut(&self.db, &self.space_id, from, to, max_depth)
    }

    /// Persists an accepted resolution and immediately upgrades the edge in `SqliteSpaceStore`.
    pub fn accept_resolution(
        &mut self,
        from: &str,
        target: &str,
        relation_type: &str,
        notes: Option<&str>,
    ) -> Result<ResolutionMutationResult> {
        self.db
            .accept_resolution(&self.space_id, from, target, relation_type, notes)
    }

    /// Removes a persisted accepted resolution and its materialized accepted edge.
    pub fn remove_resolution(
        &mut self,
        from: Option<&str>,
        target: Option<&str>,
        relation_type: &str,
        resolution_key: Option<&str>,
    ) -> Result<ResolutionMutationResult> {
        self.db
            .remove_resolution(&self.space_id, from, target, relation_type, resolution_key)
    }

    /// Lists persistent accepted resolutions optionally filtered by caller and/or relation type.
    pub fn list_resolutions(
        &self,
        from: Option<&str>,
        relation_type: Option<&str>,
    ) -> Result<Vec<ResolutionRecord>> {
        self.db
            .list_resolutions(&self.space_id, from, relation_type)
    }

    /// Verifies a `forbidden` reachability or `always_before` ordering property using
    /// HigherGraphen's `ModelChecker`.
    pub fn verify(
        &self,
        from: &str,
        before: Option<&str>,
        target: &str,
        max_depth: usize,
        include_possible: bool,
    ) -> Result<VerifyReport> {
        reasoning::verify_property(
            &self.db,
            &self.space_id,
            from,
            before,
            target,
            max_depth,
            include_possible,
        )
    }

    /// Audits repository consistency using HigherGraphen's `IncidenceConsistencyEngine`.
    pub fn audit(&self, check_test_coverage: bool) -> Result<AuditReport> {
        reasoning::audit_repository(&self.db, &self.space_id, check_test_coverage)
    }

    /// Audits repository consistency including `.codegraphen.toml` `[[invariants]]` when `repo_root` is provided.
    pub fn audit_with_repo(
        &self,
        repo_root: Option<&Path>,
        check_test_coverage: bool,
    ) -> Result<AuditReport> {
        let invariants = repo_root
            .map(|root| RepoConfig::load(root, &[]).invariants)
            .unwrap_or_default();
        reasoning::audit_repository_with_config(
            &self.db,
            &self.space_id,
            check_test_coverage,
            &invariants,
        )
    }

    /// Audits repository consistency optionally scoped to `--path` / `paths` globs.
    pub fn audit_scoped(
        &self,
        repo_root: Option<&Path>,
        check_test_coverage: bool,
        scope_paths: &[String],
        scope_mode: crate::scope_spec::CycleScopeMode,
    ) -> Result<AuditReport> {
        let invariants = repo_root
            .map(|root| RepoConfig::load(root, &[]).invariants)
            .unwrap_or_default();
        reasoning::audit_repository_scoped(
            &self.db,
            &self.space_id,
            check_test_coverage,
            &invariants,
            scope_paths,
            scope_mode,
        )
    }

    /// Expands up to `max_depth` hops of forward callees for `target`.
    pub fn callees(
        &self,
        target: &str,
        relation_type: &str,
        max_depth: usize,
        include_unresolved: bool,
    ) -> Result<Vec<HopNode>> {
        let root_id = self.db.resolve_target_cell(target)?;
        self.expand_hops(
            &root_id,
            false,
            relation_type,
            max_depth,
            include_unresolved,
            true,
        )
    }

    /// Computes the shortest directed path over `relation_type` using HigherGraphen's `reachable_in`,
    /// attaching a compact 1-line `bottleneck_summary` when reachable.
    pub fn path(
        &self,
        from_target: &str,
        to_target: &str,
        relation_type: &str,
        max_depth: usize,
    ) -> Result<CallPathResult> {
        self.path_with_options(from_target, to_target, relation_type, max_depth, false)
    }

    /// Computes shortest path with optional indirect-edge inclusion (`possible_calls`/`implements_method`).
    pub fn path_with_options(
        &self,
        from_target: &str,
        to_target: &str,
        relation_type: &str,
        max_depth: usize,
        include_indirect: bool,
    ) -> Result<CallPathResult> {
        let from_id_str = self.db.resolve_target_cell(from_target)?;
        let to_id_str = self.db.resolve_target_cell(to_target)?;
        let mut opts = TraversalOptions::new()
            .with_relation_type(relation_type)
            .with_max_depth(max_depth);
        if include_indirect && relation_type == "calls" {
            opts = opts
                .with_relation_type("possible_calls")
                .with_relation_type("implements_method");
        }
        let query = ReachabilityQuery::new(
            self.space_id.clone(),
            Id::new(from_id_str)?,
            Id::new(to_id_str)?,
        )
        .with_options(opts);
        let res = reachable_in(self.db.space_store(), &query)?;
        match res.shortest_path {
            Some(path) => {
                let cell_ids: Vec<String> = path
                    .cell_ids()
                    .into_iter()
                    .map(|id| id.to_string())
                    .collect();
                let incidence_ids: Vec<String> = path
                    .steps
                    .into_iter()
                    .map(|step| step.incidence_id.to_string())
                    .collect();
                let nodes = self.db.load_path_nodes(&cell_ids)?;
                let bottleneck_summary = if relation_type == "calls" && cell_ids.len() >= 3 {
                    hg_advanced::compute_cut_with_options(
                        &self.db,
                        &self.space_id,
                        from_target,
                        to_target,
                        max_depth.min(8),
                        include_indirect,
                    )
                    .ok()
                    .map(|c| {
                        let mut counts: std::collections::BTreeMap<&str, usize> =
                            std::collections::BTreeMap::new();
                        for s in &c.min_cut_sets {
                            for n in s {
                                *counts.entry(n.label.as_str()).or_insert(0) += 1;
                            }
                        }
                        let qual = |n: &HopNode| -> String {
                            let is_dup = counts.get(n.label.as_str()).copied().unwrap_or(0) > 1
                                || n.label.len() <= 3;
                            match (n.rel_path.as_deref(), n.start_line) {
                                (Some(p), Some(line)) if is_dup => {
                                    let base = p.rsplit('/').next().unwrap_or(p);
                                    format!("{} ({base}:{line})", n.label)
                                }
                                _ => n.label.clone(),
                            }
                        };
                        let cuts: Vec<String> = c
                            .min_cut_sets
                            .iter()
                            .take(2)
                            .map(|s| s.iter().map(qual).collect::<Vec<_>>().join("+"))
                            .collect();
                        let arts: Vec<&str> = c
                            .articulation_points
                            .iter()
                            .take(4)
                            .map(|n| n.label.as_str())
                            .collect();
                        let ind_part = c
                            .indirect_cone_summary
                            .as_deref()
                            .map(|s| format!(" | {s}"))
                            .unwrap_or_default();
                        format!(
                            "min_cut=[{}] art=[{}] bridges={}{ind_part}",
                            cuts.join(", "),
                            arts.join(", "),
                            c.bridge_count
                        )
                    })
                } else {
                    None
                };
                Ok(CallPathResult {
                    reachable: true,
                    cell_ids,
                    nodes,
                    incidence_ids,
                    bottleneck_summary,
                })
            }
            None => Ok(CallPathResult {
                reachable: false,
                cell_ids: Vec::new(),
                nodes: Vec::new(),
                incidence_ids: Vec::new(),
                bottleneck_summary: None,
            }),
        }
    }

    /// Computes bounded minimum vertex-cut sets with optional indirect dispatch edges.
    pub fn cut_with_options(
        &self,
        from: &str,
        to: &str,
        max_depth: usize,
        include_indirect: bool,
    ) -> Result<CutReport> {
        hg_advanced::compute_cut_with_options(
            &self.db,
            &self.space_id,
            from,
            to,
            max_depth,
            include_indirect,
        )
    }

    /// Detects simple directed cycles over `relation_type` directly over `SqliteSpaceStore`.
    pub fn cycles(&self, relation_type: &str, max_cycles: usize) -> Result<Vec<CycleWitness>> {
        let options = CycleSearchOptions::new()
            .with_relation_type(relation_type)
            .with_max_cycles(max_cycles);
        let found = find_simple_cycles_in(self.db.space_store(), &self.space_id, &options)?;
        Ok(found
            .into_iter()
            .map(|cycle| CycleWitness {
                vertex_cell_ids: cycle
                    .vertex_cell_ids
                    .into_iter()
                    .map(|id| id.to_string())
                    .collect(),
                edge_ids: cycle
                    .edge_cell_ids
                    .into_iter()
                    .map(|id| id.to_string())
                    .collect(),
            })
            .collect())
    }

    /// Detects simple directed cycles optionally scoped to `--path` / `paths` globs.
    ///
    /// Delegates to [`Self::cycles`] unchanged when `scope_paths` is empty.
    pub fn cycles_scoped(
        &self,
        relation_type: &str,
        max_cycles: usize,
        scope_paths: &[String],
        scope_mode: crate::scope_spec::CycleScopeMode,
    ) -> Result<Vec<CycleWitness>> {
        if scope_paths.is_empty() {
            return self.cycles(relation_type, max_cycles);
        }
        use crate::scope_impl::{
            filter_scoped_crate_edges, DefaultScopePathMatcher, DefaultScopedCycleEngine,
        };
        use crate::scope_spec::{
            CrateDepEvidence, ScopePathMatcher, ScopedCycleEngine, ScopedCycleInput,
        };

        let matcher = DefaultScopePathMatcher::compile(scope_paths)?;
        let indexed_paths: Vec<String> = self.db.load_indexed_files()?.into_keys().collect();
        let matched_files = matcher.filter_paths(&indexed_paths)?;
        if max_cycles == 0 {
            return Ok(Vec::new());
        }

        let mut in_scope_vertices = BTreeSet::new();
        for (cell_id, rel_path) in self.db.load_all_symbol_paths()? {
            if matched_files.contains(&rel_path) {
                in_scope_vertices.insert(cell_id);
            }
        }
        for rel_path in &matched_files {
            in_scope_vertices.insert(format!("file:{rel_path}"));
            in_scope_vertices.insert(format!("face:mod:{rel_path}"));
        }

        let edges = self.db.load_edges_with_ids_by_type(relation_type)?;
        if relation_type == "depends_on" {
            // Partition `file:*` (and other non-crate) edges from aggregated `crate:* -> crate:*`
            // edges (which form disjoint components). Derive scoped crate edges directly from
            // their supporting `file:* -> file:*` edges without running order-closure analysis.
            let mut file_to_crate: BTreeMap<String, String> = BTreeMap::new();
            for (crate_id, rel_path) in self.db.load_crate_file_memberships()? {
                file_to_crate.insert(rel_path, crate_id);
            }

            let mut evidences = Vec::new();
            let mut non_crate_edges = Vec::new();
            let mut crate_edges = Vec::new();
            for edge in edges {
                if edge.from.starts_with("crate:") && edge.to.starts_with("crate:") {
                    crate_edges.push(edge);
                    continue;
                }
                if let (Some(from_file), Some(to_file)) = (
                    edge.from.strip_prefix("file:"),
                    edge.to.strip_prefix("file:"),
                ) {
                    if let (Some(from_crate), Some(to_crate)) =
                        (file_to_crate.get(from_file), file_to_crate.get(to_file))
                    {
                        if from_crate != to_crate {
                            evidences.push(CrateDepEvidence {
                                from_file: from_file.to_owned(),
                                to_file: to_file.to_owned(),
                                from_crate: from_crate.clone(),
                                to_crate: to_crate.clone(),
                            });
                        }
                    }
                }
                non_crate_edges.push(edge);
            }

            let scoped_crate_pairs: BTreeSet<(String, String)> =
                filter_scoped_crate_edges(&evidences, &matched_files, scope_mode)
                    .into_iter()
                    .collect();

            let mut results = DefaultScopedCycleEngine.find_scoped_cycles(&ScopedCycleInput {
                edges: non_crate_edges,
                in_scope_vertices,
                mode: scope_mode,
                max_cycles,
            });

            match scope_mode {
                crate::scope_spec::CycleScopeMode::ClosedSubgraph => {
                    let filtered_crate_edges: Vec<crate::scope_spec::GraphEdge> = crate_edges
                        .into_iter()
                        .filter(|e| scoped_crate_pairs.contains(&(e.from.clone(), e.to.clone())))
                        .collect();
                    let scoped_crates: BTreeSet<String> = scoped_crate_pairs
                        .iter()
                        .flat_map(|(f, t)| [f.clone(), t.clone()])
                        .collect();
                    results.extend(DefaultScopedCycleEngine.find_scoped_cycles(
                        &ScopedCycleInput {
                            edges: filtered_crate_edges,
                            in_scope_vertices: scoped_crates,
                            mode: scope_mode,
                            max_cycles,
                        },
                    ));
                }
                crate::scope_spec::CycleScopeMode::Intersecting => {
                    // A crate cycle qualifies under `Intersecting` iff it passes through at least
                    // one pivot crate `r` via BOTH a scoped incoming edge `(* -> r)` AND a scoped
                    // outgoing edge `(r -> *)`. All intermediate crate edges `(u -> v)` not
                    // incident to `r` are preserved, guaranteeing monotonicity when the selected
                    // file scope expands while still preventing unrelated legacy cycles in a
                    // matched crate from polluting a clean slice.
                    let mut has_in: BTreeSet<&str> = BTreeSet::new();
                    let mut has_out: BTreeSet<&str> = BTreeSet::new();
                    for (from_c, to_c) in &scoped_crate_pairs {
                        has_out.insert(from_c.as_str());
                        has_in.insert(to_c.as_str());
                    }
                    let mut crates_with_unscoped_incident: BTreeSet<&str> = BTreeSet::new();
                    for e in &crate_edges {
                        if !scoped_crate_pairs.contains(&(e.from.clone(), e.to.clone())) {
                            crates_with_unscoped_incident.insert(e.from.as_str());
                            crates_with_unscoped_incident.insert(e.to.as_str());
                        }
                    }

                    // Pivots whose incident crate edges are ALL already scoped share the exact
                    // unfiltered crate graph, so evaluate them together in a single search.
                    let mut full_pivots: BTreeSet<String> = BTreeSet::new();
                    let mut partial_pivots: Vec<String> = Vec::new();
                    for &pivot in has_in.intersection(&has_out) {
                        if crates_with_unscoped_incident.contains(pivot) {
                            partial_pivots.push(pivot.to_owned());
                        } else {
                            full_pivots.insert(pivot.to_owned());
                        }
                    }

                    let mut seen_crate_cycles: BTreeSet<Vec<String>> = BTreeSet::new();
                    if !full_pivots.is_empty() {
                        let found = DefaultScopedCycleEngine.find_scoped_cycles(
                            &ScopedCycleInput {
                                edges: crate_edges.clone(),
                                in_scope_vertices: full_pivots,
                                mode: crate::scope_spec::CycleScopeMode::Intersecting,
                                max_cycles,
                            },
                        );
                        for cycle in found {
                            if seen_crate_cycles.insert(cycle.vertex_cell_ids.clone()) {
                                results.push(cycle);
                            }
                        }
                    }

                    if !partial_pivots.is_empty() && seen_crate_cycles.len() < max_cycles {
                        // Compute non-trivial SCCs of `crate_edges` once in O(V + E), skipping
                        // all acyclic partial pivots, restricting each cyclic pivot search
                        // strictly to its own SCC's induced edges, and stopping as soon as
                        // `max_cycles` distinct crate cycles have been collected.
                        let partial_set: BTreeSet<&str> =
                            partial_pivots.iter().map(String::as_str).collect();
                        'scc: for (scc_pivots, scc_edges) in
                            cyclic_scc_slices_for_pivots(&crate_edges, &partial_set)
                        {
                            for pivot in scc_pivots {
                                if seen_crate_cycles.len() >= max_cycles {
                                    break 'scc;
                                }
                                let pivot_edges: Vec<crate::scope_spec::GraphEdge> = scc_edges
                                    .iter()
                                    .filter(|e| {
                                        if e.from == pivot || e.to == pivot {
                                            scoped_crate_pairs
                                                .contains(&(e.from.clone(), e.to.clone()))
                                        } else {
                                            true
                                        }
                                    })
                                    .cloned()
                                    .collect();
                                // Request up to `max_cycles` so up to `seen_crate_cycles.len()`
                                // duplicates from earlier pivots cannot starve remaining slots,
                                // while capping accumulation strictly at `max_cycles`.
                                let found = DefaultScopedCycleEngine.find_scoped_cycles(
                                    &ScopedCycleInput {
                                        edges: pivot_edges,
                                        in_scope_vertices: BTreeSet::from([pivot]),
                                        mode: crate::scope_spec::CycleScopeMode::Intersecting,
                                        max_cycles,
                                    },
                                );
                                for cycle in found {
                                    if seen_crate_cycles.len() >= max_cycles {
                                        break 'scc;
                                    }
                                    if seen_crate_cycles.insert(cycle.vertex_cell_ids.clone()) {
                                        results.push(cycle);
                                    }
                                }
                            }
                        }
                    }
                }
            }

            results.sort_by(|a, b| a.vertex_cell_ids.cmp(&b.vertex_cell_ids));
            results.truncate(max_cycles);
            return Ok(results);
        }

        Ok(DefaultScopedCycleEngine.find_scoped_cycles(&ScopedCycleInput {
            edges,
            in_scope_vertices,
            mode: scope_mode,
            max_cycles,
        }))
    }

    /// Returns all non-file symbols defined in `rel_path` (exact or unique suffix match).
    pub fn outline(&self, rel_path: &str) -> Result<(String, Vec<SymbolPayload>)> {
        self.db.load_file_outline(rel_path)
    }

    /// Returns aggregate counts for indexed files, defined cells, unresolved cells, and incidences.
    pub fn stats(&self) -> Result<GraphStats> {
        let files = self.db.load_indexed_files()?.len();
        let payloads = self.db.count_payloads()?;
        let (defined_cells, unresolved_cells) = self.db.count_cells()?;
        let incidences = self.db.count_incidences()?;
        Ok(GraphStats {
            files,
            defined_cells,
            unresolved_cells,
            incidences,
            payloads,
        })
    }

    /// Computes MDL graph summarization around `seed` (or highest-degree hub when omitted).
    pub fn overview_mdl(
        &self,
        seed: Option<&str>,
        max_cells: usize,
    ) -> Result<crate::model::MdlOverviewReport> {
        crate::hg_math_cmd::compute_mdl_overview(&self.db, &self.space_id, seed, max_cells)
    }

    /// Computes `diff-impact` with optional homology/persistence drift summary.
    pub fn diff_impact_with_topology(
        &self,
        repo_root: Option<&Path>,
        targets: &[String],
        git_ref: Option<&str>,
        max_depth: usize,
        max_tests: Option<usize>,
        include_topology: bool,
    ) -> Result<DiffImpactReport> {
        self.diff_impact_full(
            repo_root,
            targets,
            git_ref,
            None,
            max_depth,
            max_tests,
            include_topology,
            &[],
        )
    }

    /// Computes unified `diff-impact` supporting `--commit <SHA>`, structural commit diffs,
    /// federation `--link-repo`, and optional topology drift.
    #[allow(clippy::too_many_arguments)]
    pub fn diff_impact_full(
        &self,
        repo_root: Option<&Path>,
        targets: &[String],
        git_ref: Option<&str>,
        commit: Option<&str>,
        max_depth: usize,
        max_tests: Option<usize>,
        include_topology: bool,
        extra_linked_repos: &[String],
    ) -> Result<DiffImpactReport> {
        let cfg = repo_root
            .map(|root| RepoConfig::load(root, &[]))
            .unwrap_or_default();
        let mut linked_repos = cfg.linked_repos;
        for r in extra_linked_repos {
            if !linked_repos.contains(r) {
                linked_repos.push(r.clone());
            }
        }
        let mut report = hg_advanced::compute_diff_impact_full(
            &self.db,
            &self.space_id,
            repo_root,
            targets,
            git_ref,
            commit,
            max_depth,
            max_tests,
            &cfg.invariants,
            &linked_repos,
        )?;
        if include_topology {
            report.topology_drift =
                crate::hg_math_cmd::compute_topology_drift(&self.db, &self.space_id, git_ref).ok();
        }
        Ok(report)
    }

    /// Runs DPO `what-if` or concurrent `conflicts` critical-pair analysis.
    pub fn scenario(
        &self,
        repo_root: Option<&Path>,
        mode: &str,
        target: Option<&str>,
        ref_a: Option<&str>,
        ref_b: Option<&str>,
    ) -> Result<crate::model::ScenarioReport> {
        crate::hg_math_cmd::compute_scenario(
            &self.db,
            &self.space_id,
            mode,
            target,
            ref_a,
            ref_b,
            repo_root,
        )
    }

    /// Runs HigherGraphen topology/math analysis across `homology|hodge|sheaf|fca|mdl|slice|zset`.
    #[allow(clippy::too_many_arguments)]
    pub fn topology(
        &self,
        analysis: &str,
        target: Option<&str>,
        base_ref: Option<&str>,
        high_sources: &[String],
        low_sinks: &[String],
        sanitizers: &[String],
        limit: usize,
    ) -> Result<crate::model::TopologyReport> {
        crate::hg_math_cmd::compute_topology(
            &self.db,
            &self.space_id,
            analysis,
            target,
            base_ref,
            high_sources,
            low_sinks,
            sanitizers,
            limit,
        )
    }

    /// Ingests LCOV/SCIP/witness evidence or summarizes stored evidence records.
    pub fn evidence(
        &self,
        action: &str,
        format: Option<&str>,
        file_path: Option<&Path>,
        limit: usize,
    ) -> Result<crate::model::EvidenceSummaryReport> {
        crate::hg_math_cmd::run_evidence(&self.db, action, format, file_path, limit)
    }

    /// Mutable variant of [`Self::evidence`] that promotes verified SCIP edges into
    /// primary `hg_incidences` when ingesting `format: "scip"`.
    /// Returns the persisted repository root path when recorded.
    pub fn repo_root(&self) -> Result<Option<String>> {
        self.db.load_repo_root()
    }

    /// Disambiguates ambiguous `possible_calls` edges on demand via an LSP server.
    pub fn lsp_disambiguate(
        &mut self,
        repo_root: &Path,
        target: Option<&str>,
        lsp_cmd: Option<&str>,
        limit: usize,
    ) -> Result<crate::model::EvidenceSummaryReport> {
        crate::lsp::run_lsp_disambiguation(
            &mut self.db,
            &self.space_id,
            repo_root,
            target,
            lsp_cmd,
            limit,
        )
    }

    /// Runs `evidence` mutations (`ingest` or `lsp-resolve`).
    pub fn evidence_mut(
        &mut self,
        action: &str,
        format: Option<&str>,
        file_path: Option<&Path>,
        limit: usize,
    ) -> Result<crate::model::EvidenceSummaryReport> {
        crate::hg_math_cmd::run_evidence_mut(
            &mut self.db,
            &self.space_id,
            action,
            format,
            file_path,
            limit,
        )
    }

    fn expand_hops(
        &self,
        root_id: &str,
        incoming: bool,
        relation_type: &str,
        max_depth: usize,
        include_unresolved: bool,
        include_tests: bool,
    ) -> Result<Vec<HopNode>> {
        let mut visited = BTreeSet::new();
        visited.insert(root_id.to_owned());
        let mut queue = VecDeque::new();
        queue.push_back((root_id.to_owned(), 0usize));
        let mut nodes = Vec::new();

        while let Some((current, depth)) = queue.pop_front() {
            if depth >= max_depth {
                continue;
            }
            let neighbors = self.db.load_neighbors_for_hops(
                &current,
                incoming,
                relation_type,
                depth + 1,
                include_unresolved,
                include_tests,
            )?;
            for node in neighbors {
                if !visited.insert(node.id.clone()) {
                    continue;
                }
                if !node.unresolved {
                    queue.push_back((node.id.clone(), depth + 1));
                }
                nodes.push(node);
            }
        }

        nodes.sort_by(|a, b| {
            a.depth
                .cmp(&b.depth)
                .then_with(|| a.label.cmp(&b.label))
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(nodes)
    }
}

/// Computes non-trivial (`len >= 2`) SCCs of `edges` once in `O(V + E)` and returns
/// `(pivots_in_scc, induced_scc_edges)` strictly for SCCs containing at least one pivot,
/// skipping acyclic pivots and edges crossing between distinct SCCs.
fn cyclic_scc_slices_for_pivots(
    edges: &[crate::scope_spec::GraphEdge],
    pivots: &BTreeSet<&str>,
) -> Vec<(Vec<String>, Vec<crate::scope_spec::GraphEdge>)> {
    if edges.is_empty() || pivots.is_empty() {
        return Vec::new();
    }

    let mut vert_set: BTreeSet<&str> = BTreeSet::new();
    for e in edges {
        if e.from != e.to {
            vert_set.insert(e.from.as_str());
            vert_set.insert(e.to.as_str());
        }
    }
    let verts: Vec<&str> = vert_set.into_iter().collect();
    let n = verts.len();
    if n < 2 {
        return Vec::new();
    }
    let v_to_idx: BTreeMap<&str, usize> = verts
        .iter()
        .enumerate()
        .map(|(i, &name)| (name, i))
        .collect();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for e in edges {
        if e.from == e.to {
            continue;
        }
        if let (Some(&u), Some(&v)) = (v_to_idx.get(e.from.as_str()), v_to_idx.get(e.to.as_str())) {
            adj[u].push(v);
        }
    }
    for nbrs in &mut adj {
        nbrs.sort_unstable();
        nbrs.dedup();
    }

    // Iterative Tarjan SCC decomposition.
    let mut index: Vec<Option<usize>> = vec![None; n];
    let mut lowlink: Vec<usize> = vec![0; n];
    let mut on_stack: Vec<bool> = vec![false; n];
    let mut tarjan_stack: Vec<usize> = Vec::new();
    let mut call_stack: Vec<(usize, usize)> = Vec::new();
    let mut next_index = 0usize;
    let mut comp_id_of: Vec<Option<usize>> = vec![None; n];
    let mut comp_pivots: Vec<Vec<String>> = Vec::new();

    for start in 0..n {
        if index[start].is_some() {
            continue;
        }
        index[start] = Some(next_index);
        lowlink[start] = next_index;
        next_index += 1;
        on_stack[start] = true;
        tarjan_stack.push(start);
        call_stack.push((start, 0));

        while let Some((v_ref, pos_ref)) = call_stack.last_mut() {
            let v = *v_ref;
            if *pos_ref < adj[v].len() {
                let w = adj[v][*pos_ref];
                *pos_ref += 1;
                if index[w].is_none() {
                    index[w] = Some(next_index);
                    lowlink[w] = next_index;
                    next_index += 1;
                    on_stack[w] = true;
                    tarjan_stack.push(w);
                    call_stack.push((w, 0));
                } else if on_stack[w] {
                    if let Some(wi) = index[w] {
                        if wi < lowlink[v] {
                            lowlink[v] = wi;
                        }
                    }
                }
            } else {
                call_stack.pop();
                if let Some(&(parent, _)) = call_stack.last() {
                    if lowlink[v] < lowlink[parent] {
                        lowlink[parent] = lowlink[v];
                    }
                }
                if index[v] == Some(lowlink[v]) {
                    let mut members = Vec::new();
                    while let Some(w) = tarjan_stack.pop() {
                        on_stack[w] = false;
                        members.push(w);
                        if w == v {
                            break;
                        }
                    }
                    if members.len() >= 2 {
                        let mut pvs: Vec<String> = members
                            .iter()
                            .filter(|&&u| pivots.contains(verts[u]))
                            .map(|&u| verts[u].to_owned())
                            .collect();
                        if !pvs.is_empty() {
                            pvs.sort_unstable();
                            let cid = comp_pivots.len();
                            for u in members {
                                comp_id_of[u] = Some(cid);
                            }
                            comp_pivots.push(pvs);
                        }
                    }
                }
            }
        }
    }

    if comp_pivots.is_empty() {
        return Vec::new();
    }

    let mut comp_edges: Vec<Vec<crate::scope_spec::GraphEdge>> =
        vec![Vec::new(); comp_pivots.len()];
    for e in edges {
        if e.from == e.to {
            continue;
        }
        if let (Some(&u), Some(&v)) = (v_to_idx.get(e.from.as_str()), v_to_idx.get(e.to.as_str())) {
            if let (Some(cu), Some(cv)) = (comp_id_of[u], comp_id_of[v]) {
                if cu == cv {
                    comp_edges[cu].push(e.clone());
                }
            }
        }
    }

    comp_pivots
        .into_iter()
        .zip(comp_edges)
        .filter(|(_, es)| !es.is_empty())
        .collect()
}

//! Fast SpannerCG-style query operations backed by indexed SQLite tables,
//! bidirectional shortest-path BFS, and HigherGraphen cycle analysis.

use crate::error::{CodeGraphenError, Result};
use crate::model::{
    CallPathResult, CycleWitness, GraphStats, HopNode, SearchHit, SymbolBrief, SymbolContext,
    SymbolPayload,
};
use crate::storage::CodeGraphDb;
use crate::sync::CODE_SPACE_ID;
use higher_graphen_core::Id;
use higher_graphen_structure::space::CycleSearchOptions;
use std::collections::{BTreeSet, VecDeque};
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

    /// Ranked substring search with optional kind, path, and unresolved filters.
    pub fn search(
        &self,
        pattern: &str,
        kind_filter: Option<&str>,
        path_filter: Option<&str>,
        include_unresolved: bool,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        self.db
            .search_cells(pattern, kind_filter, path_filter, include_unresolved, limit)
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
        let root_id = self.db.resolve_target_cell(target)?;
        self.expand_hops(
            &root_id,
            true,
            relation_type,
            max_depth,
            false,
            include_tests,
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

    /// Computes the shortest directed path over `relation_type` using indexed bidirectional BFS.
    pub fn path(
        &self,
        from_target: &str,
        to_target: &str,
        relation_type: &str,
        max_depth: usize,
    ) -> Result<CallPathResult> {
        let from_id = self.db.resolve_target_cell(from_target)?;
        let to_id = self.db.resolve_target_cell(to_target)?;
        match self
            .db
            .find_shortest_path(&from_id, &to_id, relation_type, max_depth)?
        {
            Some((cell_ids, incidence_ids)) => {
                let nodes = self.db.load_path_nodes(&cell_ids)?;
                Ok(CallPathResult {
                    reachable: true,
                    cell_ids,
                    nodes,
                    incidence_ids,
                })
            }
            None => Ok(CallPathResult {
                reachable: false,
                cell_ids: Vec::new(),
                nodes: Vec::new(),
                incidence_ids: Vec::new(),
            }),
        }
    }

    /// Detects simple directed cycles over `relation_type` using HigherGraphen traversal.
    pub fn cycles(&self, relation_type: &str, max_cycles: usize) -> Result<Vec<CycleWitness>> {
        let store = self.db.load_relation_store(&self.space_id, relation_type)?;
        let options = CycleSearchOptions::new()
            .with_relation_type(relation_type)
            .with_max_cycles(max_cycles);
        let found = store.find_simple_cycles(&self.space_id, &options)?;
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

//! MCP tool JSON schema definitions for both `core` and `full` server presets.

use serde_json::{json, Value};

fn repo_prop() -> Value {
    json!({
        "type": "string",
        "description": "Optional repository or git worktree root path (or any path inside it) to target instead of the server default."
    })
}

pub(crate) fn core_tool_definitions() -> Value {
    json!([
        {
            "name": "codegraph_inspect",
            "description": "Search, outline, brief, or context for code symbols.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "mode": { "type": "string", "enum": ["search", "outline", "brief", "context"] },
                    "pattern": { "type": "string" },
                    "path": { "type": "string" },
                    "target": { "type": "string" },
                    "targets": { "type": "array", "items": { "type": "string" } },
                    "depth": { "type": "integer" },
                    "signatures_only": { "type": "boolean" },
                    "include_tests": { "type": "boolean" },
                    "context": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        },
        {
            "name": "codegraph_impact",
            "description": "Callers, E-Graph equiv class, indirect trait sites, minimal tests & run cmd.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "target": { "type": "string" },
                    "path": { "type": "string" },
                    "depth": { "type": "integer" },
                    "summary": { "type": "boolean" },
                    "tests_minimal": { "type": "boolean" },
                    "linked_repos": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["target"]
            }
        },
        {
            "name": "codegraph_flow",
            "description": "Shortest path, min-cut DAG + defs, cycles, or reachability verify.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "mode": { "type": "string", "enum": ["path", "cut", "cycles", "verify"] },
                    "from": { "type": "string" },
                    "to": { "type": "string" },
                    "target": { "type": "string" },
                    "before": { "type": "string" },
                    "relation": { "type": "string" },
                    "max_cycles": { "type": "integer" },
                    "paths": { "type": "array", "items": { "type": "string" } },
                    "scope_mode": { "type": "string", "enum": ["intersecting", "closed"] },
                    "depth": { "type": "integer" },
                    "include_indirect": { "type": "boolean" }
                }
            }
        },
        {
            "name": "codegraph_diff_impact",
            "description": "Compact commit/diff blast radius, file deltas, impacted crates & tests.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "targets": { "type": "array", "items": { "type": "string" } },
                    "git_diff": { "type": "string" },
                    "commit": { "type": "string" },
                    "depth": { "type": "integer" },
                    "max_tests": { "type": "integer" },
                    "summary": { "type": "boolean" },
                    "linked_repos": { "type": "array", "items": { "type": "string" } }
                }
            }
        },
        {
            "name": "codegraph_analyze",
            "description": "Overview, audit, topology, DPO scenario, evidence, or stats.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "mode": { "type": "string", "enum": ["overview", "audit", "topology", "scenario", "evidence", "stats"] },
                    "seed": { "type": "string" },
                    "level": { "type": "string" },
                    "budget": { "type": "integer" },
                    "analysis": { "type": "string" },
                    "method": { "type": "string" },
                    "weight": { "type": "string" },
                    "max_nodes": { "type": "integer" },
                    "target": { "type": "string" },
                    "scenario_mode": { "type": "string", "enum": ["what-if", "conflicts"] },
                    "ref_a": { "type": "string" },
                    "ref_b": { "type": "string" },
                    "action": { "type": "string" },
                    "format": { "type": "string" },
                    "lsp_cmd": { "type": "string" },
                    "path": { "type": "string" },
                    "paths": { "type": "array", "items": { "type": "string" } },
                    "scope_mode": { "type": "string", "enum": ["intersecting", "closed"] },
                    "check_test_coverage": { "type": "boolean" },
                    "limit": { "type": "integer" }
                }
            }
        },
        {
            "name": "codegraph_resolve",
            "description": "Accept/remove/list edge resolutions or sync index.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "action": { "type": "string", "enum": ["accept", "remove", "list", "sync"] },
                    "from": { "type": "string" },
                    "target": { "type": "string" },
                    "relation": { "type": "string" },
                    "notes": { "type": "string" },
                    "key": { "type": "string" }
                },
                "required": ["action"]
            }
        }
    ])
}

pub(crate) fn tool_definitions() -> Value {
    json!([
        {
            "name": "codegraph_sync",
            "description": "Index/sync repository into the code graph.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "lenient": { "type": "boolean" },
                    "spec_extensions": { "type": "array", "items": { "type": "string" } }
                }
            }
        },
        {
            "name": "codegraph_search",
            "description": "Ranked symbol search.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "pattern": { "type": "string" },
                    "kind": { "type": "string" },
                    "path": { "type": "string" },
                    "context": { "type": "string" },
                    "include_unresolved": { "type": "boolean" },
                    "limit": { "type": "integer" }
                },
                "required": ["pattern"]
            }
        },
        {
            "name": "codegraph_context",
            "description": "Snippet/signature and relations for symbols.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "targets": { "type": "array", "items": { "type": "string" } },
                    "signatures_only": { "type": "boolean" },
                    "include_unresolved": { "type": "boolean" },
                    "include_tests": { "type": "boolean" }
                },
                "required": ["targets"]
            }
        },
        {
            "name": "codegraph_brief",
            "description": "Snippet, neighbors, and multi-hop callers.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "target": { "type": "string" },
                    "depth": { "type": "integer" },
                    "signatures_only": { "type": "boolean" },
                    "include_tests": { "type": "boolean" }
                },
                "required": ["target"]
            }
        },
        {
            "name": "codegraph_callers",
            "description": "N-hop reverse callers by file.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "target": { "type": "string" },
                    "depth": { "type": "integer" },
                    "relation": { "type": "string" },
                    "include_tests": { "type": "boolean" }
                },
                "required": ["target"]
            }
        },
        {
            "name": "codegraph_callees",
            "description": "N-hop forward callees by file.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "target": { "type": "string" },
                    "depth": { "type": "integer" },
                    "relation": { "type": "string" },
                    "include_unresolved": { "type": "boolean" }
                },
                "required": ["target"]
            }
        },
        {
            "name": "codegraph_path",
            "description": "Shortest directed path between symbols.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "from": { "type": "string" },
                    "to": { "type": "string" },
                    "relation": { "type": "string" },
                    "max_depth": { "type": "integer" },
                    "include_indirect": { "type": "boolean" }
                },
                "required": ["from", "to"]
            }
        },
        {
            "name": "codegraph_cycles",
            "description": "Detect directed cycles (optionally scoped by path globs).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "relation": { "type": "string" },
                    "max_cycles": { "type": "integer" },
                    "paths": { "type": "array", "items": { "type": "string" } },
                    "scope_mode": { "type": "string", "enum": ["intersecting", "closed"] }
                }
            }
        },
        {
            "name": "codegraph_outline",
            "description": "List symbols in a file.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "path": { "type": "string" },
                    "signatures_only": { "type": "boolean" }
                },
                "required": ["path"]
            }
        },
        {
            "name": "codegraph_stats",
            "description": "Graph counts.",
            "inputSchema": {
                "type": "object",
                "properties": { "repo": repo_prop() }
            }
        },
        {
            "name": "codegraph_impact",
            "description": "Callers, dominators, possible-flow, VOI, minimal tests, obstructions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "target": { "type": "string" },
                    "path": { "type": "string" },
                    "depth": { "type": "integer" },
                    "max_callers": { "type": "integer" },
                    "summary": { "type": "boolean" },
                    "tests_minimal": { "type": "boolean" },
                    "linked_repos": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["target"]
            }
        },
        {
            "name": "codegraph_diff_impact",
            "description": "Change-set impact (targets/git_diff/commit) with file deltas, tests, VOI.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "targets": { "type": "array", "items": { "type": "string" } },
                    "git_diff": { "type": "string" },
                    "commit": { "type": "string" },
                    "depth": { "type": "integer" },
                    "max_tests": { "type": "integer" },
                    "summary": { "type": "boolean" },
                    "linked_repos": { "type": "array", "items": { "type": "string" } }
                }
            }
        },
        {
            "name": "codegraph_cut",
            "description": "Exact s-t min vertex-cut and articulation points between two symbols.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "from": { "type": "string" },
                    "to": { "type": "string" },
                    "depth": { "type": "integer" },
                    "include_indirect": { "type": "boolean" }
                },
                "required": ["from", "to"]
            }
        },
        {
            "name": "codegraph_overview",
            "description": "Budgeted hierarchical overview (crates/files/symbols) with loss metrics.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "seed": { "type": "string" },
                    "depth": { "type": "integer" },
                    "budget": { "type": "integer" },
                    "level": { "type": "string", "enum": ["symbols", "files", "crates", "auto"] },
                    "signatures_only": { "type": "boolean" }
                }
            }
        },
        {
            "name": "codegraph_resolve",
            "description": "Accept, remove, or list persisted edge resolutions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "action": { "type": "string", "enum": ["accept", "remove", "list"] },
                    "from": { "type": "string" },
                    "target": { "type": "string" },
                    "relation": { "type": "string" },
                    "notes": { "type": "string" },
                    "key": { "type": "string" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "codegraph_verify",
            "description": "Verify forbidden or always_before invariants over call & boundary edges. Supports single symbols or multi-cell selectors (crate:<name>, context:*, path prefix, boundary:config:, boundary:db:, unresolved:*, stdlib side-effect sinks).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "from": { "type": "string" },
                    "before": { "type": "string" },
                    "target": { "type": "string" },
                    "max_depth": { "type": "integer" },
                    "include_possible": { "type": "boolean" }
                },
                "required": ["from", "target"]
            }
        },
        {
            "name": "codegraph_audit",
            "description": "Audit graph consistency, Hodge/FCA/Sheaf health, and coverage gaps (optionally scoped by path globs).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "check_test_coverage": { "type": "boolean" },
                    "paths": { "type": "array", "items": { "type": "string" } },
                    "scope_mode": { "type": "string", "enum": ["intersecting", "closed"] }
                }
            }
        },
        {
            "name": "codegraph_scenario",
            "description": "DPO what-if removal or concurrent ref critical-pair conflict check.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "mode": { "type": "string", "enum": ["what-if", "conflicts"] },
                    "target": { "type": "string" },
                    "ref_a": { "type": "string" },
                    "ref_b": { "type": "string" }
                }
            }
        },
        {
            "name": "codegraph_topology",
            "description": "Math analysis: homology, hodge, sheaf, fca, mdl, slice, zset, dowker, egraph, cochange, dbsp, curvature, tropical.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "analysis": { "type": "string", "enum": ["homology", "hodge", "sheaf", "fca", "mdl", "slice", "zset", "dowker", "egraph", "cochange", "dbsp", "curvature", "tropical"] },
                    "target": { "type": "string" },
                    "base_ref": { "type": "string" },
                    "high_sources": { "type": "array", "items": { "type": "string" } },
                    "low_sinks": { "type": "array", "items": { "type": "string" } },
                    "sanitizers": { "type": "array", "items": { "type": "string" } },
                    "method": { "type": "string", "enum": ["forman", "ollivier", "both"] },
                    "level": { "type": "string", "enum": ["auto", "crates", "files"] },
                    "weight": { "type": "string", "enum": ["coupling", "unit"] },
                    "max_nodes": { "type": "integer" },
                    "limit": { "type": "integer" }
                },
                "required": ["analysis"]
            }
        },
        {
            "name": "codegraph_evidence",
            "description": "Ingest LCOV/SCIP/witness evidence, run on-demand LSP disambiguation, or summarize confidence.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": repo_prop(),
                    "action": { "type": "string", "enum": ["ingest", "summary", "lsp-resolve"] },
                    "format": { "type": "string", "enum": ["lcov", "trace", "scip", "scip-json", "lsp-calls", "witness", "xiryu"] },
                    "target": { "type": "string" },
                    "lsp_cmd": { "type": "string" },
                    "path": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        }
    ])
}

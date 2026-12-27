//! Binary-only CLI arguments and runner for `codegraphen topology`.

use clap::Args;
use codegraphen::{format, CodeGraphQuery, Result, TopologyOptions};
use std::path::Path;

/// Arguments for `codegraphen topology <ANALYSIS>`.
#[derive(Debug, Args)]
pub(crate) struct TopologyArgs {
    /// Analysis kind (`homology`, `hodge`, `sheaf`, `fca`, `mdl`, `slice`, `zset`, `dowker`, `egraph`, `cochange`, `dbsp`, `curvature`, `tropical`).
    pub(crate) analysis: String,
    /// Optional target symbol, crate, or file (for `mdl`, `slice`, `curvature`, `tropical`).
    #[arg(long)]
    pub(crate) target: Option<String>,
    /// Optional base git ref (for `homology` drift).
    #[arg(long)]
    pub(crate) base_ref: Option<String>,
    /// High-sensitivity sources for noninterference check (`slice` mode).
    #[arg(long = "high-source", value_delimiter = ',')]
    pub(crate) high_sources: Vec<String>,
    /// Low-sensitivity sinks for noninterference check (`slice` mode).
    #[arg(long = "low-sink", value_delimiter = ',')]
    pub(crate) low_sinks: Vec<String>,
    /// Sanitizer symbols blocking taint flow (`slice` mode).
    #[arg(long = "sanitizer", value_delimiter = ',')]
    pub(crate) sanitizers: Vec<String>,
    /// Maximum output items / subgraph cap.
    #[arg(long, default_value_t = 24)]
    pub(crate) limit: usize,
    /// Curvature estimator mode (`forman`, `ollivier`, or `both`; default `forman`).
    #[arg(long)]
    pub(crate) method: Option<String>,
    /// Dependency granularity (`auto`, `crates`, or `files`; default `auto`).
    #[arg(long)]
    pub(crate) level: Option<String>,
    /// Tropical edge weighting mode (`coupling` or `unit`; default `coupling`).
    #[arg(long)]
    pub(crate) weight: Option<String>,
    /// Maximum nodes extracted for bounded Ollivier-Ricci curvature (clamped `4..=64`, default `64`).
    #[arg(long = "max-nodes")]
    pub(crate) max_nodes: Option<usize>,
}

/// Executes `codegraphen topology` and renders JSON or compact text output.
pub(crate) fn run_topology(db_path: &Path, json: bool, args: &TopologyArgs) -> Result<()> {
    codegraphen::verify::ensure_db_exists(db_path)?;
    let query = CodeGraphQuery::open_read_only(db_path)?;
    let report = query.topology_with_options(&TopologyOptions {
        analysis: args.analysis.clone(),
        target: args.target.clone(),
        base_ref: args.base_ref.clone(),
        high_sources: args.high_sources.clone(),
        low_sinks: args.low_sinks.clone(),
        sanitizers: args.sanitizers.clone(),
        limit: args.limit,
        method: args.method.clone(),
        level: args.level.clone(),
        weight: args.weight.clone(),
        max_nodes: args.max_nodes,
    })?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{}", format::format_topology(&report));
    }
    Ok(())
}

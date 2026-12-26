//! Optional repository configuration loaded from `.codegraphen.toml`.

use std::fs;
use std::path::Path;

/// Default specification/documentation extensions indexed in `context:spec`.
pub const DEFAULT_SPEC_EXTENSIONS: &[&str] = &["md", "xry", "dsl", "sqlm", "aflow", "xrytt"];

/// Architecture invariant rule declared under `[[invariants]]` in `.codegraphen.toml`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvariantRuleConfig {
    /// Stable rule identifier.
    pub id: String,
    /// Rule kind (`"forbidden"`, `"always_before"`, or `"acyclic"`).
    pub kind: String,
    /// Source selector (path prefix, `crate:<name>`, `context:*`, or symbol name/ID).
    pub from: Option<String>,
    /// Target / sink selector (`"forbidden"` and `"always_before"`).
    pub to: Option<String>,
    /// Required guard selector (`"always_before"`).
    pub guard: Option<String>,
    /// Optional scope selector (`"acyclic"`).
    pub scope: Option<String>,
    /// Severity label (`"low"`, `"medium"`, `"high"`, `"critical"`).
    pub severity: String,
    /// Maximum traversal depth for model checking.
    pub max_depth: usize,
}

impl Default for InvariantRuleConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            kind: "forbidden".to_owned(),
            from: None,
            to: None,
            guard: None,
            scope: None,
            severity: "high".to_owned(),
            max_depth: 8,
        }
    }
}

/// Per-repository indexing configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RepoConfig {
    /// Extensions (lowercase, without leading dot) routed to spec/doc analyzers.
    pub spec_extensions: Vec<String>,
    /// Optional architecture invariant rules from `[[invariants]]`.
    pub invariants: Vec<InvariantRuleConfig>,
    /// Optional linked downstream/peer repository paths for federated impact lookup.
    pub linked_repos: Vec<String>,
    /// Auto-discover local evidence files (`.codegraphen/evidence/*.json`, SCIP, lcov, trace) on sync.
    pub auto_discover_evidence: bool,
    /// Auto-discover sibling and `Cargo.toml` path-dep repositories with `.codegraphen/index.db`.
    pub auto_discover_federation: bool,
}

impl Default for RepoConfig {
    fn default() -> Self {
        Self {
            spec_extensions: DEFAULT_SPEC_EXTENSIONS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            invariants: Vec::new(),
            linked_repos: Vec::new(),
            auto_discover_evidence: true,
            auto_discover_federation: true,
        }
    }
}

impl RepoConfig {
    /// Loads `<repo_root>/.codegraphen.toml` (when present) and merges defaults
    /// plus CLI/MCP `extra_spec_exts`.
    #[must_use]
    pub fn load(repo_root: &Path, extra_spec_exts: &[String]) -> Self {
        let mut exts = Self::default().spec_extensions;
        let mut invariants = Vec::new();
        let mut linked_repos = Vec::new();
        let mut auto_discover_evidence = true;
        let mut auto_discover_federation = true;
        let config_path = repo_root.join(".codegraphen.toml");
        if let Ok(content) = fs::read_to_string(config_path) {
            for ext in parse_spec_extensions_toml(&content) {
                push_normalized_ext(&mut exts, &ext);
            }
            invariants = parse_invariants_toml(&content);
            linked_repos = parse_string_array_toml(&content, "federation", "linked_repos");
            if let Some(val) = parse_bool_toml(&content, "sync", "auto_discover") {
                auto_discover_evidence = val;
            }
            if let Some(val) = parse_bool_toml(&content, "federation", "auto_discover") {
                auto_discover_federation = val;
            }
        }
        for ext in extra_spec_exts {
            push_normalized_ext(&mut exts, ext);
        }
        Self {
            spec_extensions: exts,
            invariants,
            linked_repos,
            auto_discover_evidence,
            auto_discover_federation,
        }
    }
}

/// Minimal zero-dependency parser for `[[invariants]]` array-of-tables entries.
fn parse_invariants_toml(content: &str) -> Vec<InvariantRuleConfig> {
    let mut rules = Vec::new();
    let mut current: Option<InvariantRuleConfig> = None;
    for raw_line in content.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line == "[[invariants]]" {
            if let Some(rule) = current.take() {
                if !rule.id.is_empty() {
                    rules.push(rule);
                }
            }
            current = Some(InvariantRuleConfig::default());
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if let Some(rule) = current.take() {
                if !rule.id.is_empty() {
                    rules.push(rule);
                }
            }
            continue;
        }
        let Some(ref mut rule) = current else {
            continue;
        };
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        let val = raw_val.trim().trim_matches('"').trim_matches('\'').trim();
        match key {
            "id" => rule.id = val.to_owned(),
            "kind" => rule.kind = val.to_ascii_lowercase(),
            "from" => rule.from = (!val.is_empty()).then(|| val.to_owned()),
            "to" => rule.to = (!val.is_empty()).then(|| val.to_owned()),
            "guard" => rule.guard = (!val.is_empty()).then(|| val.to_owned()),
            "scope" => rule.scope = (!val.is_empty()).then(|| val.to_owned()),
            "severity" => rule.severity = val.to_ascii_lowercase(),
            "max_depth" => {
                if let Ok(parsed) = val.parse::<usize>() {
                    rule.max_depth = parsed.max(1);
                }
            }
            _ => {}
        }
    }
    if let Some(rule) = current {
        if !rule.id.is_empty() {
            rules.push(rule);
        }
    }
    rules
}

fn push_normalized_ext(out: &mut Vec<String>, raw: &str) {
    let cleaned = raw.trim().trim_start_matches('.').to_ascii_lowercase();
    if !cleaned.is_empty() && !out.contains(&cleaned) {
        out.push(cleaned);
    }
}

/// Minimal zero-dependency parser for `[spec]\nextensions = ["md", "xry", "fsl"]`.
fn parse_spec_extensions_toml(content: &str) -> Vec<String> {
    parse_string_array_toml(content, "spec", "extensions")
}

/// Minimal zero-dependency parser for `[<section>]\n<field> = ["a", "b"]`.
fn parse_string_array_toml(content: &str, target_section: &str, target_key: &str) -> Vec<String> {
    let mut in_section = false;
    let mut collecting_array = false;
    let mut buf = String::new();
    for raw_line in content.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = line[1..line.len() - 1].trim();
            in_section = section == target_section;
            collecting_array = false;
            continue;
        }
        if !in_section {
            continue;
        }
        if collecting_array {
            buf.push(' ');
            buf.push_str(line);
            if line.contains(']') {
                break;
            }
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            if key.trim() == target_key {
                buf.push_str(val.trim());
                if val.contains(']') {
                    break;
                }
                collecting_array = true;
            }
        }
    }
    let Some(start) = buf.find('[') else {
        return Vec::new();
    };
    let Some(end) = buf[start..].find(']') else {
        return Vec::new();
    };
    let inner = &buf[start + 1..start + end];
    inner
        .split(',')
        .map(|item| item.trim().trim_matches('"').trim_matches('\'').to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Minimal zero-dependency parser for `[<section>]\n<key> = true|false`.
fn parse_bool_toml(content: &str, target_section: &str, target_key: &str) -> Option<bool> {
    let mut in_section = false;
    for raw_line in content.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = line[1..line.len() - 1].trim();
            in_section = section == target_section;
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            if key.trim() == target_key {
                return match val.trim() {
                    "true" => Some(true),
                    "false" => Some(false),
                    _ => None,
                };
            }
        }
    }
    None
}

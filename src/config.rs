//! Optional repository configuration loaded from `.codegraphen.toml`.

use crate::error::{CodeGraphenError, Result};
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
    /// Non-fatal syntax or schema warnings discovered while parsing `.codegraphen.toml`.
    pub warnings: Vec<String>,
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
            warnings: Vec::new(),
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
        let mut warnings = Vec::new();
        let config_path = repo_root.join(".codegraphen.toml");
        if config_path.exists() {
            match fs::read_to_string(&config_path) {
                Ok(content) => {
                    warnings = validate_config_toml(&content);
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
                Err(err) => {
                    warnings.push(format!("failed to read .codegraphen.toml: {err}"));
                }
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
            warnings,
        }
    }

    /// Loads `<repo_root>/.codegraphen.toml` strictly, returning an error when
    /// syntax or schema warnings are present.
    pub fn load_strict(repo_root: &Path, extra_spec_exts: &[String]) -> Result<Self> {
        let cfg = Self::load(repo_root, extra_spec_exts);
        if !cfg.warnings.is_empty() {
            return Err(CodeGraphenError::InvalidInput(format!(
                "invalid .codegraphen.toml: {}",
                cfg.warnings.join("; ")
            )));
        }
        Ok(cfg)
    }

    /// Loads `[[invariants]]` strictly when `repo_root` is `Some`, returning an empty list for `None`.
    pub fn load_invariants_strict(repo_root: Option<&Path>) -> Result<Vec<InvariantRuleConfig>> {
        match repo_root {
            Some(root) => Ok(Self::load_strict(root, &[])?.invariants),
            None => Ok(Vec::new()),
        }
    }

    /// Converts config warnings into [`crate::model::ParseWarning`] entries.
    #[must_use]
    pub fn parse_warnings(&self) -> Vec<crate::model::ParseWarning> {
        self.warnings
            .iter()
            .map(|reason| crate::model::ParseWarning {
                rel_path: ".codegraphen.toml".to_owned(),
                reason: reason.clone(),
            })
            .collect()
    }
}

/// Strips a `#` comment outside single/double quoted strings.
fn strip_toml_comment(raw: &str) -> &str {
    let bytes = raw.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            continue;
        }
        match b {
            b'"' => in_double = true,
            b'\'' => in_single = true,
            b'#' => return &raw[..i],
            _ => {}
        }
    }
    raw
}

#[derive(Default)]
struct InvariantDraft {
    start_line: usize,
    id: Option<String>,
    kind: Option<String>,
    from: Option<String>,
    to: Option<String>,
    guard: Option<String>,
}

impl InvariantDraft {
    fn finalize(&mut self, warnings: &mut Vec<String>) {
        let start = self.start_line;
        if self.id.as_deref().is_none_or(str::is_empty) {
            warnings.push(format!("line {start}: [[invariants]] entry missing `id`"));
        }
        let kind = self.kind.as_deref().unwrap_or("forbidden");
        match kind {
            "forbidden" => {
                if self.from.as_deref().is_none_or(str::is_empty) {
                    warnings.push(format!(
                        "line {start}: [[invariants]] forbidden rule missing `from`"
                    ));
                }
                if self.to.as_deref().is_none_or(str::is_empty) {
                    warnings.push(format!(
                        "line {start}: [[invariants]] forbidden rule missing `to`"
                    ));
                }
            }
            "always_before" => {
                if self.from.as_deref().is_none_or(str::is_empty) {
                    warnings.push(format!(
                        "line {start}: [[invariants]] always_before rule missing `from`"
                    ));
                }
                if self.guard.as_deref().is_none_or(str::is_empty) {
                    warnings.push(format!(
                        "line {start}: [[invariants]] always_before rule missing `guard`"
                    ));
                }
                if self.to.as_deref().is_none_or(str::is_empty) {
                    warnings.push(format!(
                        "line {start}: [[invariants]] always_before rule missing `to`"
                    ));
                }
            }
            _ => {}
        }
        *self = Self::default();
    }
}

fn looks_like_section_header(line: &str) -> bool {
    let inner = if let Some(s) = line
        .strip_prefix("[[")
        .and_then(|rest| rest.strip_suffix("]]"))
    {
        s.trim()
    } else if let Some(s) = line
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        s.trim()
    } else {
        return false;
    };
    !inner.is_empty()
        && inner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn validate_array_field(val: &str, lineno: usize, field: &str, warnings: &mut Vec<String>) -> bool {
    if !val.starts_with('[') {
        warnings.push(format!(
            "line {lineno}: invalid array `{val}` for {field} (expected `[...]`)"
        ));
        return false;
    }
    if let Some(end) = val.find(']') {
        let inner = val[1..end].trim();
        if !inner.is_empty() {
            for item in inner.split(',') {
                let t = item.trim();
                if t.is_empty() {
                    continue;
                }
                let quoted = (t.starts_with('"') && t.ends_with('"') && t.len() >= 2)
                    || (t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2);
                if !quoted {
                    warnings.push(format!(
                        "line {lineno}: non-string array element `{t}` for {field}"
                    ));
                }
            }
        }
        let trailing = val[end + 1..].trim();
        if !trailing.is_empty() {
            warnings.push(format!(
                "line {lineno}: unexpected trailing content `{trailing}` for {field}"
            ));
        }
        return false;
    }
    true
}

fn validate_config_toml(content: &str) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut section = String::new();
    let mut collecting_array = false;
    let mut array_start_line = 0usize;
    let mut array_field = String::new();
    let mut inv_draft = InvariantDraft::default();

    for (idx, raw_line) in content.lines().enumerate() {
        let lineno = idx + 1;
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if collecting_array {
            if looks_like_section_header(line) || (line.starts_with('[') && !line.contains(']')) {
                warnings.push(format!(
                    "line {array_start_line}: unclosed array for {array_field} before line {lineno}"
                ));
                collecting_array = false;
            } else if line.contains(']') {
                collecting_array = false;
                continue;
            } else {
                continue;
            }
        }
        if line.starts_with('[') {
            if section == "invariants" {
                inv_draft.finalize(&mut warnings);
            }
            if let Some(inner) = line
                .strip_prefix("[[")
                .and_then(|rest| rest.strip_suffix("]]"))
            {
                let name = inner.trim();
                if name != "invariants" {
                    warnings.push(format!(
                        "line {lineno}: unknown array-of-tables section [[{name}]]"
                    ));
                }
                section = name.to_owned();
                inv_draft = InvariantDraft {
                    start_line: lineno,
                    ..InvariantDraft::default()
                };
            } else if let Some(inner) = line
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
            {
                let name = inner.trim();
                if name.is_empty() || name.contains('=') || name.contains('[') || name.contains(']')
                {
                    warnings.push(format!("line {lineno}: malformed section header `{line}`"));
                    section = "__invalid__".to_owned();
                } else if !matches!(name, "spec" | "sync" | "federation") {
                    warnings.push(format!("line {lineno}: unknown section [{name}]"));
                    section = name.to_owned();
                } else {
                    section = name.to_owned();
                }
            } else {
                warnings.push(format!("line {lineno}: malformed section header `{line}`"));
                section = "__invalid__".to_owned();
            }
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            warnings.push(format!(
                "line {lineno}: expected `key = value`, got `{line}`"
            ));
            continue;
        };
        let key = raw_key.trim();
        let val = raw_val.trim();
        if key.is_empty() {
            warnings.push(format!("line {lineno}: empty key in `{line}`"));
            continue;
        }
        let cleaned = val.trim_matches('"').trim_matches('\'').trim();
        let mut is_array_field = false;
        match section.as_str() {
            "" => {
                if key == "spec_extensions" {
                    is_array_field = true;
                    if validate_array_field(val, lineno, "spec_extensions", &mut warnings) {
                        collecting_array = true;
                        array_start_line = lineno;
                        array_field = "spec_extensions".to_owned();
                    }
                } else {
                    warnings.push(format!("line {lineno}: unknown top-level key `{key}`"));
                }
            }
            "spec" => {
                if key == "extensions" {
                    is_array_field = true;
                    if validate_array_field(val, lineno, "[spec].extensions", &mut warnings) {
                        collecting_array = true;
                        array_start_line = lineno;
                        array_field = "[spec].extensions".to_owned();
                    }
                } else {
                    warnings.push(format!("line {lineno}: unknown key `{key}` in [spec]"));
                }
            }
            "sync" => {
                if key != "auto_discover" {
                    warnings.push(format!("line {lineno}: unknown key `{key}` in [sync]"));
                } else if !matches!(val, "true" | "false") {
                    warnings.push(format!(
                        "line {lineno}: invalid boolean `{val}` for [sync].auto_discover"
                    ));
                }
            }
            "federation" => match key {
                "linked_repos" => {
                    is_array_field = true;
                    if validate_array_field(val, lineno, "[federation].linked_repos", &mut warnings)
                    {
                        collecting_array = true;
                        array_start_line = lineno;
                        array_field = "[federation].linked_repos".to_owned();
                    }
                }
                "auto_discover" => {
                    if !matches!(val, "true" | "false") {
                        warnings.push(format!(
                            "line {lineno}: invalid boolean `{val}` for [federation].auto_discover"
                        ));
                    }
                }
                _ => warnings.push(format!(
                    "line {lineno}: unknown key `{key}` in [federation]"
                )),
            },
            "invariants" => match key {
                "id" => {
                    if !cleaned.is_empty() {
                        inv_draft.id = Some(cleaned.to_owned());
                    }
                }
                "kind" => {
                    let lower = cleaned.to_ascii_lowercase();
                    if matches!(lower.as_str(), "forbidden" | "always_before" | "acyclic") {
                        inv_draft.kind = Some(lower);
                    } else {
                        warnings.push(format!("line {lineno}: invalid invariant kind `{cleaned}`"));
                    }
                }
                "from" => inv_draft.from = Some(cleaned.to_owned()),
                "to" => inv_draft.to = Some(cleaned.to_owned()),
                "guard" => inv_draft.guard = Some(cleaned.to_owned()),
                "scope" => {}
                "severity" => {
                    if !matches!(
                        cleaned.to_ascii_lowercase().as_str(),
                        "low" | "medium" | "high" | "critical"
                    ) {
                        warnings.push(format!(
                            "line {lineno}: invalid invariant severity `{cleaned}`"
                        ));
                    }
                }
                "max_depth" => {
                    if cleaned.parse::<usize>().ok().is_none_or(|n| n == 0) {
                        warnings.push(format!(
                            "line {lineno}: invalid max_depth `{cleaned}` (expected integer >= 1)"
                        ));
                    }
                }
                _ => warnings.push(format!(
                    "line {lineno}: unknown key `{key}` in [[invariants]]"
                )),
            },
            _ => {}
        }
        if !is_array_field && val.starts_with('[') && !val.contains(']') {
            collecting_array = true;
            array_start_line = lineno;
            array_field = key.to_owned();
        }
    }
    if collecting_array {
        warnings.push(format!(
            "line {array_start_line}: unclosed array literal for {array_field}"
        ));
    }
    if section == "invariants" {
        inv_draft.finalize(&mut warnings);
    }
    warnings
}

/// Minimal zero-dependency parser for `[[invariants]]` array-of-tables entries.
fn parse_invariants_toml(content: &str) -> Vec<InvariantRuleConfig> {
    let mut rules = Vec::new();
    let mut current: Option<InvariantRuleConfig> = None;
    for raw_line in content.lines() {
        let line = strip_toml_comment(raw_line).trim();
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

/// Minimal zero-dependency parser for `[spec]\nextensions = ...` and top-level `spec_extensions = ...`.
fn parse_spec_extensions_toml(content: &str) -> Vec<String> {
    let mut out = parse_string_array_toml(content, "", "spec_extensions");
    out.extend(parse_string_array_toml(content, "spec", "extensions"));
    out
}

/// Minimal zero-dependency parser for `[<section>]\n<field> = ["a", "b"]` (`""` for top-level).
fn parse_string_array_toml(content: &str, target_section: &str, target_key: &str) -> Vec<String> {
    let mut in_section = target_section.is_empty();
    let mut collecting_array = false;
    let mut buf = String::new();
    for raw_line in content.lines() {
        let line = strip_toml_comment(raw_line).trim();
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
        let line = strip_toml_comment(raw_line).trim();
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

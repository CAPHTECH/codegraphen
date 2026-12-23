//! Optional repository configuration loaded from `.codegraphen.toml`.

use std::fs;
use std::path::Path;

/// Default specification/documentation extensions indexed in `context:spec`.
pub const DEFAULT_SPEC_EXTENSIONS: &[&str] = &["md", "xry"];

/// Per-repository indexing configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RepoConfig {
    /// Extensions (lowercase, without leading dot) routed to spec/doc analyzers.
    pub spec_extensions: Vec<String>,
}

impl Default for RepoConfig {
    fn default() -> Self {
        Self {
            spec_extensions: DEFAULT_SPEC_EXTENSIONS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        }
    }
}

impl RepoConfig {
    /// Loads `<repo_root>/.codegraphen.toml` (when present) and merges defaults
    /// plus CLI/MCP `extra_spec_exts`.
    #[must_use]
    pub fn load(repo_root: &Path, extra_spec_exts: &[String]) -> Self {
        let mut exts = Self::default().spec_extensions;
        let config_path = repo_root.join(".codegraphen.toml");
        if let Ok(content) = fs::read_to_string(config_path) {
            for ext in parse_spec_extensions_toml(&content) {
                push_normalized_ext(&mut exts, &ext);
            }
        }
        for ext in extra_spec_exts {
            push_normalized_ext(&mut exts, ext);
        }
        Self {
            spec_extensions: exts,
        }
    }
}

fn push_normalized_ext(out: &mut Vec<String>, raw: &str) {
    let cleaned = raw.trim().trim_start_matches('.').to_ascii_lowercase();
    if !cleaned.is_empty() && !out.contains(&cleaned) {
        out.push(cleaned);
    }
}

/// Minimal zero-dependency parser for `[spec]\nextensions = ["md", "xry", "fsl"]`.
fn parse_spec_extensions_toml(content: &str) -> Vec<String> {
    let mut in_spec = false;
    let mut collecting_array = false;
    let mut buf = String::new();
    for raw_line in content.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = line[1..line.len() - 1].trim();
            in_spec = section == "spec";
            collecting_array = false;
            continue;
        }
        if !in_spec {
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
            if key.trim() == "extensions" {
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

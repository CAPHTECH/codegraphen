//! Manifest dependency gating and comment-safe import/qualified-path indexing
//! for cross-repository federation (`src/federation.rs`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Discovers mapping `member_rel_prefix -> crate_package_name` from `Cargo.toml`.
pub(crate) fn discover_upstream_crate_map(repo_root: &Path) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let root_toml = repo_root.join("Cargo.toml");
    let Ok(content) = std::fs::read_to_string(&root_toml) else {
        return map;
    };
    if let Some(pkg) = parse_package_name(&content) {
        map.insert(String::new(), pkg);
    }
    for member in parse_workspace_members(&content) {
        let m_norm = member.trim_matches('/').to_owned();
        if m_norm.is_empty() || m_norm.contains('*') {
            continue;
        }
        let m_toml = repo_root.join(&m_norm).join("Cargo.toml");
        if let Ok(m_content) = std::fs::read_to_string(&m_toml) {
            if let Some(pkg) = parse_package_name(&m_content) {
                map.insert(m_norm, pkg);
            }
        }
    }
    map
}

/// Resolves the owning crate package name for `rel_path` using the longest prefix match.
pub(crate) fn crate_for_rel_path(
    crate_map: &BTreeMap<String, String>,
    rel_path: &str,
) -> Option<String> {
    let mut best: Option<(&str, &str)> = None;
    for (prefix, pkg) in crate_map {
        if prefix.is_empty() {
            continue;
        }
        let matches = rel_path == prefix
            || rel_path
                .strip_prefix(prefix.as_str())
                .is_some_and(|rest| rest.starts_with('/'));
        if matches && best.is_none_or(|(p, _)| prefix.len() > p.len()) {
            best = Some((prefix.as_str(), pkg.as_str()));
        }
    }
    if let Some((_, pkg)) = best {
        return Some(pkg.to_owned());
    }
    if let Some(root_pkg) = crate_map.get("") {
        return Some(root_pkg.clone());
    }
    rel_path
        .strip_prefix("crates/")
        .and_then(|r| r.split('/').next())
        .map(str::to_owned)
}

/// Discovers normalized dependency crate names declared in `linked_root/Cargo.toml`
/// (and any workspace member `Cargo.toml`). Returns `None` when no `Cargo.toml` exists.
pub(crate) fn discover_downstream_deps(linked_root: &Path) -> Option<BTreeSet<String>> {
    let root_toml = linked_root.join("Cargo.toml");
    let content = std::fs::read_to_string(&root_toml).ok()?;
    let mut deps = BTreeSet::new();
    collect_deps_from_toml(&content, &mut deps);
    for member in parse_workspace_members(&content) {
        let m_norm = member.trim_matches('/');
        if m_norm.is_empty() || m_norm.contains('*') {
            continue;
        }
        if let Ok(m_content) = std::fs::read_to_string(linked_root.join(m_norm).join("Cargo.toml"))
        {
            collect_deps_from_toml(&m_content, &mut deps);
        }
    }
    Some(deps)
}

/// Includes `Cargo.toml` size/mtime in federation sync fingerprints.
pub(crate) fn manifest_fingerprint_part(root: &Path) -> String {
    let path = root.join("Cargo.toml");
    let Ok(meta) = std::fs::metadata(path) else {
        return "0:0".to_owned();
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    format!("{}:{mtime}", meta.len())
}

/// Normalized import and qualified-path index parsed from a single downstream source file.
#[derive(Default)]
pub(crate) struct FileImportIndex {
    imported_crates: BTreeSet<String>,
    crate_symbols: BTreeMap<String, BTreeSet<String>>,
    crate_globs: BTreeSet<String>,
}

impl FileImportIndex {
    /// Reads and indexes `path` while stripping line/block comments outside string literals.
    pub(crate) fn from_file(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let mut idx = Self::default();
        if ext == "py" || ext == "pyi" {
            idx.parse_python(&raw);
            return idx;
        }
        let cleaned = strip_c_style_comments(&raw);
        if matches!(
            ext.as_str(),
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts"
        ) {
            idx.parse_js_ts(&cleaned);
            return idx;
        }
        idx.parse_rust(&cleaned);
        idx
    }

    /// Returns true when this file imports or qualifies `short_name` (or its `receiver_type`)
    /// from one of the normalized crate identifiers in `crate_idents`.
    pub(crate) fn matches_symbol(
        &self,
        crate_idents: &BTreeSet<String>,
        short_name: &str,
        receiver_type: Option<&str>,
    ) -> bool {
        if crate_idents.is_empty() {
            return true;
        }
        for cid in crate_idents {
            if !self.imported_crates.contains(cid) {
                continue;
            }
            if self.crate_globs.contains(cid) {
                return true;
            }
            if let Some(syms) = self.crate_symbols.get(cid) {
                if syms.contains(short_name) {
                    return true;
                }
                if receiver_type.is_some_and(|ty| syms.contains(ty)) {
                    return true;
                }
            }
        }
        false
    }

    fn record_crate_sym(&mut self, crate_ident: &str, sym: &str) {
        let norm = norm_crate_ident(crate_ident);
        if norm.is_empty() || is_builtin_root(&norm) {
            return;
        }
        self.imported_crates.insert(norm.clone());
        if sym == "*" {
            self.crate_globs.insert(norm);
        } else if is_ident(sym) {
            self.crate_symbols
                .entry(norm)
                .or_default()
                .insert(sym.to_owned());
        }
    }

    fn parse_rust(&mut self, src: &str) {
        // 1. Parse `use ...;` statements (including multi-line braces).
        let mut rest = src;
        while let Some(pos) = rest.find("use ") {
            let before = rest[..pos].bytes().next_back();
            let valid_start =
                before.is_none_or(|b| b.is_ascii_whitespace() || b == b';' || b == b'{');
            let after_kw = &rest[pos + 4..];
            if valid_start {
                if let Some(semi) = after_kw.find(';') {
                    self.parse_rust_use_tree(&after_kw[..semi]);
                    rest = &after_kw[semi + 1..];
                    continue;
                }
            }
            rest = after_kw;
        }

        // 2. Parse inline qualified paths `<crate>::<seg>(::<seg>)*`.
        let bytes = src.as_bytes();
        let mut i = 0usize;
        while i + 2 < bytes.len() {
            if bytes[i] == b':' && bytes[i + 1] == b':' {
                let mut s = i;
                while s > 0 && is_ident_byte(bytes[s - 1]) {
                    s -= 1;
                }
                let root = &src[s..i];
                let mut segs = Vec::new();
                let mut j = i;
                while j + 2 <= bytes.len() && bytes[j] == b':' && bytes[j + 1] == b':' {
                    let k_start = j + 2;
                    let mut k = k_start;
                    while k < bytes.len() && is_ident_byte(bytes[k]) {
                        k += 1;
                    }
                    if k > k_start {
                        segs.push(&src[k_start..k]);
                    }
                    j = k;
                }
                if !root.is_empty() && !is_builtin_root(&norm_crate_ident(root)) && !segs.is_empty()
                {
                    for seg in segs {
                        self.record_crate_sym(root, seg);
                    }
                }
                i = j.max(i + 2);
                continue;
            }
            i += 1;
        }
    }

    fn parse_rust_use_tree(&mut self, tree: &str) {
        let trimmed = tree.trim().trim_start_matches("::");
        let Some((root_raw, tail)) = trimmed.split_once("::") else {
            return;
        };
        let root = root_raw.trim();
        if !is_ident(root) || is_builtin_root(&norm_crate_ident(root)) {
            return;
        }
        let mut leaves = Vec::new();
        collect_use_leaves(tail, &mut leaves);
        for leaf in leaves {
            self.record_crate_sym(root, &leaf);
        }
    }

    fn parse_python(&mut self, src: &str) {
        for line in src.lines() {
            let t = line.split('#').next().unwrap_or("").trim();
            if let Some(rest) = t.strip_prefix("from ") {
                if let Some((mod_part, imp_part)) = rest.split_once(" import ") {
                    let root = mod_part
                        .trim()
                        .trim_start_matches('.')
                        .split('.')
                        .next()
                        .unwrap_or("");
                    for item in imp_part.split(',') {
                        let sym = item.split_whitespace().next().unwrap_or("");
                        if !sym.is_empty() {
                            self.record_crate_sym(root, sym);
                        }
                    }
                }
            }
        }
    }

    fn parse_js_ts(&mut self, src: &str) {
        for line in src.lines() {
            let t = line.trim();
            if !t.starts_with("import ") {
                continue;
            }
            if let (Some(lb), Some(rb), Some(fr)) = (t.find('{'), t.find('}'), t.find(" from ")) {
                let pkg = t[fr + 6..]
                    .trim()
                    .trim_matches(|c: char| matches!(c, '\'' | '"' | ';'));
                let root = pkg.split('/').next().unwrap_or(pkg);
                for item in t[lb + 1..rb].split(',') {
                    let sym = item.split_whitespace().next().unwrap_or("");
                    if !sym.is_empty() {
                        self.record_crate_sym(root, sym);
                    }
                }
            }
        }
    }
}

fn collect_use_leaves(expr: &str, out: &mut Vec<String>) {
    let mut buf = String::new();
    let mut depth = 0usize;
    let chars: Vec<char> = expr.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '{' => {
                if depth == 0 {
                    buf.clear();
                } else {
                    buf.push('{');
                }
                depth += 1;
            }
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    collect_use_leaves(&buf, out);
                    buf.clear();
                } else {
                    buf.push('}');
                }
            }
            ',' if depth == 0 => {
                push_use_leaf(&buf, out);
                buf.clear();
            }
            c => buf.push(c),
        }
        i += 1;
    }
    push_use_leaf(&buf, out);
}

fn push_use_leaf(segment: &str, out: &mut Vec<String>) {
    let cleaned = segment.split(" as ").next().unwrap_or(segment).trim();
    if cleaned.is_empty() || cleaned == "self" {
        return;
    }
    let last = cleaned.rsplit("::").next().unwrap_or(cleaned).trim();
    if last == "*" || is_ident(last) {
        out.push(last.to_owned());
    }
}

fn strip_c_style_comments(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                if b[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(b.len());
            out.push(' ');
            continue;
        }
        if b[i] == b'"' {
            out.push('"');
            i += 1;
            while i < b.len() {
                let c = b[i] as char;
                out.push(c);
                i += 1;
                if c == '\\' && i < b.len() {
                    out.push(b[i] as char);
                    i += 1;
                } else if c == '"' {
                    break;
                }
            }
            continue;
        }
        out.push(b[i] as char);
        i += 1;
    }
    out
}

fn parse_package_name(content: &str) -> Option<String> {
    let mut in_pkg = false;
    for line in content.lines() {
        let t = line.split('#').next().unwrap_or("").trim();
        if t.starts_with('[') && t.ends_with(']') {
            in_pkg = t == "[package]";
            continue;
        }
        if in_pkg {
            if let Some(rest) = t.strip_prefix("name") {
                if let Some(val) = rest.trim_start().strip_prefix('=') {
                    let name = val.trim().trim_matches(|c: char| c == '"' || c == '\'');
                    if !name.is_empty() {
                        return Some(name.to_owned());
                    }
                }
            }
        }
    }
    None
}

fn parse_workspace_members(content: &str) -> Vec<String> {
    let mut in_ws = false;
    let mut in_arr = false;
    let mut out = Vec::new();
    for line in content.lines() {
        let t = line.split('#').next().unwrap_or("").trim();
        if t.starts_with('[') && t.ends_with(']') && !in_arr {
            in_ws = t == "[workspace]";
            continue;
        }
        if !in_ws {
            continue;
        }
        let body = if in_arr {
            t
        } else if let Some(rest) = t.strip_prefix("members") {
            let Some(rhs) = rest.trim_start().strip_prefix('=') else {
                continue;
            };
            in_arr = true;
            rhs.trim()
        } else {
            continue;
        };
        extract_quoted_strings(body, &mut out);
        if body.contains(']') {
            in_arr = false;
        }
    }
    out
}

fn collect_deps_from_toml(content: &str, out: &mut BTreeSet<String>) {
    let mut in_deps = false;
    for line in content.lines() {
        let t = line.split('#').next().unwrap_or("").trim();
        if t.starts_with('[') && t.ends_with(']') {
            let sec = t.trim_matches(|c| c == '[' || c == ']').trim();
            in_deps = matches!(
                sec,
                "dependencies"
                    | "dev-dependencies"
                    | "build-dependencies"
                    | "workspace.dependencies"
            ) || sec.ends_with(".dependencies")
                || sec.ends_with(".dev-dependencies");
            continue;
        }
        if !in_deps || t.is_empty() {
            continue;
        }
        if let Some((key_raw, rhs)) = t.split_once('=') {
            let key = key_raw.trim().trim_matches(|c| c == '"' || c == '\'');
            if !key.is_empty() {
                insert_crate_variants(key, out);
            }
            if let Some(pkg_pos) = rhs.find("package") {
                let after = &rhs[pkg_pos + 7..];
                if let Some(eq) = after.trim_start().strip_prefix('=') {
                    let mut quoted = Vec::new();
                    extract_quoted_strings(eq, &mut quoted);
                    if let Some(pkg) = quoted.first() {
                        insert_crate_variants(pkg, out);
                    }
                }
            }
        }
    }
}

fn insert_crate_variants(name: &str, out: &mut BTreeSet<String>) {
    let lower = name.trim().to_ascii_lowercase();
    if !lower.is_empty() {
        out.insert(lower.replace('-', "_"));
        out.insert(lower);
    }
}

fn extract_quoted_strings(text: &str, out: &mut Vec<String>) {
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '"' || c == '\'' {
            let mut s = String::new();
            for inner in chars.by_ref() {
                if inner == c {
                    break;
                }
                s.push(inner);
            }
            if !s.is_empty() {
                out.push(s);
            }
        }
    }
}

pub(crate) fn norm_crate_ident(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace('-', "_")
}

fn is_builtin_root(norm: &str) -> bool {
    matches!(norm, "crate" | "self" | "super" | "std" | "core" | "alloc")
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_ident(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(is_ident_byte)
}

/// Discovers external sibling and `Cargo.toml` path-dependency repositories that
/// already contain a `.codegraphen/index.db` (zero-config federation).
pub(crate) fn discover_auto_linked_repos(repo_root: &Path) -> Vec<String> {
    let Ok(root_canon) = repo_root.canonicalize() else {
        return Vec::new();
    };
    let mut found: BTreeMap<std::path::PathBuf, String> = BTreeMap::new();

    // 1. External `path = "..."` dependencies declared in Cargo.toml / workspace members.
    let mut manifests = vec![repo_root.join("Cargo.toml")];
    if let Ok(root_toml) = std::fs::read_to_string(&manifests[0]) {
        for member in parse_workspace_members(&root_toml) {
            let m_norm = member.trim_matches('/');
            if !m_norm.is_empty() && !m_norm.contains('*') {
                manifests.push(repo_root.join(m_norm).join("Cargo.toml"));
            }
        }
    }
    for manifest in &manifests {
        let Ok(content) = std::fs::read_to_string(manifest) else {
            continue;
        };
        let Some(base_dir) = manifest.parent() else {
            continue;
        };
        for raw_dep in extract_dep_paths_from_toml(&content) {
            let dep_dir = base_dir.join(raw_dep);
            if !dep_dir.join(".codegraphen/index.db").is_file() {
                continue;
            }
            if let Ok(dep_canon) = dep_dir.canonicalize() {
                if !dep_canon.starts_with(&root_canon) {
                    found
                        .entry(dep_canon.clone())
                        .or_insert_with(|| dep_canon.to_string_lossy().into_owned());
                }
            }
        }
    }

    // 2. Sibling repositories under the same parent directory whose Cargo.toml depends on ours.
    let upstream_crates: BTreeSet<String> = discover_upstream_crate_map(repo_root)
        .into_values()
        .map(|c| norm_crate_ident(&c))
        .filter(|c| !c.is_empty())
        .collect();
    let tmp_canon = std::env::temp_dir()
        .canonicalize()
        .unwrap_or_else(|_| std::env::temp_dir());
    if !upstream_crates.is_empty() {
        if let Some(parent) = root_canon.parent() {
            if parent != tmp_canon && root_canon != tmp_canon {
                if let Ok(entries) = std::fs::read_dir(parent) {
                    let mut siblings: Vec<std::path::PathBuf> = entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| p.is_dir())
                        .collect();
                    siblings.sort();
                    for sib in siblings.into_iter().take(64) {
                        if !sib.join(".codegraphen/index.db").is_file()
                            || !sib.join("Cargo.toml").is_file()
                        {
                            continue;
                        }
                        let Ok(sib_canon) = sib.canonicalize() else {
                            continue;
                        };
                        if sib_canon == root_canon {
                            continue;
                        }
                        let Some(deps) = discover_downstream_deps(&sib_canon) else {
                            continue;
                        };
                        if deps.iter().any(|d| upstream_crates.contains(d)) {
                            found
                                .entry(sib_canon.clone())
                                .or_insert_with(|| sib_canon.to_string_lossy().into_owned());
                        }
                    }
                }
            }
        }
    }

    found.into_values().collect()
}

fn extract_dep_paths_from_toml(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_deps = false;
    for line in content.lines() {
        let t = line.split('#').next().unwrap_or("").trim();
        if t.starts_with('[') && t.ends_with(']') {
            let sec = t.trim_matches(|c| c == '[' || c == ']').trim();
            in_deps = matches!(
                sec,
                "dependencies"
                    | "dev-dependencies"
                    | "build-dependencies"
                    | "workspace.dependencies"
            ) || sec.ends_with(".dependencies")
                || sec.ends_with(".dev-dependencies")
                || sec.contains(".dependencies.")
                || sec.contains(".dev-dependencies.");
            continue;
        }
        if !in_deps || t.is_empty() {
            continue;
        }
        let Some(pos) = t.find("path") else {
            continue;
        };
        if pos > 0 && is_ident_byte(t.as_bytes()[pos - 1]) {
            continue;
        }
        let after = t[pos + 4..].trim_start();
        let Some(eq) = after.strip_prefix('=') else {
            continue;
        };
        let mut quoted = Vec::new();
        extract_quoted_strings(eq, &mut quoted);
        if let Some(p) = quoted.first() {
            out.push(p.clone());
        }
    }
    out
}

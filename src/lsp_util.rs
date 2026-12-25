//! Protocol framing, URI conversion, command discovery, and source position helpers for LSP.

use crate::error::{CodeGraphenError, Result};
use serde_json::Value;
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

pub(crate) fn write_lsp_message(writer: &mut impl Write, msg: &Value) -> Result<()> {
    let body = serde_json::to_vec(msg)
        .map_err(|e| CodeGraphenError::InvalidInput(format!("LSP JSON encode error: {e}")))?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()?;
    Ok(())
}

pub(crate) fn read_lsp_message(reader: &mut impl BufRead) -> Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let bytes = reader.read_line(&mut line)?;
        if bytes == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((key, val)) = trimmed.split_once(':') {
            if key.trim().eq_ignore_ascii_case("content-length") {
                content_length = val.trim().parse::<usize>().ok();
            }
        }
    }
    let Some(len) = content_length else {
        return Ok(None);
    };
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let val: Value = serde_json::from_slice(&buf)
        .map_err(|e| CodeGraphenError::InvalidInput(format!("LSP JSON decode error: {e}")))?;
    Ok(Some(val))
}

pub(crate) fn binary_in_path(name: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return true;
        }
        #[cfg(windows)]
        {
            if dir.join(format!("{name}.exe")).is_file()
                || dir.join(format!("{name}.cmd")).is_file()
            {
                return true;
            }
        }
    }
    false
}

/// Returns a default installed LSP command for `lang_family`, if one is found on `PATH`.
#[must_use]
pub fn default_lsp_command(lang_family: &str) -> Option<Vec<String>> {
    let candidates: &[&[&str]] = match lang_family {
        "rust" => &[&["rust-analyzer"]],
        "js_ts" => &[&["typescript-language-server", "--stdio"]],
        "python" => &[
            &["basedpyright-langserver", "--stdio"],
            &["pyright-langserver", "--stdio"],
        ],
        "go" => &[&["gopls"]],
        "c_cpp" => &[&["clangd"]],
        "java" => &[&["jdtls"]],
        "csharp" => &[&["csharp-ls"], &["omnisharp", "-lsp"]],
        "kotlin" => &[&["kotlin-language-server"]],
        "swift" => &[&["sourcekit-lsp"]],
        "php" => &[&["intelephense", "--stdio"]],
        _ => &[],
    };
    for argv in candidates {
        if let Some(first) = argv.first() {
            if binary_in_path(first) {
                return Some(argv.iter().map(|s| (*s).to_owned()).collect());
            }
        }
    }
    None
}

pub(crate) fn lsp_install_hint(server_name: &str, family: &str) -> &'static str {
    if server_name == "rust-analyzer" || family == "rust" {
        "install with: rustup component add rust-analyzer (or pass --lsp-cmd <cmd>)"
    } else if server_name.contains("pyright") || family == "python" {
        "install with: pip install pyright (or basedpyright) or pass --lsp-cmd <cmd>"
    } else if server_name == "typescript-language-server" || family == "js_ts" {
        "install with: npm i -g typescript-language-server typescript (or pass --lsp-cmd <cmd>)"
    } else if server_name == "gopls" || family == "go" {
        "install with: go install golang.org/x/tools/gopls@latest (or pass --lsp-cmd <cmd>)"
    } else if family == "c_cpp" {
        "install clangd or pass --lsp-cmd <cmd>"
    } else {
        "install an LSP server for this language or pass --lsp-cmd <cmd>"
    }
}

/// Maps a canonical LSP binary name (or known alias) to its target language family.
#[must_use]
pub fn server_family_for_name(program: &str) -> Option<&'static str> {
    let base = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program);
    let stem = base.strip_suffix(".exe").unwrap_or(base);
    match stem {
        "rust-analyzer" => Some("rust"),
        "pyright-langserver" | "pyright" | "basedpyright-langserver" | "basedpyright" => {
            Some("python")
        }
        "typescript-language-server" => Some("js_ts"),
        "gopls" => Some("go"),
        _ => None,
    }
}

/// Returns the list of known multi-language LSP servers currently found on `PATH`.
#[must_use]
pub fn detect_installed_lsp_servers() -> Vec<(&'static str, &'static str)> {
    const KNOWN: &[(&str, &str)] = &[
        ("rust", "rust-analyzer"),
        ("python", "basedpyright-langserver"),
        ("python", "pyright-langserver"),
        ("js_ts", "typescript-language-server"),
        ("go", "gopls"),
    ];
    KNOWN
        .iter()
        .copied()
        .filter(|(_, bin)| binary_in_path(bin))
        .collect()
}

/// Normalizes an explicit `--lsp-cmd` override, appending `--stdio` when a bare known
/// server alias requiring stdio transport is provided, and returning its restricted
/// language family when given as a canonical bare server name.
#[must_use]
pub(crate) fn resolve_lsp_override(raw: &str) -> (Vec<String>, Option<&'static str>) {
    let mut argv = parse_cmd_override(raw);
    let Some(first) = argv.first().cloned() else {
        return (argv, None);
    };
    let is_bare_name = !first.contains('/') && !first.contains('\\');
    let family = if is_bare_name {
        server_family_for_name(&first)
    } else {
        None
    };
    if is_bare_name && argv.len() == 1 {
        match first.as_str() {
            "pyright" => argv = vec!["pyright-langserver".to_owned(), "--stdio".to_owned()],
            "basedpyright" => {
                argv = vec!["basedpyright-langserver".to_owned(), "--stdio".to_owned()]
            }
            "pyright-langserver" | "basedpyright-langserver" | "typescript-language-server" => {
                argv.push("--stdio".to_owned());
            }
            _ => {}
        }
    }
    (argv, family)
}

/// Returns server/family-appropriate LSP `initializationOptions`.
pub(crate) fn lsp_init_options(server_name: &str, family: &str) -> Value {
    if server_name == "rust-analyzer" || family == "rust" {
        serde_json::json!({
            "checkOnSave": false,
            "cargo": { "buildScripts": { "enable": false } },
            "procMacro": { "enable": false }
        })
    } else {
        serde_json::json!({})
    }
}

/// Returns `true` for repository-relative dependency/cache paths where definitions
/// should be treated as external when not indexed in `symbol_payloads`.
pub(crate) fn is_external_dep_rel_path(rel: &str) -> bool {
    rel.split('/').any(|seg| {
        matches!(
            seg,
            "node_modules" | ".venv" | "venv" | "site-packages" | "dist-packages" | "__pycache__"
        )
    })
}

/// Extracts the short identifier from a Rust (`::`) or Python/TS/Go (`.`) qualified label.
pub(crate) fn short_callee_name(callee_label: &str) -> String {
    let after_colon = callee_label.rsplit("::").next().unwrap_or(callee_label);
    after_colon
        .rsplit('.')
        .next()
        .unwrap_or(after_colon)
        .trim()
        .to_owned()
}

pub(crate) fn lsp_language_id(lang: &str) -> &str {
    match lang {
        "tsx" => "typescriptreact",
        "jsx" => "javascriptreact",
        "javascript" => "javascript",
        "c" => "c",
        "cpp" => "cpp",
        "csharp" => "csharp",
        other => other,
    }
}

pub(crate) fn path_to_file_uri(path: &Path) -> String {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let posix = abs.to_string_lossy().replace('\\', "/");
    let encoded: String = posix
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                (b as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect();
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

pub(crate) fn file_uri_to_rel_path(uri: &str, repo_root: &Path) -> Option<String> {
    let stripped = uri.strip_prefix("file://")?;
    let decoded = percent_decode(stripped);
    let path =
        if decoded.len() >= 3 && decoded.as_bytes()[0] == b'/' && decoded.as_bytes()[2] == b':' {
            PathBuf::from(&decoded[1..])
        } else {
            PathBuf::from(&decoded)
        };
    let canon_root = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let canon_path = fs::canonicalize(&path).unwrap_or(path);
    let rel = canon_path.strip_prefix(&canon_root).ok()?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

pub(crate) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Locates all 0-based `(line, utf16_col)` occurrences of calls to `callee` within `[start_line..=end_line]`.
/// Prefers explicit call sites (`callee(`); falls back to non-first-line identifier matches.
pub(crate) fn find_call_positions(
    source: &str,
    start_line: usize,
    end_line: usize,
    callee: &str,
) -> Vec<(usize, usize)> {
    if callee.is_empty() {
        return Vec::new();
    }
    let lines: Vec<&str> = source.lines().collect();
    let first_idx = start_line.saturating_sub(1);
    let last_idx = end_line.min(lines.len());
    let mut calls = Vec::new();
    let mut fallbacks = Vec::new();
    for (idx, line_text) in lines.iter().enumerate().take(last_idx).skip(first_idx) {
        let mut search_from = 0usize;
        while let Some(rel) = line_text[search_from..].find(callee) {
            let pos = search_from + rel;
            let after = pos + callee.len();
            let left_ok = pos == 0 || !is_ident_byte(line_text.as_bytes()[pos - 1]);
            let right_ok = after >= line_text.len() || !is_ident_byte(line_text.as_bytes()[after]);
            if left_ok && right_ok {
                let utf16_col = line_text[..pos].encode_utf16().count();
                let is_decl_head = idx == first_idx && is_decl_keyword_before(&line_text[..pos]);
                if line_text[after..].trim_start().starts_with('(') && !is_decl_head {
                    calls.push((idx, utf16_col));
                } else if idx > first_idx {
                    fallbacks.push((idx, utf16_col));
                }
            }
            search_from = after;
        }
    }
    if calls.is_empty() {
        fallbacks
    } else {
        calls
    }
}

pub(crate) fn extract_definition_locations(result: &Value) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let push_one = |item: &Value, out: &mut Vec<(String, usize)>| {
        if let (Some(uri), Some(line)) = (
            item.get("targetUri").and_then(Value::as_str),
            item.pointer("/targetSelectionRange/start/line")
                .or_else(|| item.pointer("/targetRange/start/line"))
                .and_then(Value::as_u64),
        ) {
            out.push((uri.to_owned(), line as usize));
        } else if let (Some(uri), Some(line)) = (
            item.get("uri").and_then(Value::as_str),
            item.pointer("/range/start/line").and_then(Value::as_u64),
        ) {
            out.push((uri.to_owned(), line as usize));
        }
    };
    if let Some(arr) = result.as_array() {
        for item in arr {
            push_one(item, &mut out);
        }
    } else if result.is_object() {
        push_one(result, &mut out);
    }
    out
}

pub(crate) fn parse_cmd_override(lsp_cmd: &str) -> Vec<String> {
    lsp_cmd.split_whitespace().map(str::to_owned).collect()
}

fn is_keyword_before(prefix: &str, kw: &str) -> bool {
    let trimmed = prefix.trim_end();
    trimmed.ends_with(kw)
        && (trimmed.len() == kw.len()
            || !is_ident_byte(trimmed.as_bytes()[trimmed.len() - kw.len() - 1]))
}

fn is_decl_keyword_before(prefix: &str) -> bool {
    let trimmed = prefix.trim_end();
    if ["fn", "def", "func", "function"]
        .iter()
        .any(|kw| is_keyword_before(trimmed, kw))
    {
        return true;
    }
    // Go method receiver declaration: `func (s *Srv) run(`
    if trimmed.ends_with(')') {
        if let Some(open) = trimmed.rfind('(') {
            if is_keyword_before(&trimmed[..open], "func") {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_known_servers_and_auto_appends_stdio() {
        assert_eq!(server_family_for_name("rust-analyzer"), Some("rust"));
        assert_eq!(server_family_for_name("pyright-langserver"), Some("python"));
        assert_eq!(server_family_for_name("pyright"), Some("python"));
        assert_eq!(
            server_family_for_name("typescript-language-server"),
            Some("js_ts")
        );
        assert_eq!(server_family_for_name("gopls"), Some("go"));
        assert_eq!(server_family_for_name("custom-lsp"), None);

        assert_eq!(
            resolve_lsp_override("rust-analyzer"),
            (vec!["rust-analyzer".to_owned()], Some("rust"))
        );
        assert_eq!(
            resolve_lsp_override("pyright-langserver"),
            (
                vec!["pyright-langserver".to_owned(), "--stdio".to_owned()],
                Some("python")
            )
        );
        assert_eq!(
            resolve_lsp_override("pyright"),
            (
                vec!["pyright-langserver".to_owned(), "--stdio".to_owned()],
                Some("python")
            )
        );
        assert_eq!(
            resolve_lsp_override("typescript-language-server"),
            (
                vec![
                    "typescript-language-server".to_owned(),
                    "--stdio".to_owned()
                ],
                Some("js_ts")
            )
        );
        assert_eq!(
            resolve_lsp_override("gopls"),
            (vec!["gopls".to_owned()], Some("go"))
        );
        // Custom script path must NOT inject --stdio or restrict family.
        assert_eq!(
            resolve_lsp_override("/tmp/mock/rust-analyzer"),
            (vec!["/tmp/mock/rust-analyzer".to_owned()], None)
        );
        assert_eq!(
            resolve_lsp_override("python3 /tmp/mock_lsp.py"),
            (
                vec!["python3".to_owned(), "/tmp/mock_lsp.py".to_owned()],
                None
            )
        );
    }

    #[test]
    fn install_hints_and_init_options_are_language_specific() {
        assert!(lsp_install_hint("rust-analyzer", "rust").contains("rustup component add"));
        assert!(lsp_install_hint("pyright-langserver", "python").contains("pyright"));
        assert!(lsp_install_hint("typescript-language-server", "js_ts")
            .contains("typescript-language-server"));
        assert!(lsp_install_hint("gopls", "go").contains("go install"));

        assert!(lsp_init_options("rust-analyzer", "rust")
            .get("checkOnSave")
            .is_some());
        assert_eq!(
            lsp_init_options("pyright-langserver", "python"),
            serde_json::json!({})
        );
        assert_eq!(
            lsp_init_options("typescript-language-server", "js_ts"),
            serde_json::json!({})
        );
        assert_eq!(lsp_init_options("gopls", "go"), serde_json::json!({}));
    }

    #[test]
    fn short_callee_dep_path_and_decl_skip_work_across_languages() {
        assert_eq!(short_callee_name("crate::mod::Worker::run"), "run");
        assert_eq!(short_callee_name("pkg.Service.handle"), "handle");
        assert_eq!(short_callee_name("helper"), "helper");

        assert!(is_external_dep_rel_path("web/node_modules/pkg/index.js"));
        assert!(is_external_dep_rel_path(
            ".venv/lib/python3.12/site-packages/foo.py"
        ));
        assert!(!is_external_dep_rel_path("src/service.py"));

        assert_eq!(lsp_language_id("jsx"), "javascriptreact");
        assert_eq!(lsp_language_id("tsx"), "typescriptreact");

        // Declaration line with same identifier must not be reported as a call site.
        let py_src = "def run(self):\n    return self.run()\n";
        assert_eq!(find_call_positions(py_src, 1, 2, "run"), vec![(1, 16)]);
        let go_src = "func run(x int) int {\n    return run(x - 1)\n}\n";
        assert_eq!(find_call_positions(go_src, 1, 3, "run"), vec![(1, 11)]);
        let go_method_src = "func (s *Srv) run(x int) int {\n    return s.run(x - 1)\n}\n";
        assert_eq!(
            find_call_positions(go_method_src, 1, 3, "run"),
            vec![(1, 13)]
        );
        let ts_src = "function run(x: number) { return run(x); }\n";
        assert_eq!(find_call_positions(ts_src, 1, 1, "run"), vec![(0, 33)]);
    }
}

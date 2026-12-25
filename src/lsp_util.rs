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
    } else if family == "python" {
        "install pyright-langserver / basedpyright-langserver or pass --lsp-cmd <cmd>"
    } else if family == "js_ts" {
        "install typescript-language-server or pass --lsp-cmd <cmd>"
    } else if family == "go" {
        "install gopls or pass --lsp-cmd <cmd>"
    } else if family == "c_cpp" {
        "install clangd or pass --lsp-cmd <cmd>"
    } else {
        "install an LSP server for this language or pass --lsp-cmd <cmd>"
    }
}

pub(crate) fn lsp_language_id(lang: &str) -> &str {
    match lang {
        "tsx" => "typescriptreact",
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
                if line_text[after..].trim_start().starts_with('(') {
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

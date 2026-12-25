//! Normalized symbol-body hashing for `code_only` contract drift detection.
//!
//! Strips source comments (preserving string/char/raw-string literals verbatim) and
//! normalizes whitespace and blank lines deterministically so comment-only edits and
//! unrelated sibling edits (including line shifts) do not trigger false drift alerts.

use sha2::{Digest, Sha256};
use std::path::Path;

/// Returns lowercase hex SHA-256 of `bytes`.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Extracts the exact `[start_line..=end_line]` (1-based, inclusive) line span from `source`.
pub(crate) fn extract_line_span(source: &str, start_line: usize, end_line: usize) -> Option<&str> {
    if start_line == 0 || end_line < start_line {
        return None;
    }
    let mut line = 1usize;
    let mut start_byte = (start_line == 1).then_some(0);
    let mut end_byte = None;
    for (idx, b) in source.bytes().enumerate() {
        if b == b'\n' {
            if line == end_line {
                end_byte = Some(idx);
                break;
            }
            line += 1;
            if line == start_line {
                start_byte = Some(idx + 1);
            }
        }
    }
    let s = start_byte?;
    let e = match end_byte {
        Some(end) => end,
        None if line == end_line => source.len(),
        None => return None,
    };
    source.get(s..e)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum CommentStyle {
    Slash,
    SlashNested,
    SlashAndHash,
    Hash,
}

/// Strips comments (preserving string/char/raw-string literals verbatim) and normalizes
/// whitespace/blank lines deterministically according to the source file extension.
pub(crate) fn normalize_symbol_source(source: &str, rel_path: &str) -> String {
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let style = match ext.as_str() {
        "py" | "pyi" => CommentStyle::Hash,
        "php" => CommentStyle::SlashAndHash,
        "rs" | "swift" | "kt" | "kts" => CommentStyle::SlashNested,
        _ => CommentStyle::Slash,
    };
    if style == CommentStyle::Hash {
        return normalize_python_source(source);
    }
    let is_rust = ext == "rs";
    let is_go = ext == "go";
    let is_csharp = ext == "cs";
    let is_js_ts = matches!(ext.as_str(), "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx");
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0usize;
    let mut pending_space = false;

    while i < bytes.len() {
        let b = bytes[i];
        let nxt = bytes.get(i + 1).copied();

        if b == b'/' && nxt == Some(b'/') {
            i = skip_to_newline(bytes, i + 2);
            pending_space = !out.is_empty();
            continue;
        }
        if b == b'/' && nxt == Some(b'*') {
            i = skip_block_comment(bytes, i + 2, style == CommentStyle::SlashNested);
            pending_space = !out.is_empty();
            continue;
        }
        if style == CommentStyle::SlashAndHash && b == b'#' {
            i = skip_to_newline(bytes, i + 1);
            pending_space = !out.is_empty();
            continue;
        }
        if is_rust {
            if let Some(end) = match_rust_raw_string(bytes, i) {
                push_slice(&mut out, &mut pending_space, source, i, end);
                i = end;
                continue;
            }
        }
        if is_csharp && b == b'@' && nxt == Some(b'"') {
            let end = skip_csharp_verbatim_string(bytes, i + 2);
            push_slice(&mut out, &mut pending_space, source, i, end);
            i = end;
            continue;
        }
        if b == b'"' {
            let end = skip_quoted(bytes, i, b'"');
            push_slice(&mut out, &mut pending_space, source, i, end);
            i = end;
            continue;
        }
        if b == b'`' && (is_go || is_js_ts) {
            let end = if is_go {
                bytes[i + 1..]
                    .iter()
                    .position(|&c| c == b'`')
                    .map_or(bytes.len(), |p| i + 1 + p + 1)
            } else {
                skip_quoted(bytes, i, b'`')
            };
            push_slice(&mut out, &mut pending_space, source, i, end);
            i = end;
            continue;
        }
        if b == b'\'' {
            let end = if is_rust {
                match_rust_char_literal(bytes, i)
            } else {
                Some(skip_quoted(bytes, i, b'\''))
            };
            if let Some(end_pos) = end {
                push_slice(&mut out, &mut pending_space, source, i, end_pos);
                i = end_pos;
                continue;
            }
        }

        let Some(ch) = source.get(i..).and_then(|s| s.chars().next()) else {
            break;
        };
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
        } else {
            flush_space(&mut out, &mut pending_space);
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    out
}

/// Normalizes Python source by stripping `#` comments and blank lines while preserving
/// leading indentation (semantically significant in Python) and string literals verbatim.
fn normalize_python_source(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut indent = String::new();
    let mut at_indent = true;
    let mut pending_space = false;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\r' {
            i += 1;
            continue;
        }
        if b == b'\n' {
            if !cur.is_empty() {
                lines.push(format!("{indent}{cur}"));
            }
            cur.clear();
            indent.clear();
            at_indent = true;
            pending_space = false;
            i += 1;
            continue;
        }
        if at_indent && (b == b' ' || b == b'\t') {
            indent.push(b as char);
            i += 1;
            continue;
        }
        if b == b'#' {
            i = skip_to_newline(bytes, i + 1);
            continue;
        }
        if b == b'"' || b == b'\'' {
            at_indent = false;
            let triple = bytes.len() >= i + 3 && bytes[i + 1] == b && bytes[i + 2] == b;
            let end = if triple {
                skip_python_triple(bytes, i, b)
            } else {
                skip_quoted(bytes, i, b)
            };
            push_slice(&mut cur, &mut pending_space, source, i, end);
            i = end;
            continue;
        }
        let Some(ch) = source.get(i..).and_then(|s| s.chars().next()) else {
            break;
        };
        if ch.is_whitespace() {
            pending_space = !cur.is_empty();
        } else {
            at_indent = false;
            flush_space(&mut cur, &mut pending_space);
            cur.push(ch);
        }
        i += ch.len_utf8();
    }
    if !cur.is_empty() {
        lines.push(format!("{indent}{cur}"));
    }
    lines.join("\n")
}

fn push_slice(out: &mut String, pending: &mut bool, source: &str, start: usize, end: usize) {
    flush_space(out, pending);
    if let Some(slice) = source.get(start..end) {
        out.push_str(slice);
    }
}

fn flush_space(out: &mut String, pending: &mut bool) {
    if *pending {
        out.push(' ');
        *pending = false;
    }
}

fn skip_to_newline(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

fn skip_block_comment(bytes: &[u8], mut i: usize, nested: bool) -> usize {
    let mut depth = 1usize;
    while i < bytes.len() && depth > 0 {
        if nested && bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            depth += 1;
            i += 2;
        } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
            depth -= 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    i
}

fn skip_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_python_triple(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 3;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes.len() >= i + 3
            && bytes[i] == quote
            && bytes[i + 1] == quote
            && bytes[i + 2] == quote
        {
            return i + 3;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_csharp_verbatim_string(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i] == b'"' {
            if bytes.get(i + 1) == Some(&b'"') {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn match_rust_raw_string(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes[i] != b'r' {
        return None;
    }
    if i > 0 {
        let prev = bytes[i - 1];
        let is_prefix = prev == b'b' || prev == b'c';
        let prev2_ident =
            is_prefix && i >= 2 && (bytes[i - 2].is_ascii_alphanumeric() || bytes[i - 2] == b'_');
        if (prev.is_ascii_alphanumeric() || prev == b'_') && (!is_prefix || prev2_ident) {
            return None;
        }
    }
    let mut j = i + 1;
    let mut hashes = 0usize;
    while j < bytes.len() && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if bytes.get(j) != Some(&b'"') {
        return None;
    }
    j += 1;
    while j < bytes.len() {
        if bytes[j] == b'"'
            && j + 1 + hashes <= bytes.len()
            && bytes[j + 1..j + 1 + hashes].iter().all(|&b| b == b'#')
        {
            return Some(j + 1 + hashes);
        }
        j += 1;
    }
    Some(bytes.len())
}

fn match_rust_char_literal(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes.get(i + 1) == Some(&b'\\') {
        let mut j = i + 3;
        while j < bytes.len() && j <= i + 12 {
            if bytes[j] == b'\'' {
                return Some(j + 1);
            }
            if bytes[j] == b'\n' {
                return None;
            }
            j += 1;
        }
        return None;
    }
    let ch = std::str::from_utf8(bytes.get(i + 1..)?)
        .ok()?
        .chars()
        .next()?;
    let close = i + 1 + ch.len_utf8();
    (ch != '\n' && bytes.get(close) == Some(&b'\'')).then_some(close + 1)
}

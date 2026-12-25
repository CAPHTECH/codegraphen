//! Normalized symbol-body and whole-file hashing for `code_only` contract drift detection.
//!
//! Strips source comments (preserving string/char/raw-string/regex literals verbatim) and
//! normalizes whitespace and blank lines deterministically so pure comment/whitespace edits
//! do not trigger false drift alerts. JS/TS files use `tree-sitter` to locate exact
//! `comment` and literal spans while preserving newlines for ASI safety.

use sha2::{Digest, Sha256};
use std::path::Path;
use tree_sitter::{Language, Parser};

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

/// Returns true if `rel_path` uses a JS/TS extension parsed via `tree-sitter`.
pub(crate) fn is_js_ts_path(rel_path: &str) -> bool {
    matches!(
        file_ext(rel_path).as_str(),
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx"
    )
}

fn file_ext(rel_path: &str) -> String {
    Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default()
}

/// Returns the byte range `(start, end)` for 1-based inclusive `[start_line..=end_line]`.
pub(crate) fn extract_line_span_bytes(
    source: &str,
    start_line: usize,
    end_line: usize,
) -> Option<(usize, usize)> {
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
    Some((s, e))
}

/// Extends a symbol's 1-based `start_line` upward to include contiguous preceding
/// decorator/attribute lines (Python/JS/TS/Java/Kotlin `@...`, Rust/PHP `#[...]`, C# `[...]`).
pub(crate) fn extend_decorator_start_line(
    source: &str,
    start_line: usize,
    rel_path: &str,
) -> usize {
    if start_line <= 1 {
        return start_line;
    }
    let ext = file_ext(rel_path);
    let has_decorators = matches!(
        ext.as_str(),
        "py" | "pyi"
            | "rs"
            | "php"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "ts"
            | "tsx"
            | "java"
            | "kt"
            | "kts"
            | "cs"
    );
    if !has_decorators {
        return start_line;
    }
    let lines: Vec<&str> = source.split('\n').collect();
    let mut effective = start_line;
    let mut cur = start_line - 1;
    let mut pending_close = 0isize;
    let mut pending_lines = false;

    while cur >= 1 {
        let trimmed = lines.get(cur - 1).map(|s| s.trim()).unwrap_or("");
        if trimmed.is_empty() {
            break;
        }
        if is_comment_line(trimmed, &ext) && !pending_lines {
            cur -= 1;
            continue;
        }
        if pending_lines {
            pending_close += delimiter_delta(trimmed);
            if is_decorator_start(trimmed, &ext) {
                effective = cur;
                pending_lines = false;
                pending_close = 0;
            } else if pending_close <= 0 {
                break;
            }
            cur -= 1;
            continue;
        }
        if is_decorator_start(trimmed, &ext) {
            effective = cur;
            cur -= 1;
            continue;
        }
        let delta = delimiter_delta(trimmed);
        if delta > 0 && (trimmed.ends_with(')') || trimmed.ends_with(']')) {
            pending_lines = true;
            pending_close = delta;
            cur -= 1;
            continue;
        }
        break;
    }
    effective
}

fn is_comment_line(trimmed: &str, ext: &str) -> bool {
    match ext {
        "py" | "pyi" => trimmed.starts_with('#'),
        "php" => {
            trimmed.starts_with("//")
                || trimmed.starts_with("/*")
                || (trimmed.starts_with('#') && !trimmed.starts_with("#["))
        }
        _ => trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*'),
    }
}

fn is_decorator_start(trimmed: &str, ext: &str) -> bool {
    match ext {
        "rs" | "php" => trimmed.starts_with("#["),
        "py" | "pyi" | "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "java" | "kt" | "kts" => {
            trimmed.starts_with('@') && trimmed.len() > 1
        }
        "cs" => trimmed.starts_with('[') && !trimmed.ends_with(';') && !trimmed.ends_with('{'),
        _ => false,
    }
}

fn delimiter_delta(line: &str) -> isize {
    let mut delta = 0isize;
    for b in line.bytes() {
        match b {
            b')' | b']' => delta += 1,
            b'(' | b'[' => delta -= 1,
            _ => {}
        }
    }
    delta
}

/// Cached `tree-sitter` comment and verbatim-literal byte spans for a JS/TS source file.
pub(crate) struct JsTsParsed {
    comments: Vec<(usize, usize)>,
    verbatim: Vec<(usize, usize)>,
}

/// Parses a JS/TS source file with `tree-sitter` and collects exact `comment` and verbatim
/// literal spans. Fails closed to `None` when parsing fails or produces syntax errors.
pub(crate) fn parse_js_ts(source: &str, rel_path: &str) -> Option<JsTsParsed> {
    let lang: Language = match file_ext(rel_path).as_str() {
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        "ts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "js" | "jsx" | "mjs" | "cjs" => tree_sitter_javascript::LANGUAGE.into(),
        _ => return None,
    };
    let mut parser = Parser::new();
    parser.set_language(&lang).ok()?;
    let tree = parser.parse(source, None)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut comments = Vec::new();
    let mut verbatim = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let kind = node.kind();
        if kind == "comment" {
            comments.push((node.start_byte(), node.end_byte()));
            continue;
        }
        if matches!(kind, "string" | "regex" | "string_fragment") {
            verbatim.push((node.start_byte(), node.end_byte()));
            continue;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }
    comments.sort_unstable();
    verbatim.sort_unstable();
    Some(JsTsParsed { comments, verbatim })
}

/// Normalizes a byte slice `[slice_start..slice_end]` of a JS/TS file using pre-parsed
/// `tree-sitter` spans: strips ONLY comment nodes, preserves literal spans verbatim,
/// collapses horizontal whitespace, preserves newlines (for ASI safety), and drops blank lines.
pub(crate) fn normalize_js_ts_slice(
    source: &str,
    slice_start: usize,
    slice_end: usize,
    parsed: &JsTsParsed,
) -> String {
    let mut events: Vec<(usize, usize, u8)> = Vec::new();
    for &(cs, ce) in &parsed.comments {
        if ce > slice_start && cs < slice_end {
            events.push((cs.max(slice_start), ce.min(slice_end), 1));
        }
    }
    for &(vs, ve) in &parsed.verbatim {
        if ve > slice_start && vs < slice_end {
            events.push((vs.max(slice_start), ve.min(slice_end), 2));
        }
    }
    events.sort_unstable();

    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut pending_space = false;
    let mut has_verbatim = false;
    let mut pos = slice_start;

    for (es, ee, tag) in events {
        if es < pos {
            continue;
        }
        if es > pos {
            push_js_code(
                source,
                pos,
                es,
                &mut lines,
                &mut cur,
                &mut pending_space,
                &mut has_verbatim,
            );
        }
        if tag == 1 {
            if source
                .get(es..ee)
                .is_some_and(|c| c.as_bytes().contains(&b'\n'))
            {
                finish_js_line(&mut lines, &mut cur, &mut pending_space, &mut has_verbatim);
            } else {
                pending_space = !cur.is_empty();
            }
        } else if let Some(lit) = source.get(es..ee) {
            if pending_space {
                cur.push(' ');
                pending_space = false;
            }
            cur.push_str(lit);
            has_verbatim = true;
        }
        pos = ee;
    }
    if pos < slice_end {
        push_js_code(
            source,
            pos,
            slice_end,
            &mut lines,
            &mut cur,
            &mut pending_space,
            &mut has_verbatim,
        );
    }
    finish_js_line(&mut lines, &mut cur, &mut pending_space, &mut has_verbatim);
    lines.join("\n")
}

fn push_js_code(
    source: &str,
    start: usize,
    end: usize,
    lines: &mut Vec<String>,
    cur: &mut String,
    pending_space: &mut bool,
    has_verbatim: &mut bool,
) {
    let Some(slice) = source.get(start..end) else {
        return;
    };
    for ch in slice.chars() {
        if ch == '\n' {
            finish_js_line(lines, cur, pending_space, has_verbatim);
        } else if ch == '\r' || ch.is_whitespace() {
            *pending_space = !cur.is_empty();
        } else {
            flush_space(cur, pending_space);
            cur.push(ch);
        }
    }
}

fn finish_js_line(
    lines: &mut Vec<String>,
    cur: &mut String,
    pending_space: &mut bool,
    has_verbatim: &mut bool,
) {
    if !cur.is_empty() || *has_verbatim {
        lines.push(std::mem::take(cur));
    }
    *pending_space = false;
    *has_verbatim = false;
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum CommentStyle {
    Slash,
    SlashNested,
    SlashAndHash,
    Hash,
}

/// Strips comments (preserving string/char/raw-string/regex literals verbatim) and normalizes
/// whitespace/blank lines deterministically. Returns `None` if JS/TS parsing fails.
pub(crate) fn normalize_symbol_source(source: &str, rel_path: &str) -> Option<String> {
    if is_js_ts_path(rel_path) {
        let parsed = parse_js_ts(source, rel_path)?;
        return Some(normalize_js_ts_slice(source, 0, source.len(), &parsed));
    }
    let ext = file_ext(rel_path);
    let style = match ext.as_str() {
        "py" | "pyi" => CommentStyle::Hash,
        "php" => CommentStyle::SlashAndHash,
        "rs" | "swift" | "kt" | "kts" => CommentStyle::SlashNested,
        _ => CommentStyle::Slash,
    };
    if style == CommentStyle::Hash {
        return Some(normalize_python_source(source));
    }
    let is_rust = ext == "rs";
    let is_go = ext == "go";
    let is_csharp = ext == "cs";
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
        // Preserve PHP 8 `#[...]` attributes; only treat bare `#` as a comment.
        if style == CommentStyle::SlashAndHash && b == b'#' && nxt != Some(b'[') {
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
        if b == b'`' && is_go {
            let end = bytes[i + 1..]
                .iter()
                .position(|&c| c == b'`')
                .map_or(bytes.len(), |p| i + 1 + p + 1);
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
    Some(out)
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

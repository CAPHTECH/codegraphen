//! Normalized symbol-body and whole-file hashing for `code_only` contract drift detection.
//!
//! Uses each language's `tree-sitter` grammar to skip genuine comment AST nodes while
//! preserving every non-comment leaf token verbatim (strings, raw strings, heredocs,
//! regex literals, f-strings, char literals), collapsing horizontal whitespace,
//! preserving newlines (for JS ASI and Kotlin newline-sensitive syntax), and preserving
//! Python leading indentation. Fails closed (`None` -> raw whole-file SHA-256) on any
//! parse error or extension without a `tree-sitter` grammar.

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

/// Returns the `tree-sitter` [`Language`] for `rel_path`, or `None` when the extension
/// has no grammar (callers must fail closed to raw whole-file SHA-256).
pub(crate) fn ts_language_for_path(rel_path: &str) -> Option<Language> {
    let lang = match file_ext(rel_path).as_str() {
        "rs" => tree_sitter_rust::LANGUAGE.into(),
        "ts" | "mts" | "cts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        "js" | "jsx" | "mjs" | "cjs" => tree_sitter_javascript::LANGUAGE.into(),
        "py" | "pyi" => tree_sitter_python::LANGUAGE.into(),
        "go" => tree_sitter_go::LANGUAGE.into(),
        "c" | "h" => tree_sitter_c::LANGUAGE.into(),
        "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => tree_sitter_cpp::LANGUAGE.into(),
        "cs" => tree_sitter_c_sharp::LANGUAGE.into(),
        "java" => tree_sitter_java::LANGUAGE.into(),
        "kt" | "kts" => tree_sitter_kotlin_ng::LANGUAGE.into(),
        "php" => tree_sitter_php::LANGUAGE_PHP.into(),
        "swift" => tree_sitter_swift::LANGUAGE.into(),
        _ => return None,
    };
    Some(lang)
}

/// Returns true if `rel_path` has a `tree-sitter` grammar supported by symhash normalization.
#[cfg(test)]
pub(crate) fn has_ts_normalizer(rel_path: &str) -> bool {
    ts_language_for_path(rel_path).is_some()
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
            | "mts"
            | "cts"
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
        "py" | "pyi" | "js" | "jsx" | "mjs" | "cjs" | "ts" | "mts" | "cts" | "tsx" | "java"
        | "kt" | "kts" => trimmed.starts_with('@') && trimmed.len() > 1,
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

/// Cached non-comment leaf byte spans produced by `tree-sitter` for any supported language.
pub(crate) struct TsParsed {
    leaves: Vec<(usize, usize)>,
    preserve_indent: bool,
}

fn is_comment_node_kind(kind: &str) -> bool {
    matches!(
        kind,
        "comment"
            | "line_comment"
            | "block_comment"
            | "multiline_comment"
            | "documentation_comment"
            | "doc_comment"
            | "shebang_line"
    )
}

/// Parses `source` with its extension's `tree-sitter` grammar and collects sorted non-comment,
/// non-whitespace-only leaf byte spans. Fails closed to `None` when the extension has no
/// grammar, parsing fails, or the AST contains syntax errors.
pub(crate) fn parse_source_ts(source: &str, rel_path: &str) -> Option<TsParsed> {
    let lang = ts_language_for_path(rel_path)?;
    let mut parser = Parser::new();
    parser.set_language(&lang).ok()?;
    let tree = parser.parse(source, None)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let preserve_indent = matches!(file_ext(rel_path).as_str(), "py" | "pyi");
    let mut leaves = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if is_comment_node_kind(node.kind()) {
            continue;
        }
        if node.child_count() == 0 {
            let (s, e) = (node.start_byte(), node.end_byte());
            if e > s {
                if let Some(txt) = source.get(s..e) {
                    if !txt.chars().all(char::is_whitespace) {
                        leaves.push((s, e));
                    }
                }
            }
            continue;
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
    leaves.sort_unstable();
    Some(TsParsed {
        leaves,
        preserve_indent,
    })
}

/// Normalizes byte slice `[slice_start..slice_end]` using pre-parsed `tree-sitter` non-comment
/// leaves: verbatim token contents, newlines preserved, blank lines dropped, horizontal gaps
/// collapsed to one space, and leading indentation preserved for Python.
pub(crate) fn normalize_ts_slice(
    source: &str,
    slice_start: usize,
    slice_end: usize,
    parsed: &TsParsed,
) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut prev_end: Option<usize> = None;

    for &(ls, le) in &parsed.leaves {
        if le <= slice_start {
            continue;
        }
        if ls >= slice_end {
            break;
        }
        let s = ls.max(slice_start);
        let e = le.min(slice_end);
        let Some(tok) = source.get(s..e) else {
            continue;
        };

        let starts_new_line = match prev_end {
            None => true,
            Some(pe) => source
                .get(pe..s)
                .is_some_and(|gap| gap.as_bytes().contains(&b'\n')),
        };
        if starts_new_line {
            if !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
            }
            if parsed.preserve_indent {
                let line_start = source
                    .get(..s)
                    .and_then(|prefix| prefix.rfind('\n').map(|i| i + 1))
                    .unwrap_or(0);
                if let Some(indent_raw) = source.get(line_start..s) {
                    for ch in indent_raw.chars() {
                        if ch == ' ' || ch == '\t' {
                            cur.push(ch);
                        } else {
                            break;
                        }
                    }
                }
            }
        } else if let Some(pe) = prev_end {
            if s > pe {
                cur.push(' ');
            }
        }
        cur.push_str(tok);
        prev_end = Some(e);
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines.join("\n")
}

/// Strips genuine `tree-sitter` comment nodes and normalizes whitespace/newlines.
/// Returns `None` if the extension is unsupported or parsing fails (fail-closed).
pub(crate) fn normalize_symbol_source(source: &str, rel_path: &str) -> Option<String> {
    let parsed = parse_source_ts(source, rel_path)?;
    Some(normalize_ts_slice(source, 0, source.len(), &parsed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_all_code_extensions_and_rejects_unknown() {
        for ext in [
            "rs", "ts", "mts", "cts", "tsx", "js", "jsx", "mjs", "cjs", "py", "pyi", "go", "c",
            "h", "cpp", "cc", "cxx", "hpp", "hh", "hxx", "cs", "java", "kt", "kts", "php", "swift",
        ] {
            assert!(
                has_ts_normalizer(&format!("src/sample.{ext}")),
                "missing tree-sitter normalizer for .{ext}"
            );
        }
        assert!(!has_ts_normalizer("a.md"));
        assert!(!has_ts_normalizer("a.xry"));
        assert!(!has_ts_normalizer("a.txt"));
        assert_eq!(normalize_symbol_source("hello", "a.unknown"), None);
    }

    #[test]
    fn n2_tree_sitter_preserves_tricky_literals_and_newlines() {
        let assert_distinguishes = |rel: &str, a: &str, b: &str| {
            let na = normalize_symbol_source(a, rel);
            let nb = normalize_symbol_source(b, rel);
            if let (Some(sa), Some(sb)) = (na, nb) {
                assert_ne!(
                    sa, sb,
                    "normalized output collided for {rel}:\n{a}\nvs\n{b}"
                );
            }
        };
        // 1. PHP heredoc URL change
        assert_distinguishes(
            "a.php",
            "<?php\n$u = <<<EOT\nhttps://safe.example\nEOT;\n",
            "<?php\n$u = <<<EOT\nhttps://evil.example\nEOT;\n",
        );
        // 2. C++ raw string containing quote + double-slash
        assert_distinguishes(
            "a.cpp",
            "const char* s = R\"(a\"//safe)\";\n",
            "const char* s = R\"(a\"//evil)\";\n",
        );
        // 3. Kotlin triple-quoted string ending with backslash + trailing code
        assert_distinguishes(
            "a.kt",
            "fun f() {\n  val p = \"\"\"C:\\\"\"\"\n  val ok = true\n}\n",
            "fun f() {\n  val p = \"\"\"C:\\\"\"\"\n  val ok = false\n}\n",
        );
        // 4. Kotlin newline-sensitive subtraction vs unary minus
        assert_distinguishes(
            "a.kt",
            "fun f(a: Int, b: Int) = a -b\n",
            "fun f(a: Int, b: Int) {\n  a\n  -b\n}\n",
        );
        // 5. Swift extended regex literal + same-line guard change
        assert_distinguishes(
            "a.swift",
            "func f(_ ok: Bool) { let r = #/https?:\\/\\//#; guard ok else { return }; _ = r }\n",
            "func f(_ ok: Bool) { let r = #/https?:\\/\\//#; guard true else { return }; _ = r }\n",
        );
        // 6. Python 3.12 f-string with nested quotes and `#` + trailing expression
        assert_distinguishes(
            "a.py",
            "def f(d):\n    return f\"{d[\"a#b\"]}\" + \"ok\"\n",
            "def f(d):\n    return f\"{d[\"a#b\"]}\" + \"no\"\n",
        );
    }

    #[test]
    fn n1_mts_cts_regex_literal_does_not_mask_guard_deletion() {
        for ext in ["mts", "cts"] {
            let rel = format!("src/url.{ext}");
            let before = "export function clean(u: string, ok: boolean): string {\n  const x = u.replace(/\\/*$/, '');\n  if (!ok) throw new Error('bad');\n  return x;\n}\n";
            let after = "export function clean(u: string, ok: boolean): string {\n  const x = u.replace(/\\/*$/, '');\n  return x;\n}\n";
            let nb = normalize_symbol_source(before, &rel).expect("before parsed");
            let na = normalize_symbol_source(after, &rel).expect("after parsed");
            assert_ne!(nb, na, "guard deletion masked in {rel}");
        }
    }
}

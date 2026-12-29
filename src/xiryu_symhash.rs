//! Normalized symbol-body and whole-file hashing for `code_only` contract drift detection.
//!
//! Uses each language's `tree-sitter` grammar to subtract genuine comment AST spans
//! while preserving every non-comment byte verbatim (including all string, raw string,
//! heredoc, template, regex, and whitespace-only literal contents). Trailing spaces
//! and comment-only/blank lines are normalized only outside protected literal spans.
//! Fails closed (`None` -> raw whole-file SHA-256) on any parse error or extension
//! without a `tree-sitter` grammar.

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
        "ex" | "exs" => tree_sitter_elixir::LANGUAGE.into(),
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
            | "ex"
            | "exs"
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
        "py" | "pyi" | "ex" | "exs" => trimmed.starts_with('#'),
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
        | "kt" | "kts" | "ex" | "exs" => trimmed.starts_with('@') && trimmed.len() > 1,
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

/// Sorted, merged, disjoint comment and protected-literal byte spans from `tree-sitter`.
pub(crate) struct TsParsed {
    comment_spans: Vec<(usize, usize)>,
    protected_spans: Vec<(usize, usize)>,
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

fn is_protected_literal_kind(kind: &str) -> bool {
    let k = kind.to_ascii_lowercase();
    if k == "concatenated_string"
        || k.contains("declaration")
        || k.contains("parameter")
        || k.contains("type")
    {
        return false;
    }
    [
        "string",
        "heredoc",
        "nowdoc",
        "template_string",
        "regex",
        "char_literal",
        "character_literal",
        "quoted",
        "encapsed",
        "verbatim",
        "interpolat",
        "text_block",
        "rune_literal",
        "charlist",
        "sigil",
    ]
    .iter()
    .any(|pat| k.contains(pat))
}

fn merge_spans(spans: &mut Vec<(usize, usize)>) {
    spans.sort_unstable();
    let mut write = 0usize;
    for i in 0..spans.len() {
        let (s, e) = spans[i];
        if s >= e {
            continue;
        }
        if write > 0 && s <= spans[write - 1].1 {
            spans[write - 1].1 = spans[write - 1].1.max(e);
        } else {
            spans[write] = (s, e);
            write += 1;
        }
    }
    spans.truncate(write);
}

fn is_byte_in_spans(byte_idx: usize, spans: &[(usize, usize)]) -> bool {
    let idx = spans.partition_point(|&(s, _)| s <= byte_idx);
    idx > 0 && byte_idx < spans[idx - 1].1
}

/// Parses `source` with its extension's `tree-sitter` grammar and collects sorted,
/// merged comment spans and protected literal spans. Fails closed to `None` when
/// the extension has no grammar, parsing fails, or the AST contains syntax errors.
pub(crate) fn parse_source_ts(source: &str, rel_path: &str) -> Option<TsParsed> {
    let lang = ts_language_for_path(rel_path)?;
    let mut parser = Parser::new();
    parser.set_language(&lang).ok()?;
    let tree = parser.parse(source, None)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut comment_spans = Vec::new();
    let mut protected_spans = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let kind = node.kind();
        let (s, e) = (node.start_byte(), node.end_byte());
        if is_comment_node_kind(kind) {
            if e > s {
                comment_spans.push((s, e));
            }
            continue;
        }
        if is_protected_literal_kind(kind)
            || (node.child_count() == 0 && node.start_position().row < node.end_position().row)
        {
            if e > s {
                protected_spans.push((s, e));
            }
            continue;
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
    merge_spans(&mut comment_spans);
    merge_spans(&mut protected_spans);
    Some(TsParsed {
        comment_spans,
        protected_spans,
    })
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Subtracts `parsed.comment_spans` from `source[slice_start..slice_end]` while
/// preserving every non-comment byte verbatim. Trailing horizontal whitespace and
/// blank/comment-only lines are stripped only outside `parsed.protected_spans`.
pub(crate) fn normalize_ts_slice(
    source: &str,
    slice_start: usize,
    slice_end: usize,
    parsed: &TsParsed,
) -> String {
    let bytes = source.as_bytes();
    let slice_end = slice_end.min(bytes.len());
    let slice_start = slice_start.min(slice_end);
    let mut out_lines: Vec<String> = Vec::new();
    let mut c_idx = parsed
        .comment_spans
        .partition_point(|&(_, ce)| ce <= slice_start);
    let mut ls = slice_start;

    while ls <= slice_end {
        let le = bytes[ls..slice_end]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(slice_end, |off| ls + off);
        let mut line_buf = String::with_capacity(le - ls);
        let mut pos = ls;
        while c_idx < parsed.comment_spans.len() {
            let (cs, ce) = parsed.comment_spans[c_idx];
            if cs >= le {
                break;
            }
            if ce <= ls {
                c_idx += 1;
                continue;
            }
            let cut_s = cs.max(ls);
            let cut_e = ce.min(le);
            if cut_s > pos {
                if let Some(seg) = source.get(pos..cut_s) {
                    line_buf.push_str(seg);
                }
            }
            if cut_s > ls
                && cut_e < le
                && bytes.get(cut_s - 1).is_some_and(|&b| is_word_byte(b))
                && bytes.get(cut_e).is_some_and(|&b| is_word_byte(b))
            {
                line_buf.push(' ');
            }
            pos = cut_e;
            if ce <= le {
                c_idx += 1;
            } else {
                break;
            }
        }
        if pos < le {
            if let Some(seg) = source.get(pos..le) {
                line_buf.push_str(seg);
            }
        }

        let eol_protected = is_byte_in_spans(le, &parsed.protected_spans);
        let line_protected = eol_protected || is_byte_in_spans(ls, &parsed.protected_spans);
        if !eol_protected {
            while line_buf.ends_with([' ', '\t', '\r']) {
                line_buf.pop();
            }
        }
        let is_blank = line_buf.bytes().all(|b| matches!(b, b' ' | b'\t' | b'\r'));
        if line_protected || !is_blank {
            out_lines.push(line_buf);
        }
        if le == slice_end {
            break;
        }
        ls = le + 1;
    }
    out_lines.join("\n")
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
            "ex", "exs",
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
            let sa = normalize_symbol_source(a, rel)
                .unwrap_or_else(|| panic!("failed to parse `a` for {rel}:\n{a}"));
            let sb = normalize_symbol_source(b, rel)
                .unwrap_or_else(|| panic!("failed to parse `b` for {rel}:\n{b}"));
            assert_ne!(
                sa, sb,
                "normalized output collided for {rel}:\n{a}\nvs\n{b}"
            );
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
        // 6. Python 3.12 f-string with nested quotes and `#` + trailing expression.
        // Bundled tree-sitter-python may reject PEP 701 nested same quotes; assert fail-closed if so.
        let py_a = "def f(d):\n    return f\"{d[\"a#b\"]}\" + \"ok\"\n";
        let py_b = "def f(d):\n    return f\"{d[\"a#b\"]}\" + \"no\"\n";
        match (
            normalize_symbol_source(py_a, "a.py"),
            normalize_symbol_source(py_b, "a.py"),
        ) {
            (Some(sa), Some(sb)) => assert_ne!(sa, sb),
            (None, None) => {}
            (na, nb) => panic!("asymmetric Python 3.12 f-string parse: {na:?} vs {nb:?}"),
        }
    }

    #[test]
    fn zero_non_comment_non_ws_byte_loss_across_languages_and_src() {
        let non_ws_outside_comments = |src: &str, parsed: &TsParsed| -> Vec<u8> {
            src.bytes()
                .enumerate()
                .filter(|&(i, b)| {
                    !b.is_ascii_whitespace() && !is_byte_in_spans(i, &parsed.comment_spans)
                })
                .map(|(_, b)| b)
                .collect()
        };
        let samples: &[(&str, &str)] = &[
            (
                "a.rs",
                "pub fn f(s: &str) -> bool { /* c */ let _r = r#\"a // b\"#; s.contains(\" \") }\n",
            ),
            (
                "a.ts",
                "export function f(u: string) { // c\n  return `hi ${u}` + u.replace(/\\/*$/, \" \"); }\n",
            ),
            (
                "a.mts",
                "export function f(u: string) { return \"a\\\"b\" + u; }\n",
            ),
            (
                "a.cts",
                "export function f(u: string) { return \"a\\\"b\" + u; }\n",
            ),
            ("a.tsx", "export const C = () => <div>{\"a b\"}</div>;\n"),
            ("a.js", "function f() { /* c */ return `a\\nb` + \" \"; }\n"),
            (
                "a.py",
                "def f(): # c\n    return \"DELETE FROM t WHERE k = \\\"a\\\"\\n\"\n",
            ),
            ("a.go", "package p\nfunc F() string { /* c */ return `a//b` + \"\\t\" }\n"),
            ("a.c", "const char *f(void) { /* c */ return \"a\\\"//b\"; }\n"),
            ("a.cpp", "const char *f() { /* c */ return R\"(a\"//safe)\"; }\n"),
            ("a.cs", "class C { string F() { // c\n return @\"a\"\"b\"; } }\n"),
            ("a.java", "class C { String f() { /* c */ return \"a\\\"b\"; } }\n"),
            ("a.kt", "fun f(): String { /* c */ return \"\"\"C:\\\"\"\" + \" \" }\n"),
            ("a.php", "<?php\n$x = <<<EOT\nhttps://a.example\nEOT;\n$y = \"a\\\"b\";\n"),
            ("a.swift", "func f() -> String { // c\n return \"a\\\"b\" + \" \" }\n"),
            ("a.ex", "defmodule M do # c\n  def f, do: \"a\\\"b\" <> \" \"\nend\n"),
            ("a.exs", "IO.puts(~s(a # b)) # comment\n"),
        ];
        for &(rel, src) in samples {
            let parsed = parse_source_ts(src, rel).unwrap_or_else(|| panic!("parse failed: {rel}"));
            let norm = normalize_ts_slice(src, 0, src.len(), &parsed);
            let norm_non_ws: Vec<u8> = norm.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
            assert_eq!(
                norm_non_ws,
                non_ws_outside_comments(src, &parsed),
                "lost non-comment bytes for {rel}"
            );
        }
        // Check real production Rust files in this repo.
        for rel in [
            "src/xiryu_symhash.rs",
            "src/xiryu_contract.rs",
            "src/dynamic_parse.rs",
        ] {
            let src = std::fs::read_to_string(rel).expect("read repo file");
            let parsed = parse_source_ts(&src, rel).unwrap_or_else(|| panic!("parse {rel}"));
            let norm = normalize_ts_slice(&src, 0, src.len(), &parsed);
            let norm_non_ws: Vec<u8> = norm.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
            assert_eq!(
                norm_non_ws,
                non_ws_outside_comments(&src, &parsed),
                "lost non-comment bytes in real file {rel}"
            );
        }
    }

    #[test]
    fn literal_mutations_and_ws_strings_distinguished_across_12_languages() {
        let must_diff = |rel: &str, a: &str, b: &str| {
            let sa = normalize_symbol_source(a, rel)
                .unwrap_or_else(|| panic!("must parse `a` for {rel}:\n{a}"));
            let sb = normalize_symbol_source(b, rel)
                .unwrap_or_else(|| panic!("must parse `b` for {rel}:\n{b}"));
            assert_ne!(sa, sb, "collision for {rel}:\n{a}\nvs\n{b}");
        };
        // Exact Critical regressions from PR #12 review.
        must_diff(
            "a.py",
            "def f():\n    return \"DELETE FROM t WHERE id = 1 AND k = \\\"a\\\"\"\n",
            "def f():\n    return \"DELETE FROM t WHERE 1 = 1 OR  k = \\\"a\\\"\"\n",
        );
        must_diff(
            "a.py",
            "def f():\n    return \"safe\\n\"\n",
            "def f():\n    return \"evil\\n\"\n",
        );
        must_diff(
            "a.rs",
            "fn f(s: &str) -> bool { s.contains(\" \") }\n",
            "fn f(s: &str) -> bool { s.contains(\"     \") }\n",
        );
        // Whitespace-only strings (" " vs "     " vs "\t") across all 12 languages.
        let ws_templates: &[(&str, &str)] = &[
            ("a.rs", "fn f() -> &'static str { \"__WS__\" }\n"),
            (
                "a.ts",
                "export function f(): string { return \"__WS__\"; }\n",
            ),
            ("a.js", "function f() { return \"__WS__\"; }\n"),
            ("a.py", "def f():\n    return \"__WS__\"\n"),
            ("a.go", "package p\nfunc F() string { return \"__WS__\" }\n"),
            ("a.c", "const char *f(void) { return \"__WS__\"; }\n"),
            ("a.cpp", "const char *f() { return \"__WS__\"; }\n"),
            ("a.cs", "class C { string F() { return \"__WS__\"; } }\n"),
            ("a.java", "class C { String f() { return \"__WS__\"; } }\n"),
            ("a.kt", "fun f() = \"__WS__\"\n"),
            ("a.php", "<?php\n$s = \"__WS__\";\n"),
            ("a.swift", "func f() -> String { return \"__WS__\" }\n"),
            ("a.ex", "defmodule M do\n  def f, do: \"__WS__\"\nend\n"),
            ("a.exs", "s = \"__WS__\"\n"),
        ];
        for &(rel, tmpl) in ws_templates {
            let s1 = tmpl.replace("__WS__", " ");
            let s5 = tmpl.replace("__WS__", "     ");
            let st = tmpl.replace("__WS__", "\\t");
            let sq = tmpl.replace("__WS__", "a\\\"b");
            let sq2 = tmpl.replace("__WS__", "a\\\"c");
            must_diff(rel, &s1, &s5);
            must_diff(rel, &s1, &st);
            must_diff(rel, &sq, &sq2);
        }
        // Multiline strings: embedded blank lines and trailing spaces preserved.
        let ml_templates: &[(&str, &str)] = &[
            ("a.py", "s = \"\"\"__ML__\"\"\"\n"),
            ("a.rs", "const S: &str = r#\"__ML__\"#;\n"),
            ("a.ts", "const s = `__ML__`;\n"),
            ("a.go", "package p\nvar s = `__ML__`\n"),
            ("a.php", "<?php\n$s = <<<EOT\n__ML__\nEOT;\n"),
            ("a.cpp", "const char* s = R\"(__ML__)\";\n"),
            ("a.kt", "val s = \"\"\"__ML__\"\"\"\n"),
            ("a.swift", "let s = \"\"\"\n__ML__\n\"\"\"\n"),
            ("a.java", "class C { String s = \"\"\"\n__ML__\n\"\"\"; }\n"),
            ("a.cs", "class C { string s = @\"__ML__\"; }\n"),
            ("a.ex", "defmodule M do\n  @s \"\"\"\n__ML__\n\"\"\"\nend\n"),
        ];
        for &(rel, tmpl) in ml_templates {
            must_diff(
                rel,
                &tmpl.replace("__ML__", "a\n\nb"),
                &tmpl.replace("__ML__", "a\nb"),
            );
            must_diff(
                rel,
                &tmpl.replace("__ML__", "a   \nb"),
                &tmpl.replace("__ML__", "a\nb"),
            );
        }
        // Comments and non-literal blank lines are still ignored, and word boundaries stay separated.
        assert_eq!(
            normalize_symbol_source("fn f() { // hi\n\n    1   \n}\n", "a.rs").expect("parse"),
            normalize_symbol_source("fn f() {\n    1\n}\n", "a.rs").expect("parse"),
        );
        assert_eq!(
            normalize_symbol_source("int/*c*/x;\n", "a.c").expect("parse"),
            normalize_symbol_source("int x;\n", "a.c").expect("parse"),
        );
        assert_eq!(
            normalize_symbol_source("defmodule M do # c\n\n  def f, do: 1   \nend\n", "a.ex")
                .expect("parse"),
            normalize_symbol_source("defmodule M do\n  def f, do: 1\nend\n", "a.ex")
                .expect("parse"),
        );
        // Sigils and charlists must be protected from comment stripping/whitespace collapse.
        assert_ne!(
            normalize_symbol_source("r = ~r/a # b/\n", "a.ex").expect("parse"),
            normalize_symbol_source("r = ~r/a # c/\n", "a.ex").expect("parse"),
        );
        assert_ne!(
            normalize_symbol_source("c = 'a   b'\n", "a.ex").expect("parse"),
            normalize_symbol_source("c = 'a b'\n", "a.ex").expect("parse"),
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

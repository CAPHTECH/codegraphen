//! Specification and documentation analyzers (`.md`, `.xry`, and configurable DSLs such as `.fsl`).

use crate::analyzer::common::{is_ident, normalize_inline, qualify, FileBuilder};
use crate::analyzer::LanguageAnalyzer;
use crate::error::Result;
use crate::model::{ExtractedFile, SymbolKind};
use std::collections::BTreeSet;

/// Extracts Markdown headings as `code.spec_section` symbols and links inline
/// backticked code references (e.g. `` `apply_patch` ``, `` `Type::method` ``)
/// via soft `corresponds_to` relations.
#[derive(Clone, Debug, Default)]
pub struct MarkdownAnalyzer;

impl MarkdownAnalyzer {
    /// Creates a new Markdown analyzer.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl LanguageAnalyzer for MarkdownAnalyzer {
    fn language_id(&self) -> &'static str {
        "markdown"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["md"]
    }

    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        let mut builder = FileBuilder::new(rel_path, "markdown", source);
        let file_id = builder.file_id.clone();
        let lines: Vec<&str> = source.lines().collect();

        let mut headings: Vec<(usize, usize, String)> = Vec::new();
        let mut in_fence = false;
        for (idx, line) in lines.iter().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                in_fence = !in_fence;
                continue;
            }
            if in_fence {
                continue;
            }
            if let Some((level, title)) = parse_md_heading(trimmed) {
                headings.push((idx + 1, level, title));
            }
        }

        // Record symbols for each heading with line span up to the next heading of <= level.
        let mut section_ranges: Vec<(String, usize, usize)> = Vec::new();
        let mut scope_stack: Vec<(usize, String)> = Vec::new();
        for (pos, (start_line, level, title)) in headings.iter().enumerate() {
            while let Some((prev_lvl, _)) = scope_stack.last() {
                if *prev_lvl >= *level {
                    scope_stack.pop();
                } else {
                    break;
                }
            }
            let parent_scope = scope_stack
                .last()
                .map(|(_, q)| q.as_str())
                .filter(|s| !s.is_empty());
            let qualified = qualify(parent_scope, title);
            let end_line = headings[pos + 1..]
                .iter()
                .find(|(_, next_lvl, _)| *next_lvl <= *level)
                .map(|(next_start, _, _)| next_start.saturating_sub(1))
                .unwrap_or_else(|| lines.len().max(1));

            let sym_id = add_line_span_symbol(
                &mut builder,
                &file_id,
                SymbolKind::SpecSection,
                title.clone(),
                qualified.clone(),
                *start_line,
                end_line.max(*start_line),
                (*line_at(&lines, *start_line)).to_owned(),
            );
            section_ranges.push((sym_id, *start_line, end_line.max(*start_line)));
            scope_stack.push((*level, qualified));
        }

        // Emit soft `corresponds_to` links for backticked identifiers per section.
        let mut seen_refs_per_owner: BTreeSet<(String, String)> = BTreeSet::new();
        for (idx, line) in lines.iter().enumerate() {
            let line_no = idx + 1;
            let owner_id = section_ranges
                .iter()
                .rev()
                .find(|(_, start, end)| line_no >= *start && line_no <= *end)
                .map(|(id, _, _)| id.as_str())
                .unwrap_or(file_id.as_str());
            for token in extract_backtick_refs(line) {
                if seen_refs_per_owner.insert((owner_id.to_owned(), token.clone())) {
                    builder.add_plain_ref(owner_id, "corresponds_to", token);
                }
            }
        }

        Ok(builder.finish())
    }
}

/// Zero-dependency line-based specification/DSL analyzer supporting `.xry`, `.fsl`,
/// and any extension configured via `.codegraphen.toml` or `--spec-ext`.
#[derive(Clone, Debug)]
pub struct GenericSpecAnalyzer {
    extensions: Vec<String>,
}

impl GenericSpecAnalyzer {
    /// Creates a generic specification analyzer handling `extensions` (lowercase, no leading dot).
    #[must_use]
    pub fn new(extensions: Vec<String>) -> Self {
        let mut cleaned = Vec::new();
        for ext in extensions {
            let norm = ext.trim().trim_start_matches('.').to_ascii_lowercase();
            if !norm.is_empty() && norm != "md" && !cleaned.contains(&norm) {
                cleaned.push(norm);
            }
        }
        Self {
            extensions: cleaned,
        }
    }
}

impl LanguageAnalyzer for GenericSpecAnalyzer {
    fn language_id(&self) -> &'static str {
        "spec"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["xry"]
    }

    fn matches_extension(&self, ext: &str) -> bool {
        let norm = ext.to_ascii_lowercase();
        self.extensions.iter().any(|e| e == &norm)
    }

    fn extract_file(&self, rel_path: &str, source: &str) -> Result<ExtractedFile> {
        let mut builder = FileBuilder::new(rel_path, "spec", source);
        let file_id = builder.file_id.clone();
        let lines: Vec<&str> = source.lines().collect();

        let mut decls: Vec<(usize, String, String)> = Vec::new();
        for (idx, raw_line) in lines.iter().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || is_spec_comment(trimmed) {
                continue;
            }
            if let Some((kw, name)) = parse_spec_declaration(trimmed) {
                decls.push((idx + 1, kw, name));
            }
        }

        let mut item_ranges: Vec<(String, usize, usize)> = Vec::new();
        for (pos, (start_line, kw, name)) in decls.iter().enumerate() {
            let end_line = decls
                .get(pos + 1)
                .map(|(next_start, _, _)| next_start.saturating_sub(1))
                .unwrap_or_else(|| lines.len().max(1));
            let qualified = format!("{kw}::{name}");
            let sig = (*line_at(&lines, *start_line)).trim().to_owned();
            let sym_id = add_line_span_symbol(
                &mut builder,
                &file_id,
                SymbolKind::SpecItem,
                name.clone(),
                qualified,
                *start_line,
                end_line.max(*start_line),
                sig,
            );
            item_ranges.push((sym_id, *start_line, end_line.max(*start_line)));
        }

        let mut seen_refs: BTreeSet<(String, String)> = BTreeSet::new();
        for (idx, raw_line) in lines.iter().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || is_spec_comment(trimmed) {
                continue;
            }
            let line_no = idx + 1;
            let owner_id = item_ranges
                .iter()
                .rev()
                .find(|(_, start, end)| line_no >= *start && line_no <= *end)
                .map(|(id, _, _)| id.as_str())
                .unwrap_or(file_id.as_str());
            for tok in extract_spec_identifiers(trimmed) {
                if seen_refs.insert((owner_id.to_owned(), tok.clone())) {
                    builder.add_plain_ref(owner_id, "corresponds_to", tok);
                }
            }
        }

        Ok(builder.finish())
    }
}

#[allow(clippy::too_many_arguments)]
fn add_line_span_symbol(
    builder: &mut FileBuilder<'_>,
    owner_id: &str,
    kind: SymbolKind,
    name: String,
    qualified_name: String,
    start_line: usize,
    end_line: usize,
    signature: String,
) -> String {
    let base_id = format!(
        "sym:{}:{}:{}",
        builder.rel_path,
        kind.as_str(),
        qualified_name
    );
    let count = builder
        .symbols
        .iter()
        .filter(|s| s.id == base_id || s.id.starts_with(&format!("{base_id}#")))
        .count();
    let sym_id = if count == 0 {
        base_id
    } else {
        format!("{base_id}#{}", count + 1)
    };
    let snippet_lines =
        &builder.lines[start_line.saturating_sub(1)..end_line.min(builder.lines.len())];
    let snippet = crate::analyzer::common::truncate_snippet(&snippet_lines.join("\n"), 4000);
    builder.symbols.push(crate::model::ExtractedSymbol {
        id: sym_id.clone(),
        kind,
        name,
        qualified_name,
        start_line,
        end_line,
        signature: normalize_inline(&signature),
        snippet,
        is_test: false,
        cfg_contexts: Vec::new(),
    });
    builder.relations.push(crate::model::ExtractedRelation {
        from_id: owner_id.to_owned(),
        relation_type: "contains".to_owned(),
        target: crate::model::RelationTarget::LocalCell(sym_id.clone()),
    });
    sym_id
}

fn line_at<'a>(lines: &'a [&'a str], line_no: usize) -> &'a &'a str {
    lines.get(line_no.saturating_sub(1)).unwrap_or(&"")
}

fn parse_md_heading(trimmed: &str) -> Option<(usize, String)> {
    let level = trimmed.bytes().take_while(|b| *b == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = trimmed[level..].strip_prefix(' ')?;
    let title = normalize_inline(rest.trim_end_matches('#'));
    (!title.is_empty()).then_some((level, title))
}

fn extract_backtick_refs(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else {
            break;
        };
        let inner = after[..end].trim();
        rest = &after[end + 1..];
        let cleaned = inner
            .trim_end_matches("()")
            .trim_start_matches('&')
            .split('(')
            .next()
            .unwrap_or("")
            .trim();
        if is_code_ref_token(cleaned) {
            out.push(cleaned.to_owned());
        }
    }
    out
}

fn is_code_ref_token(s: &str) -> bool {
    if s.len() < 3 || s.len() > 120 {
        return false;
    }
    let parts: Vec<&str> = s.split("::").collect();
    parts.iter().all(|part| is_ident(part))
}

fn is_spec_comment(trimmed: &str) -> bool {
    trimmed.starts_with('#')
        || trimmed.starts_with("//")
        || trimmed.starts_with("--")
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
}

const SPEC_DECL_KEYWORDS: &[&str] = &[
    "spec",
    "module",
    "model",
    "action",
    "invariant",
    "theorem",
    "lemma",
    "rule",
    "claim",
    "check",
    "property",
    "state",
    "type",
    "entity",
    "relation",
    "pred",
    "predicate",
    "fun",
    "def",
    "fn",
    "table",
    "message",
    "service",
    "rpc",
    "enum",
    "struct",
    "interface",
    "contract",
    "law",
    "scenario",
];

fn parse_spec_declaration(trimmed: &str) -> Option<(String, String)> {
    let mut parts = trimmed.split_whitespace();
    let kw = parts.next()?.trim_end_matches(':');
    if !SPEC_DECL_KEYWORDS.contains(&kw) {
        return None;
    }
    let raw_name = parts.next()?;
    let name = raw_name
        .trim_end_matches([':', '{', '(', ';', ',', '='])
        .trim();
    is_ident(name).then(|| (kw.to_owned(), name.to_owned()))
}

const SPEC_STOPWORDS: &[&str] = &[
    "true",
    "false",
    "and",
    "or",
    "not",
    "next",
    "init",
    "mode",
    "steps",
    "var",
    "let",
    "for",
    "if",
    "else",
    "then",
    "match",
    "return",
    "pub",
    "use",
    "import",
    "from",
    "where",
    "when",
    "all",
    "any",
    "exists",
    "forall",
    "implies",
    "string",
    "int",
    "bool",
    "float",
    "void",
    "none",
    "null",
    "self",
    "this",
    "induction",
    "bmc",
    "const",
    "mut",
    "ref",
    "with",
    "into",
    "has",
    "the",
    "that",
    "this",
    "must",
    "never",
    "always",
];

fn extract_spec_identifiers(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let ch = bytes[i] as char;
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                let c = bytes[i] as char;
                if c.is_ascii_alphanumeric() || c == '_' {
                    i += 1;
                } else if c == ':' && i + 1 < bytes.len() && bytes[i + 1] == b':' {
                    i += 2;
                } else {
                    break;
                }
            }
            let tok = line[start..i].trim_end_matches(':');
            if is_code_ref_token(tok)
                && !SPEC_STOPWORDS.contains(&tok.to_ascii_lowercase().as_str())
                && !SPEC_DECL_KEYWORDS.contains(&tok)
            {
                out.push(tok.to_owned());
            }
        } else {
            i += 1;
        }
    }
    out
}

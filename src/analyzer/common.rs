//! Shared tree-sitter parsing helpers and symbol/relation builder across language analyzers.

use crate::error::{CodeGraphenError, Result};
use crate::model::{
    ExtractedFile, ExtractedRelation, ExtractedSymbol, RelationTarget, SymbolKind, SymbolRefTarget,
};
use crate::storage::is_test_rel_path;
use std::collections::BTreeMap;
use tree_sitter::{Language, Node, Parser, Tree};

/// Parses `source` using `language` and returns the concrete syntax tree.
pub(crate) fn parse_tree(language: &Language, rel_path: &str, source: &str) -> Result<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(language)
        .map_err(|err| CodeGraphenError::Parse {
            path: rel_path.to_owned(),
            reason: format!("failed to load tree-sitter grammar: {err}"),
        })?;
    parser
        .parse(source, None)
        .ok_or_else(|| CodeGraphenError::Parse {
            path: rel_path.to_owned(),
            reason: "tree-sitter returned no parse tree".to_owned(),
        })
}

/// Returns `Err(CodeGraphenError::Parse)` if `root` contains any syntax error or missing node.
pub(crate) fn require_no_syntax_errors(root: Node<'_>, rel_path: &str, source: &str) -> Result<()> {
    if root.has_error() {
        return Err(CodeGraphenError::Parse {
            path: rel_path.to_owned(),
            reason: format!("syntax error at {}", first_error_hint(root, source)),
        });
    }
    Ok(())
}

/// Formats a compact diagnostic pointing at the first error or missing node.
pub(crate) fn first_error_hint(node: Node<'_>, source: &str) -> String {
    if node.is_error() || node.is_missing() {
        let pos = node.start_position();
        let text = truncate_snippet(node_text(node, source), 60);
        return format!(
            "{}:{} ({}) {:?}",
            pos.row + 1,
            pos.column + 1,
            node.kind(),
            text
        );
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.has_error() {
            return first_error_hint(child, source);
        }
    }
    "unknown error node".to_owned()
}

/// Returns the UTF-8 source slice corresponding to `node`.
pub(crate) fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    source.get(node.byte_range()).unwrap_or("")
}

/// Returns the trimmed `name` field text of `node`, when present and non-empty.
pub(crate) fn node_name(node: Node<'_>, source: &str) -> Option<String> {
    let name_node = node.child_by_field_name("name")?;
    let name = normalize_inline(node_text(name_node, source));
    (!name.is_empty()).then_some(name)
}

/// Collapses internal whitespace sequences into single spaces and trims ends.
pub(crate) fn normalize_inline(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Truncates `text` to at most `max_chars` Unicode scalar values.
pub(crate) fn truncate_snippet(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        text.chars().take(max_chars).collect()
    }
}

/// Joins an optional scope prefix with `name` using the canonical `"::"` separator.
pub(crate) fn qualify(prefix: Option<&str>, name: &str) -> String {
    match prefix {
        Some(p) if !p.is_empty() => format!("{p}::{name}"),
        _ => name.to_owned(),
    }
}

/// Returns true when `s` begins with an ASCII uppercase letter.
pub(crate) fn starts_uppercase(s: &str) -> bool {
    s.chars().next().is_some_and(|ch| ch.is_ascii_uppercase())
}

/// Returns true when `s` is a non-empty ASCII identifier (`[A-Za-z0-9_]+`).
pub(crate) fn is_ident(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Strips matching surrounding single, double, or backtick quotes.
pub(crate) fn strip_quotes(raw: &str) -> &str {
    let trimmed = raw.trim();
    for q in ['"', '\'', '`'] {
        if let Some(inner) = trimmed.strip_prefix(q).and_then(|s| s.strip_suffix(q)) {
            return inner;
        }
    }
    trimmed
}

/// Normalizes a type expression across languages into a bare type identifier.
///
/// Strips references/pointers, nullability markers, lifetimes, common generic wrappers,
/// type parameter lists, array suffixes, and namespace qualifiers (`::`, `.`, `\`).
pub(crate) fn clean_simple_type(raw: &str) -> String {
    let mut text = normalize_inline(raw);
    loop {
        if let Some(rest) = text.strip_prefix("&mut ") {
            text = rest.trim().to_owned();
        } else if let Some(rest) = text.strip_prefix('&') {
            text = rest.trim().to_owned();
        } else if let Some(rest) = text.strip_prefix("mut ") {
            text = rest.trim().to_owned();
        } else if let Some(rest) = text.strip_prefix('*') {
            text = rest.trim().to_owned();
        } else if let Some(rest) = text.strip_prefix('?') {
            text = rest.trim().to_owned();
        } else if let Some(rest) = text.strip_prefix('!') {
            text = rest.trim().to_owned();
        } else if let Some(rest) = text.strip_prefix(':') {
            text = rest.trim().to_owned();
        } else if let Some(rest) = text.strip_prefix("[]") {
            text = rest.trim().to_owned();
        } else {
            break;
        }
    }
    while let Some(rest) = text
        .strip_suffix('?')
        .or_else(|| text.strip_suffix('!'))
        .or_else(|| text.strip_suffix("[]"))
    {
        text = rest.trim().to_owned();
    }
    if text.starts_with('\'') {
        if let Some((_, after)) = text.split_once(' ') {
            return clean_simple_type(after);
        }
    }
    for wrapper in [
        "Option<",
        "Box<",
        "Arc<",
        "Rc<",
        "RefCell<",
        "Mutex<",
        "Promise<",
        "Result<",
        "Task<",
        "List<",
        "Array<",
        "Set<",
        "Optional<",
        "ArrayList<",
        "MutableList<",
    ] {
        if let Some(inner) = text.strip_prefix(wrapper).and_then(|s| s.strip_suffix('>')) {
            let first_arg = inner.split(',').next().unwrap_or(inner);
            return clean_simple_type(first_arg);
        }
    }
    if let Some(inner) = text
        .strip_prefix("Optional[")
        .and_then(|s| s.strip_suffix(']'))
    {
        return clean_simple_type(inner);
    }
    let head = text
        .split(['<', '[', '(', '|'])
        .next()
        .unwrap_or(&text)
        .trim();
    let tail = head
        .rsplit("::")
        .next()
        .unwrap_or(head)
        .rsplit('.')
        .next()
        .unwrap_or(head)
        .rsplit('\\')
        .next()
        .unwrap_or(head)
        .trim();
    tail.to_owned()
}

/// Accumulates extracted symbols and relations for one source file with deterministic `#N` deduplication.
pub(crate) struct FileBuilder<'a> {
    pub(crate) rel_path: &'a str,
    pub(crate) language: &'static str,
    pub(crate) source: &'a str,
    pub(crate) lines: Vec<&'a str>,
    pub(crate) file_id: String,
    pub(crate) file_is_test: bool,
    pub(crate) symbols: Vec<ExtractedSymbol>,
    pub(crate) relations: Vec<ExtractedRelation>,
    pub(crate) import_aliases: BTreeMap<String, String>,
    seen_ids: BTreeMap<String, usize>,
}

impl<'a> FileBuilder<'a> {
    /// Creates a builder pre-populated with the root `SymbolKind::File` symbol.
    pub(crate) fn new(rel_path: &'a str, language: &'static str, source: &'a str) -> Self {
        let lines: Vec<&str> = source.lines().collect();
        let file_id = format!("file:{rel_path}");
        let file_is_test = is_test_rel_path(rel_path);
        let root_symbol = ExtractedSymbol {
            id: file_id.clone(),
            kind: SymbolKind::File,
            name: rel_path.to_owned(),
            qualified_name: rel_path.to_owned(),
            start_line: 1,
            end_line: lines.len().max(1),
            signature: rel_path.to_owned(),
            snippet: truncate_snippet(source, 8000),
            is_test: file_is_test,
            cfg_contexts: Vec::new(),
        };
        Self {
            rel_path,
            language,
            source,
            lines,
            file_id,
            file_is_test,
            symbols: vec![root_symbol],
            relations: Vec::new(),
            import_aliases: BTreeMap::new(),
            seen_ids: BTreeMap::new(),
        }
    }

    /// Adds a symbol and its `contains` relation from `owner_id`, returning its unique cell ID.
    pub(crate) fn add_symbol(
        &mut self,
        node: Node<'_>,
        owner_id: &str,
        kind: SymbolKind,
        name: String,
        qualified_name: String,
        is_test: bool,
    ) -> String {
        self.add_symbol_with_contexts(
            node,
            owner_id,
            kind,
            name,
            qualified_name,
            is_test,
            Vec::new(),
        )
    }

    /// Adds a symbol with explicit higher-order context IDs (e.g. `context:cfg:feature:foo`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add_symbol_with_contexts(
        &mut self,
        node: Node<'_>,
        owner_id: &str,
        kind: SymbolKind,
        name: String,
        qualified_name: String,
        is_test: bool,
        cfg_contexts: Vec<String>,
    ) -> String {
        let base_id = format!("sym:{}:{}:{}", self.rel_path, kind.as_str(), qualified_name);
        let count = self.seen_ids.entry(base_id.clone()).or_insert(0);
        *count += 1;
        let sym_id = if *count == 1 {
            base_id
        } else {
            format!("{base_id}#{count}")
        };
        let start_line = node.start_position().row + 1;
        let end_line = node.end_position().row + 1;
        let snippet = node_text(node, self.source);
        let signature = self
            .lines
            .get(start_line.saturating_sub(1))
            .map(|line| line.trim().to_owned())
            .unwrap_or_else(|| name.clone());

        self.symbols.push(ExtractedSymbol {
            id: sym_id.clone(),
            kind,
            name,
            qualified_name,
            start_line,
            end_line,
            signature,
            snippet: truncate_snippet(snippet, 4000),
            is_test,
            cfg_contexts,
        });
        self.relations.push(ExtractedRelation {
            from_id: owner_id.to_owned(),
            relation_type: "contains".to_owned(),
            target: RelationTarget::LocalCell(sym_id.clone()),
        });
        sym_id
    }

    /// Records a relation pointing to a symbolic reference target.
    pub(crate) fn add_ref(&mut self, from_id: &str, relation_type: &str, target: SymbolRefTarget) {
        if target.name.trim().is_empty() {
            return;
        }
        self.relations.push(ExtractedRelation {
            from_id: from_id.to_owned(),
            relation_type: relation_type.to_owned(),
            target: RelationTarget::SymbolRef(target),
        });
    }

    /// Records a plain symbolic reference relation (e.g. `imports`, `extends`, `implements`).
    pub(crate) fn add_plain_ref(&mut self, from_id: &str, relation_type: &str, name: String) {
        let cleaned = normalize_inline(&name);
        if cleaned.is_empty() {
            return;
        }
        self.add_ref(from_id, relation_type, SymbolRefTarget::plain(cleaned));
    }

    /// Records a file-local import alias (`local_name -> canonical :: path`).
    pub(crate) fn add_import_alias(&mut self, local: String, target_path: String) {
        let local_clean = normalize_inline(&local);
        let target_clean = normalize_inline(&target_path);
        if !local_clean.is_empty() && !target_clean.is_empty() {
            self.import_aliases.insert(local_clean, target_clean);
        }
    }

    /// Finalizes the extracted file output.
    pub(crate) fn finish(self) -> ExtractedFile {
        ExtractedFile {
            rel_path: self.rel_path.to_owned(),
            language: self.language.to_owned(),
            symbols: self.symbols,
            relations: self.relations,
            import_aliases: self.import_aliases,
        }
    }
}

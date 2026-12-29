//! Strict SQL table read/write extraction from comment-stripped string literals.

use std::collections::BTreeSet;

const SQL_KEYWORDS_LIST: &str = "\
select from where table index values set into and or not null true false as on in is by order \
group having limit offset join inner left right outer cross full natural union all distinct \
exists if case when then else end create alter drop insert update delete replace with recursive \
each row rows only temp temporary virtual view trigger column constraint primary foreign key \
references default check unique sqlite_master sqlite_schema sqlite_sequence sqlite_temp_master \
dual information_schema pg_catalog excluded new old json_each json_tree unnest generate_series \
the an to of for that this these those which any some such no it be are was were self none \
returning conflict ignore abort fail rollback using between like glob \
add modify change rename";

fn is_stmt_start(tokens: &[&str], i: usize) -> bool {
    i == 0 || tokens[i - 1] == ";" || is_kw(tokens[i - 1], "EXPLAIN")
}

/// Collects table names declared via `CREATE TABLE` in `sql`.
pub(crate) fn extract_create_tables(raw_sql: &str) -> Vec<(String, &'static str)> {
    let sql = strip_sql_comments(raw_sql);
    let tokens = tokenize_sql(&sql);
    let mut out = Vec::new();
    for i in 0..tokens.len().saturating_sub(2) {
        if !is_kw(tokens[i], "CREATE") || !is_stmt_start(&tokens, i) {
            continue;
        }
        let mut j = i + 1;
        if tokens
            .get(j)
            .is_some_and(|t| is_kw(t, "TEMP") || is_kw(t, "TEMPORARY") || is_kw(t, "VIRTUAL"))
        {
            j += 1;
        }
        if !tokens.get(j).is_some_and(|t| is_kw(t, "TABLE")) {
            continue;
        }
        j += 1;
        if tokens.get(j).is_some_and(|t| is_kw(t, "IF"))
            && tokens.get(j + 1).is_some_and(|t| is_kw(t, "NOT"))
            && tokens.get(j + 2).is_some_and(|t| is_kw(t, "EXISTS"))
        {
            j += 3;
        }
        let Some((name, _)) = tokens.get(j).and_then(|raw| normalize_table_name(raw)) else {
            continue;
        };
        let next_ok = tokens
            .get(j + 1)
            .is_some_and(|t| *t == "(" || is_kw(t, "AS") || is_kw(t, "USING"));
        if next_ok {
            out.push((name, "writes_table"));
        }
    }
    out
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StmtKind {
    Select,
    Insert,
    Update,
    Delete,
    Ddl,
}

/// Extracts validated `(table_name, relation_type)` pairs from a SQL string literal.
pub(crate) fn extract_sql_tables(
    lit: &str,
    known_tables: &BTreeSet<String>,
) -> Vec<(String, &'static str)> {
    let sql = strip_sql_comments(lit);
    let tokens = tokenize_sql(&sql);
    if tokens.len() < 3 {
        return Vec::new();
    }
    let (ctes, cte_end_indices) = parse_ctes(&tokens);
    let mut out = extract_create_tables(&sql);
    let mut stmt: Option<StmtKind> = None;
    let mut stmt_stack: Vec<Option<StmtKind>> = Vec::new();
    let mut stmt_has_read_signal = false;
    let mut stmt_end = next_stmt_end(&tokens, 0);
    let mut read_signal = has_sql_read_signal(&tokens[0..stmt_end]);

    for (i, &tok) in tokens.iter().enumerate() {
        if tok == ";" {
            stmt = None;
            stmt_stack.clear();
            stmt_end = next_stmt_end(&tokens, i + 1);
            stmt_has_read_signal = false;
            read_signal = has_sql_read_signal(&tokens[i + 1..stmt_end]);
            continue;
        }
        if tok == "(" {
            stmt_stack.push(stmt);
            stmt = None;
            continue;
        }
        if tok == ")" {
            stmt = stmt_stack.pop().flatten();
            continue;
        }
        if !stmt_has_read_signal && read_signal {
            stmt_has_read_signal = true;
        }
        if let Some(new_stmt) = detect_stmt_start(&tokens, i, stmt, &cte_end_indices) {
            stmt = Some(new_stmt);
        }
        let Some(active) = stmt else {
            continue;
        };
        if let Some(hit) = match_sql_clause(
            &tokens,
            i,
            active,
            stmt_has_read_signal,
            known_tables,
            &ctes,
        ) {
            out.push(hit);
        }
    }
    out
}

fn next_stmt_end(tokens: &[&str], from: usize) -> usize {
    let mut depth = 0usize;
    for (idx, &tok) in tokens.iter().enumerate().skip(from) {
        match tok {
            "(" => depth += 1,
            ")" => depth = depth.saturating_sub(1),
            ";" if depth == 0 => return idx,
            _ => {}
        }
    }
    tokens.len()
}

fn is_dml_start_prev(tokens: &[&str], i: usize, cte_end_indices: &BTreeSet<usize>) -> bool {
    if i == 0 {
        return true;
    }
    let prev = tokens[i - 1];
    prev == ";"
        || prev == "("
        || is_kw(prev, "EXPLAIN")
        || is_kw(prev, "PLAN")
        || cte_end_indices.contains(&(i - 1))
}

fn detect_stmt_start(
    tokens: &[&str],
    i: usize,
    current: Option<StmtKind>,
    cte_end_indices: &BTreeSet<usize>,
) -> Option<StmtKind> {
    let tok = tokens[i];
    let dml_start = is_dml_start_prev(tokens, i, cte_end_indices);
    if is_kw(tok, "SELECT") {
        let prev = i.checked_sub(1).map(|idx| tokens[idx]);
        let after_union = prev.is_some_and(|p| {
            is_kw(p, "UNION")
                || is_kw(p, "INTERSECT")
                || is_kw(p, "EXCEPT")
                || (is_kw(p, "ALL") && i >= 2 && is_kw(tokens[i - 2], "UNION"))
        });
        let after_ddl_as = current == Some(StmtKind::Ddl) && prev.is_some_and(|p| is_kw(p, "AS"));
        let after_insert = current == Some(StmtKind::Insert);
        return (dml_start || after_union || after_ddl_as || after_insert)
            .then_some(StmtKind::Select);
    }
    if (is_kw(tok, "INSERT") || is_kw(tok, "REPLACE")) && dml_start {
        return Some(StmtKind::Insert);
    }
    if is_kw(tok, "UPDATE") && dml_start {
        return Some(StmtKind::Update);
    }
    if is_kw(tok, "DELETE") && dml_start {
        return Some(StmtKind::Delete);
    }
    if (is_kw(tok, "CREATE") || is_kw(tok, "ALTER") || is_kw(tok, "DROP"))
        && is_stmt_start(tokens, i)
    {
        return Some(StmtKind::Ddl);
    }
    None
}

fn is_strong(
    name: &str,
    quoted: bool,
    extra: bool,
    known: &BTreeSet<String>,
    ctes: &BTreeSet<String>,
) -> bool {
    !ctes.contains(name) && (known.contains(name) || quoted || name.contains('_') || extra)
}

fn match_sql_clause(
    tokens: &[&str],
    i: usize,
    stmt: StmtKind,
    read_signal: bool,
    known: &BTreeSet<String>,
    ctes: &BTreeSet<String>,
) -> Option<(String, &'static str)> {
    let tok = tokens[i];
    if stmt == StmtKind::Ddl
        && (is_kw(tok, "ALTER") || is_kw(tok, "DROP"))
        && is_stmt_start(tokens, i)
        && tokens.get(i + 1).is_some_and(|t| is_kw(t, "TABLE"))
    {
        let skip_if = usize::from(
            tokens.get(i + 2).is_some_and(|t| is_kw(t, "IF"))
                && tokens.get(i + 3).is_some_and(|t| is_kw(t, "EXISTS")),
        ) * 2;
        let name_idx = i + 2 + skip_if;
        let (name, _) = tokens.get(name_idx).and_then(|t| normalize_table_name(t))?;
        let next = tokens.get(name_idx + 1).copied();
        let syntax_ok = if is_kw(tok, "ALTER") {
            next.is_some_and(|t| {
                [
                    "ADD", "DROP", "RENAME", "ALTER", "MODIFY", "CHANGE", "SET", "VALIDATE",
                    "ENABLE", "DISABLE", "OWNER", "CONVERT", "CLUSTER",
                ]
                .iter()
                .any(|kw| is_kw(t, kw))
            })
        } else {
            next.is_none()
                || next.is_some_and(|t| t == ";" || is_kw(t, "CASCADE") || is_kw(t, "RESTRICT"))
        };
        return syntax_ok.then_some((name, "writes_table"));
    }
    if stmt == StmtKind::Insert && is_kw(tok, "INTO") && i > 0 {
        let prev = tokens[i - 1];
        if [
            "INSERT", "REPLACE", "IGNORE", "OR", "FAIL", "ABORT", "ROLLBACK",
        ]
        .iter()
        .any(|kw| is_kw(prev, kw))
        {
            let (name, q) = tokens.get(i + 1).and_then(|t| normalize_table_name(t))?;
            let extra = tok == "INTO"
                || tokens
                    .iter()
                    .any(|t| is_kw(t, "VALUES") || is_kw(t, "SELECT") || is_kw(t, "DEFAULT"));
            return is_strong(&name, q, extra, known, ctes).then_some((name, "writes_table"));
        }
    }
    if stmt == StmtKind::Update && is_kw(tok, "UPDATE") {
        let j = i + 1 + usize::from(tokens.get(i + 1).is_some_and(|t| is_kw(t, "OR"))) * 2;
        let (name, _) = tokens.get(j).and_then(|t| normalize_table_name(t))?;
        let has_set = tokens[j + 1..].iter().take(4).any(|t| is_kw(t, "SET"));
        return (has_set && !ctes.contains(&name)).then_some((name, "writes_table"));
    }
    if stmt == StmtKind::Delete
        && is_kw(tok, "DELETE")
        && tokens.get(i + 1).is_some_and(|t| is_kw(t, "FROM"))
    {
        let (name, q) = tokens.get(i + 2).and_then(|t| normalize_table_name(t))?;
        let extra = (tok == "DELETE" && tokens[i + 1] == "FROM")
            || tokens.iter().any(|t| is_kw(t, "WHERE") || *t == ";");
        return is_strong(&name, q, extra, known, ctes).then_some((name, "writes_table"));
    }
    if stmt == StmtKind::Select && is_kw(tok, "FROM") && !(i > 0 && is_kw(tokens[i - 1], "DELETE"))
    {
        let (name, q) = tokens.get(i + 1).and_then(|t| normalize_table_name(t))?;
        let extra = name.contains('.') || read_signal;
        return is_strong(&name, q, extra, known, ctes).then_some((name, "reads_table"));
    }
    if matches!(stmt, StmtKind::Select | StmtKind::Update | StmtKind::Delete) && is_kw(tok, "JOIN")
    {
        let (name, q) = tokens.get(i + 1).and_then(|t| normalize_table_name(t))?;
        return is_strong(&name, q, read_signal, known, ctes).then_some((name, "reads_table"));
    }
    None
}

fn strip_sql_comments(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(b' ');
        } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    i += 2;
                    break;
                }
                i += 1;
            }
            out.push(b' ');
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn tokenize_sql(sql: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if matches!(b, b'(' | b')' | b',' | b';' | b'=') {
            tokens.push(&sql[i..i + 1]);
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'(' | b')' | b',' | b';' | b'=')
        {
            i += 1;
        }
        tokens.push(&sql[start..i]);
    }
    tokens
}

fn normalize_table_name(raw: &str) -> Option<(String, bool)> {
    let trimmed = raw.trim_end_matches([';', ',']);
    let quoted = (trimmed.starts_with('`') && trimmed.ends_with('`'))
        || (trimmed.starts_with('"') && trimmed.ends_with('"'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'));
    let inner = if quoted && trimmed.len() >= 2 {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    if !(2..=64).contains(&inner.len()) {
        return None;
    }
    let first = inner.as_bytes()[0];
    if (!first.is_ascii_alphabetic() && first != b'_')
        || !inner
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.'))
    {
        return None;
    }
    let lower = inner.to_ascii_lowercase();
    if lower.contains("..") || lower.ends_with('.') || lower.starts_with('.') {
        return None;
    }
    let leaf = lower.rsplit('.').next().unwrap_or(&lower);
    let is_kw_leaf = SQL_KEYWORDS_LIST
        .split_ascii_whitespace()
        .any(|k| k == leaf);
    (!is_kw_leaf).then_some((lower, quoted))
}

fn is_kw(tok: &str, expected: &str) -> bool {
    tok.eq_ignore_ascii_case(expected)
}

fn skip_paren_group(tokens: &[&str], open_idx: usize) -> Option<usize> {
    if tokens.get(open_idx) != Some(&"(") {
        return None;
    }
    let mut depth = 0usize;
    for (idx, &tok) in tokens.iter().enumerate().skip(open_idx) {
        if tok == "(" {
            depth += 1;
        } else if tok == ")" {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(idx);
            }
        }
    }
    None
}

fn parse_ctes(tokens: &[&str]) -> (BTreeSet<String>, BTreeSet<usize>) {
    let mut ctes = BTreeSet::new();
    let mut end_indices = BTreeSet::new();
    for i in 0..tokens.len().saturating_sub(2) {
        let at_start = is_stmt_start(tokens, i) || tokens.get(i.wrapping_sub(1)) == Some(&"(");
        if !is_kw(tokens[i], "WITH") || !at_start {
            continue;
        }
        let mut j = i + 1 + usize::from(tokens.get(i + 1).is_some_and(|t| is_kw(t, "RECURSIVE")));
        while let Some((name, _)) = tokens.get(j).and_then(|t| normalize_table_name(t)) {
            j += 1;
            if tokens.get(j) == Some(&"(") {
                let Some(cols_end) = skip_paren_group(tokens, j) else {
                    break;
                };
                j = cols_end + 1;
            }
            if !tokens.get(j).is_some_and(|t| is_kw(t, "AS")) {
                break;
            }
            j += 1;
            if tokens.get(j).is_some_and(|t| is_kw(t, "NOT")) {
                j += 1;
            }
            if tokens.get(j).is_some_and(|t| is_kw(t, "MATERIALIZED")) {
                j += 1;
            }
            let Some(body_end) = skip_paren_group(tokens, j) else {
                break;
            };
            ctes.insert(name);
            j = body_end + 1;
            if tokens.get(j) == Some(&",") {
                j += 1;
            } else {
                end_indices.insert(body_end);
                break;
            }
        }
    }
    (ctes, end_indices)
}

fn has_sql_read_signal(tokens: &[&str]) -> bool {
    tokens.iter().any(|t| {
        matches!(*t, "=" | ";" | "*" | ",")
            || t.starts_with('?')
            || t.starts_with('$')
            || [
                "WHERE", "JOIN", "ORDER", "GROUP", "LIMIT", "HAVING", "UNION", "DISTINCT",
            ]
            .iter()
            .any(|kw| is_kw(t, kw))
    })
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Returns byte length of a Rust char literal starting at `bytes[i] == b'\''`.
fn rust_char_literal_len(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes.get(i) != Some(&b'\'') {
        return None;
    }
    let next = *bytes.get(i + 1)?;
    if next == b'\n' || next == b'\'' {
        return None;
    }
    if next == b'\\' {
        if bytes.get(i + 3) == Some(&b'\'') {
            return Some(4);
        }
        if bytes.get(i + 2) == Some(&b'x') && bytes.get(i + 5) == Some(&b'\'') {
            return Some(6);
        }
        if bytes.get(i + 2) == Some(&b'u') && bytes.get(i + 3) == Some(&b'{') {
            for k in (i + 5)..bytes.len().min(i + 12) {
                if bytes[k] == b'}' && bytes.get(k + 1) == Some(&b'\'') {
                    return Some(k + 2 - i);
                }
            }
        }
        return None;
    }
    if bytes.get(i + 2) == Some(&b'\'') {
        return Some(3);
    }
    let tail = std::str::from_utf8(&bytes[i + 1..]).ok()?;
    let ch_len = tail.chars().next()?.len_utf8();
    (bytes.get(i + 1 + ch_len) == Some(&b'\'')).then_some(ch_len + 2)
}

/// Strips language comments while preserving string literals and line numbers.
pub(crate) fn strip_comments(src: &str, language: &str) -> String {
    let bytes = src.as_bytes();
    let (is_hash_comment, is_rust) = (matches!(language, "python" | "elixir"), language == "rust");
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let at_word_start = i == 0 || !is_ident_byte(bytes[i - 1]);
        if !is_hash_comment && b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                out.push(b' ');
                i += 1;
            }
        } else if !is_hash_comment && b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            out.extend_from_slice(b"  ");
            while i < bytes.len() {
                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    out.extend_from_slice(b"  ");
                    i += 2;
                    break;
                }
                out.push(if bytes[i] == b'\n' { b'\n' } else { b' ' });
                i += 1;
            }
        } else if is_hash_comment && b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                out.push(b' ');
                i += 1;
            }
        } else if is_rust
            && at_word_start
            && b == b'r'
            && matches!(bytes.get(i + 1), Some(b'"' | b'#'))
        {
            if let Some((end, _)) = read_rust_raw_string(bytes, i) {
                out.extend_from_slice(&bytes[i..end]);
                i = end;
            } else {
                out.push(b);
                i += 1;
            }
        } else if is_rust && at_word_start && b == b'b' && bytes.get(i + 1) == Some(&b'\'') {
            if let Some(len) = rust_char_literal_len(bytes, i + 1) {
                let end = (i + 1 + len).min(bytes.len());
                out.extend_from_slice(&bytes[i..end]);
                i = end;
            } else {
                out.push(b);
                i += 1;
            }
        } else if is_rust && b == b'\'' {
            let step = rust_char_literal_len(bytes, i).unwrap_or(1);
            out.extend_from_slice(&bytes[i..(i + step).min(bytes.len())]);
            i += step;
        } else if b == b'"' || (!is_rust && b == b'\'') || (!is_hash_comment && b == b'`') {
            copy_string_literal(bytes, &mut i, &mut out, is_hash_comment);
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Extracts `(1-based start line, literal body)` pairs of length >= 10.
pub(crate) fn extract_string_literals(clean: &str, language: &str) -> Vec<(usize, String)> {
    let bytes = clean.as_bytes();
    let (is_rust, is_hash_comment) = (language == "rust", matches!(language, "python" | "elixir"));
    let mut out = Vec::new();
    let (mut i, mut line) = (0usize, 1usize);
    while i < bytes.len() {
        let b = bytes[i];
        let at_word_start = i == 0 || !is_ident_byte(bytes[i - 1]);
        if b == b'\n' {
            line += 1;
            i += 1;
        } else if is_rust
            && at_word_start
            && b == b'r'
            && matches!(bytes.get(i + 1), Some(b'"' | b'#'))
        {
            if let Some((end, text)) = read_rust_raw_string(bytes, i) {
                let start_line = line;
                line += text.bytes().filter(|&c| c == b'\n').count();
                if text.len() >= 10 {
                    out.push((start_line, text));
                }
                i = end;
            } else {
                i += 1;
            }
        } else if is_rust && at_word_start && b == b'b' && bytes.get(i + 1) == Some(&b'\'') {
            if let Some(len) = rust_char_literal_len(bytes, i + 1) {
                i += 1 + len;
            } else {
                i += 1;
            }
        } else if is_rust && b == b'\'' {
            i += rust_char_literal_len(bytes, i).unwrap_or(1);
        } else if b == b'"' || (!is_rust && b == b'\'') || (!is_hash_comment && b == b'`') {
            let start_line = line;
            let (end, text) = read_quoted_literal(bytes, i, is_hash_comment);
            line += text.bytes().filter(|&c| c == b'\n').count();
            if text.len() >= 10 {
                out.push((start_line, text));
            }
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

fn copy_string_literal(bytes: &[u8], i: &mut usize, out: &mut Vec<u8>, is_py: bool) {
    let q = bytes[*i];
    let triple = is_py && bytes.get(*i + 1) == Some(&q) && bytes.get(*i + 2) == Some(&q);
    let delim = if triple { 3 } else { 1 };
    out.extend_from_slice(&bytes[*i..*i + delim]);
    *i += delim;
    while *i < bytes.len() {
        if bytes[*i] == b'\\' && *i + 1 < bytes.len() {
            out.extend_from_slice(&bytes[*i..*i + 2]);
            *i += 2;
            continue;
        }
        let closed = if triple {
            bytes[*i] == q && bytes.get(*i + 1) == Some(&q) && bytes.get(*i + 2) == Some(&q)
        } else {
            bytes[*i] == q
        };
        if closed {
            out.extend_from_slice(&bytes[*i..*i + delim]);
            *i += delim;
            return;
        }
        out.push(bytes[*i]);
        *i += 1;
    }
}

fn read_rust_raw_string(bytes: &[u8], start: usize) -> Option<(usize, String)> {
    let mut j = start + 1;
    let mut hashes = 0usize;
    while j < bytes.len() && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if bytes.get(j) != Some(&b'"') {
        return None;
    }
    j += 1;
    let body_start = j;
    while j < bytes.len() {
        if bytes[j] == b'"'
            && bytes[j + 1..].len() >= hashes
            && bytes[j + 1..j + 1 + hashes].iter().all(|&c| c == b'#')
        {
            return Some((
                j + 1 + hashes,
                String::from_utf8_lossy(&bytes[body_start..j]).into_owned(),
            ));
        }
        j += 1;
    }
    None
}

fn read_quoted_literal(bytes: &[u8], start: usize, is_py: bool) -> (usize, String) {
    let q = bytes[start];
    let triple = is_py && bytes.get(start + 1) == Some(&q) && bytes.get(start + 2) == Some(&q);
    let delim = if triple { 3 } else { 1 };
    let mut j = start + delim;
    let body_start = j;
    while j < bytes.len() {
        if bytes[j] == b'\\' && j + 1 < bytes.len() {
            j += 2;
            continue;
        }
        let closed = if triple {
            bytes[j] == q && bytes.get(j + 1) == Some(&q) && bytes.get(j + 2) == Some(&q)
        } else {
            bytes[j] == q
        };
        if closed {
            return (
                j + delim,
                String::from_utf8_lossy(&bytes[body_start..j]).into_owned(),
            );
        }
        j += 1;
    }
    (j, String::new())
}

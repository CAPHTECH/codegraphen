//! SQLite `file:` URI parsing, existence checks, and percent-encoded URI synthesis
//! so `SqliteSpaceStore::open` never treats a `file:` URI as a nested directory path.

use crate::error::{CodeGraphenError, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Parsed representation of a SQLite database path or `file:` URI.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedDbPath {
    /// Whether the input used the `file:` URI scheme.
    pub is_uri: bool,
    /// Whether the target refers to an in-memory SQLite database.
    pub is_memory: bool,
    /// Decoded filesystem path (empty for anonymous in-memory databases).
    pub fs_path: PathBuf,
    /// Percent-decoded `(key, value)` query parameters in original order.
    pub query_params: Vec<(String, String)>,
}

impl ParsedDbPath {
    /// Returns the first value for query parameter `key` (matching SQLite's `sqlite3_uri_parameter`).
    #[must_use]
    pub fn query_param(&self, key: &str) -> Option<&str> {
        self.query_params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// Returns true when the URI explicitly sets `immutable` to a SQLite-truthy value.
    #[must_use]
    pub fn has_immutable_enabled(&self) -> bool {
        self.query_param("immutable")
            .and_then(parse_sqlite_uri_bool)
            == Some(true)
    }

    /// Returns true when the URI explicitly disables `immutable` (`0`/`false`/`no`/`off`).
    #[must_use]
    pub fn has_immutable_disabled(&self) -> bool {
        self.query_param("immutable")
            .and_then(parse_sqlite_uri_bool)
            == Some(false)
    }

    /// Returns true when the URI explicitly requests read-only access (`mode=ro` or `immutable=1`).
    #[must_use]
    pub fn is_read_only_uri(&self) -> bool {
        self.query_params
            .iter()
            .any(|(k, v)| k == "mode" && v == "ro")
            || self.has_immutable_enabled()
    }

    /// Returns true when the URI forbids creating a missing database file (`mode=ro`, `mode=rw`, or `immutable=1`).
    #[must_use]
    pub fn disallows_create(&self) -> bool {
        self.is_read_only_uri()
            || self
                .query_params
                .iter()
                .any(|(k, v)| k == "mode" && v == "rw")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UriOpenMode {
    Preserve,
    ReadOnly,
    ReadOnlyImmutable,
}

/// Parses a plain filesystem path, `:memory:`, or SQLite `file:` URI.
pub fn parse_db_path(path: &Path) -> Result<ParsedDbPath> {
    let Some(raw) = path.to_str() else {
        return Ok(ParsedDbPath {
            is_uri: false,
            is_memory: false,
            fs_path: path.to_path_buf(),
            query_params: Vec::new(),
        });
    };

    if raw == ":memory:" {
        return Ok(ParsedDbPath {
            is_uri: false,
            is_memory: true,
            fs_path: PathBuf::new(),
            query_params: Vec::new(),
        });
    }

    let Some(after_scheme) = raw.strip_prefix("file:") else {
        return Ok(ParsedDbPath {
            is_uri: false,
            is_memory: false,
            fs_path: path.to_path_buf(),
            query_params: Vec::new(),
        });
    };

    let without_frag = after_scheme.split('#').next().unwrap_or(after_scheme);
    let path_and_query = if let Some(rest) = without_frag.strip_prefix("//") {
        if let Some(slash_idx) = rest.find('/') {
            let authority = &rest[..slash_idx];
            if !authority.is_empty() && authority != "localhost" {
                return Err(CodeGraphenError::InvalidInput(format!(
                    "invalid SQLite URI authority {authority:?} in {}",
                    path.display()
                )));
            }
            &rest[slash_idx..]
        } else if rest.is_empty() || rest == "localhost" {
            ""
        } else {
            return Err(CodeGraphenError::InvalidInput(format!(
                "invalid SQLite URI authority {rest:?} in {}",
                path.display()
            )));
        }
    } else {
        without_frag
    };

    let (raw_path, raw_query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_and_query, None),
    };

    let decoded_path_bytes = percent_decode_bytes(raw_path)?;
    let fs_path = bytes_to_pathbuf(decoded_path_bytes)?;

    let mut query_params = Vec::new();
    let mut seen_mode: Option<String> = None;
    if let Some(query) = raw_query {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (raw_k, raw_v) = match pair.split_once('=') {
                Some((k, v)) => (k, v),
                None => (pair, ""),
            };
            if raw_k.is_empty() {
                continue;
            }
            let k = percent_decode_utf8(raw_k)?;
            let v = percent_decode_utf8(raw_v)?;
            if k == "mode" {
                if !matches!(v.as_str(), "ro" | "rw" | "rwc" | "memory") {
                    return Err(CodeGraphenError::InvalidInput(format!(
                        "no such SQLite URI access mode {v:?} in {}",
                        path.display()
                    )));
                }
                if let Some(ref prev) = seen_mode {
                    if prev != &v {
                        return Err(CodeGraphenError::InvalidInput(format!(
                            "conflicting SQLite URI access modes ({prev:?} vs {v:?}) in {}",
                            path.display()
                        )));
                    }
                } else {
                    seen_mode = Some(v.clone());
                }
            }
            query_params.push((k, v));
        }
    }

    let is_memory = fs_path.as_os_str().is_empty()
        || fs_path.as_os_str() == ":memory:"
        || query_params
            .iter()
            .any(|(k, v)| k == "mode" && v == "memory");

    Ok(ParsedDbPath {
        is_uri: true,
        is_memory,
        fs_path,
        query_params,
    })
}

/// Returns true when `path` refers to an existing database file (supporting `file:` URIs)
/// or an in-memory SQLite database.
#[must_use]
pub fn db_file_exists(path: &Path) -> bool {
    match parse_db_path(path) {
        Ok(parsed) => parsed.is_memory || parsed.fs_path.is_file(),
        Err(_) => false,
    }
}

/// Ensures the SQLite index database exists on disk before running a read-only CLI gate
/// command, accepting both plain filesystem paths and file-backed SQLite `file:` URIs.
pub fn ensure_db_exists(db_path: &Path) -> Result<()> {
    let parsed = parse_db_path(db_path)?;
    if parsed.is_memory || !parsed.fs_path.is_file() {
        return Err(CodeGraphenError::InvalidInput(format!(
            "index database not found at {}; run `codegraphen sync` first",
            db_path.display()
        )));
    }
    Ok(())
}

/// Encodes `parsed` into a `file:` URI whose path and query contain NO raw `/` or `\`
/// characters, ensuring `Path::parent()` is empty so `SqliteSpaceStore::open` never
/// attempts `fs::create_dir_all` on a `file:...` pseudo-directory.
pub(crate) fn encode_sqlite_uri_for_store(
    parsed: &ParsedDbPath,
    mode: UriOpenMode,
) -> Result<String> {
    let mut uri = String::from("file:");
    let raw_bytes = path_to_bytes(&parsed.fs_path)?;
    percent_encode_into(raw_bytes, &mut uri);

    let mut params: Vec<(String, String)> = Vec::new();
    for (k, v) in &parsed.query_params {
        if matches!(mode, UriOpenMode::ReadOnly | UriOpenMode::ReadOnlyImmutable)
            && (k == "mode" || k == "immutable")
        {
            continue;
        }
        params.push((k.clone(), v.clone()));
    }
    match mode {
        UriOpenMode::Preserve => {}
        UriOpenMode::ReadOnly => {
            params.push(("mode".to_owned(), "ro".to_owned()));
        }
        UriOpenMode::ReadOnlyImmutable => {
            params.push(("mode".to_owned(), "ro".to_owned()));
            params.push(("immutable".to_owned(), "1".to_owned()));
        }
    }

    if !params.is_empty() {
        uri.push('?');
        for (idx, (k, v)) in params.iter().enumerate() {
            if idx > 0 {
                uri.push('&');
            }
            percent_encode_into(k.as_bytes(), &mut uri);
            uri.push('=');
            percent_encode_into(v.as_bytes(), &mut uri);
        }
    }
    Ok(uri)
}

fn percent_encode_into(bytes: &[u8], out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[(b >> 4) as usize]));
            out.push(char::from(HEX[(b & 0x0f) as usize]));
        }
    }
}

fn percent_decode_bytes(raw: &str) -> Result<Vec<u8>> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                let decoded = (hi << 4) | lo;
                if decoded == 0 {
                    return Err(CodeGraphenError::InvalidInput(format!(
                        "unexpected NUL (%00) escape in SQLite URI: {raw:?}"
                    )));
                }
                out.push(decoded);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    Ok(out)
}

fn percent_decode_utf8(raw: &str) -> Result<String> {
    let bytes = percent_decode_bytes(raw)?;
    String::from_utf8(bytes).map_err(|_| {
        CodeGraphenError::InvalidInput(format!(
            "SQLite URI query component is not valid UTF-8: {raw:?}"
        ))
    })
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_sqlite_uri_bool(val: &str) -> Option<bool> {
    if val.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        let digits: String = val
            .bytes()
            .take_while(u8::is_ascii_digit)
            .map(char::from)
            .collect();
        return digits.parse::<u64>().ok().map(|n| (n as u8) != 0);
    }
    match val.to_ascii_lowercase().as_str() {
        "yes" | "true" | "on" => Some(true),
        "no" | "false" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(unix)]
fn path_to_bytes(path: &Path) -> Result<&[u8]> {
    use std::os::unix::ffi::OsStrExt;
    Ok(path.as_os_str().as_bytes())
}

#[cfg(not(unix))]
fn path_to_bytes(path: &Path) -> Result<&[u8]> {
    let s = path.to_str().ok_or_else(|| {
        CodeGraphenError::InvalidInput(format!("non-UTF-8 database path: {}", path.display()))
    })?;
    Ok(s.as_bytes())
}

#[cfg(unix)]
fn bytes_to_pathbuf(bytes: Vec<u8>) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

#[cfg(not(unix))]
fn bytes_to_pathbuf(bytes: Vec<u8>) -> Result<PathBuf> {
    let s = String::from_utf8(bytes).map_err(|_| {
        CodeGraphenError::InvalidInput("SQLite URI path is not valid UTF-8".to_owned())
    })?;
    Ok(PathBuf::from(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoded_store_uri_has_empty_parent_so_create_dir_all_is_skipped() {
        let parsed = parse_db_path(Path::new("/tmp/a b/c?d#e/.codegraphen/index.db")).unwrap();
        let ro_uri = encode_sqlite_uri_for_store(&parsed, UriOpenMode::ReadOnly).unwrap();
        assert!(ro_uri.starts_with("file:%2Ftmp%2F") && ro_uri.ends_with("?mode=ro"));
        assert!(Path::new(&ro_uri)
            .parent()
            .is_none_or(|p| p.as_os_str().is_empty()));
        let imm_uri = encode_sqlite_uri_for_store(&parsed, UriOpenMode::ReadOnlyImmutable).unwrap();
        assert!(imm_uri.ends_with("?mode=ro&immutable=1"));
        assert!(!imm_uri.contains('/') && !imm_uri.contains('\\'));
    }
}

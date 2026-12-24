//! Zero-dependency pure-Rust SCIP protobuf wire decoder (`index.scip`).
//!
//! Decodes standard Sourcegraph SCIP binary protobuf messages:
//! - `Index.documents` (field 2, repeated `Document`)
//! - `Document.relative_path` (field 1, string)
//! - `Document.occurrences` (field 2, repeated `Occurrence`)
//! - `Document.symbols` (field 3, repeated `SymbolInformation`)
//! - `Occurrence.{range (1, packed/repeated int32), symbol (2, string), symbol_roles (3, int32)}`
//! - `SymbolInformation.{symbol (1, string), relationships (3, repeated Relationship)}`
//! - `Relationship.{symbol (1, string), is_implementation (3, bool)}`

use crate::error::{CodeGraphenError, Result};
use crate::model::EvidenceRecord;
use crate::storage::CodeGraphDb;
use std::collections::{BTreeMap, BTreeSet};

/// Decoded SCIP occurrence record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScipOccurrence {
    /// 0-based start line.
    pub line: usize,
    /// SCIP symbol descriptor string.
    pub symbol: String,
    /// Bitmask (`1` = definition, `8` = write, `4` = read, etc.).
    pub symbol_roles: u32,
}

/// Decoded SCIP symbol relationship (`is_implementation`, etc.).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScipRelationship {
    /// Target SCIP symbol string.
    pub symbol: String,
    /// True if `symbol` is implemented by the enclosing symbol.
    pub is_implementation: bool,
}

/// Decoded SCIP symbol information record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScipSymbolInfo {
    /// SCIP symbol string.
    pub symbol: String,
    /// Outgoing relationships.
    pub relationships: Vec<ScipRelationship>,
}

/// Decoded SCIP document record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScipDocument {
    /// Repository-relative POSIX path.
    pub relative_path: String,
    /// Occurrences inside this document.
    pub occurrences: Vec<ScipOccurrence>,
    /// Symbol metadata inside this document.
    pub symbols: Vec<ScipSymbolInfo>,
}

/// Decoded SCIP index.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ScipIndex {
    /// Documents contained in the index.
    pub documents: Vec<ScipDocument>,
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.buf.len()
    }

    fn read_varint(&mut self) -> Result<u64> {
        let mut out = 0u64;
        let mut shift = 0u32;
        while shift < 64 {
            let Some(&byte) = self.buf.get(self.pos) else {
                return Err(CodeGraphenError::InvalidInput(
                    "truncated protobuf varint".to_owned(),
                ));
            };
            self.pos += 1;
            out |= u64::from(byte & 0x7f) << shift;
            if (byte & 0x80) == 0 {
                return Ok(out);
            }
            shift += 7;
        }
        Err(CodeGraphenError::InvalidInput(
            "protobuf varint overflow".to_owned(),
        ))
    }

    fn read_tag(&mut self) -> Result<(u64, u64)> {
        let tag = self.read_varint()?;
        Ok((tag >> 3, tag & 0x07))
    }

    fn read_bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.read_varint()? as usize;
        let end = self.pos.saturating_add(len);
        let Some(slice) = self.buf.get(self.pos..end) else {
            return Err(CodeGraphenError::InvalidInput(
                "truncated protobuf length-delimited field".to_owned(),
            ));
        };
        self.pos = end;
        Ok(slice)
    }

    fn read_string(&mut self) -> Result<String> {
        let bytes = self.read_bytes()?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|e| CodeGraphenError::InvalidInput(format!("invalid UTF-8 in SCIP: {e}")))
    }

    fn skip(&mut self, wire_type: u64) -> Result<()> {
        match wire_type {
            0 => {
                let _ = self.read_varint()?;
            }
            1 => {
                self.pos = self.pos.saturating_add(8);
            }
            2 => {
                let _ = self.read_bytes()?;
            }
            5 => {
                self.pos = self.pos.saturating_add(4);
            }
            _ => {
                return Err(CodeGraphenError::InvalidInput(format!(
                    "unsupported protobuf wire type {wire_type}"
                )));
            }
        }
        if self.pos > self.buf.len() {
            return Err(CodeGraphenError::InvalidInput(
                "truncated protobuf skip".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Decodes a binary SCIP protobuf `Index`.
pub fn decode_scip_index(bytes: &[u8]) -> Result<ScipIndex> {
    let mut r = Reader::new(bytes);
    let mut documents = Vec::new();
    while !r.is_eof() {
        let (field, wire) = r.read_tag()?;
        if field == 2 && wire == 2 {
            documents.push(decode_document(r.read_bytes()?)?);
        } else {
            r.skip(wire)?;
        }
    }
    Ok(ScipIndex { documents })
}

fn decode_document(bytes: &[u8]) -> Result<ScipDocument> {
    let mut r = Reader::new(bytes);
    let mut doc = ScipDocument {
        relative_path: String::new(),
        occurrences: Vec::new(),
        symbols: Vec::new(),
    };
    while !r.is_eof() {
        let (field, wire) = r.read_tag()?;
        match (field, wire) {
            (1, 2) => doc.relative_path = r.read_string()?,
            (2, 2) => doc.occurrences.push(decode_occurrence(r.read_bytes()?)?),
            (3, 2) => doc.symbols.push(decode_symbol_info(r.read_bytes()?)?),
            _ => r.skip(wire)?,
        }
    }
    Ok(doc)
}

fn decode_occurrence(bytes: &[u8]) -> Result<ScipOccurrence> {
    let mut r = Reader::new(bytes);
    let mut line = 0usize;
    let mut got_line = false;
    let mut symbol = String::new();
    let mut symbol_roles = 0u32;
    while !r.is_eof() {
        let (field, wire) = r.read_tag()?;
        match (field, wire) {
            (1, 2) => {
                let mut pr = Reader::new(r.read_bytes()?);
                if !pr.is_eof() {
                    line = pr.read_varint()? as usize;
                    got_line = true;
                }
            }
            (1, 0) => {
                let val = r.read_varint()? as usize;
                if !got_line {
                    line = val;
                    got_line = true;
                }
            }
            (2, 2) => symbol = r.read_string()?,
            (3, 0) => symbol_roles = r.read_varint()? as u32,
            _ => r.skip(wire)?,
        }
    }
    Ok(ScipOccurrence {
        line,
        symbol,
        symbol_roles,
    })
}

fn decode_symbol_info(bytes: &[u8]) -> Result<ScipSymbolInfo> {
    let mut r = Reader::new(bytes);
    let mut symbol = String::new();
    let mut relationships = Vec::new();
    while !r.is_eof() {
        let (field, wire) = r.read_tag()?;
        match (field, wire) {
            (1, 2) => symbol = r.read_string()?,
            (3, 2) => relationships.push(decode_relationship(r.read_bytes()?)?),
            _ => r.skip(wire)?,
        }
    }
    Ok(ScipSymbolInfo {
        symbol,
        relationships,
    })
}

fn decode_relationship(bytes: &[u8]) -> Result<ScipRelationship> {
    let mut r = Reader::new(bytes);
    let mut symbol = String::new();
    let mut is_implementation = false;
    while !r.is_eof() {
        let (field, wire) = r.read_tag()?;
        match (field, wire) {
            (1, 2) => symbol = r.read_string()?,
            (3, 0) => is_implementation = r.read_varint()? != 0,
            _ => r.skip(wire)?,
        }
    }
    Ok(ScipRelationship {
        symbol,
        is_implementation,
    })
}

/// Maps a decoded [`ScipIndex`] to `codegraphen` [`EvidenceRecord`]s against `db`.
pub fn scip_index_to_evidence(
    db: &CodeGraphDb,
    index: &ScipIndex,
    source_uri: &str,
    now: i64,
) -> Result<Vec<EvidenceRecord>> {
    let mut def_cell: BTreeMap<String, String> = BTreeMap::new();
    let mut seen_edges: BTreeSet<(String, String, String)> = BTreeSet::new();
    let mut out = Vec::new();

    for doc in &index.documents {
        let rel = doc.relative_path.replace('\\', "/");
        for occ in &doc.occurrences {
            if (occ.symbol_roles & 1) != 0 && !occ.symbol.is_empty() {
                let line1 = occ.line + 1;
                if let Ok(syms) = db.load_symbols_in_line_ranges(&rel, &[(line1, line1)]) {
                    if let Some(cid) = syms.first() {
                        def_cell.insert(occ.symbol.clone(), cid.clone());
                    }
                }
            }
        }
    }

    for doc in &index.documents {
        let rel = doc.relative_path.replace('\\', "/");
        for sym in &doc.symbols {
            let Some(from_id) = def_cell.get(&sym.symbol) else {
                continue;
            };
            for r in &sym.relationships {
                if !r.is_implementation {
                    continue;
                }
                if let Some(to_id) = def_cell.get(&r.symbol) {
                    if seen_edges.insert((from_id.clone(), to_id.clone(), "impl".to_owned())) {
                        out.push(EvidenceRecord {
                            evidence_id: format!("ev:scip:impl:{from_id}->{to_id}"),
                            kind: "scip".to_owned(),
                            subject_cell_id: from_id.clone(),
                            target_cell_id: Some(to_id.clone()),
                            confidence: 0.99,
                            source_uri: source_uri.to_owned(),
                            witness_json: format!(
                                "{{\"rel\":\"implements_method\",\"scip\":\"{}\"}}",
                                sym.symbol
                            ),
                            recorded_at: now,
                        });
                    }
                }
            }
        }
        for occ in &doc.occurrences {
            if (occ.symbol_roles & 1) != 0 {
                continue;
            }
            let Some(target_id) = def_cell.get(&occ.symbol) else {
                continue;
            };
            let line1 = occ.line + 1;
            let Ok(callers) = db.load_symbols_in_line_ranges(&rel, &[(line1, line1)]) else {
                continue;
            };
            let Some(caller_id) = callers.first() else {
                continue;
            };
            if caller_id != target_id
                && seen_edges.insert((caller_id.clone(), target_id.clone(), "call".to_owned()))
            {
                out.push(EvidenceRecord {
                    evidence_id: format!("ev:scip:call:{caller_id}->{target_id}"),
                    kind: "scip".to_owned(),
                    subject_cell_id: caller_id.clone(),
                    target_cell_id: Some(target_id.clone()),
                    confidence: 0.99,
                    source_uri: source_uri.to_owned(),
                    witness_json: format!(
                        "{{\"rel\":\"calls\",\"line\":{line1},\"scip\":\"{}\"}}",
                        occ.symbol
                    ),
                    recorded_at: now,
                });
            }
        }
    }
    Ok(out)
}

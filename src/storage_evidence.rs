//! Accepted resolutions, evidence ledger delegation (`hg_evidence`),
//! and verified/SCIP edge promotion for [`CodeGraphDb`].

use crate::error::{CodeGraphenError, Result};
use crate::model::{ResolutionMutationResult, ResolutionRecord};
use crate::storage::{to_storage_err, CodeGraphDb, ACCEPTED_RESOLUTION_URI};
use higher_graphen_core::{Confidence, Id, Provenance, ReviewStatus, SourceKind, SourceRef};
use higher_graphen_store_sqlite::AcceptedResolution;
use higher_graphen_structure::space::{Incidence, IncidenceOrientation, SpacePatch};
use rusqlite::{params, OptionalExtension};
use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

impl CodeGraphDb {
    /// Finds `possible_calls` incidence IDs between a specific caller/callee pair.
    pub fn load_possible_calls_between(
        &self,
        space_id: &Id,
        from_cell_id: &str,
        to_cell_id: &str,
    ) -> Result<Vec<Id>> {
        load_possible_calls_between_conn(
            self.store.connection(),
            space_id,
            from_cell_id,
            to_cell_id,
        )
    }

    /// Persists an accepted resolution in `hg_accepted_resolutions` and immediately upgrades
    /// the edge in `SqliteSpaceStore`, removing any matching `possible_calls` edge between the pair.
    pub fn accept_resolution(
        &mut self,
        space_id: &Id,
        from: &str,
        target: &str,
        relation_type: &str,
        notes: Option<&str>,
    ) -> Result<ResolutionMutationResult> {
        let relation = relation_type.trim();
        if relation.is_empty() {
            return Err(CodeGraphenError::InvalidInput(
                "relation must not be empty".to_owned(),
            ));
        }
        let from_id_str = self.resolve_target_cell(from)?;
        let target_id_str = self.resolve_target_cell(target)?;
        let from_id = Id::new(from_id_str.clone())?;
        let target_id = Id::new(target_id_str.clone())?;
        let key = accepted_resolution_key(&from_id_str, &target_id_str, relation);
        let mut resolution = AcceptedResolution::new(
            space_id.clone(),
            key.clone(),
            from_id,
            target_id,
            relation,
            Confidence::new(1.0)?,
            ReviewStatus::Accepted,
            current_utc_timestamp(),
        );
        if let Some(raw_notes) = notes {
            let trimmed = raw_notes.trim();
            if !trimmed.is_empty() {
                resolution = resolution.with_notes(trimmed);
            }
        }
        let accepted_inc = build_accepted_incidence(space_id, &resolution)?;

        let cleared_possible_edges = self.store.with_transaction(|tx| {
            tx.upsert_accepted_resolution(&resolution)?;
            let mut patch = SpacePatch::new(space_id.clone());
            let mut cleared = 0usize;
            if relation == "calls" {
                let possible_ids = load_possible_calls_between_conn(
                    tx.connection(),
                    space_id,
                    &from_id_str,
                    &target_id_str,
                )
                .map_err(|err| {
                    higher_graphen_core::CoreError::storage_failure(
                        "load_possible_calls",
                        err.to_string(),
                    )
                })?;
                cleared = possible_ids.len();
                for inc_id in possible_ids {
                    patch = patch.remove_incidence(inc_id);
                }
            }
            patch = patch.upsert_incidence(accepted_inc);
            tx.apply_space_patch(patch)?;
            Ok(cleared)
        })?;

        crate::storage_sync::try_nonblocking_wal_checkpoint(self.store.connection());
        let record = self.enrich_resolution(&resolution)?;
        Ok(ResolutionMutationResult {
            action: "accepted".to_owned(),
            resolution_key: key,
            changed: true,
            cleared_possible_edges,
            record: Some(record),
        })
    }

    /// Removes a persisted accepted resolution and its materialized accepted incidence.
    pub fn remove_resolution(
        &mut self,
        space_id: &Id,
        from: Option<&str>,
        target: Option<&str>,
        relation_type: &str,
        resolution_key: Option<&str>,
    ) -> Result<ResolutionMutationResult> {
        let key = if let Some(raw_key) = resolution_key {
            let trimmed = raw_key.trim();
            if trimmed.is_empty() {
                return Err(CodeGraphenError::InvalidInput(
                    "resolution key must not be empty".to_owned(),
                ));
            }
            trimmed.to_owned()
        } else {
            let from_q = from.ok_or_else(|| {
                CodeGraphenError::InvalidInput(
                    "provide either `--key` or both `--from` and `--target`".to_owned(),
                )
            })?;
            let target_q = target.ok_or_else(|| {
                CodeGraphenError::InvalidInput(
                    "provide either `--key` or both `--from` and `--target`".to_owned(),
                )
            })?;
            let from_id = self
                .resolve_target_cell(from_q)
                .unwrap_or_else(|_| from_q.trim().to_owned());
            let target_id = self
                .resolve_target_cell(target_q)
                .unwrap_or_else(|_| target_q.trim().to_owned());
            accepted_resolution_key(&from_id, &target_id, relation_type.trim())
        };

        let existing = self.store.get_accepted_resolution(space_id, &key)?;
        let record = match &existing {
            Some(res) => Some(self.enrich_resolution(res)?),
            None => None,
        };
        let removed = self.store.with_transaction(|tx| {
            let deleted = tx.remove_accepted_resolution(space_id, &key)?;
            if let Some(ref res) = existing {
                let inc_id = accepted_incidence_id(
                    res.from_cell_id.as_str(),
                    res.target_cell_id.as_str(),
                    &res.relation_type,
                )
                .map_err(|err| {
                    higher_graphen_core::CoreError::storage_failure(
                        "accepted_inc_id",
                        err.to_string(),
                    )
                })?;
                let exists: Option<i64> = tx
                    .connection()
                    .query_row(
                        "SELECT 1 FROM hg_incidences i
                         JOIN hg_spaces s ON s.space_pk = i.space_pk
                         WHERE s.space_id = ?1 AND i.inc_id = ?2",
                        params![space_id.as_str(), inc_id.as_str()],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|err| {
                        higher_graphen_core::CoreError::storage_failure(
                            "check_accepted_inc",
                            err.to_string(),
                        )
                    })?;
                if exists.is_some() {
                    tx.apply_space_patch(
                        SpacePatch::new(space_id.clone()).remove_incidence(inc_id),
                    )?;
                }
            }
            Ok(deleted)
        })?;

        crate::storage_sync::try_nonblocking_wal_checkpoint(self.store.connection());
        Ok(ResolutionMutationResult {
            action: "removed".to_owned(),
            resolution_key: key,
            changed: removed,
            cleared_possible_edges: 0,
            record,
        })
    }

    /// Lists persistent accepted resolutions enriched with symbol metadata.
    pub fn list_resolutions(
        &self,
        space_id: &Id,
        from: Option<&str>,
        relation_type: Option<&str>,
    ) -> Result<Vec<ResolutionRecord>> {
        let from_id = match from {
            Some(q) => Some(Id::new(self.resolve_target_cell(q)?)?),
            None => None,
        };
        let rel = relation_type.map(str::trim).filter(|s| !s.is_empty());
        let rows = self
            .store
            .list_accepted_resolutions(space_id, from_id.as_ref(), rel)?;
        rows.iter().map(|res| self.enrich_resolution(res)).collect()
    }

    fn enrich_resolution(&self, res: &AcceptedResolution) -> Result<ResolutionRecord> {
        let from_info = self.load_cell_info(res.from_cell_id.as_str())?;
        let from_payload = self.load_payload(res.from_cell_id.as_str())?;
        let target_info = self.load_cell_info(res.target_cell_id.as_str())?;
        let target_payload = self.load_payload(res.target_cell_id.as_str())?;
        Ok(ResolutionRecord {
            resolution_key: res.resolution_key.clone(),
            from_cell_id: res.from_cell_id.as_str().to_owned(),
            from_label: from_info
                .map(|i| i.label)
                .unwrap_or_else(|| res.from_cell_id.as_str().to_owned()),
            from_path: from_payload.as_ref().map(|p| p.rel_path.clone()),
            from_line: from_payload.as_ref().map(|p| p.start_line),
            target_cell_id: res.target_cell_id.as_str().to_owned(),
            target_label: target_info
                .map(|i| i.label)
                .unwrap_or_else(|| res.target_cell_id.as_str().to_owned()),
            target_path: target_payload.as_ref().map(|p| p.rel_path.clone()),
            target_line: target_payload.as_ref().map(|p| p.start_line),
            relation_type: res.relation_type.clone(),
            confidence: res.confidence.value(),
            review_status: res.review_status.as_str().to_owned(),
            notes: res.notes.clone(),
            updated_at: res.updated_at.clone(),
        })
    }

    /// Upserts one persisted evidence record into `hg_evidence` (never promotes review status).
    pub fn upsert_evidence_record(&self, rec: &crate::model::EvidenceRecord) -> Result<()> {
        use higher_graphen_evidence::ledger::{
            EvidenceVerdict, LedgerEvidenceRecord, VerificationScope,
        };
        let space_id = Id::new(crate::sync::CODE_SPACE_ID)?;
        let subject_id = Id::new(rec.subject_cell_id.as_str())?;
        let conf = Confidence::new(rec.confidence.clamp(0.0, 1.0))?;
        let source_uri = if rec.source_uri.trim().is_empty() {
            "codegraphen://evidence"
        } else {
            rec.source_uri.as_str()
        };
        let mut lr = LedgerEvidenceRecord::unreviewed(
            &rec.evidence_id,
            space_id,
            &rec.kind,
            subject_id,
            EvidenceVerdict::Observed,
            VerificationScope::Unspecified,
            conf,
            source_uri,
            rec.recorded_at,
        )?;
        if let Some(ref raw_tgt) = rec.target_cell_id {
            if let Ok(tgt_id) = Id::new(raw_tgt.as_str()) {
                lr = lr.with_target_cell_id(tgt_id);
            }
        }
        lr = lr.with_witness_json(rec.witness_json.clone());
        self.store.upsert_evidence(&lr)?;
        Ok(())
    }

    /// Lists stored evidence records from `hg_evidence` ordered deterministically by `evidence_id`.
    pub fn list_evidence_records(&self, limit: usize) -> Result<Vec<crate::model::EvidenceRecord>> {
        let mut out = self.list_all_evidence_records()?;
        out.truncate(limit.max(1));
        Ok(out)
    }

    /// Lists all stored evidence records from `hg_evidence` ordered by `evidence_id`.
    pub fn list_all_evidence_records(&self) -> Result<Vec<crate::model::EvidenceRecord>> {
        let space_id = Id::new(crate::sync::CODE_SPACE_ID)?;
        let records = self.store.list_evidence(
            &space_id,
            &higher_graphen_evidence::ledger::EvidenceQuery::default(),
        )?;
        Ok(records.into_iter().map(ledger_to_evidence_record).collect())
    }

    /// Counts stored evidence records in `hg_evidence`.
    pub fn count_evidence_records(&self) -> Result<usize> {
        let space_id = Id::new(crate::sync::CODE_SPACE_ID)?;
        Ok(self.store.count_evidence(&space_id)?)
    }

    /// Counts stored evidence records whose subject or target cell belongs to `cell_ids`.
    pub fn count_evidence_records_for_cells(&self, cell_ids: &BTreeSet<String>) -> Result<usize> {
        if cell_ids.is_empty() {
            return Ok(0);
        }
        let mut stmt = self.store.connection().prepare(
            "SELECT subject_cell_id, target_cell_id FROM hg_evidence WHERE space_id = ?1",
        )?;
        let rows = stmt.query_map(params![crate::sync::CODE_SPACE_ID], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?;
        let mut count = 0usize;
        for row in rows {
            let (subj, tgt) = row?;
            if cell_ids.contains(&subj) || tgt.as_deref().is_some_and(|t| cell_ids.contains(t)) {
                count += 1;
            }
        }
        Ok(count)
    }

    /// Lists all stored evidence records of a given `kind` from `hg_evidence` ordered by `evidence_id`.
    pub fn list_evidence_records_by_kind(
        &self,
        kind: &str,
    ) -> Result<Vec<crate::model::EvidenceRecord>> {
        let space_id = Id::new(crate::sync::CODE_SPACE_ID)?;
        let query = higher_graphen_evidence::ledger::EvidenceQuery {
            kind: Some(kind.to_owned()),
            ..higher_graphen_evidence::ledger::EvidenceQuery::default()
        };
        let records = self.store.list_evidence(&space_id, &query)?;
        Ok(records.into_iter().map(ledger_to_evidence_record).collect())
    }

    /// Lists all `evidence_id` values currently stored in `hg_evidence` for `codegraphen`.
    pub fn list_evidence_ids(&self) -> Result<BTreeSet<String>> {
        let mut stmt = self
            .store
            .connection()
            .prepare("SELECT evidence_id FROM hg_evidence WHERE space_id = ?1")?;
        let rows = stmt.query_map(params![crate::sync::CODE_SPACE_ID], |r| {
            r.get::<_, String>(0)
        })?;
        rows.collect::<rusqlite::Result<BTreeSet<_>>>()
            .map_err(Into::into)
    }

    /// Deletes specific evidence rows by exact `evidence_id` in `hg_evidence`.
    pub fn delete_evidence_by_ids(&self, ids: &[String]) -> Result<usize> {
        let mut deleted = 0usize;
        let mut stmt = self
            .store
            .connection()
            .prepare("DELETE FROM hg_evidence WHERE space_id = ?1 AND evidence_id = ?2")?;
        for id in ids {
            deleted += stmt.execute(params![crate::sync::CODE_SPACE_ID, id])?;
        }
        Ok(deleted)
    }

    /// Deletes all evidence rows associated with `source_uri` in `hg_evidence`.
    pub fn delete_evidence_by_source_uri(&self, source_uri: &str) -> Result<usize> {
        let count = self.store.connection().execute(
            "DELETE FROM hg_evidence WHERE space_id = ?1 AND source_uri = ?2",
            params![crate::sync::CODE_SPACE_ID, source_uri],
        )?;
        Ok(count)
    }

    /// Promotes high-confidence SCIP evidence records into `hg_incidences`
    /// (`source_kind: custom:scip`, `ReviewStatus::Unreviewed`).
    pub fn promote_scip_edges(
        &mut self,
        space_id: &Id,
        records: &[crate::model::EvidenceRecord],
    ) -> Result<(usize, usize)> {
        self.promote_verified_edges(space_id, "scip", "codegraphen://scip", records)
    }

    /// Loads distinct `(from_cell_id, to_cell_id, to_label)` pairs for ambiguous `possible_calls` edges.
    pub fn load_possible_call_pairs(
        &self,
        target_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, String, String)>> {
        let mut stmt = self.store.connection().prepare(
            "SELECT cf.cell_id, ct.cell_id, COALESCE(ct.label, ct.cell_id)
             FROM hg_incidences i
             JOIN hg_cells cf ON cf.cell_pk = i.from_pk
             JOIN hg_cells ct ON ct.cell_pk = i.to_pk
             WHERE i.relation_type = 'possible_calls'
               AND (?1 IS NULL OR ct.cell_id = ?1)
             ORDER BY cf.cell_id, ct.cell_id
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![target_filter, limit.max(1) as i64], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Promotes high-confidence evidence records (`confidence >= 0.90`, matching `kind`) into
    /// primary `hg_incidences` via one atomic `SpacePatch`, clearing redundant `possible_calls`
    /// edges while preserving `ReviewStatus::Unreviewed` and `source_kind: custom:<kind>`.
    pub fn promote_verified_edges(
        &mut self,
        space_id: &Id,
        kind: &str,
        source_uri: &str,
        records: &[crate::model::EvidenceRecord],
    ) -> Result<(usize, usize)> {
        let mut candidates: Vec<(String, String, &'static str)> = Vec::new();
        let mut seen = BTreeSet::new();
        for rec in records {
            if rec.kind != kind || rec.confidence < 0.90 {
                continue;
            }
            let Some(ref dst) = rec.target_cell_id else {
                continue;
            };
            if rec.subject_cell_id == *dst {
                continue;
            }
            let rel = if rec.witness_json.contains("implements_method") {
                "implements_method"
            } else {
                "calls"
            };
            if seen.insert((rec.subject_cell_id.clone(), dst.clone(), rel)) {
                candidates.push((rec.subject_cell_id.clone(), dst.clone(), rel));
            }
        }
        if candidates.is_empty() {
            return Ok((0, 0));
        }

        let ev_kind = SourceKind::custom(kind)?;
        let ev_prov = Provenance::new(
            SourceRef::new(ev_kind).with_uri(source_uri)?,
            Confidence::new(if kind == "lsp" { 0.98 } else { 0.99 })?,
        )
        .with_review_status(ReviewStatus::Unreviewed);

        let result = self.store.with_transaction(|tx| {
            let mut exists_stmt = tx
                .connection()
                .prepare("SELECT 1 FROM hg_cells WHERE cell_id = ?1 LIMIT 1")
                .map_err(|e| to_storage_err(e.into()))?;
            let mut patch = SpacePatch::new(space_id.clone());
            let mut promoted = 0usize;
            let mut cleared = 0usize;

            for (src, dst, rel) in &candidates {
                let src_ok = exists_stmt
                    .query_row(params![src], |_| Ok(()))
                    .optional()
                    .map_err(|e| to_storage_err(e.into()))?
                    .is_some();
                let dst_ok = exists_stmt
                    .query_row(params![dst], |_| Ok(()))
                    .optional()
                    .map_err(|e| to_storage_err(e.into()))?
                    .is_some();
                if !(src_ok && dst_ok) {
                    continue;
                }
                let (Ok(src_id), Ok(dst_id)) = (Id::new(src.clone()), Id::new(dst.clone())) else {
                    continue;
                };
                if *rel == "calls" {
                    let possible_ids =
                        load_possible_calls_between_conn(tx.connection(), space_id, src, dst)
                            .map_err(|e| {
                                higher_graphen_core::CoreError::storage_failure(
                                    "load_possible_calls",
                                    e.to_string(),
                                )
                            })?;
                    cleared += possible_ids.len();
                    for pid in possible_ids {
                        patch = patch.remove_incidence(pid);
                    }
                }
                let inc_id = crate::sync::compact_inc_id(&format!("{kind}:{rel}:{src}->{dst}"))
                    .map_err(|e| {
                        higher_graphen_core::CoreError::storage_failure(
                            "verified_inc_id",
                            e.to_string(),
                        )
                    })?;
                patch = patch.upsert_incidence(
                    Incidence::new(
                        inc_id,
                        space_id.clone(),
                        src_id,
                        dst_id,
                        (*rel).to_owned(),
                        IncidenceOrientation::Directed,
                    )
                    .with_provenance(ev_prov.clone()),
                );
                promoted += 1;
            }
            drop(exists_stmt);
            if promoted > 0 || cleared > 0 {
                tx.apply_space_patch(patch)?;
            }
            Ok((promoted, cleared))
        })?;
        crate::storage_sync::try_nonblocking_wal_checkpoint(self.store.connection());
        Ok(result)
    }

    /// Removes `possible_calls` incidences for `(src, dst)` pairs whose call sites were
    /// deterministically refuted (e.g. LSP resolved every occurrence outside the repository).
    pub fn clear_refuted_possible_calls(
        &mut self,
        space_id: &Id,
        pairs: &[(String, String)],
    ) -> Result<usize> {
        let unique: BTreeSet<(&str, &str)> = pairs
            .iter()
            .map(|(s, d)| (s.as_str(), d.as_str()))
            .collect();
        if unique.is_empty() {
            return Ok(0);
        }
        let cleared = self.store.with_transaction(|tx| {
            let mut patch = SpacePatch::new(space_id.clone());
            let mut count = 0usize;
            for (src, dst) in unique {
                let ids = load_possible_calls_between_conn(tx.connection(), space_id, src, dst)
                    .map_err(|e| {
                        higher_graphen_core::CoreError::storage_failure(
                            "load_refuted_possible_calls",
                            e.to_string(),
                        )
                    })?;
                count += ids.len();
                for pid in ids {
                    patch = patch.remove_incidence(pid);
                }
            }
            if count > 0 {
                tx.apply_space_patch(patch)?;
            }
            Ok(count)
        })?;
        crate::storage_sync::try_nonblocking_wal_checkpoint(self.store.connection());
        Ok(cleared)
    }
}

/// Computes the canonical `hg_accepted_resolutions` key for a `(from, target, relation)` tuple.
#[must_use]
pub fn accepted_resolution_key(
    from_cell_id: &str,
    target_cell_id: &str,
    relation_type: &str,
) -> String {
    format!("{relation_type}:{from_cell_id}->{target_cell_id}")
}

/// Computes the canonical HigherGraphen incidence ID for a materialized accepted resolution.
pub fn accepted_incidence_id(
    from_cell_id: &str,
    target_cell_id: &str,
    relation_type: &str,
) -> Result<Id> {
    Ok(Id::new(format!(
        "inc:accepted:{relation_type}:{from_cell_id}->{target_cell_id}"
    ))?)
}

/// Materializes an [`AcceptedResolution`] into a directed HigherGraphen [`Incidence`].
pub fn build_accepted_incidence(
    space_id: &Id,
    resolution: &AcceptedResolution,
) -> Result<Incidence> {
    let inc_id = accepted_incidence_id(
        resolution.from_cell_id.as_str(),
        resolution.target_cell_id.as_str(),
        &resolution.relation_type,
    )?;
    let mut prov = Provenance::new(
        SourceRef::new(SourceKind::Code)
            .with_uri(ACCEPTED_RESOLUTION_URI)?
            .with_source_local_id(&resolution.resolution_key)?,
        resolution.confidence,
    )
    .with_review_status(resolution.review_status);
    if let Some(ref notes) = resolution.notes {
        if !notes.trim().is_empty() {
            prov = prov.with_notes(notes.clone())?;
        }
    }
    Ok(Incidence::new(
        inc_id,
        space_id.clone(),
        resolution.from_cell_id.clone(),
        resolution.target_cell_id.clone(),
        resolution.relation_type.clone(),
        IncidenceOrientation::Directed,
    )
    .with_provenance(prov))
}

pub(crate) fn load_possible_calls_between_conn(
    conn: &rusqlite::Connection,
    space_id: &Id,
    from_cell_id: &str,
    to_cell_id: &str,
) -> Result<Vec<Id>> {
    let mut stmt = conn.prepare_cached(
        "SELECT i.inc_id
         FROM hg_incidences i
         JOIN hg_spaces s ON s.space_pk = i.space_pk
         JOIN hg_cells cf ON cf.cell_pk = i.from_pk
         JOIN hg_cells ct ON ct.cell_pk = i.to_pk
         WHERE s.space_id = ?1 AND cf.cell_id = ?2 AND ct.cell_id = ?3 AND i.relation_type = 'possible_calls'
         ORDER BY i.inc_id",
    )?;
    let rows = stmt.query_map(
        params![space_id.as_str(), from_cell_id, to_cell_id],
        |row| row.get::<_, String>(0),
    )?;
    let mut out = Vec::new();
    for row in rows {
        out.push(Id::new(row?)?);
    }
    Ok(out)
}

pub(crate) fn current_utc_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    // Civil date from Unix days (Howard Hinnant algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

pub(crate) fn ledger_to_evidence_record(
    lr: higher_graphen_evidence::ledger::LedgerEvidenceRecord,
) -> crate::model::EvidenceRecord {
    crate::model::EvidenceRecord {
        evidence_id: lr.evidence_id,
        kind: lr.kind,
        subject_cell_id: lr.subject_cell_id.as_str().to_owned(),
        target_cell_id: lr.target_cell_id.map(|id| id.as_str().to_owned()),
        confidence: lr.confidence.value(),
        source_uri: lr.source_uri,
        witness_json: lr.witness_json.unwrap_or_else(|| "{}".to_owned()),
        recorded_at: lr.recorded_at,
    }
}

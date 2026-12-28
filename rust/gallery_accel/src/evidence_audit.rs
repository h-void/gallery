//! Read-only audit for historical `kemono_files.evidence_item_id` bindings (V4).

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension, Result};
use serde::{Deserialize, Serialize};

use crate::db::{table_columns, table_has_column};

const MAX_AUDIT_SAMPLES: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingAuditStatus {
    VerifiedMatch,
    IndexHashPending,
    FileChanged,
    DefiniteMismatch,
    ItemNotFound,
    ItemFileMissing,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceAuditSample {
    pub file_id: i64,
    pub post_id: String,
    pub target_path: String,
    pub evidence_item_id: i64,
    pub status: BindingAuditStatus,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EvidenceAuditReport {
    pub audited_total: usize,
    pub verified_match: usize,
    pub index_hash_pending: usize,
    pub file_changed: usize,
    pub definite_mismatch: usize,
    pub item_missing: usize,
    pub samples: Vec<EvidenceAuditSample>,
}

fn classify_binding(
    conn: &Connection,
    item_id: i64,
    expected_len: i64,
    job_id: Option<i64>,
    has_job_hash: bool,
) -> Result<(BindingAuditStatus, String)> {
    use BindingAuditStatus::*;
    let item: Option<(String, i64, Option<String>, i64)> = conn
        .query_row(
            "SELECT COALESCE(file_path, ''), COALESCE(file_size, 0), content_hash, COALESCE(missing, 0) FROM items WHERE id = ?1",
            params![item_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((path, size, content_hash, missing)) = item else {
        return Ok((
            ItemNotFound,
            format!("item id {item_id} not found in items table"),
        ));
    };
    if missing != 0 {
        return Ok((
            ItemFileMissing,
            format!("item {item_id} is marked missing in library"),
        ));
    }
    if !path.is_empty() && !Path::new(&path).exists() {
        return Ok((
            ItemFileMissing,
            format!("file does not exist on disk at {path}"),
        ));
    }
    if expected_len > 0 && size > 0 && expected_len != size {
        return Ok((
            FileChanged,
            format!("expected size {expected_len} != item size {size}"),
        ));
    }
    let job_hash: Option<String> = match (has_job_hash, job_id) {
        (true, Some(jid)) => conn
            .query_row(
                "SELECT expected_blake3 FROM download_publish_jobs WHERE id = ?1",
                [jid],
                |r| r.get(0),
            )
            .optional()?,
        _ => None,
    };
    let item_hash = content_hash.unwrap_or_default().trim().to_ascii_lowercase();
    if let Some(exp) = job_hash
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        if item_hash.is_empty() {
            return Ok((
                IndexHashPending,
                format!("item content hash pending; expected blake3 is {exp}"),
            ));
        }
        if !item_hash.eq_ignore_ascii_case(&exp) {
            return Ok((
                DefiniteMismatch,
                format!("item hash {item_hash} does not match published artifact {exp}"),
            ));
        }
    }
    Ok(if item_hash.is_empty() {
        (IndexHashPending, "item content hash pending".to_string())
    } else {
        (VerifiedMatch, String::new())
    })
}

pub fn audit_evidence_bindings(conn: &Connection, limit: usize) -> Result<EvidenceAuditReport> {
    use BindingAuditStatus::*;
    let mut report = EvidenceAuditReport::default();
    let cols = table_columns(conn, "kemono_files").unwrap_or_default();
    let col = |name: &str, fb: &str| {
        if cols.iter().any(|c| c == name) {
            format!("f.{name}")
        } else {
            fb.to_string()
        }
    };
    let has_job_hash =
        table_has_column(conn, "download_publish_jobs", "expected_blake3").unwrap_or(false);

    let sql = format!(
        "SELECT f.id, CAST(f.post_id AS TEXT), f.evidence_item_id, {}, {}, {}
         FROM kemono_files f WHERE f.evidence_item_id IS NOT NULL ORDER BY f.id ASC LIMIT ?1",
        col("target_path", "''"),
        col("expected_length", "0"),
        col("publish_job_id", "NULL"),
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map([limit.clamp(1, 5000) as i64], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                r.get::<_, Option<i64>>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>>>()?;

    for (file_id, post_id, evidence_item_id, target_path, expected_len, job_id) in rows {
        report.audited_total += 1;
        let (status, detail) =
            classify_binding(conn, evidence_item_id, expected_len, job_id, has_job_hash)?;
        match status {
            VerifiedMatch => report.verified_match += 1,
            IndexHashPending => report.index_hash_pending += 1,
            FileChanged => report.file_changed += 1,
            DefiniteMismatch => report.definite_mismatch += 1,
            ItemNotFound | ItemFileMissing => report.item_missing += 1,
        }
        if status != VerifiedMatch && report.samples.len() < MAX_AUDIT_SAMPLES {
            report.samples.push(EvidenceAuditSample {
                file_id,
                post_id,
                target_path,
                evidence_item_id,
                status,
                detail,
            });
        }
    }
    Ok(report)
}

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

use crate::content_hash::hash_file;
use crate::db::{query_opt, query_vec, table_exists};
use crate::dimensions::media_dimensions;
use crate::fs_util::file_identity_i64;
use crate::media_roots::{authorized_media_path, MediaRoots};

#[derive(Clone)]
struct MoveTargetCandidate {
    id: i64,
    artist_id: i64,
    artist_path: String,
    file_path: String,
    file_name: String,
    file_size: i64,
    file_mtime: f64,
    folder_name: String,
    date: String,
    is_archive: i64,
    media_type: String,
    content_hash: String,
    hash_status: String,
    st_dev: Option<i64>,
    st_ino: Option<i64>,
}

/// Derive the precision-preserving raw date from the candidate's folder chain
/// relative to its artist root (mirroring `scan.rs`), falling back to the
/// candidate's canonical `date` when the folder no longer reveals precision.
fn candidate_detected_raw(candidate: &MoveTargetCandidate) -> String {
    let artist = candidate.artist_path.trim_end_matches('/');
    let full = candidate.file_path.trim_end_matches('/');
    let chain = if artist.is_empty() || full == artist {
        ""
    } else if let Some(rest) = full.strip_prefix(&format!("{artist}/")) {
        rest
    } else {
        full
    };
    let date_folder = chain.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
    crate::media_type::extract_date_value_from_folder(date_folder)
        .map(|value| value.raw)
        .unwrap_or_else(|| candidate.date.clone())
}

struct ItemMissing {
    artist_id: i64,
    file_path: String,
    file_name: String,
    file_size: i64,
    st_dev: Option<i64>,
    st_ino: Option<i64>,
    missing: i64,
    content_hash: String,
}

const ALLOWED_MOVE_REASONS: &[&str] = &["inode", "category_rename"];

fn resolve_candidate_path(roots: Option<&MediaRoots>, file_path: &str) -> Result<PathBuf> {
    match roots {
        Some(roots) => authorized_media_path(roots, file_path),
        None => Ok(Path::new(file_path).to_path_buf()),
    }
}

fn metadata_mtime_secs(metadata: &std::fs::Metadata) -> f64 {
    crate::fs_util::metadata_mtime_secs(metadata)
}

fn candidate_identity_matches(
    candidate: &MoveTargetCandidate,
    identity: Option<(i64, i64)>,
) -> bool {
    match ((candidate.st_dev, candidate.st_ino), identity) {
        ((Some(expected_dev), Some(expected_ino)), Some(actual)) => {
            (expected_dev, expected_ino) == actual
        }
        _ => true,
    }
}

/// Snapshot of a file's filesystem identity captured immediately after its
/// bytes were verified outside any SQLite write lock.
#[derive(Clone, Debug)]
pub(crate) struct VerifiedCandidateProof {
    path: PathBuf,
    file_size: i64,
    mtime_ns: Option<i128>,
    identity: Option<(i64, i64)>,
    ctime_ns: Option<i128>,
    verified_hash: Option<String>,
}

fn metadata_mtime_ns(metadata: &std::fs::Metadata) -> Option<i128> {
    crate::fs_util::metadata_mtime_ns(metadata)
}

#[cfg(unix)]
fn metadata_ctime_ns(metadata: &std::fs::Metadata) -> Option<i128> {
    use std::os::unix::fs::MetadataExt;
    Some(
        (metadata.ctime() as i128)
            .saturating_mul(1_000_000_000)
            .saturating_add(metadata.ctime_nsec() as i128),
    )
}

#[cfg(not(unix))]
fn metadata_ctime_ns(_metadata: &std::fs::Metadata) -> Option<i128> {
    None
}

impl VerifiedCandidateProof {
    pub(crate) fn from_metadata(
        path: PathBuf,
        metadata: &std::fs::Metadata,
        verified_hash: Option<String>,
    ) -> Self {
        Self {
            path,
            file_size: metadata.len() as i64,
            mtime_ns: metadata_mtime_ns(metadata),
            identity: file_identity_i64(metadata),
            ctime_ns: metadata_ctime_ns(metadata),
            verified_hash,
        }
    }

    fn covers_candidate(&self, candidate: &MoveTargetCandidate) -> bool {
        if candidate.hash_status == "done"
            && (candidate.content_hash.is_empty()
                || self.verified_hash.as_deref() != Some(candidate.content_hash.as_str()))
        {
            return false;
        }
        self.matches_live_stat()
    }

    fn matches_live_stat(&self) -> bool {
        let Some(metadata) = std::fs::metadata(&self.path).ok().filter(|m| m.is_file()) else {
            return false;
        };
        metadata.len() as i64 == self.file_size
            && metadata_mtime_ns(&metadata) == self.mtime_ns
            && file_identity_i64(&metadata) == self.identity
            && (self.ctime_ns.is_none() || metadata_ctime_ns(&metadata) == self.ctime_ns)
    }
}

fn candidate_file_is_current_proof(
    roots: Option<&MediaRoots>,
    candidate: &MoveTargetCandidate,
    existing_proof: Option<&VerifiedCandidateProof>,
) -> Result<Option<VerifiedCandidateProof>> {
    let Ok(path) = resolve_candidate_path(roots, &candidate.file_path) else {
        return Ok(None);
    };
    if let Some(proof) = existing_proof {
        if proof.path == path && proof.covers_candidate(candidate) {
            let meta_ok = candidate.file_size == proof.file_size
                && proof.mtime_ns.is_some_and(|ns| {
                    let secs = (ns as f64) / 1_000_000_000.0;
                    (candidate.file_mtime - secs).abs() < crate::scan::MTIME_REUSE_EPSILON
                })
                && candidate_identity_matches(candidate, proof.identity);
            if meta_ok {
                return Ok(Some(proof.clone()));
            }
        }
    }
    candidate_file_is_current_path_proof(&path, candidate)
}

fn candidate_file_is_current_path_proof(
    path: &Path,
    candidate: &MoveTargetCandidate,
) -> Result<Option<VerifiedCandidateProof>> {
    let Some(before) = std::fs::metadata(path).ok().filter(|m| m.is_file()) else {
        return Ok(None);
    };
    let identity = file_identity_i64(&before);
    let metadata_matches = candidate.file_size == before.len() as i64
        && (candidate.file_mtime - metadata_mtime_secs(&before)).abs()
            < crate::scan::MTIME_REUSE_EPSILON;
    if !metadata_matches || !candidate_identity_matches(candidate, identity) {
        return Ok(None);
    }
    if candidate.hash_status != "done" {
        return Ok(Some(VerifiedCandidateProof::from_metadata(
            path.to_path_buf(),
            &before,
            None,
        )));
    }
    if candidate.content_hash.is_empty() {
        return Ok(None);
    }
    let Ok(digest) = hash_file(path, 1024 * 1024) else {
        return Ok(None);
    };
    if digest != candidate.content_hash {
        return Ok(None);
    }
    let Some(after) = std::fs::metadata(path).ok().filter(|m| m.is_file()) else {
        return Ok(None);
    };
    if after.len() != before.len()
        || metadata_mtime_ns(&after) != metadata_mtime_ns(&before)
        || file_identity_i64(&after) != identity
        || metadata_ctime_ns(&after) != metadata_ctime_ns(&before)
    {
        return Ok(None);
    }
    Ok(Some(VerifiedCandidateProof::from_metadata(
        path.to_path_buf(),
        &after,
        Some(digest),
    )))
}

/// Stat-only identity check for use INSIDE a write transaction.
fn candidate_stat_is_current(roots: Option<&MediaRoots>, candidate: &MoveTargetCandidate) -> bool {
    let Ok(path) = resolve_candidate_path(roots, &candidate.file_path) else {
        return false;
    };
    let Some(metadata) = std::fs::metadata(path).ok().filter(|m| m.is_file()) else {
        return false;
    };
    candidate.file_size == metadata.len() as i64
        && (candidate.file_mtime - metadata_mtime_secs(&metadata)).abs()
            < crate::scan::MTIME_REUSE_EPSILON
        && candidate_identity_matches(candidate, file_identity_i64(&metadata))
}

fn supersede_candidate(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    candidate: &MoveTargetCandidate,
) -> Result<()> {
    conn.execute_batch("BEGIN IMMEDIATE")
        .context("begin scan-candidate supersede")?;
    let result = (|| -> Result<()> {
        if !candidate_row_is_unchanged(conn, candidate)? {
            return Ok(());
        }
        let path = resolve_candidate_path(roots, &candidate.file_path);
        match path.ok().and_then(|path| std::fs::metadata(path).ok()) {
            Some(metadata) if metadata.is_file() => {
                let (st_dev, st_ino) = file_identity_i64(&metadata)
                    .map(|(d, i)| (Some(d), Some(i)))
                    .unwrap_or((candidate.st_dev, candidate.st_ino));
                conn.execute(
                    "UPDATE scan_candidates
                     SET file_size=?, file_mtime=?, content_hash='', hash_status='pending',
                         st_dev=?, st_ino=?, status='superseded',
                         resolved_at=strftime('%s','now')
                     WHERE id=? AND status IN ('pending','candidate')",
                    params![
                        metadata.len() as i64,
                        metadata_mtime_secs(&metadata),
                        st_dev,
                        st_ino,
                        candidate.id
                    ],
                )?;
            }
            _ => {
                conn.execute(
                    "UPDATE scan_candidates
                     SET content_hash='', hash_status='error', status='superseded',
                         resolved_at=strftime('%s','now')
                     WHERE id=? AND status IN ('pending','candidate')",
                    params![candidate.id],
                )?;
            }
        }
        conn.execute(
            "UPDATE move_candidates SET status='superseded', resolved_at=strftime('%s','now')
             WHERE scan_candidate_id=? AND status='pending'",
            params![candidate.id],
        )?;
        Ok(())
    })();
    match result {
        Ok(()) => {
            conn.execute_batch("COMMIT")
                .context("commit scan-candidate supersede")?;
            Ok(())
        }
        Err(error) => {
            rollback(conn);
            Err(error)
        }
    }
}

fn candidate_row_is_unchanged(conn: &Connection, candidate: &MoveTargetCandidate) -> Result<bool> {
    let current = conn
        .query_row(
            "SELECT artist_id, file_path, file_name, file_size, file_mtime,
                    folder_name, date, is_archive, media_type, content_hash,
                    hash_status, st_dev, st_ino, status
             FROM scan_candidates WHERE id=?",
            params![candidate.id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, f64>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, String>(9)?,
                    row.get::<_, String>(10)?,
                    row.get::<_, Option<i64>>(11)?,
                    row.get::<_, Option<i64>>(12)?,
                    row.get::<_, String>(13)?,
                ))
            },
        )
        .optional()?;
    Ok(current.is_some_and(|row| {
        row.0 == candidate.artist_id
            && row.1 == candidate.file_path
            && row.2 == candidate.file_name
            && row.3 == candidate.file_size
            && row.4 == candidate.file_mtime
            && row.5 == candidate.folder_name
            && row.6 == candidate.date
            && row.7 == candidate.is_archive
            && row.8 == candidate.media_type
            && row.9 == candidate.content_hash
            && row.10 == candidate.hash_status
            && row.11 == candidate.st_dev
            && row.12 == candidate.st_ino
            && matches!(row.13.as_str(), "pending" | "candidate")
    }))
}

fn inferred_media_type(file_name: &str, media_type: &str) -> String {
    if !media_type.is_empty() {
        return media_type.to_string();
    }
    let ext = file_name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    match ext.as_deref() {
        Some(
            "mp4" | "mkv" | "mov" | "webm" | "avi" | "wmv" | "m4v" | "mpg" | "mpeg" | "ts" | "m2ts"
            | "flv" | "3gp",
        ) => "video",
        Some("psd" | "psb" | "clip" | "tga" | "dds") => "source",
        Some("rar" | "zip" | "7z" | "tar" | "gz" | "bz2" | "xz") => "archive",
        Some("txt" | "md" | "html" | "htm") => "text",
        _ => "image",
    }
    .to_string()
}

fn candidate_dimensions(
    roots: Option<&MediaRoots>,
    candidate: &MoveTargetCandidate,
    media_type: &str,
) -> (i64, i64) {
    resolve_candidate_path(roots, &candidate.file_path)
        .ok()
        .and_then(|path| media_dimensions(&path, media_type).ok())
        .filter(|(width, height)| *width > 0 && *height > 0)
        .map(|(width, height)| (i64::from(width), i64::from(height)))
        .unwrap_or_default()
}

/// Shared transactional wrapper for candidate mutations: acquires `BEGIN IMMEDIATE`,
/// re-checks candidate row & live file stat + Unix ctime against the pre-tx proof,
/// commits + invalidates artists cache on `Ok(Some(v))`, rolls back on `Ok(None)`,
/// or rolls back + supersedes on `candidate_stale`.
#[allow(clippy::too_many_arguments)]
fn with_verified_candidate_tx<T, F, G>(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    candidate: &MoveTargetCandidate,
    proof: &VerifiedCandidateProof,
    label: &str,
    include_stale_reason: bool,
    body: F,
    on_commit: G,
) -> Result<Value>
where
    F: FnOnce() -> Result<Option<T>>,
    G: FnOnce(T) -> Value,
{
    conn.execute_batch("BEGIN IMMEDIATE")
        .with_context(|| format!("begin {label}"))?;
    let result = (|| -> Result<Option<T>> {
        if !candidate_row_is_unchanged(conn, candidate)?
            || !candidate_stat_is_current(roots, candidate)
            || !proof.matches_live_stat()
        {
            bail!("candidate_stale");
        }
        body()
    })();
    match result {
        Ok(Some(value)) => {
            conn.execute_batch("COMMIT")
                .with_context(|| format!("commit {label}"))?;
            crate::artists::invalidate_artists_cache();
            Ok(on_commit(value))
        }
        Ok(None) => {
            rollback(conn);
            Ok(json!({"action": "no_match"}))
        }
        Err(error) if error.to_string() == "candidate_stale" => {
            rollback(conn);
            supersede_candidate(conn, roots, candidate)?;
            if include_stale_reason {
                Ok(json!({
                    "action": "no_match",
                    "reason": "candidate_stale",
                    "scan_candidate_id": candidate.id
                }))
            } else {
                Ok(json!({"action": "no_match"}))
            }
        }
        Err(error) => {
            rollback(conn);
            Err(error)
        }
    }
}

fn target_occupied_by_other(
    conn: &Connection,
    file_path: &str,
    exclude_item_id: i64,
    ctx: &'static str,
) -> Result<bool> {
    Ok(query_opt(
        conn,
        "SELECT id FROM items WHERE file_path = ?1 AND id != ?2 LIMIT 1",
        params![file_path, exclude_item_id],
        |row| row.get::<_, i64>(0),
    )
    .context(ctx)?
    .is_some())
}

#[allow(clippy::too_many_arguments)]
fn apply_moved_item_and_history(
    conn: &Connection,
    item_id: i64,
    new_artist_id: Option<i64>,
    file_path: &str,
    file_name: &str,
    file_size: i64,
    file_mtime: f64,
    folder_name: &str,
    detected_raw: &str,
    date: &str,
    is_archive: i64,
    media_type: &str,
    content_hash: &str,
    hash_status: &str,
    st_dev: Option<i64>,
    st_ino: Option<i64>,
    history_artist_id: i64,
    old_path: &str,
    reason: &str,
    candidate_id: i64,
    require_single_update: bool,
) -> Result<()> {
    let updated = conn
        .execute(
            "UPDATE items
             SET artist_id = COALESCE(?1, artist_id),
                 file_path = ?2, file_name = ?3, file_size = ?4, file_mtime = ?5,
                 folder_name = ?6, detected_date = ?7,
                 date = CASE WHEN manual_date IS NULL THEN ?8 ELSE date END,
                 is_archive = ?9, media_type = ?10, content_hash = ?11, hash_status = ?12,
                 hash_updated_at = CASE WHEN ?12 = 'done' THEN strftime('%s','now') ELSE NULL END,
                 st_dev = ?13, st_ino = ?14, missing = 0, missing_at = NULL,
                 scanned_at = strftime('%s','now')
             WHERE id = ?15",
            params![
                new_artist_id,
                file_path,
                file_name,
                file_size,
                file_mtime,
                folder_name,
                detected_raw,
                date,
                is_archive,
                media_type,
                content_hash,
                hash_status,
                st_dev,
                st_ino,
                item_id,
            ],
        )
        .context("update moved item")?;
    if require_single_update && updated != 1 {
        bail!("target item row did not update exactly once");
    }
    conn.execute(
        "INSERT INTO move_history
             (item_id, artist_id, old_path, new_path, reason, status, applied_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'applied', strftime('%s','now'))",
        params![item_id, history_artist_id, old_path, file_path, reason],
    )
    .context("insert move history")?;
    if candidate_id > 0 {
        conn.execute(
            "UPDATE scan_candidates SET status = 'resolved', resolved_at = strftime('%s','now') WHERE id = ?1",
            params![candidate_id],
        )
        .context("mark scan candidate resolved")?;
        conn.execute(
            "UPDATE move_candidates SET status = 'applied', resolved_at = strftime('%s','now')
             WHERE scan_candidate_id = ?1 AND status = 'pending'",
            params![candidate_id],
        )
        .context("mark pending move candidates applied")?;
    }
    Ok(())
}

type PendingGroupRow = (i64, i64, i64, String, String, i64, String);

fn load_pending_group_rows(
    conn: &Connection,
    scan_candidate_id: i64,
) -> Result<Vec<PendingGroupRow>> {
    query_vec(
        conn,
        "SELECT mc.item_id, mc.artist_id, i.artist_id, mc.reason, mc.new_path,
                i.missing, i.content_hash
         FROM move_candidates mc
         JOIN items i ON i.id = mc.item_id
         WHERE mc.status = 'pending' AND mc.scan_candidate_id = ?1
         ORDER BY mc.id",
        params![scan_candidate_id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        },
    )
}

/// Return scan candidates that still need a user decision.
pub fn scan_candidates_response(
    conn: &Connection,
    status: &str,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<Value> {
    let (limit, offset) = crate::normalize_pagination(limit, offset);
    if !table_exists(conn, "scan_candidates")? {
        return Ok(json!({
            "candidates": [],
            "total": 0,
            "offset": offset,
            "limit": limit,
            "next_offset": Value::Null,
        }));
    }

    let total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM scan_candidates WHERE status=?1",
        params![status],
        |row| row.get(0),
    )?;
    let candidates = query_vec(
        conn,
        "SELECT sc.id, sc.scan_id, sc.artist_id, a.name, a.path,
                sc.file_path, sc.file_name, sc.file_size, sc.file_mtime,
                sc.folder_name, sc.date, sc.is_archive, sc.media_type,
                sc.content_hash, sc.hash_status, sc.status, sc.created_at
         FROM scan_candidates sc
         LEFT JOIN artists a ON a.id=sc.artist_id
         WHERE sc.status=?1
         ORDER BY sc.id ASC
         LIMIT ?2 OFFSET ?3",
        params![status, limit, offset],
        |row| {
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "scan_id": row.get::<_, String>(1)?,
                "artist_id": row.get::<_, i64>(2)?,
                "artist_name": row.get::<_, Option<String>>(3)?,
                "artist_path": row.get::<_, Option<String>>(4)?,
                "file_path": row.get::<_, String>(5)?,
                "file_name": row.get::<_, String>(6)?,
                "file_size": row.get::<_, i64>(7)?,
                "file_mtime": row.get::<_, f64>(8)?,
                "folder_name": row.get::<_, String>(9)?,
                "date": row.get::<_, String>(10)?,
                "is_archive": row.get::<_, i64>(11)?,
                "media_type": row.get::<_, String>(12)?,
                "content_hash": row.get::<_, String>(13)?,
                "hash_status": row.get::<_, String>(14)?,
                "status": row.get::<_, String>(15)?,
                "created_at": row.get::<_, f64>(16)?,
            }))
        },
    )?;
    let next_offset_value = offset.saturating_add(candidates.len() as i64);
    let next_offset = (next_offset_value < total).then_some(next_offset_value);
    Ok(json!({
        "candidates": candidates,
        "total": total,
        "offset": offset,
        "limit": limit,
        "next_offset": next_offset,
    }))
}

pub fn resolve_existing_scan_candidate_response_with_roots(
    conn: &Connection,
    roots: &MediaRoots,
    candidate_id: i64,
) -> Result<Value> {
    resolve_existing_scan_candidate_response_inner(conn, Some(roots), candidate_id)
}

fn resolve_existing_scan_candidate_response_inner(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    candidate_id: i64,
) -> Result<Value> {
    let Some(candidate) = move_target_candidate(conn, candidate_id)? else {
        return Ok(json!({"action": "no_match"}));
    };
    resolve_existing_scan_candidate_loaded(conn, roots, &candidate, None)
}

fn resolve_existing_scan_candidate_loaded(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    candidate: &MoveTargetCandidate,
    existing_proof: Option<&VerifiedCandidateProof>,
) -> Result<Value> {
    let Some(proof) = candidate_file_is_current_proof(roots, candidate, existing_proof)? else {
        supersede_candidate(conn, roots, candidate)?;
        return Ok(json!({"action": "no_match", "reason": "candidate_stale"}));
    };
    with_verified_candidate_tx(
        conn,
        roots,
        candidate,
        &proof,
        "same-path scan-candidate resolution",
        true,
        || {
            let Some(item_id) = query_opt(
                conn,
                "SELECT id FROM items WHERE file_path = ?1 LIMIT 1",
                params![candidate.file_path],
                |row| row.get::<_, i64>(0),
            )
            .context("fetch same-path item")?
            else {
                return Ok(None);
            };
            conn.execute(
                "UPDATE items
                 SET missing=0, missing_at=NULL, file_size=?1, file_mtime=?2, media_type=?3,
                     st_dev=?4, st_ino=?5, scanned_at=strftime('%s','now'),
                     content_hash = CASE
                       WHEN ?7 = 'done' AND ?8 <> '' THEN ?8
                       WHEN file_size <> ?1 OR abs(file_mtime - ?2) >= ?9 THEN ''
                       ELSE content_hash
                     END,
                     hash_status = CASE
                       WHEN ?7 = 'done' AND ?8 <> '' THEN 'done'
                       WHEN file_size <> ?1 OR abs(file_mtime - ?2) >= ?9 THEN 'pending'
                       ELSE hash_status
                     END,
                     hash_updated_at = CASE
                       WHEN ?7 = 'done' AND ?8 <> '' THEN strftime('%s','now')
                       WHEN file_size <> ?1 OR abs(file_mtime - ?2) >= ?9 THEN NULL
                       ELSE hash_updated_at
                     END
                 WHERE id=?6",
                params![
                    candidate.file_size,
                    candidate.file_mtime,
                    inferred_media_type(&candidate.file_name, &candidate.media_type),
                    candidate.st_dev,
                    candidate.st_ino,
                    item_id,
                    candidate.hash_status,
                    candidate.content_hash,
                    crate::scan::MTIME_REUSE_EPSILON,
                ],
            )
            .context("update same-path item")?;
            if conn.execute(
                "UPDATE scan_candidates SET status='resolved', resolved_at=strftime('%s','now')
                 WHERE id=?1 AND status IN ('pending','candidate')",
                params![candidate.id],
            )? != 1
            {
                return Ok(None);
            }
            conn.execute(
                "UPDATE move_candidates SET status='superseded', resolved_at=strftime('%s','now')
                 WHERE scan_candidate_id=?1 AND status='pending'",
                params![candidate.id],
            )
            .context("close resolved same-path move candidates")?;
            Ok(Some(item_id))
        },
        |item_id| json!({"action": "existing", "item_id": item_id}),
    )
}

fn active_duplicate_count(conn: &Connection, candidate: &MoveTargetCandidate) -> Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM items
         WHERE artist_id = ?1 AND file_path != ?2 AND hash_status = 'done'
           AND content_hash = ?3 AND missing = 0",
        params![
            candidate.artist_id,
            &candidate.file_path,
            &candidate.content_hash,
        ],
        |row| row.get(0),
    )
    .context("count active same-hash duplicates")
}

fn rollback(conn: &Connection) {
    let _ = conn.execute_batch("ROLLBACK");
}

pub fn apply_hash_unique_scan_candidate_response_with_roots(
    conn: &Connection,
    roots: &MediaRoots,
    candidate_id: i64,
) -> Result<Value> {
    apply_hash_unique_scan_candidate_response_inner(conn, Some(roots), candidate_id)
}

fn apply_hash_unique_scan_candidate_response_inner(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    candidate_id: i64,
) -> Result<Value> {
    let Some(candidate) = move_target_candidate(conn, candidate_id)? else {
        return Ok(json!({"action": "no_match"}));
    };
    apply_hash_unique_scan_candidate_loaded(conn, roots, &candidate, None)
}

fn apply_hash_unique_scan_candidate_loaded(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    candidate: &MoveTargetCandidate,
    existing_proof: Option<&VerifiedCandidateProof>,
) -> Result<Value> {
    if candidate.hash_status != "done" || candidate.content_hash.is_empty() {
        return Ok(json!({"action": "no_match"}));
    }
    let Some(proof) = candidate_file_is_current_proof(roots, candidate, existing_proof)? else {
        supersede_candidate(conn, roots, candidate)?;
        return Ok(json!({"action": "no_match"}));
    };
    let hash_ids = missing_hash_ids(conn, candidate)?;
    if hash_ids.len() != 1 || active_duplicate_count(conn, candidate)? != 0 {
        return Ok(json!({"action": "no_match"}));
    }
    let item_id = hash_ids[0];
    with_verified_candidate_tx(
        conn,
        roots,
        candidate,
        &proof,
        "hash-unique move",
        false,
        || {
            let Some(old_path) = query_opt(
                conn,
                "SELECT file_path FROM items WHERE id = ?1 AND missing = 1",
                params![item_id],
                |row| row.get::<_, String>(0),
            )
            .context("refresh missing hash item")?
            else {
                return Ok(None);
            };
            if target_occupied_by_other(
                conn,
                &candidate.file_path,
                item_id,
                "check hash-unique target occupancy",
            )? {
                return Ok(None);
            }
            let detected_raw = candidate_detected_raw(candidate);
            let media = inferred_media_type(&candidate.file_name, &candidate.media_type);
            apply_moved_item_and_history(
                conn,
                item_id,
                None,
                &candidate.file_path,
                &candidate.file_name,
                candidate.file_size,
                candidate.file_mtime,
                &candidate.folder_name,
                &detected_raw,
                &candidate.date,
                candidate.is_archive,
                &media,
                &candidate.content_hash,
                &candidate.hash_status,
                candidate.st_dev,
                candidate.st_ino,
                candidate.artist_id,
                &old_path,
                "hash_unique",
                candidate.id,
                false,
            )?;
            Ok(Some(()))
        },
        |()| json!({"action": "moved", "item_id": item_id, "reason": "hash_unique"}),
    )
}

pub fn create_new_item_response_with_roots(
    conn: &Connection,
    roots: &MediaRoots,
    candidate_id: i64,
) -> Result<Value> {
    create_new_item_response_inner(conn, Some(roots), candidate_id, &[])
}

pub fn create_new_item_response_with_tags(
    conn: &Connection,
    roots: &MediaRoots,
    candidate_id: i64,
    inherit_tag_item_ids: &[i64],
) -> Result<Value> {
    create_new_item_response_inner(conn, Some(roots), candidate_id, inherit_tag_item_ids)
}

fn create_new_item_response_inner(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    candidate_id: i64,
    inherit_tag_item_ids: &[i64],
) -> Result<Value> {
    let Some(candidate) = move_target_candidate(conn, candidate_id)? else {
        return Ok(json!({"action": "no_match"}));
    };
    create_new_item_loaded(conn, roots, &candidate, inherit_tag_item_ids, None)
}

fn create_new_item_loaded(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    candidate: &MoveTargetCandidate,
    inherit_tag_item_ids: &[i64],
    existing_proof: Option<&VerifiedCandidateProof>,
) -> Result<Value> {
    let Some(proof) = candidate_file_is_current_proof(roots, candidate, existing_proof)? else {
        supersede_candidate(conn, roots, candidate)?;
        return Ok(json!({"action": "no_match"}));
    };

    let media_type = inferred_media_type(&candidate.file_name, &candidate.media_type);
    let (width, height) = candidate_dimensions(roots, candidate, &media_type);

    with_verified_candidate_tx(
        conn,
        roots,
        candidate,
        &proof,
        "scan-candidate create-new-item",
        false,
        || {
            if target_occupied(conn, &candidate.file_path)? {
                return Ok(None);
            }
            let detected_raw = candidate_detected_raw(candidate);
            let inserted = conn.execute(
                "INSERT INTO items
                    (artist_id, file_path, file_name, file_size, file_mtime,
                     folder_name, date, detected_date, auto_role, tags, is_archive, media_type,
                     content_hash, hash_status, hash_updated_at, st_dev, st_ino,
                     missing, missing_at, scanned_at, width, height)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, '', '[]', ?9, ?10, ?11, ?12,
                         CASE WHEN ?12 = 'done' THEN strftime('%s','now') ELSE NULL END,
                         ?13, ?14, 0, NULL, strftime('%s','now'), ?15, ?16)",
                params![
                    candidate.artist_id,
                    &candidate.file_path,
                    &candidate.file_name,
                    candidate.file_size,
                    candidate.file_mtime,
                    &candidate.folder_name,
                    &candidate.date,
                    &detected_raw,
                    candidate.is_archive,
                    &media_type,
                    &candidate.content_hash,
                    &candidate.hash_status,
                    candidate.st_dev,
                    candidate.st_ino,
                    width,
                    height,
                ],
            );
            let inserted = match inserted {
                Ok(count) => count,
                Err(error) if error.to_string().contains("UNIQUE") => return Ok(None),
                Err(error) => return Err(error).context("insert new scan-candidate item"),
            };
            if inserted == 0 {
                return Ok(None);
            }
            let item_id = conn.last_insert_rowid();
            if !inherit_tag_item_ids.is_empty() {
                move_item_tags_to_item(conn, inherit_tag_item_ids, item_id, candidate.artist_id)
                    .context("inherit source tags into new scan-candidate item")?;
            }
            conn.execute(
                "UPDATE scan_candidates SET status = 'new', resolved_at = strftime('%s','now') WHERE id = ?1",
                params![candidate.id],
            )
            .context("mark new scan candidate")?;
            conn.execute(
                "UPDATE move_candidates SET status = 'new', resolved_at = strftime('%s','now')
                 WHERE scan_candidate_id = ?1 AND status = 'pending'",
                params![candidate.id],
            )
            .context("mark pending move candidates new")?;
            Ok(Some(item_id))
        },
        |item_id| json!({"action": "new", "item_id": item_id}),
    )
}

fn move_target_candidate(
    conn: &Connection,
    candidate_id: i64,
) -> Result<Option<MoveTargetCandidate>> {
    conn.query_row(
        "
        SELECT sc.id, sc.artist_id, a.path, sc.file_path, sc.file_name, sc.file_size,
               sc.file_mtime, sc.folder_name, sc.date, sc.is_archive, sc.media_type,
               sc.content_hash, sc.hash_status, sc.st_dev, sc.st_ino
        FROM scan_candidates sc
        JOIN artists a ON a.id = sc.artist_id
        WHERE sc.id = ?1 AND sc.status IN ('pending', 'candidate')
        ",
        params![candidate_id],
        |row| {
            Ok(MoveTargetCandidate {
                id: row.get(0)?,
                artist_id: row.get(1)?,
                artist_path: row.get(2)?,
                file_path: row.get(3)?,
                file_name: row.get(4)?,
                file_size: row.get(5)?,
                file_mtime: row.get(6)?,
                folder_name: row.get(7)?,
                date: row.get(8)?,
                is_archive: row.get(9)?,
                media_type: row.get(10)?,
                content_hash: row.get(11)?,
                hash_status: row.get(12)?,
                st_dev: row.get(13)?,
                st_ino: row.get(14)?,
            })
        },
    )
    .optional()
    .context("fetch scan-candidate move target")
}

fn target_occupied(conn: &Connection, path: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM items WHERE file_path=?1 LIMIT 1",
            params![path],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .is_some())
}

fn missing_inode_ids(conn: &Connection, candidate: &MoveTargetCandidate) -> Result<Vec<i64>> {
    let (Some(st_dev), Some(st_ino)) = (candidate.st_dev, candidate.st_ino) else {
        return Ok(Vec::new());
    };
    let mut stmt = conn.prepare(
        "SELECT id FROM items
         WHERE artist_id=?1 AND missing=1 AND st_dev=?2 AND st_ino=?3
         ORDER BY id",
    )?;
    let rows = stmt
        .query_map(params![candidate.artist_id, st_dev, st_ino], |row| {
            row.get(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn strip_category_prefix(segment: &str) -> String {
    segment.trim_start_matches('-').trim_start().to_string()
}

fn category_normalized_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    parts
        .iter()
        .enumerate()
        .map(|(index, part)| {
            if index + 1 == parts.len() {
                (*part).to_string()
            } else {
                strip_category_prefix(part)
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn missing_category_ids(conn: &Connection, candidate: &MoveTargetCandidate) -> Result<Vec<i64>> {
    let target = category_normalized_path(&candidate.file_path);
    let mut stmt = conn.prepare(
        "SELECT id, file_path FROM items
         WHERE artist_id=?1 AND missing=1 AND file_name=?2 AND file_size=?3
         ORDER BY id",
    )?;
    let rows = stmt.query_map(
        params![
            candidate.artist_id,
            &candidate.file_name,
            candidate.file_size
        ],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    )?;
    let mut ids = Vec::new();
    for row in rows {
        let (id, path) = row?;
        if category_normalized_path(&path) == target {
            ids.push(id);
        }
    }
    Ok(ids)
}

fn missing_hash_ids(conn: &Connection, candidate: &MoveTargetCandidate) -> Result<Vec<i64>> {
    query_vec(
        conn,
        "SELECT id FROM items
         WHERE artist_id=?1 AND missing=1 AND hash_status='done' AND content_hash=?2
         ORDER BY id",
        params![candidate.artist_id, &candidate.content_hash],
        |row| row.get(0),
    )
}

fn cross_artist_hash_ids(conn: &Connection, candidate: &MoveTargetCandidate) -> Result<Vec<i64>> {
    query_vec(
        conn,
        "SELECT id FROM items
         WHERE artist_id != ?1 AND missing=1 AND hash_status='done' AND content_hash=?2
         ORDER BY id",
        params![candidate.artist_id, &candidate.content_hash],
        |row| row.get(0),
    )
}

fn has_missing_same_size(conn: &Connection, candidate: &MoveTargetCandidate) -> Result<bool> {
    Ok(query_opt(
        conn,
        "SELECT 1 FROM items WHERE missing=1 AND file_size=?1 LIMIT 1",
        params![candidate.file_size],
        |row| row.get::<_, i64>(0),
    )?
    .is_some())
}

fn has_unhashed_missing_same_size(
    conn: &Connection,
    candidate: &MoveTargetCandidate,
) -> Result<bool> {
    Ok(query_opt(
        conn,
        "SELECT 1 FROM items
         WHERE artist_id=?1 AND missing=1 AND hash_status != 'done' AND file_size=?2 LIMIT 1",
        params![candidate.artist_id, candidate.file_size],
        |row| row.get::<_, i64>(0),
    )?
    .is_some())
}

fn create_scan_move_candidate(
    conn: &Connection,
    candidate: &MoveTargetCandidate,
    item_id: Option<i64>,
    reason: &str,
) -> Result<()> {
    let old_path = item_id
        .map(|id| {
            conn.query_row(
                "SELECT file_path FROM items WHERE id=?1",
                params![id],
                |row| row.get::<_, String>(0),
            )
        })
        .transpose()?
        .unwrap_or_default();
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM move_candidates
         WHERE status='pending' AND new_path=?1
           AND COALESCE(item_id,0)=COALESCE(?2,0) AND reason=?3",
        params![&candidate.file_path, item_id, reason],
        |row| row.get(0),
    )?;
    if exists == 0 {
        conn.execute(
            "INSERT INTO move_candidates
             (scan_candidate_id, item_id, artist_id, old_path, new_path, reason,
              content_hash, st_dev, st_ino, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'pending')",
            params![
                candidate.id,
                item_id,
                candidate.artist_id,
                old_path,
                &candidate.file_path,
                reason,
                &candidate.content_hash,
                candidate.st_dev,
                candidate.st_ino,
            ],
        )?;
    } else {
        // Reuse the still-pending row for this (new path, old record, reason)
        // pair instead of stacking duplicates, but refresh its evidence so it
        // tracks the current scan version (A3): the scanner abandons resolved
        // scan-candidate rows and inserts a fresh one for the same path, so a
        // row kept from the previous round would otherwise stay linked to a
        // terminal scan candidate and display a stale hash.
        conn.execute(
            "UPDATE move_candidates
             SET scan_candidate_id=?1, old_path=?2, content_hash=?3, st_dev=?4, st_ino=?5
             WHERE status='pending' AND new_path=?6
               AND COALESCE(item_id,0)=COALESCE(?7,0) AND reason=?8",
            params![
                candidate.id,
                old_path,
                &candidate.content_hash,
                candidate.st_dev,
                candidate.st_ino,
                &candidate.file_path,
                item_id,
                reason,
            ],
        )?;
    }
    // Status guard: a concurrent resolver may have just moved this row to
    // resolved/new; never flip such rows back to candidate (same contract as
    // `waiting_for_hash` below).
    conn.execute(
        "UPDATE scan_candidates SET status='candidate', resolved_at=NULL
         WHERE id=?1 AND status IN ('pending','candidate')",
        params![candidate.id],
    )?;
    Ok(())
}

fn waiting_for_hash(conn: &Connection, candidate_id: i64, reason: &str) -> Result<Value> {
    // Status guard: a concurrent resolver may have just moved this row to
    // resolved/new; never flip such rows back to pending.
    conn.execute(
        "UPDATE scan_candidates SET status='pending', resolved_at=NULL
         WHERE id=?1 AND status IN ('pending','candidate')",
        params![candidate_id],
    )?;
    Ok(json!({"action": "waiting_hash", "reason": reason}))
}

pub fn resolve_scan_candidate_response_with_roots(
    conn: &Connection,
    roots: &MediaRoots,
    candidate_id: i64,
) -> Result<Value> {
    resolve_scan_candidate_response_with_proof(conn, roots, candidate_id, None)
}

pub(crate) fn resolve_scan_candidate_response_with_proof(
    conn: &Connection,
    roots: &MediaRoots,
    candidate_id: i64,
    existing_proof: Option<VerifiedCandidateProof>,
) -> Result<Value> {
    let Some(candidate) = move_target_candidate(conn, candidate_id)? else {
        return Ok(json!({"action": "missing"}));
    };
    let Some(proof) =
        candidate_file_is_current_proof(Some(roots), &candidate, existing_proof.as_ref())?
    else {
        supersede_candidate(conn, Some(roots), &candidate)?;
        return Ok(json!({"action": "no_match", "reason": "candidate_stale"}));
    };
    let existing =
        resolve_existing_scan_candidate_loaded(conn, Some(roots), &candidate, Some(&proof))?;
    if existing.get("action").and_then(|value| value.as_str()) != Some("no_match") {
        return Ok(existing);
    }
    if existing.get("reason").and_then(|value| value.as_str()) == Some("candidate_stale") {
        return Ok(existing);
    }

    let inode_ids = missing_inode_ids(conn, &candidate)?;
    if inode_ids.len() == 1 {
        if target_occupied(conn, &candidate.file_path)? {
            create_scan_move_candidate(conn, &candidate, Some(inode_ids[0]), "target_occupied")?;
            return Ok(json!({"action": "candidate", "reason": "target_occupied"}));
        }
        return apply_scan_candidate_move_loaded(
            conn,
            Some(roots),
            &candidate,
            inode_ids[0],
            "inode",
            Some(&proof),
        );
    }
    if inode_ids.len() > 1 {
        for item_id in inode_ids {
            create_scan_move_candidate(conn, &candidate, Some(item_id), "inode_untrusted")?;
        }
        return Ok(json!({"action": "candidate", "reason": "inode_untrusted"}));
    }

    let category_ids = missing_category_ids(conn, &candidate)?;
    if category_ids.len() == 1 {
        if target_occupied(conn, &candidate.file_path)? {
            create_scan_move_candidate(conn, &candidate, Some(category_ids[0]), "target_occupied")?;
            return Ok(json!({"action": "candidate", "reason": "target_occupied"}));
        }
        return apply_scan_candidate_move_loaded(
            conn,
            Some(roots),
            &candidate,
            category_ids[0],
            "category_rename",
            Some(&proof),
        );
    }
    if category_ids.len() > 1 {
        for item_id in category_ids {
            create_scan_move_candidate(conn, &candidate, Some(item_id), "manual_needed")?;
        }
        return Ok(json!({"action": "candidate", "reason": "manual_needed"}));
    }

    if candidate.hash_status != "done" || candidate.content_hash.is_empty() {
        if has_missing_same_size(conn, &candidate)? {
            return waiting_for_hash(conn, candidate.id, "missing_hash_not_ready");
        }
        return create_new_item_loaded(conn, Some(roots), &candidate, &[], Some(&proof));
    }

    let hash_ids = missing_hash_ids(conn, &candidate)?;
    let active_duplicates = active_duplicate_count(conn, &candidate)?;
    if hash_ids.len() == 1 && active_duplicates == 0 {
        if target_occupied(conn, &candidate.file_path)? {
            create_scan_move_candidate(conn, &candidate, Some(hash_ids[0]), "target_occupied")?;
            return Ok(json!({"action": "candidate", "reason": "target_occupied"}));
        }
        return apply_hash_unique_scan_candidate_loaded(
            conn,
            Some(roots),
            &candidate,
            Some(&proof),
        );
    }
    if hash_ids.len() == 1 && active_duplicates > 0 {
        create_scan_move_candidate(conn, &candidate, Some(hash_ids[0]), "hash_duplicate_active")?;
        return Ok(json!({"action": "candidate", "reason": "hash_duplicate_active"}));
    }
    if hash_ids.len() > 1 {
        for item_id in hash_ids {
            create_scan_move_candidate(conn, &candidate, Some(item_id), "hash_multiple_missing")?;
        }
        return Ok(json!({"action": "candidate", "reason": "hash_multiple_missing"}));
    }

    let cross_artist_ids = cross_artist_hash_ids(conn, &candidate)?;
    if !cross_artist_ids.is_empty() {
        for item_id in cross_artist_ids {
            create_scan_move_candidate(conn, &candidate, Some(item_id), "manual_needed")?;
        }
        return Ok(json!({"action": "candidate", "reason": "manual_needed"}));
    }
    if has_unhashed_missing_same_size(conn, &candidate)? {
        return waiting_for_hash(conn, candidate.id, "missing_hash_not_ready");
    }
    create_new_item_loaded(conn, Some(roots), &candidate, &[], Some(&proof))
}

pub fn apply_scan_candidate_move_response_with_roots(
    conn: &Connection,
    roots: &MediaRoots,
    candidate_id: i64,
    item_id: i64,
    reason: &str,
) -> Result<Value> {
    apply_scan_candidate_move_response_inner(conn, Some(roots), candidate_id, item_id, reason)
}

fn apply_scan_candidate_move_response_inner(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    candidate_id: i64,
    item_id: i64,
    reason: &str,
) -> Result<Value> {
    if !ALLOWED_MOVE_REASONS.contains(&reason) {
        return Ok(json!({"action": "no_match"}));
    }
    let Some(candidate) = move_target_candidate(conn, candidate_id)? else {
        return Ok(json!({"action": "no_match"}));
    };
    apply_scan_candidate_move_loaded(conn, roots, &candidate, item_id, reason, None)
}

fn apply_scan_candidate_move_loaded(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    candidate: &MoveTargetCandidate,
    item_id: i64,
    reason: &str,
    existing_proof: Option<&VerifiedCandidateProof>,
) -> Result<Value> {
    if !ALLOWED_MOVE_REASONS.contains(&reason) {
        return Ok(json!({"action": "no_match"}));
    }
    let Some(proof) = candidate_file_is_current_proof(roots, candidate, existing_proof)? else {
        supersede_candidate(conn, roots, candidate)?;
        return Ok(json!({"action": "no_match"}));
    };

    with_verified_candidate_tx(
        conn,
        roots,
        candidate,
        &proof,
        "scan-candidate move",
        false,
        || {
            let Some(item) = query_opt(
                conn,
                "SELECT artist_id, file_path, file_name, file_size, st_dev, st_ino, missing, content_hash
                 FROM items WHERE id=?1 AND missing=1",
                params![item_id],
                |row| {
                    Ok(ItemMissing {
                        artist_id: row.get(0)?,
                        file_path: row.get(1)?,
                        file_name: row.get(2)?,
                        file_size: row.get(3)?,
                        st_dev: row.get(4)?,
                        st_ino: row.get(5)?,
                        missing: row.get(6)?,
                        content_hash: row.get(7)?,
                    })
                },
            )
            .context("refresh missing scan-candidate item")?
            else {
                return Ok(None);
            };
            if item.artist_id != candidate.artist_id
                || match reason {
                    "inode" => {
                        (item.st_dev, item.st_ino) != (candidate.st_dev, candidate.st_ino)
                            || candidate.st_dev.is_none()
                            || candidate.st_ino.is_none()
                    }
                    "category_rename" => {
                        item.file_name != candidate.file_name
                            || item.file_size != candidate.file_size
                            || category_normalized_path(&item.file_path)
                                != category_normalized_path(&candidate.file_path)
                    }
                    _ => true,
                }
            {
                return Ok(None);
            }
            if target_occupied_by_other(
                conn,
                &candidate.file_path,
                item_id,
                "check scan-candidate move target occupancy",
            )? {
                return Ok(None);
            }
            let detected_raw = candidate_detected_raw(candidate);
            let media = inferred_media_type(&candidate.file_name, &candidate.media_type);
            apply_moved_item_and_history(
                conn,
                item_id,
                None,
                &candidate.file_path,
                &candidate.file_name,
                candidate.file_size,
                candidate.file_mtime,
                &candidate.folder_name,
                &detected_raw,
                &candidate.date,
                candidate.is_archive,
                &media,
                &candidate.content_hash,
                &candidate.hash_status,
                candidate.st_dev,
                candidate.st_ino,
                candidate.artist_id,
                &item.file_path,
                reason,
                candidate.id,
                false,
            )?;
            Ok(Some(()))
        },
        |()| json!({"action": "moved", "item_id": item_id, "reason": reason}),
    )
}

struct MoveCandidateRow {
    id: i64,
    item_id: i64,
    scan_candidate_id: Option<i64>,
    new_path: String,
    artist_id: i64,
    reason: String,
}

fn path_file_name(path: &str) -> &str {
    path.rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(path)
}

pub fn apply_move_candidate_response_with_roots(
    conn: &Connection,
    roots: &MediaRoots,
    move_candidate_id: i64,
) -> Result<Value> {
    apply_move_candidate_response_inner_with_roots(conn, Some(roots), move_candidate_id, None)
}

/// Apply one revalidated cross-artist group member. This is intentionally not
/// exposed through the single-candidate route.
pub(crate) fn apply_move_candidate_group_item_response_with_roots(
    conn: &Connection,
    roots: &MediaRoots,
    move_candidate_id: i64,
    old_artist_id: i64,
    new_artist_id: i64,
) -> Result<Value> {
    apply_move_candidate_response_inner_with_roots(
        conn,
        Some(roots),
        move_candidate_id,
        Some((old_artist_id, new_artist_id)),
    )
}

fn apply_move_candidate_response_inner_with_roots(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    move_candidate_id: i64,
    group_artists: Option<(i64, i64)>,
) -> Result<Value> {
    let Some(move_row) = query_opt(
        conn,
        "SELECT id, item_id, scan_candidate_id, new_path, artist_id, reason
         FROM move_candidates WHERE id = ?1 AND status = 'pending'",
        params![move_candidate_id],
        |row| {
            Ok(MoveCandidateRow {
                id: row.get(0)?,
                item_id: row.get(1)?,
                scan_candidate_id: row.get(2)?,
                new_path: row.get(3)?,
                artist_id: row.get(4)?,
                reason: row.get(5)?,
            })
        },
    )
    .context("fetch move candidate")?
    else {
        return Ok(json!({"action": "no_match"}));
    };
    let Some(candidate_id) = move_row.scan_candidate_id.filter(|id| *id > 0) else {
        return Ok(json!({"action": "no_match"}));
    };
    let Some(candidate) = move_target_candidate(conn, candidate_id)? else {
        return Ok(json!({"action": "no_match"}));
    };
    if candidate.artist_id != move_row.artist_id || candidate.file_path != move_row.new_path {
        return Ok(json!({"action": "no_match"}));
    }
    let Some(proof) = candidate_file_is_current_proof(roots, &candidate, None)? else {
        supersede_candidate(conn, roots, &candidate)?;
        return Ok(json!({"action": "no_match", "reason": "candidate_stale"}));
    };

    with_verified_candidate_tx(
        conn,
        roots,
        &candidate,
        &proof,
        "move-candidate apply",
        true,
        || {
            let Some(item) = query_opt(
                conn,
                "SELECT artist_id, file_path, file_name, file_size, st_dev, st_ino, missing, content_hash
                 FROM items WHERE id=?1",
                params![move_row.item_id],
                |row| {
                    Ok(ItemMissing {
                        artist_id: row.get(0)?,
                        file_path: row.get(1)?,
                        file_name: row.get(2)?,
                        file_size: row.get(3)?,
                        st_dev: row.get(4)?,
                        st_ino: row.get(5)?,
                        missing: row.get(6)?,
                        content_hash: row.get(7)?,
                    })
                },
            )
            .context("refresh move-candidate item")?
            else {
                return Ok(None);
            };
            if item.missing != 1 {
                return Ok(None);
            }
            let mut group_tag_item_ids = Vec::new();
            match group_artists {
                Some((old_artist_id, new_artist_id)) => {
                    if item.artist_id != old_artist_id
                        || move_row.artist_id != new_artist_id
                        || move_row.reason != "manual_needed"
                    {
                        return Ok(None);
                    }
                    let Some(scan_candidate_id) = move_row.scan_candidate_id.filter(|id| *id > 0)
                    else {
                        return Ok(None);
                    };
                    let Some((
                        candidate_artist_id,
                        candidate_path,
                        candidate_status,
                        candidate_hash,
                    )) = query_opt(
                        conn,
                        "SELECT artist_id, file_path, status, content_hash
                             FROM scan_candidates WHERE id=?1",
                        params![scan_candidate_id],
                        |row| {
                            Ok((
                                row.get::<_, i64>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, String>(3)?,
                            ))
                        },
                    )
                    .context("fetch group scan candidate")?
                    else {
                        return Ok(None);
                    };
                    if candidate_artist_id != new_artist_id
                        || !matches!(candidate_status.as_str(), "pending" | "candidate")
                        || candidate_path != move_row.new_path
                        || candidate_hash.is_empty()
                        || item.content_hash.is_empty()
                        || candidate_hash != item.content_hash
                    {
                        return Ok(None);
                    }
                    let group_rows = load_pending_group_rows(conn, scan_candidate_id)?;
                    let group_total: i64 = conn.query_row(
                        "SELECT COUNT(*) FROM move_candidates
                         WHERE status='pending' AND scan_candidate_id=?1",
                        params![scan_candidate_id],
                        |row| row.get(0),
                    )?;
                    let target_total: i64 = conn.query_row(
                        "SELECT COUNT(*) FROM move_candidates
                         WHERE status='pending' AND (new_path=?1 OR scan_candidate_id=?2)",
                        params![&move_row.new_path, scan_candidate_id],
                        |row| row.get(0),
                    )?;
                    if group_rows.is_empty()
                        || group_rows.len() as i64 != group_total
                        || target_total != group_total
                        || group_rows.iter().any(
                            |(
                                item_id,
                                row_candidate_artist,
                                row_item_artist,
                                row_reason,
                                row_path,
                                missing,
                                hash,
                            )| {
                                *item_id <= 0
                                    || *row_candidate_artist != new_artist_id
                                    || *row_item_artist != old_artist_id
                                    || row_reason != "manual_needed"
                                    || row_path != &move_row.new_path
                                    || *missing != 1
                                    || hash.is_empty()
                                    || hash != &candidate_hash
                            },
                        )
                    {
                        return Ok(None);
                    }
                    let mut distinct_sources: Vec<i64> =
                        group_rows.iter().map(|row| row.0).collect();
                    distinct_sources.sort_unstable();
                    distinct_sources.dedup();
                    if distinct_sources.len() != 1 || distinct_sources[0] != move_row.item_id {
                        return Ok(None);
                    }
                    let other_targets: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM move_candidates
                             WHERE status='pending' AND item_id=?1
                               AND COALESCE(scan_candidate_id,0) <> COALESCE(?2,0)",
                            params![move_row.item_id, scan_candidate_id],
                            |row| row.get(0),
                        )
                        .context("count competing targets for move source")?;
                    let active_copies: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM items
                             WHERE missing=0 AND id<>?1 AND content_hash<>'' AND content_hash=?2",
                            params![move_row.item_id, &item.content_hash],
                            |row| row.get(0),
                        )
                        .context("count active copies of move source")?;
                    if other_targets > 0 || active_copies > 0 {
                        return Ok(None);
                    }
                    group_tag_item_ids = vec![move_row.item_id];
                }
                None if item.artist_id != move_row.artist_id => {
                    return Ok(None);
                }
                None => {}
            }
            if target_occupied_by_other(
                conn,
                &move_row.new_path,
                move_row.item_id,
                "check move-candidate target occupancy",
            )? {
                return Ok(None);
            }
            if let Some((_, target_artist_id)) = group_artists {
                move_item_tags_to_item(
                    conn,
                    &group_tag_item_ids,
                    move_row.item_id,
                    target_artist_id,
                )?;
            }

            let (
                file_size,
                file_mtime,
                folder_name,
                date,
                is_archive,
                media_type,
                content_hash,
                _sc_hash_status,
            ): (i64, f64, String, String, i64, String, String, String) = conn
                .query_row(
                    "SELECT file_size, file_mtime, folder_name, date, is_archive,
                            media_type, content_hash, hash_status
                     FROM scan_candidates WHERE id = ?1",
                    params![candidate.id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                            row.get(7)?,
                        ))
                    },
                )
                .context("fetch linked scan candidate")?;
            let file_name = path_file_name(&move_row.new_path).to_string();
            let media = inferred_media_type(&file_name, &media_type);
            let hash_status = if content_hash.is_empty() {
                "pending"
            } else {
                "done"
            };
            let detected_raw = candidate_detected_raw(&candidate);
            apply_moved_item_and_history(
                conn,
                move_row.item_id,
                group_artists.map(|(_, target_artist_id)| target_artist_id),
                &move_row.new_path,
                &file_name,
                file_size,
                file_mtime,
                &folder_name,
                &detected_raw,
                &date,
                is_archive,
                &media,
                &content_hash,
                hash_status,
                candidate.st_dev,
                candidate.st_ino,
                item.artist_id,
                &item.file_path,
                &move_row.reason,
                move_row.scan_candidate_id.filter(|&id| id > 0).unwrap_or(0),
                true,
            )?;
            conn.execute(
                "UPDATE move_candidates SET status='applied', resolved_at=strftime('%s','now') WHERE id=?1",
                params![move_row.id],
            )
            .context("mark move candidate applied")?;
            Ok(Some((move_row.item_id, move_row.reason.clone())))
        },
        |(item_id, reason)| json!({"action": "moved", "item_id": item_id, "reason": reason}),
    )
}

/// Move the selected source item's tags onto the target item (reused by
/// target-artist tag name). The target itself moved across artists, so its
/// old artist-owned tag rows are replaced by the target-artist rows.
///
/// Callers pass exactly the selected old record: competing candidates are
/// unverified hypotheses rather than proven copies, so their tags, paths,
/// dates and favourites are never merged into the survivor.
fn move_item_tags_to_item(
    conn: &Connection,
    source_item_ids: &[i64],
    target_item_id: i64,
    target_artist_id: i64,
) -> Result<()> {
    let mut tags = Vec::new();
    for item_id in source_item_ids {
        tags.extend(
            conn.prepare(
                "SELECT t.name, t.sort_order FROM item_tags it
                 JOIN tags t ON t.id=it.tag_id
                 WHERE it.item_id=?1 ORDER BY t.sort_order, t.name",
            )?
            .query_map(params![item_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(String, i64)>>>()?,
        );
    }
    if tags.is_empty() {
        return Ok(());
    }
    let mut target_tag_ids = Vec::new();
    for (name, source_sort_order) in tags {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let existing = conn
            .query_row(
                "SELECT id FROM tags WHERE artist_id=?1 AND name=?2 LIMIT 1",
                params![target_artist_id, name],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        let tag_id = match existing {
            Some(id) => id,
            None => {
                let max_sort_order: i64 = conn.query_row(
                    "SELECT COALESCE(MAX(sort_order), 0) FROM tags WHERE artist_id=?1",
                    params![target_artist_id],
                    |row| row.get(0),
                )?;
                conn.execute(
                    "INSERT INTO tags (artist_id, name, sort_order) VALUES (?1, ?2, ?3)",
                    params![
                        target_artist_id,
                        name,
                        max_sort_order.max(source_sort_order) + 1
                    ],
                )?;
                conn.last_insert_rowid()
            }
        };
        target_tag_ids.push(tag_id);
    }
    // Tags belong to an artist: the moved item must not keep its previous
    // artist's tag rows. Sibling sources are untouched.
    conn.execute(
        "DELETE FROM item_tags WHERE item_id=?1",
        params![target_item_id],
    )?;
    for tag_id in target_tag_ids {
        conn.execute(
            "INSERT OR IGNORE INTO item_tags (item_id, tag_id) VALUES (?1, ?2)",
            params![target_item_id, tag_id],
        )?;
    }
    Ok(())
}

/// Ignore a single `move_candidate` (the "ignore candidate" button) via the
/// Rust sidecar. Mirrors the Python `ignore_move_candidate` write: a single
/// status flip to `ignored` scoped to still-`pending` rows, returning the
/// number of affected rows. Always succeeds with `{"action":"ignored"}` (the
/// Python fallback is behaviourally identical for missing/non-pending ids,
/// returning `updated: 0`).
pub fn ignore_move_candidate_response(conn: &Connection, move_candidate_id: i64) -> Result<Value> {
    let updated = conn
        .execute(
            "
            UPDATE move_candidates
            SET status = 'ignored', resolved_at = strftime('%s','now')
            WHERE id = ?1 AND status = 'pending'
            ",
            params![move_candidate_id],
        )
        .context("ignore move candidate")?;
    Ok(json!({"action": "ignored", "updated": updated as i64}))
}

pub fn mark_move_candidate_new_response_with_roots(
    conn: &Connection,
    roots: &MediaRoots,
    move_candidate_id: i64,
) -> Result<Value> {
    mark_move_candidate_new_response_inner(conn, Some(roots), move_candidate_id)
}

fn mark_move_candidate_new_response_inner(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    move_candidate_id: i64,
) -> Result<Value> {
    let scan_candidate_id = query_opt(
        conn,
        "SELECT scan_candidate_id FROM move_candidates WHERE id = ?1 AND status = 'pending'",
        params![move_candidate_id],
        |row| row.get::<_, Option<i64>>(0),
    )
    .context("fetch move candidate for mark-new")?;
    let Some(scan_candidate_id) = scan_candidate_id.flatten().filter(|id| *id > 0) else {
        return Ok(json!({"action": "missing", "reason": "scan_candidate_missing"}));
    };

    let created = create_new_item_response_inner(conn, roots, scan_candidate_id, &[])?;
    if created.get("action").and_then(|a| a.as_str()) == Some("new") {
        conn.execute(
            "UPDATE move_candidates SET status = 'new', resolved_at = strftime('%s','now') WHERE id = ?1",
            params![move_candidate_id],
        )
        .context("mark move candidate new")?;
    }
    Ok(created)
}

/// Resolve a cross-artist cluster where several missing old records all claim
/// the same new file. Rewriting one of them would silently pick an identity
/// and hand the new file that record's history, so the new file gets its own
/// record instead and inherits the union of every source's tags. Sources that
/// disagree on tags (or that also wait on another target) are not blocked:
/// this path rewrites nothing, all sources share the candidate's content
/// hash, and an extra tag on the new record is reversible by editing it,
/// while leaving the cluster pending would demand a human decision for every
/// such cluster.
pub fn resolve_ambiguous_cluster_as_new_response(
    conn: &Connection,
    roots: &MediaRoots,
    move_candidate_id: i64,
) -> Result<Value> {
    let scan_candidate_id: Option<Option<i64>> = conn
        .query_row(
            "SELECT scan_candidate_id FROM move_candidates
             WHERE id = ?1 AND status = 'pending' AND reason = 'manual_needed'",
            params![move_candidate_id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()
        .context("fetch move candidate for ambiguous cluster")?;
    let Some(scan_candidate_id) = scan_candidate_id.flatten().filter(|id| *id > 0) else {
        return Ok(json!({"action": "no_match"}));
    };
    let candidate = conn
        .query_row(
            "SELECT artist_id, file_path, status, content_hash
             FROM scan_candidates WHERE id = ?1",
            params![scan_candidate_id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()
        .context("fetch ambiguous-cluster scan candidate")?;
    let Some((candidate_artist_id, candidate_path, candidate_status, candidate_hash)) = candidate
    else {
        return Ok(json!({"action": "no_match"}));
    };
    if !matches!(candidate_status.as_str(), "pending" | "candidate") || candidate_hash.is_empty() {
        return Ok(json!({"action": "no_match"}));
    }
    let rows = load_pending_group_rows(conn, scan_candidate_id)?;
    if rows.len() < 2 {
        return Ok(json!({"action": "no_match"}));
    }
    let old_artist_id = rows[0].2;
    if old_artist_id == candidate_artist_id
        || rows.iter().any(
            |(item_id, row_candidate_artist, row_item_artist, reason, new_path, missing, hash)| {
                *item_id <= 0
                    || *row_candidate_artist != candidate_artist_id
                    || *row_item_artist != old_artist_id
                    || reason != "manual_needed"
                    || new_path != &candidate_path
                    || *missing != 1
                    || hash != &candidate_hash
            },
        )
    {
        return Ok(json!({"action": "no_match"}));
    }
    let mut sources: Vec<i64> = rows.iter().map(|row| row.0).collect();
    sources.sort_unstable();
    sources.dedup();
    if sources.len() < 2 {
        // Repeated rows for one old record are duplicate evidence for a single
        // identity, not a dispute; the normal group apply owns that case.
        return Ok(json!({"action": "no_match"}));
    }
    let active_copies: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM items
             WHERE missing = 0 AND content_hash <> '' AND content_hash = ?1",
            params![&candidate_hash],
            |row| row.get(0),
        )
        .context("count live copies for ambiguous cluster")?;
    if active_copies > 0 {
        return Ok(json!({"action": "no_match"}));
    }
    // Sources that also wait on a *different* new file are deliberately not
    // blocked here: every pending target of a source shares its content hash,
    // so the tags follow the content and every same-content copy may carry
    // them. Unlike the single-record identity gate above (which rewrites an
    // old record and must stay strict), this path only creates a new record
    // and copies tags, so a wrong extra tag is reversible by editing the new
    // record, while blocking would leave the cluster for a human.
    create_new_item_response_with_tags(conn, roots, scan_candidate_id, &sources)
}

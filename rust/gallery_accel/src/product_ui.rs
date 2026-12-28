//! Native handlers for product UI routes: operation logs, folder tagging/bundling,
//! folder rename plan confirmations, move resolution, character reference management,
//! and character tag-import jobs.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

pub(crate) use crate::db::escape_like;
use crate::db::{
    env_bool, now_unix_secs as now, query_scalar_opt, query_vec, query_vec_cached,
    sql_placeholders, table_exists, table_has_column,
};
use crate::media_roots::MediaRoots;
use crate::operations::operation_history_response;
use crate::scan_candidates_write::{
    apply_move_candidate_group_item_response_with_roots, apply_move_candidate_response_with_roots,
    resolve_ambiguous_cluster_as_new_response,
};
use crate::tags_write::{update_item_tags_by_name_response, update_item_tags_response};

pub const LOG_TAIL_MAX_BYTES: u64 = 256 * 1024;
pub const REFERENCE_IMAGE_MAX_BYTES: usize = 10 * 1024 * 1024;
const LOG_ERROR_WINDOW_HOURS_DEFAULT: i64 = 168;
const AUTO_APPLY_MOVE_REASONS: &[&str] = &["inode", "category_rename"];

fn env_i64(key: &str, default: i64) -> i64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|v| *v >= 0)
        .unwrap_or(default)
}

fn data_dir_path() -> PathBuf {
    PathBuf::from(std::env::var("DATA_DIR").unwrap_or_else(|_| "data".into()))
}

// ---------------------------------------------------------------------------
// Operation log, bounded log tail, and recent error log aggregation
// ---------------------------------------------------------------------------

pub fn operation_log_response(
    conn: &Connection,
    roots: &MediaRoots,
    limit: Option<i64>,
    error_limit: Option<i64>,
) -> Result<Value> {
    let history_limit = match limit {
        Some(v) if v > 0 => v.min(crate::MAX_OPERATION_LOG_LIMIT),
        _ => crate::DEFAULT_PREVIEW_RECYCLE_LIMIT,
    };
    let err_limit = match error_limit {
        Some(v) if v > 0 => v.min(crate::MAX_RECENT_ERRORS_LIMIT),
        _ => 40,
    };
    let mut hist = operation_history_response(conn, roots, Some(history_limit))?;
    let log_dir = data_dir_path().join("logs");
    let errors = recent_log_errors(&log_dir, err_limit as usize);
    if let Some(obj) = hist.as_object_mut() {
        obj.insert("errors".into(), json!(errors));
        obj.insert("error_limit".into(), json!(err_limit));
        obj.insert(
            "sources".into(),
            json!({
                "moves": "move_history",
                "folder_renames": "folder_rename_plans.execution_log",
                "errors": log_dir.display().to_string(),
            }),
        );
    }
    Ok(hist)
}

pub fn read_log_tail(
    path: &Path,
    line_limit: usize,
    max_bytes: u64,
) -> io::Result<(Vec<String>, bool)> {
    let max_bytes = max_bytes.clamp(1, LOG_TAIL_MAX_BYTES);
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let start = size.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(max_bytes).read_to_end(&mut bytes)?;
    let truncated = start > 0;
    if truncated {
        if let Some(nl) = bytes.iter().position(|b| *b == b'\n') {
            bytes.drain(..=nl);
        } else {
            bytes.clear();
        }
    }
    let lines = String::from_utf8_lossy(&bytes)
        .lines()
        .rev()
        .take(line_limit)
        .map(str::to_owned)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    Ok((lines, truncated))
}

fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    !needle_lower.is_empty()
        && haystack.len() >= needle_lower.len()
        && haystack
            .windows(needle_lower.len())
            .any(|w| w.eq_ignore_ascii_case(needle_lower))
}

fn is_error_log_line(line: &str) -> bool {
    let b = line.as_bytes();
    contains_ascii_ci(b, b"[error]")
        || contains_ascii_ci(b, b"traceback")
        || contains_ascii_ci(b, b"frontend_error")
        || contains_ascii_ci(b, b"frontend_rejection")
}

fn is_error_log_continuation(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.len() != line.len()
        || trimmed.starts_with("Caused by:")
        || trimmed.starts_with("note:")
        || trimmed.starts_with("thread '")
}

fn extract_log_timestamp_slice(line: &str) -> Option<&str> {
    let start = line.find("20")?;
    let ts = line.get(start..start + 23)?;
    let b = ts.as_bytes();
    let ok = b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b' '
        && b[13] == b':'
        && b[16] == b':'
        && (b[19] == b',' || b[19] == b'.')
        && [0..4, 5..7, 8..10, 11..13, 14..16, 17..19, 20..23]
            .into_iter()
            .all(|r| b[r].iter().all(u8::is_ascii_digit));
    ok.then_some(ts)
}

fn parse_log_timestamp_slice_millis(timestamp: &str) -> Option<i64> {
    use chrono::TimeZone;
    ["%Y-%m-%d %H:%M:%S,%f", "%Y-%m-%d %H:%M:%S.%f"]
        .iter()
        .find_map(|fmt| chrono::NaiveDateTime::parse_from_str(timestamp, fmt).ok())
        .and_then(|dt| chrono::Local.from_local_datetime(&dt).earliest())
        .map(|local| local.timestamp_millis())
}

/// Parse a persisted local-wall-clock log stamp into epoch millis.
fn log_line_timestamp_millis(line: &str) -> Option<i64> {
    parse_log_timestamp_slice_millis(extract_log_timestamp_slice(line)?)
}

fn log_error_window_millis() -> i64 {
    let hours = env_i64(
        "GALLERY_LOG_ERROR_WINDOW_HOURS",
        LOG_ERROR_WINDOW_HOURS_DEFAULT,
    );
    if hours <= 0 {
        i64::MAX
    } else {
        hours.saturating_mul(3_600_000)
    }
}

fn now_millis() -> i64 {
    (now() * 1000.0) as i64
}

fn collect_file_log_errors(path: &Path, fallback_ts: i64) -> Option<Vec<(i64, String)>> {
    let (lines, _) = read_log_tail(path, LOG_TAIL_MAX_BYTES as usize, LOG_TAIL_MAX_BYTES).ok()?;
    let mut entries = Vec::new();
    let mut timestamp = fallback_ts;
    let mut pending_stamp: Option<String> = None;
    let mut in_error_block = false;
    for line in lines {
        if !in_error_block {
            if let Some(ts) = extract_log_timestamp_slice(&line) {
                pending_stamp = Some(ts.to_string());
            }
            if !is_error_log_line(&line) {
                continue;
            }
            if let Some(parsed) = pending_stamp
                .take()
                .and_then(|raw| parse_log_timestamp_slice_millis(&raw))
            {
                timestamp = parsed;
            }
            in_error_block = true;
        } else {
            if let Some(value) = log_line_timestamp_millis(&line) {
                timestamp = value;
                in_error_block = false;
            }
            let is_err =
                is_error_log_line(&line) || (in_error_block && is_error_log_continuation(&line));
            if is_err {
                in_error_block = true;
            } else if !is_error_log_continuation(&line) {
                in_error_block = false;
            }
            if !is_err {
                continue;
            }
        }
        let truncated = if line.len() <= 500 {
            line
        } else {
            line.chars().take(500).collect()
        };
        entries.push((timestamp, truncated));
    }
    Some(entries)
}

type LogErrorFileCacheEntry = (PathBuf, u64, u128, Vec<(i64, String)>);

static LOG_ERROR_FILE_CACHE: OnceLock<Mutex<Vec<LogErrorFileCacheEntry>>> = OnceLock::new();

pub fn recent_log_errors(log_dir: &Path, limit: usize) -> Vec<Value> {
    if limit == 0 {
        return Vec::new();
    }
    let cutoff = now_millis().saturating_sub(log_error_window_millis());
    let mut out = Vec::new();
    let mut seq = 0usize;
    for name in ["gallery.log", "startup.log", "ui-actions.log"] {
        let path = log_dir.join(name);
        let Ok(meta) = path.metadata() else {
            continue;
        };
        let modified_nanos = meta
            .modified()
            .ok()
            .and_then(|v| v.duration_since(UNIX_EPOCH).ok())
            .map(|v| v.as_nanos())
            .unwrap_or(0);
        let fallback_ts = (modified_nanos / 1_000_000).min(i64::MAX as u128) as i64;

        let entries = {
            let file_len = meta.len();
            let cache = LOG_ERROR_FILE_CACHE.get_or_init(|| Mutex::new(Vec::new()));
            let cached = cache.lock().ok().and_then(|g| {
                g.iter()
                    .find(|(p, l, m, _)| p == &path && *l == file_len && *m == modified_nanos)
                    .map(|(_, _, _, items)| items.clone())
            });
            match cached {
                Some(items) => items,
                None => {
                    let Some(parsed) = collect_file_log_errors(&path, fallback_ts) else {
                        continue;
                    };
                    if let Ok(mut g) = cache.lock() {
                        if let Some(slot) = g.iter_mut().find(|(p, _, _, _)| p == &path) {
                            *slot = (path.clone(), file_len, modified_nanos, parsed.clone());
                        } else {
                            if g.len() >= 12 {
                                g.remove(0);
                            }
                            g.push((path.clone(), file_len, modified_nanos, parsed.clone()));
                        }
                    }
                    parsed
                }
            }
        };

        for (ts, line) in entries {
            if ts >= cutoff {
                out.push((ts, seq, json!({ "source": name, "line": line })));
                seq += 1;
            }
        }
    }
    out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    out.truncate(limit);
    out.into_iter().map(|(_, _, v)| v).collect()
}

// ---------------------------------------------------------------------------
// Folder tags, annotation, and item bundling
// ---------------------------------------------------------------------------

fn folder_item_ids(conn: &Connection, artist_id: i64, folder: &str) -> Result<Vec<i64>> {
    let Some(artist_path): Option<String> = query_scalar_opt(
        conn,
        "SELECT path FROM artists WHERE id=?",
        params![artist_id],
    )?
    else {
        return Ok(vec![]);
    };
    let folder = folder.trim().trim_matches('/').replace('\\', "/");
    if folder.is_empty() {
        return query_vec_cached(
            conn,
            "SELECT id FROM items WHERE artist_id=? AND missing=0
             AND (media_type IN ('image','video','source','archive','text') OR is_archive=1)",
            params![artist_id],
            |r| r.get(0),
        );
    }
    if artist_path.starts_with('/') && !artist_path.contains('\\') {
        let base = artist_path.trim_end_matches('/');
        let prefix = format!("{base}/{folder}/");
        let upper = format!("{base}/{folder}0");
        return query_vec_cached(
            conn,
            "SELECT id FROM items WHERE artist_id=? AND missing=0
             AND (media_type IN ('image','video','source','archive','text') OR is_archive=1)
             AND file_path >= ? AND file_path < ?",
            params![artist_id, prefix, upper],
            |r| r.get(0),
        );
    }
    let base = artist_path.replace('\\', "/");
    let prefix = format!("{}/{folder}/", base.trim_end_matches('/'));
    query_vec_cached(
        conn,
        "SELECT id FROM items WHERE artist_id=? AND missing=0
         AND (media_type IN ('image','video','source','archive','text') OR is_archive=1)
         AND substr(replace(file_path,'\\','/'), 1, length(?)) = ? COLLATE BINARY",
        params![artist_id, prefix, prefix],
        |r| r.get(0),
    )
}

pub fn update_folder_tags_response(
    conn: &Connection,
    artist_id: i64,
    folder: &str,
    tag_ids: &[i64],
    mode: &str,
) -> Result<Value> {
    let item_ids = folder_item_ids(conn, artist_id, folder)?;
    if item_ids.is_empty() {
        return Ok(json!({"updated": 0, "item_ids": [], "changed_item_ids": []}));
    }
    let mut result = update_item_tags_response(conn, artist_id, &item_ids, tag_ids, mode)?;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("item_ids".into(), json!(item_ids));
    }
    Ok(result)
}

pub fn update_folder_tags_by_name_response(
    conn: &Connection,
    artist_id: i64,
    folder: &str,
    tag_names: &[String],
    mode: &str,
) -> Result<Value> {
    let item_ids = folder_item_ids(conn, artist_id, folder)?;
    if item_ids.is_empty() {
        return Ok(json!({
            "updated": 0, "artists": 0, "tags": 0, "propagated": 0,
            "tag_names": tag_names, "item_ids": [], "changed_item_ids": []
        }));
    }
    let mut result = update_item_tags_by_name_response(conn, &item_ids, tag_names, mode)?;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("item_ids".into(), json!(item_ids));
        obj.insert("tag_names".into(), json!(tag_names));
    }
    Ok(result)
}

#[derive(Debug, serde::Deserialize)]
pub struct FolderAnnotatePayload {
    pub artist_id: i64,
    pub folder: String,
    #[serde(default)]
    pub tag_names: Vec<String>,
    #[serde(default)]
    pub tag_ids: Vec<i64>,
    #[serde(default = "default_mode_add")]
    pub mode: String,
    pub manual_date: Option<String>,
    pub keep_together: Option<bool>,
}

fn default_mode_add() -> String {
    "add".into()
}

pub fn annotate_folder_response(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    payload: FolderAnnotatePayload,
) -> Result<Value> {
    let artist_id = payload.artist_id;
    let folder = payload.folder.trim().trim_matches('/').replace('\\', "/");
    if artist_id <= 0 {
        return Err(anyhow!("artist_id must be positive"));
    }
    if folder.is_empty() {
        return Err(anyhow!("folder must not be empty"));
    }
    let item_ids = folder_item_ids(conn, artist_id, &folder)?;
    if item_ids.is_empty() {
        return Err(anyhow!("folder has no items or does not exist"));
    }

    if !payload.tag_names.is_empty() {
        update_item_tags_by_name_response(conn, &item_ids, &payload.tag_names, &payload.mode)?;
    } else if !payload.tag_ids.is_empty() {
        update_item_tags_response(conn, artist_id, &item_ids, &payload.tag_ids, &payload.mode)?;
    }

    if let Some(ref date_str) = payload.manual_date {
        let trimmed = date_str.trim();
        let date_arg = (!trimmed.is_empty()).then_some(trimmed);
        crate::item_dates::update_item_dates_response(conn, artist_id, &item_ids, date_arg)?;
    }

    if let Some(keep) = payload.keep_together {
        crate::folder_archive::ensure_folder_schema(conn)?;
        let existing: Option<String> = query_scalar_opt(
            conn,
            "SELECT format_snapshot FROM folder_rename_plans WHERE artist_id=? AND source_folder=?",
            params![artist_id, folder],
        )?;
        let mut snapshot = existing
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        snapshot.insert("keep_together".into(), json!(keep));
        let snap_str = serde_json::to_string(&snapshot)?;
        let ts = now();
        let n = conn.execute(
            "UPDATE folder_rename_plans
             SET format_snapshot=?, plan_kind=CASE WHEN ?=1 THEN 'rename_folder' ELSE plan_kind END,
                 updated_at=?
             WHERE artist_id=? AND source_folder=? AND status NOT IN ('confirmed', 'executed')",
            params![snap_str, i32::from(keep), ts, artist_id, folder],
        )?;
        if n == 0 {
            let _ = conn.execute(
                "INSERT INTO folder_rename_plans
                 (artist_id, source_folder, original_folder_name, original_title, format_snapshot, plan_kind, updated_at)
                 VALUES (?, ?, ?, ?, ?, 'rename_folder', ?)
                 ON CONFLICT(artist_id, source_folder) DO UPDATE SET
                     format_snapshot=excluded.format_snapshot, updated_at=excluded.updated_at
                 WHERE folder_rename_plans.status NOT IN ('confirmed', 'executed')",
                params![artist_id, folder, folder, folder, snap_str, ts],
            );
        }
    }

    crate::folder_archive::auto_discover_artist_folder_plans(conn, artist_id)?;
    crate::folder_archive::recompute_artist_plan_targets(conn, roots, artist_id)?;

    let plan = conn
        .query_row(
            "SELECT id, artist_id, source_folder, target_folder, status, parsed_date,
                    selected_tag_ids, plan_kind, file_count, format_snapshot
             FROM folder_rename_plans WHERE artist_id=? AND source_folder=?",
            params![artist_id, folder],
            |r| {
                Ok(json!({
                    "id": r.get::<_, i64>(0)?,
                    "artist_id": r.get::<_, i64>(1)?,
                    "source_folder": r.get::<_, String>(2)?,
                    "target_folder": r.get::<_, String>(3)?,
                    "status": r.get::<_, String>(4)?,
                    "parsed_date": r.get::<_, String>(5)?,
                    "selected_tag_ids": serde_json::from_str::<Value>(&r.get::<_, String>(6)?).unwrap_or(json!([])),
                    "plan_kind": r.get::<_, String>(7)?,
                    "file_count": r.get::<_, i64>(8)?,
                    "format_snapshot": serde_json::from_str::<Value>(&r.get::<_, String>(9)?).unwrap_or(json!({})),
                }))
            },
        )
        .optional()?;

    Ok(json!({
        "ok": true,
        "artist_id": artist_id,
        "folder": folder,
        "updated_items": item_ids.len(),
        "plan": plan,
    }))
}

#[derive(Debug, serde::Deserialize)]
pub struct BundleItemsPayload {
    pub artist_id: i64,
    pub item_ids: Vec<i64>,
    pub target_folder: String,
}

fn rollback_bundle_moves(moves: &[(PathBuf, PathBuf)]) {
    for (source, dest) in moves.iter().rev() {
        if dest != source {
            if let Err(err) = crate::media_serve::move_file_exact_no_overwrite(dest, source) {
                log_warn!(
                    "bundle rollback: cannot restore {}: {err}",
                    source.display()
                );
            }
        }
    }
}

fn move_bundle_file_no_overwrite(
    src: &Path,
    dest: &Path,
    roots: Option<&MediaRoots>,
) -> io::Result<()> {
    match roots.filter(|r| !r.roots.is_empty()) {
        Some(r) => crate::media_serve::move_file_to_authorized_path_no_overwrite(src, dest, r),
        None => crate::media_serve::move_file_exact_no_overwrite(src, dest),
    }
}

fn remove_created_bundle_dirs(created: &[PathBuf]) {
    for path in created.iter().rev() {
        if let Err(err) = std::fs::remove_dir(path) {
            if err.kind() != io::ErrorKind::NotFound {
                log_warn!(
                    "bundle: cannot remove newly created directory {}: {err}",
                    path.display()
                );
            }
        }
    }
}

fn prepare_bundle_target_dir(artist_root: &Path, target_folder: &str) -> Result<PathBuf> {
    let canonical_root = crate::fs_util::safe_canonicalize(artist_root)
        .map_err(|err| anyhow!("cannot resolve artist directory: {err}"))?;
    let mut current = artist_root.to_path_buf();
    let mut created = Vec::new();
    let step = (|| -> Result<PathBuf> {
        for component in Path::new(target_folder).components() {
            let std::path::Component::Normal(name) = component else {
                return Err(anyhow!("invalid target_folder path"));
            };
            current.push(name);
            match std::fs::symlink_metadata(&current) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(anyhow!("target folder contains a symlink"));
                }
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    std::fs::create_dir(&current)?;
                    created.push(current.clone());
                }
                Err(err) => return Err(err.into()),
            }
            let canonical = crate::fs_util::safe_canonicalize(&current)?;
            if !canonical.starts_with(&canonical_root) || !canonical.is_dir() {
                return Err(anyhow!("target folder must be within artist directory"));
            }
        }
        Ok(current)
    })();
    if step.is_err() {
        remove_created_bundle_dirs(&created);
    }
    step
}

pub fn bundle_items_response(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    payload: BundleItemsPayload,
) -> Result<Value> {
    let artist_id = payload.artist_id;
    if artist_id <= 0 {
        return Err(anyhow!("artist_id must be positive"));
    }
    if payload.item_ids.is_empty() {
        return Err(anyhow!("item_ids must not be empty"));
    }
    if payload.item_ids.len() as i64 > crate::MAX_BATCH_ITEM_LIMIT {
        return Err(anyhow!("too many item_ids"));
    }
    if payload.item_ids.iter().any(|id| *id <= 0) {
        return Err(anyhow!("item_ids must be positive"));
    }
    let mut sorted_ids = payload.item_ids.clone();
    sorted_ids.sort_unstable();
    sorted_ids.dedup();
    if sorted_ids.len() != payload.item_ids.len() {
        return Err(anyhow!("item_ids must not contain duplicates"));
    }
    let trimmed = payload.target_folder.trim();
    let target_folder = crate::folder_archive::validate_relative_folder(trimmed)
        .map_err(|_| anyhow!("invalid target_folder path"))?;
    if target_folder != trimmed.replace('\\', "/").trim_matches('/') {
        return Err(anyhow!("invalid target_folder path"));
    }

    let artist_path: String = conn
        .query_row(
            "SELECT path FROM artists WHERE id=?",
            params![artist_id],
            |r| r.get(0),
        )
        .map_err(|_| anyhow!("artist not found"))?;
    let map_path = |p: &str| {
        roots
            .and_then(|r| r.map_to_real(p).ok())
            .unwrap_or_else(|| PathBuf::from(p))
    };
    let artist_real_root = map_path(&artist_path);
    let target_dir = prepare_bundle_target_dir(&artist_real_root, &target_folder)?;

    let mut moved_count = 0usize;
    let mut skipped = Vec::new();
    let mut applied: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut planned_updates: Vec<(i64, String, String)> =
        Vec::with_capacity(payload.item_ids.len());
    let mut real_group_moves: Vec<(String, String)> = Vec::with_capacity(payload.item_ids.len());
    let mut logical_group_moves: Vec<(String, String)> = Vec::with_capacity(payload.item_ids.len());
    let mut affected_folders: HashSet<String> = HashSet::new();
    let leaf_folder_name = target_folder
        .rsplit('/')
        .next()
        .unwrap_or(&target_folder)
        .to_string();

    let outcome = (|| -> Result<()> {
        let mut select_stmt = conn.prepare_cached(
            "SELECT file_path, file_name, COALESCE(folder_name, '')
             FROM items WHERE id=?1 AND artist_id=?2 AND missing=0",
        )?;
        for item_id in &payload.item_ids {
            let Some((file_path, file_name, old_folder_name)): Option<(String, String, String)> =
                select_stmt
                    .query_row(params![item_id, artist_id], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })
                    .optional()?
            else {
                continue;
            };
            if file_name.is_empty()
                || matches!(file_name.as_str(), "." | "..")
                || file_name.contains(['/', '\\'])
            {
                log_warn!("bundle: skipping item {item_id}: unsafe file_name {file_name:?}");
                skipped.push(json!({"item_id": item_id, "reason": "unsafe_file_name"}));
                continue;
            }
            let src_real = map_path(&file_path);
            if !src_real.is_file() {
                skipped.push(json!({"item_id": item_id, "reason": "source_missing"}));
                continue;
            }
            let direct = target_dir.join(&file_name);
            let (dest_file, final_file_name) = if direct == src_real {
                (direct, file_name.clone())
            } else {
                let stem = Path::new(&file_name)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("file");
                let ext = Path::new(&file_name)
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|e| format!(".{e}"))
                    .unwrap_or_default();
                let mut moved_pair = None;
                for idx in 0..1000usize {
                    let cand_name = if idx == 0 {
                        file_name.clone()
                    } else {
                        format!("{stem} ({idx}){ext}")
                    };
                    let cand = target_dir.join(&cand_name);
                    match move_bundle_file_no_overwrite(&src_real, &cand, roots) {
                        Ok(()) => {
                            applied.push((src_real.clone(), cand.clone()));
                            moved_pair = Some((cand, cand_name));
                            break;
                        }
                        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                        Err(err) => {
                            return Err(anyhow!("bundle move failed for item {item_id}: {err}"));
                        }
                    }
                }
                match moved_pair {
                    Some(pair) => pair,
                    None => {
                        skipped
                            .push(json!({"item_id": item_id, "reason": "target_name_exhausted"}));
                        continue;
                    }
                }
            };
            let new_file_path = format!(
                "{}/{target_folder}/{final_file_name}",
                artist_path.trim_end_matches(['/', '\\'])
            );
            if let Some(old_folder) = crate::folder_archive::source_folder_for_item(
                &artist_path,
                &file_path,
                &old_folder_name,
            ) {
                if !old_folder.is_empty() {
                    affected_folders.insert(old_folder);
                }
            }
            affected_folders.insert(target_folder.clone());
            if dest_file != src_real {
                real_group_moves.push((
                    src_real.to_string_lossy().to_string(),
                    dest_file.to_string_lossy().to_string(),
                ));
                logical_group_moves.push((file_path, new_file_path.clone()));
            }
            planned_updates.push((*item_id, new_file_path, final_file_name));
        }
        drop(select_stmt);

        if !planned_updates.is_empty() {
            let tx = crate::db::begin_immediate_tx(conn)?;
            {
                let mut stmt = tx.prepare_cached(
                    "UPDATE items SET file_path=?1, file_name=?2, folder_name=?3
                     WHERE id=?4 AND artist_id=?5",
                )?;
                for (item_id, new_path, final_name) in &planned_updates {
                    stmt.execute(params![
                        new_path,
                        final_name,
                        &leaf_folder_name,
                        item_id,
                        artist_id
                    ])?;
                    moved_count += 1;
                }
            }
            if !real_group_moves.is_empty() {
                let artist_real_str = artist_real_root.to_string_lossy().to_string();
                crate::pawchive_groups::relocate_groups_in_tx(
                    &tx,
                    &artist_real_str,
                    &real_group_moves,
                    "item_bundle",
                )?;
                if artist_path.replace('\\', "/").trim_end_matches('/')
                    != artist_real_str.replace('\\', "/").trim_end_matches('/')
                {
                    crate::pawchive_groups::relocate_groups_in_tx(
                        &tx,
                        &artist_path,
                        &logical_group_moves,
                        "item_bundle",
                    )?;
                }
            }
            if table_exists(&tx, "folder_rename_plans")? && !affected_folders.is_empty() {
                let folders: Vec<String> = affected_folders.into_iter().collect();
                for chunk in folders.chunks(500) {
                    crate::folder_archive::invalidate_plans_after_item_date_change(
                        &tx, artist_id, chunk,
                    )?;
                }
            }
            tx.commit()?;
        }
        Ok(())
    })();
    if let Err(err) = outcome {
        rollback_bundle_moves(&applied);
        return Err(err);
    }
    if moved_count > 0 {
        crate::artists::invalidate_artists_cache();
        crate::db::bump_db_write_generation();
    }
    crate::folder_archive::auto_discover_artist_folder_plans(conn, artist_id)?;
    crate::folder_archive::recompute_artist_plan_targets(conn, roots, artist_id)?;
    Ok(json!({
        "ok": true,
        "artist_id": artist_id,
        "target_folder": target_folder,
        "moved_count": moved_count,
        "skipped": skipped,
    }))
}

// ---------------------------------------------------------------------------
// Folder rename plan confirm / unconfirm / auto run
// ---------------------------------------------------------------------------

pub fn reconfirm_plan(conn: &Connection, roots: &MediaRoots, plan_id: i64) -> Result<Value> {
    let check = crate::folder_archive::check_plan_paths(conn, roots, plan_id)?;
    if let Some(reason) = check.reason {
        let perm = check
            .permission_path
            .as_deref()
            .map(|p| format!(": {p}"))
            .unwrap_or_default();
        return Err(anyhow!(
            "plan is not physically ready for reconfirmation: {}{perm}",
            crate::folder_archive::archive_failure_message(&reason),
        ));
    }
    let ts = now();
    let n = conn.execute(
        "UPDATE folder_rename_plans
         SET status='confirmed', confirmed_at=?, confirmation_source='manual', updated_at=?
         WHERE id=? AND status IN ('ready','needs_tags','manual_review','confirmed','draft')",
        params![ts, ts, plan_id],
    )?;
    if n == 0 {
        return Err(anyhow!("plan not found or not confirmable"));
    }
    Ok(json!({"ok": true, "id": plan_id, "status": "confirmed"}))
}

pub fn unconfirm_plan(conn: &Connection, plan_id: i64) -> Result<Value> {
    let n = conn.execute(
        "UPDATE folder_rename_plans
         SET status='ready', confirmed_at=NULL, confirmation_source='', updated_at=?
         WHERE id=? AND status='confirmed'",
        params![now(), plan_id],
    )?;
    if n == 0 {
        return Err(anyhow!("plan not found or not confirmed"));
    }
    Ok(json!({"ok": true, "id": plan_id, "status": "ready"}))
}

pub fn confirm_all_artist_plans(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
) -> Result<Value> {
    crate::folder_archive::ensure_folder_schema(conn)?;
    let plan_ids: Vec<i64> = query_vec(
        conn,
        "SELECT id FROM folder_rename_plans
         WHERE artist_id=? AND status IN ('ready', 'needs_tags', 'manual_review', 'draft')
           AND (target_folder != '' OR (plan_kind='split_by_tag' AND split_actions != '[]'))",
        params![artist_id],
        |r| r.get(0),
    )?;
    let mut ready_ids = Vec::with_capacity(plan_ids.len());
    let mut failed = 0i64;
    for plan_id in plan_ids {
        match crate::folder_archive::check_plan_paths(conn, roots, plan_id) {
            Ok(check) if check.reason.is_none() => ready_ids.push(plan_id),
            _ => failed += 1,
        }
    }
    let mut confirmed = 0i64;
    if !ready_ids.is_empty() {
        let ts = now();
        let tx = crate::db::begin_immediate_tx(conn)?;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE folder_rename_plans
                 SET status='confirmed', confirmed_at=?, confirmation_source='manual', updated_at=?
                 WHERE id=? AND status IN ('ready','needs_tags','manual_review','confirmed','draft')",
            )?;
            for plan_id in ready_ids {
                if stmt.execute(params![ts, ts, plan_id])? > 0 {
                    confirmed += 1;
                } else {
                    failed += 1;
                }
            }
        }
        tx.commit()?;
    }
    Ok(json!({ "ok": true, "artist_id": artist_id, "confirmed": confirmed, "failed": failed }))
}

pub fn folder_rename_auto_run(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
) -> Result<Value> {
    let auto_named =
        crate::folder_archive::auto_name_artist_draft_plans(conn, roots, &[artist_id])?;
    let ts = now();
    let confirmed = conn.execute(
        "UPDATE folder_rename_plans
         SET status='confirmed', confirmed_at=?, confirmation_source='auto', updated_at=?
         WHERE artist_id=? AND status='ready'
           AND (target_folder != '' OR (plan_kind='split_by_tag' AND split_actions != '[]'))",
        params![ts, ts, artist_id],
    )?;
    Ok(json!({
        "ok": true,
        "status": "confirmed",
        "scope": "manual_artist",
        "artist_id": artist_id,
        "auto_named": auto_named,
        "auto_confirmed": confirmed,
        "message": "confirm_current_artist_plans",
    }))
}

pub fn unconfirm_all_artist_plans(conn: &Connection, artist_id: i64) -> Result<Value> {
    crate::folder_archive::ensure_folder_schema(conn)?;
    let updated = conn.execute(
        "UPDATE folder_rename_plans
         SET status='ready', confirmed_at=NULL, confirmation_source='', updated_at=?
         WHERE artist_id=? AND status='confirmed'",
        params![now(), artist_id],
    )?;
    Ok(json!({ "ok": true, "artist_id": artist_id, "unconfirmed": updated }))
}

pub fn merge_move_candidate_group_with_roots(
    conn: &Connection,
    roots: &MediaRoots,
    old_artist_id: i64,
    new_artist_id: i64,
) -> Result<Value> {
    if old_artist_id == new_artist_id {
        return Ok(json!({
            "action": "group_applied",
            "item_artist_id": old_artist_id,
            "candidate_artist_id": new_artist_id,
            "applied": 0, "stale": 0, "skipped": 0, "resolved_existing": 0,
            "applied_candidates": [], "skipped_candidates": [],
        }));
    }
    let moves = query_vec(
        conn,
        "SELECT mc.id, mc.scan_candidate_id FROM move_candidates mc
         JOIN items i ON i.id = mc.item_id
         WHERE mc.status='pending' AND mc.reason='manual_needed'
           AND i.artist_id=? AND mc.artist_id=?",
        params![old_artist_id, new_artist_id],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?)),
    )?;
    let mut applied = Vec::new();
    let mut skipped = Vec::new();
    let mut handled_sc = HashSet::new();
    let mut stale = 0i64;
    for (id, sc_id) in moves {
        if let Some(sc_id) = sc_id {
            if !handled_sc.insert(sc_id) {
                continue;
            }
        }
        match apply_move_candidate_group_item_response_with_roots(
            conn,
            roots,
            id,
            old_artist_id,
            new_artist_id,
        ) {
            Ok(v) if v.get("action").and_then(Value::as_str) == Some("moved") => {
                applied.push(json!({"id": id, "item_id": v.get("item_id")}));
            }
            Ok(v) => {
                let reason = v
                    .get("reason")
                    .or_else(|| v.get("action"))
                    .cloned()
                    .unwrap_or_else(|| json!("not_moved"));
                if reason == json!("candidate_stale") {
                    stale += 1;
                }
                skipped.push(json!({"id": id, "reason": reason}));
            }
            Err(e) => {
                let msg = e.to_string();
                if msg == "candidate_stale" {
                    stale += 1;
                }
                skipped.push(json!({"id": id, "reason": msg}));
            }
        }
    }
    Ok(json!({
        "action": "group_applied",
        "item_artist_id": old_artist_id,
        "candidate_artist_id": new_artist_id,
        "applied": applied.len(),
        "stale": stale,
        "skipped": skipped.len(),
        "resolved_existing": 0,
        "applied_candidates": applied,
        "skipped_candidates": skipped,
    }))
}

struct AutoResolveMoveRow {
    id: i64,
    item_artist_id: i64,
    candidate_artist_id: i64,
    reason: String,
    scan_candidate_id: Option<i64>,
    item_hash: String,
    candidate_hash: String,
    missing: i64,
    group_count: i64,
    target_count: i64,
    tag_count: i64,
    active_hash_duplicates: i64,
}

pub fn auto_resolve_move_candidates_with_roots(
    conn: &Connection,
    roots: &MediaRoots,
    limit: i64,
) -> Result<Value> {
    let limit = if limit > 0 {
        limit.min(crate::MAX_BATCH_ITEM_LIMIT)
    } else {
        crate::DEFAULT_BATCH_ITEM_LIMIT
    };
    let moves = query_vec_cached(
        conn,
        "WITH pending AS MATERIALIZED (
           SELECT mc.id AS id, i.artist_id AS item_artist_id, mc.artist_id AS candidate_artist_id,
                  mc.reason AS reason, mc.scan_candidate_id AS scan_candidate_id, mc.new_path AS new_path,
                  i.content_hash AS item_hash, COALESCE(sc.content_hash, '') AS candidate_hash,
                  i.missing AS i_missing,
                  CASE WHEN mc.scan_candidate_id IS NULL THEN 0
                       ELSE COUNT(*) OVER (PARTITION BY mc.scan_candidate_id) END AS group_count,
                  COUNT(*) OVER (PARTITION BY mc.new_path) AS target_count,
                  EXISTS(SELECT 1 FROM item_tags it WHERE it.item_id=i.id) AS tag_count,
                  EXISTS(
                    SELECT 1 FROM items dup
                     WHERE dup.missing=0 AND dup.id<>i.id
                       AND dup.hash_status='done'
                       AND dup.content_hash<>'' AND dup.content_hash=i.content_hash
                  ) AS active_hash_duplicates
             FROM move_candidates mc
             JOIN items i ON i.id=mc.item_id
             LEFT JOIN scan_candidates sc ON sc.id=mc.scan_candidate_id
             WHERE mc.status='pending'
         )
         SELECT id, item_artist_id, candidate_artist_id, reason, scan_candidate_id,
                item_hash, candidate_hash, i_missing, group_count, target_count,
                tag_count, active_hash_duplicates,
            (CASE
               WHEN item_artist_id <> candidate_artist_id AND reason = 'manual_needed' AND i_missing = 1
                    AND item_hash <> '' AND item_hash = candidate_hash
                    AND active_hash_duplicates = 0 AND group_count >= 2 THEN 1
               WHEN item_artist_id <> candidate_artist_id AND reason = 'manual_needed' AND i_missing = 1
                    AND item_hash <> '' AND item_hash = candidate_hash
                    AND active_hash_duplicates = 0 AND group_count = 1 AND target_count = 1 THEN 1
               WHEN reason = 'manual_needed' AND i_missing = 0 AND tag_count = 0
                    AND group_count = 1 AND target_count = 1
                    AND item_hash <> '' AND item_hash = candidate_hash THEN 1
               WHEN reason IN ('inode', 'category_rename')
                    AND group_count = 1 AND target_count = 1 AND i_missing = 1
                    AND active_hash_duplicates = 0
                    AND (item_hash = '' OR candidate_hash = '' OR item_hash = candidate_hash) THEN 1
               ELSE 0
             END) AS auto_eligible
         FROM pending
         ORDER BY auto_eligible DESC, id LIMIT ?",
        params![limit],
        |r| {
            Ok(AutoResolveMoveRow {
                id: r.get(0)?,
                item_artist_id: r.get(1)?,
                candidate_artist_id: r.get(2)?,
                reason: r.get(3)?,
                scan_candidate_id: r.get(4)?,
                item_hash: r.get(5)?,
                candidate_hash: r.get(6)?,
                missing: r.get(7)?,
                group_count: r.get(8)?,
                target_count: r.get(9)?,
                tag_count: r.get(10)?,
                active_hash_duplicates: r.get(11)?,
            })
        },
    )?;

    let (
        mut applied,
        mut added_as_new,
        mut skipped,
        mut left_for_manual,
        mut resolved_existing,
        mut stale,
    ) = (0i64, 0i64, 0i64, 0i64, 0i64, 0i64);
    let mut handled_sc = HashSet::new();
    for m in moves {
        let hashes_match = !m.item_hash.is_empty() && m.item_hash == m.candidate_hash;
        let hash_agrees = m.item_hash.is_empty()
            || m.candidate_hash.is_empty()
            || m.item_hash == m.candidate_hash;
        let single_edge = m.group_count == 1 && m.target_count == 1;
        let cross_manual_missing = m.item_artist_id != m.candidate_artist_id
            && m.reason == "manual_needed"
            && m.missing == 1
            && hashes_match
            && m.active_hash_duplicates == 0;
        if cross_manual_missing && m.group_count >= 2 {
            if let Some(sc_id) = m.scan_candidate_id {
                if !handled_sc.insert(sc_id) {
                    continue;
                }
            }
            match resolve_ambiguous_cluster_as_new_response(conn, roots, m.id) {
                Ok(v) if v.get("action").and_then(Value::as_str) == Some("new") => {
                    added_as_new += 1
                }
                _ => left_for_manual += 1,
            }
            continue;
        }
        let result = if cross_manual_missing && single_edge {
            if let Some(sc_id) = m.scan_candidate_id {
                if !handled_sc.insert(sc_id) {
                    continue;
                }
            }
            apply_move_candidate_group_item_response_with_roots(
                conn,
                roots,
                m.id,
                m.item_artist_id,
                m.candidate_artist_id,
            )
        } else if m.reason == "manual_needed"
            && m.missing == 0
            && m.tag_count == 0
            && single_edge
            && hashes_match
        {
            crate::scan_candidates_write::mark_move_candidate_new_response_with_roots(
                conn, roots, m.id,
            )
        } else if AUTO_APPLY_MOVE_REASONS.contains(&m.reason.as_str())
            && single_edge
            && m.missing == 1
            && m.active_hash_duplicates == 0
            && hash_agrees
        {
            apply_move_candidate_response_with_roots(conn, roots, m.id)
        } else {
            left_for_manual += 1;
            continue;
        };
        match result {
            Ok(v) => match v.get("action").and_then(Value::as_str) {
                Some("moved") => applied += 1,
                Some("new") => added_as_new += 1,
                Some("existing") => resolved_existing += 1,
                Some("no_match")
                    if v.get("reason").and_then(Value::as_str) == Some("candidate_stale") =>
                {
                    stale += 1
                }
                _ => skipped += 1,
            },
            Err(e) if e.to_string() == "candidate_stale" => stale += 1,
            _ => skipped += 1,
        }
    }
    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM move_candidates WHERE status='pending'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    Ok(json!({
        "action": "auto_processed",
        "resolved_existing": resolved_existing,
        "applied": applied,
        "added_as_new": added_as_new,
        "stale": stale,
        "skipped": skipped,
        "left_for_manual": left_for_manual,
        "remaining": remaining,
    }))
}

pub fn confirm_artist_suggestion(conn: &Connection, item_id: i64, artist_id: i64) -> Result<Value> {
    let artist_name: String = query_scalar_opt(
        conn,
        "SELECT name FROM artists WHERE id=?",
        params![artist_id],
    )?
    .unwrap_or_default();
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS artist_suggestions (
            item_id INTEGER NOT NULL, artist_id INTEGER NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending', reason TEXT NOT NULL DEFAULT '',
            fused_score REAL, confirmed_at REAL, PRIMARY KEY (item_id, artist_id)
        )",
        [],
    );
    conn.execute(
        "INSERT INTO artist_suggestions (item_id, artist_id, status, reason, confirmed_at)
         VALUES (?, ?, 'confirmed', 'manual', ?)
         ON CONFLICT(item_id, artist_id) DO UPDATE SET
           status='confirmed', reason='manual', confirmed_at=excluded.confirmed_at",
        params![item_id, artist_id, now()],
    )?;
    Ok(json!({
        "ok": true,
        "item_id": item_id,
        "artist_id": artist_id,
        "artist_name": artist_name,
        "status": "confirmed",
    }))
}

// ---------------------------------------------------------------------------
// Character reference image management, verification, and index refresh
// ---------------------------------------------------------------------------

pub fn character_references_dir() -> PathBuf {
    data_dir_path().join("character-references")
}

pub fn reference_image_extension_for_bytes(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("png")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else if bytes.starts_with(b"BM") {
        Some("bmp")
    } else {
        None
    }
}

pub fn store_manual_reference_image(
    character_id: i64,
    extension: &str,
    bytes: &[u8],
) -> Result<PathBuf> {
    let dir = character_references_dir().join(character_id.to_string());
    std::fs::create_dir_all(&dir)?;
    let target = dir.join(format!("{}.{extension}", uuid::Uuid::new_v4().simple()));
    let staging = dir.join(format!(".{}.upload", uuid::Uuid::new_v4().simple()));
    std::fs::write(&staging, bytes)?;
    std::fs::rename(&staging, &target)?;
    Ok(target)
}

pub fn is_safe_character_reference_path(image_path: &Path) -> bool {
    if image_path.as_os_str().is_empty()
        || image_path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    let base = character_references_dir();
    match (
        crate::fs_util::safe_canonicalize(image_path),
        crate::fs_util::safe_canonicalize(&base),
    ) {
        (Ok(p), Ok(b)) => p.starts_with(&b),
        _ => image_path.starts_with(&base),
    }
}

pub fn remove_reference_image_file(image_path: &str) {
    if image_path.trim().is_empty() {
        return;
    }
    let path = Path::new(image_path);
    if !is_safe_character_reference_path(path) {
        log_warn!("character reference: refusing to delete outside upload dir: {image_path}");
        return;
    }
    let _ = std::fs::remove_file(path);
}

pub fn remove_character_reference_images(conn: &Connection, character_id: i64) -> Result<()> {
    for path in query_vec(
        conn,
        "SELECT image_path FROM character_references
         WHERE character_id=? AND image_path IS NOT NULL",
        params![character_id],
        |r| r.get::<_, String>(0),
    )? {
        remove_reference_image_file(&path);
    }
    let _ = std::fs::remove_dir(character_references_dir().join(character_id.to_string()));
    Ok(())
}

fn insert_character_reference_row(
    conn: &Connection,
    character_id: i64,
    embedding: &[f32],
    source_type: &str,
    item_id: Option<i64>,
    image_path: Option<&str>,
    candidate_mode: bool,
) -> Result<i64> {
    let blob = crate::character_ccip::pack_embedding_blob(embedding)?;
    let (repo, variant, file) = crate::character_ccip::embedding_model_meta();
    let dim = crate::character_ccip::CCIP_EMBEDDING_DIM as i64;
    let ts = now();
    if candidate_mode {
        conn.execute(
            "INSERT INTO character_references
             (character_id, embedding, embedding_dim, source_type, item_id, created_at,
              embedding_model_repo_id, embedding_model_variant, embedding_model_file,
              embedding_updated_at, verified, prototype_role)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, 'candidate')",
            params![
                character_id,
                blob,
                dim,
                source_type,
                item_id,
                ts,
                repo,
                variant,
                file,
                ts
            ],
        )?;
    } else if let Some(path) = image_path {
        conn.execute(
            "INSERT INTO character_references
             (character_id, embedding, embedding_dim, source_type, item_id, created_at,
              embedding_model_repo_id, embedding_model_variant, embedding_model_file,
              embedding_updated_at, image_path)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                character_id,
                blob,
                dim,
                source_type,
                item_id,
                ts,
                repo,
                variant,
                file,
                ts,
                path
            ],
        )?;
    } else {
        conn.execute(
            "INSERT INTO character_references
             (character_id, embedding, embedding_dim, source_type, item_id, created_at,
              embedding_model_repo_id, embedding_model_variant, embedding_model_file,
              embedding_updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                character_id,
                blob,
                dim,
                source_type,
                item_id,
                ts,
                repo,
                variant,
                file,
                ts
            ],
        )?;
    }
    Ok(conn.last_insert_rowid())
}

pub fn insert_manual_reference(
    conn: &Connection,
    character_id: i64,
    image_path: &Path,
    embedding: &[f32],
) -> Result<i64> {
    let path = image_path.to_string_lossy();
    insert_character_reference_row(
        conn,
        character_id,
        embedding,
        "manual",
        None,
        Some(&path),
        false,
    )
}

pub(crate) fn insert_tag_single_reference(
    conn: &Connection,
    character_id: i64,
    item_id: i64,
    embedding: &[f32],
) -> Result<()> {
    insert_character_reference_row(
        conn,
        character_id,
        embedding,
        "tag_single",
        Some(item_id),
        None,
        false,
    )?;
    Ok(())
}

pub fn embed_manual_reference_image(image_path: &Path) -> Result<Vec<f32>> {
    if fake_import_embedding_enabled() {
        return Ok(fake_embedding_for_item(1));
    }
    crate::character_ccip::embed_image_path(image_path)
}

pub fn manual_reference_embedding_blocker() -> Option<&'static str> {
    if fake_import_embedding_enabled() {
        return None;
    }
    match crate::character_ccip::session_status()
        .get("reason")
        .and_then(Value::as_str)
    {
        Some("disabled") => Some("识别功能已关闭"),
        Some("ccip_model_not_found") => Some("识别模型未就绪，请先在「模型与推理」中准备"),
        Some("session_load_failed") => Some("识别模型加载失败，请先在「模型与推理」中重试准备"),
        _ => None,
    }
}

pub fn delete_character_reference(
    conn: &Connection,
    character_id: i64,
    reference_id: i64,
) -> Result<Value> {
    let deleted_row: Option<(i64, Option<String>)> = conn
        .query_row(
            "DELETE FROM character_references WHERE id=? AND character_id=?
             RETURNING id, image_path",
            params![reference_id, character_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((_, Some(path))) = deleted_row.as_ref() {
        remove_reference_image_file(path);
    }
    let deleted = i64::from(deleted_row.is_some());
    Ok(json!({
        "ok": deleted > 0,
        "character_id": character_id,
        "reference_id": reference_id,
        "deleted": deleted,
    }))
}

pub fn verify_character_reference(
    conn: &Connection,
    character_id: i64,
    reference_id: i64,
) -> Result<Value> {
    let exists: Option<i64> = query_scalar_opt(
        conn,
        "SELECT COALESCE(verified, 1) FROM character_references WHERE id=? AND character_id=?",
        params![reference_id, character_id],
    )?;
    if exists.is_none() {
        return Ok(json!({
            "ok": false, "character_id": character_id, "reference_id": reference_id, "verified": 0,
        }));
    }
    let updated = conn.execute(
        "UPDATE character_references SET verified = 1
         WHERE id=? AND character_id=? AND COALESCE(verified, 1) = 0",
        params![reference_id, character_id],
    )? as i64;
    Ok(json!({
        "ok": true, "character_id": character_id, "reference_id": reference_id, "verified": updated,
    }))
}

pub fn verify_all_character_references(conn: &Connection, character_id: i64) -> Result<Value> {
    let exists: Option<i64> = query_scalar_opt(
        conn,
        "SELECT id FROM characters WHERE id=?",
        params![character_id],
    )?;
    if exists.is_none() {
        return Ok(json!({ "ok": false, "character_id": character_id, "verified": 0 }));
    }
    let updated = conn.execute(
        "UPDATE character_references SET verified = 1
         WHERE character_id=? AND COALESCE(verified, 1) = 0",
        params![character_id],
    )? as i64;
    Ok(json!({ "ok": true, "character_id": character_id, "verified": updated }))
}

struct EmbeddingCache {
    enabled: bool,
    cached: HashMap<String, Vec<f32>>,
    newly_embedded: Vec<(String, Vec<f32>)>,
}

impl EmbeddingCache {
    fn load<'a>(conn: &Connection, hashes: impl Iterator<Item = &'a str>) -> Self {
        let enabled = !fake_import_embedding_enabled();
        let cached = if enabled {
            let keys: Vec<&str> = hashes.filter(|h| !h.is_empty()).collect();
            crate::character_ccip::load_cached_item_embeddings_batch(conn, &keys)
        } else {
            HashMap::new()
        };
        Self {
            enabled,
            cached,
            newly_embedded: Vec::new(),
        }
    }

    fn embed(
        &mut self,
        roots: &MediaRoots,
        item_id: i64,
        file_path: &str,
        media_type: &str,
        content_hash: &str,
    ) -> Result<Vec<f32>> {
        if self.enabled && !content_hash.is_empty() {
            if let Some(vec) = self.cached.get(content_hash) {
                return Ok(vec.clone());
            }
            let vec = embed_for_import_with_roots(roots, item_id, file_path, media_type)?;
            self.cached.insert(content_hash.to_string(), vec.clone());
            self.newly_embedded
                .push((content_hash.to_string(), vec.clone()));
            Ok(vec)
        } else {
            embed_for_import_with_roots(roots, item_id, file_path, media_type)
        }
    }

    fn flush(&self, conn: &Connection) {
        if !self.newly_embedded.is_empty() {
            let pairs: Vec<(&str, &[f32])> = self
                .newly_embedded
                .iter()
                .map(|(h, v)| (h.as_str(), v.as_slice()))
                .collect();
            crate::character_ccip::store_cached_item_embeddings_batch(conn, &pairs);
        }
    }
}

pub fn discover_character_reference_candidates(
    conn: &Connection,
    roots: &MediaRoots,
    character_id: i64,
    limit: i64,
) -> Result<Value> {
    let Some(char_name): Option<String> = query_scalar_opt(
        conn,
        "SELECT name FROM characters WHERE id=?",
        params![character_id],
    )?
    else {
        return Ok(json!({
            "ok": false, "character_id": character_id, "added": 0, "error": "character not found",
        }));
    };
    let limit = limit.clamp(1, 24) as usize;
    let tagged_candidates = query_vec(
        conn,
        "SELECT i.id, i.file_path, COALESCE(i.media_type, 'image') AS media_type,
                (SELECT COUNT(*) FROM item_tags it2 WHERE it2.item_id = i.id) AS tag_count
         FROM items i
         JOIN item_tags it ON it.item_id = i.id
         JOIN tags t ON t.id = it.tag_id
         WHERE i.missing = 0 AND COALESCE(i.is_archive, 0) = 0
           AND (i.media_type = 'image' OR i.media_type IS NULL OR i.media_type = '')
           AND t.name = ?
           AND NOT EXISTS (SELECT 1 FROM character_references cr WHERE cr.item_id = i.id)
         ORDER BY tag_count ASC, i.id DESC LIMIT ?",
        params![char_name, (limit * 2) as i64],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        },
    )?;

    let mut added = 0i64;
    let mut scanned = 0i64;
    for (item_id, file_path, media_type) in tagged_candidates {
        if added as usize >= limit {
            break;
        }
        scanned += 1;
        let Ok(embedding) = embed_for_import_with_roots(roots, item_id, &file_path, &media_type)
        else {
            continue;
        };
        if insert_character_reference_row(
            conn,
            character_id,
            &embedding,
            "cluster_verified",
            Some(item_id),
            None,
            true,
        )
        .is_ok()
        {
            added += 1;
        }
    }

    if (added as usize) < limit {
        let existing_refs =
            crate::character_cleanup::load_character_refs(conn, character_id).unwrap_or_default();
        let verified_vecs: Vec<(&[f32], f32)> = existing_refs
            .iter()
            .map(|r| r.vector.as_slice())
            .filter(|v| v.len() == crate::character_ccip::CCIP_EMBEDDING_DIM)
            .filter_map(|v| {
                let norm = crate::character_clusters::dot(v, v).sqrt();
                (norm > 1e-8).then_some((v, norm))
            })
            .collect();
        if !verified_vecs.is_empty() {
            let untagged_rows = query_vec_cached(
                conn,
                "SELECT i.id, i.file_path, COALESCE(i.media_type, 'image'),
                        COALESCE(i.content_hash, '')
                 FROM items i
                 WHERE i.missing = 0 AND i.is_archive = 0
                   AND (i.media_type = 'image' OR i.media_type IS NULL OR i.media_type = '')
                   AND NOT EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id = i.id)
                   AND NOT EXISTS (SELECT 1 FROM character_references cr WHERE cr.item_id = i.id)
                   AND (
                       i.artist_id IN (SELECT DISTINCT t.artist_id FROM tags t WHERE t.name = ?)
                       OR NOT EXISTS (SELECT 1 FROM tags t WHERE t.name = ?)
                   )
                 ORDER BY i.id DESC LIMIT 40",
                params![char_name, char_name],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )?;
            let mut cache = EmbeddingCache::load(conn, untagged_rows.iter().map(|r| r.3.as_str()));
            for (item_id, file_path, media_type, content_hash) in untagged_rows {
                if added as usize >= limit {
                    break;
                }
                scanned += 1;
                let Ok(embedding) =
                    cache.embed(roots, item_id, &file_path, &media_type, &content_hash)
                else {
                    continue;
                };
                let norm_a = crate::character_clusters::dot(&embedding, &embedding).sqrt();
                if norm_a <= 1e-8 {
                    continue;
                }
                let best_sim = verified_vecs
                    .iter()
                    .map(|&(v, norm_b)| {
                        crate::character_clusters::dot(&embedding, v) / (norm_a * norm_b)
                    })
                    .fold(f32::NEG_INFINITY, f32::max);
                if best_sim >= 0.68
                    && insert_character_reference_row(
                        conn,
                        character_id,
                        &embedding,
                        "cluster_verified",
                        Some(item_id),
                        None,
                        true,
                    )
                    .is_ok()
                {
                    added += 1;
                }
            }
            cache.flush(conn);
        }
    }

    Ok(json!({
        "ok": true,
        "character_id": character_id,
        "character_name": char_name,
        "scanned": scanned,
        "added": added,
    }))
}

pub fn rebuild_character_index(conn: &Connection) -> Result<Value> {
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM character_references", [], |r| {
            r.get(0)
        })
        .unwrap_or(0);
    Ok(json!({
        "ok": true,
        "status": "metadata_only",
        "reference_count": count,
        "rebuilt": 0,
        "message": "reference_inventory_refreshed_no_embedding_rebuild",
    }))
}

// ---------------------------------------------------------------------------
// Character tag-import jobs and optional idle background import worker
// ---------------------------------------------------------------------------

fn import_max_refs_per_character() -> i64 {
    env_i64("CHARACTER_IMPORT_MAX_REFERENCES_PER_CHARACTER", 0)
}

fn import_limit_per_tag_default() -> i64 {
    env_i64("CHARACTER_IMPORT_LIMIT_PER_TAG", 0)
}

fn import_job_candidate_limit() -> i64 {
    env_i64("CHARACTER_IMPORT_JOB_CANDIDATE_LIMIT", 2000).clamp(50, 20_000)
}

fn character_recognition_enabled() -> bool {
    env_bool("CHARACTER_RECOGNITION_ENABLED", true)
}

fn character_import_idle_enabled() -> bool {
    env_bool("CHARACTER_IMPORT_IDLE_ENABLED", false)
}

#[derive(Clone)]
struct ImportJob {
    value: Value,
}

fn import_job_slot() -> &'static Mutex<Option<ImportJob>> {
    static SLOT: OnceLock<Mutex<Option<ImportJob>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn cancelled_import_job_ids() -> &'static Mutex<HashSet<String>> {
    static SLOT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(HashSet::new()))
}

fn fail_job_obj(obj: &mut Map<String, Value>, reason: &str) {
    obj.insert("status".into(), json!("failed"));
    obj.insert("failed".into(), json!(1));
    obj.insert("failures".into(), json!([{ "error": reason }]));
    obj.insert("first_failure_reason".into(), json!(reason));
    obj.insert("finished_at".into(), json!(now()));
    obj.insert("busy".into(), json!(false));
    obj.insert("ok".into(), json!(false));
}

struct ImportJobRunGuard<'a> {
    conn: &'a Connection,
    job_id: String,
    changed: bool,
}

impl Drop for ImportJobRunGuard<'_> {
    fn drop(&mut self) {
        {
            let mut g = cancelled_import_job_ids()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            g.remove(&self.job_id);
        }
        {
            let mut g = import_job_slot().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(obj) = g
                .as_mut()
                .filter(|j| j.value.get("job_id").and_then(Value::as_str) == Some(&self.job_id))
                .and_then(|j| j.value.as_object_mut())
            {
                if matches!(
                    obj.get("status").and_then(Value::as_str),
                    Some("pending" | "running")
                ) {
                    fail_job_obj(obj, "character import failed before completion");
                }
            }
        }
        if self.changed {
            let _ = rebuild_character_index(self.conn);
        }
    }
}

fn idle_import_job() -> Value {
    json!({
        "job_id": "", "status": "idle", "scope": "",
        "total": 0, "processed": 0, "added": 0, "added_references": 0,
        "skipped_existing": 0, "skipped_low_similarity": 0, "skipped_duplicate": 0,
        "skipped_max_references": 0, "failed": 0, "current_tag": "",
        "failures": [], "first_failure_reason": "", "characters": {},
        "references": [], "imported_character_ids": [],
        "created_at": null, "started_at": null, "finished_at": null,
        "cancel_requested": false, "busy": false,
    })
}

pub fn get_character_import_job() -> Value {
    let g = import_job_slot().lock().unwrap_or_else(|e| e.into_inner());
    g.as_ref()
        .map(|j| j.value.clone())
        .unwrap_or_else(idle_import_job)
}

fn import_job_status_is_active(job: Option<&ImportJob>) -> bool {
    matches!(
        job.and_then(|j| j.value.get("status"))
            .and_then(Value::as_str),
        Some("pending" | "running")
    )
}

fn import_job_busy() -> bool {
    import_job_status_is_active(
        import_job_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref(),
    )
}

fn claim_import_job_or_busy(job: Value) -> Option<Value> {
    let mut g = import_job_slot().lock().unwrap_or_else(|e| e.into_inner());
    if import_job_status_is_active(g.as_ref()) {
        let mut busy = g
            .as_ref()
            .map(|j| j.value.clone())
            .unwrap_or_else(|| json!({}));
        if let Some(obj) = busy.as_object_mut() {
            obj.insert("busy".into(), json!(true));
        }
        return Some(busy);
    }
    *g = Some(ImportJob { value: job });
    None
}

pub fn cancel_character_import_job(job_id: &str) -> Value {
    {
        cancelled_import_job_ids()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(job_id.to_string());
    }
    let mut g = import_job_slot().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(job) = g
        .as_mut()
        .filter(|j| j.value.get("job_id").and_then(Value::as_str) == Some(job_id))
    {
        if let Some(obj) = job.value.as_object_mut() {
            obj.insert("cancel_requested".into(), json!(true));
            if matches!(
                obj.get("status").and_then(Value::as_str),
                Some("pending" | "running")
            ) {
                obj.insert("status".into(), json!("cancelled"));
                obj.insert("finished_at".into(), json!(now()));
                obj.insert("busy".into(), json!(false));
            }
        }
        return job.value.clone();
    }
    drop(g);
    cancelled_import_job_ids()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(job_id);
    json!({"ok": false, "error": "job_not_found", "job_id": job_id})
}

fn cancel_requested(job_id: &str) -> bool {
    if cancelled_import_job_ids()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(job_id)
    {
        return true;
    }
    import_job_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .filter(|j| j.value.get("job_id").and_then(Value::as_str) == Some(job_id))
        .and_then(|j| j.value.get("cancel_requested").and_then(Value::as_bool))
        .unwrap_or(false)
}

fn mark_import_job_failed(job_id: &str, reason: &str) {
    let mut g = import_job_slot().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(obj) = g
        .as_mut()
        .filter(|j| j.value.get("job_id").and_then(Value::as_str) == Some(job_id))
        .and_then(|j| j.value.as_object_mut())
    {
        fail_job_obj(obj, reason);
    }
}

pub fn purge_pseudo_tag_single_references(conn: &Connection) -> Result<i64> {
    Ok(conn.execute(
        "DELETE FROM character_references
         WHERE source_type='tag_single' AND embedding_dim=1
           AND length(embedding)=4 AND embedding = x'00000000'",
        [],
    )? as i64)
}

static FAKE_EMBEDDING_FOR_TESTS: AtomicBool = AtomicBool::new(false);

fn fake_import_embedding_enabled() -> bool {
    FAKE_EMBEDDING_FOR_TESTS.load(Ordering::SeqCst)
        || env_bool("CHARACTER_IMPORT_FAKE_EMBEDDING", false)
}

fn fake_embedding_for_item(item_id: i64) -> Vec<f32> {
    let dim = crate::character_ccip::CCIP_EMBEDDING_DIM;
    let mut v = vec![0.0f32; dim];
    let idx = (item_id.unsigned_abs() as usize) % dim;
    v[idx] = 1.0;
    if idx + 1 < dim {
        v[idx + 1] = 0.25;
    }
    v
}

fn embed_for_import_with_roots(
    roots: &MediaRoots,
    item_id: i64,
    file_path: &str,
    media_type: &str,
) -> Result<Vec<f32>> {
    if fake_import_embedding_enabled() {
        return Ok(fake_embedding_for_item(item_id));
    }
    crate::character_ccip::embed_candidate_with_roots(roots, item_id, file_path, media_type)
}

pub fn cleanup_stale_tag_single_references(conn: &Connection, limit: i64) -> Result<i64> {
    let limit = if limit > 0 { limit.min(200) } else { 50 };
    let ids = query_vec(
        conn,
        "SELECT cr.id
         FROM character_references cr
         JOIN characters c ON c.id = cr.character_id
         LEFT JOIN items i ON i.id = cr.item_id
         WHERE cr.source_type = 'tag_single'
           AND (
             cr.item_id IS NULL OR i.id IS NULL OR i.missing = 1
             OR NOT EXISTS (
               SELECT 1 FROM item_tags it
               JOIN tags t ON t.id = it.tag_id
               WHERE it.item_id = cr.item_id AND t.name = c.name
             )
           )
         LIMIT ?",
        params![limit],
        |r| r.get::<_, i64>(0),
    )?;
    if ids.is_empty() {
        return Ok(0);
    }
    let tx = crate::db::begin_immediate_tx(conn)?;
    let mut deleted = 0i64;
    {
        let mut stmt = tx.prepare_cached("DELETE FROM character_references WHERE id=?")?;
        for id in ids {
            deleted += stmt.execute(params![id])? as i64;
        }
    }
    tx.commit()?;
    Ok(deleted)
}

struct ImportJobParams {
    artist_id: Option<i64>,
    tag_ids: Vec<i64>,
    tag_names: Vec<String>,
    limit_per_tag: i64,
    unreferenced_only: bool,
    hard_max: i64,
    candidate_limit: i64,
}

impl ImportJobParams {
    fn from_body(body: &Value) -> Self {
        let artist_id = body.get("artist_id").and_then(Value::as_i64);
        let tag_ids = body
            .get("tag_ids")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        let tag_names = body
            .get("tag_names")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let limit_per_tag = body
            .get("limit_per_tag")
            .and_then(Value::as_i64)
            .unwrap_or_else(import_limit_per_tag_default)
            .max(0);
        let unreferenced_only = body
            .get("unreferenced_only")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let hard_max = body
            .get("max_references_per_character")
            .and_then(Value::as_i64)
            .or_else(|| {
                body.get("seed_references_per_character")
                    .and_then(Value::as_i64)
            })
            .unwrap_or_else(import_max_refs_per_character)
            .max(0);
        let candidate_limit = body
            .get("candidate_limit")
            .and_then(Value::as_i64)
            .filter(|v| *v > 0)
            .unwrap_or_else(import_job_candidate_limit)
            .clamp(50, 20_000);
        Self {
            artist_id,
            tag_ids,
            tag_names,
            limit_per_tag,
            unreferenced_only,
            hard_max,
            candidate_limit,
        }
    }

    fn build_initial_job(&self) -> Value {
        let scope = if !self.tag_ids.is_empty() || !self.tag_names.is_empty() {
            "tag"
        } else if self.artist_id.is_some() {
            "artist"
        } else {
            "all"
        };
        let ts = now();
        json!({
            "job_id": format!("{:x}", (ts * 1000.0) as u64),
            "status": "running", "scope": scope,
            "total": 0, "processed": 0, "added": 0, "added_references": 0,
            "skipped_existing": 0, "skipped_low_similarity": 0, "skipped_duplicate": 0,
            "skipped_max_references": 0, "failed": 0, "current_tag": "",
            "failures": [], "first_failure_reason": "", "characters": {},
            "references": [], "imported_character_ids": [],
            "created_at": ts, "started_at": ts, "finished_at": null,
            "cancel_requested": false, "busy": false,
            "limit_per_tag": self.limit_per_tag,
            "unreferenced_only": self.unreferenced_only,
            "max_references_per_character": self.hard_max,
            "candidate_limit": self.candidate_limit,
        })
    }
}

struct ImportProgress {
    job_id: String,
    total: i64,
    processed: i64,
    added: i64,
    skipped_existing: i64,
    skipped_low_similarity: i64,
    skipped_duplicate: i64,
    skipped_max: i64,
    failed: i64,
    failures: Vec<Value>,
    imported_character_ids: Vec<i64>,
    last_sync: Instant,
}

impl ImportProgress {
    fn new(job_id: String, total: i64) -> Self {
        Self {
            job_id,
            total,
            processed: 0,
            added: 0,
            skipped_existing: 0,
            skipped_low_similarity: 0,
            skipped_duplicate: 0,
            skipped_max: 0,
            failed: 0,
            failures: Vec::new(),
            imported_character_ids: Vec::new(),
            last_sync: Instant::now(),
        }
    }

    fn record_failure(&mut self, item_id: i64, tag_name: &str, err: &anyhow::Error) {
        self.failed += 1;
        if self.failures.len() < 20 {
            self.failures
                .push(json!({"item_id": item_id, "tag": tag_name, "error": err.to_string()}));
        }
    }

    fn apply_to_obj(&self, obj: &mut Map<String, Value>, total: i64, current_tag: &str) {
        obj.insert("total".into(), json!(total));
        obj.insert("processed".into(), json!(self.processed));
        obj.insert("added".into(), json!(self.added));
        obj.insert("added_references".into(), json!(self.added));
        obj.insert("skipped_existing".into(), json!(self.skipped_existing));
        obj.insert(
            "skipped_low_similarity".into(),
            json!(self.skipped_low_similarity),
        );
        obj.insert("skipped_duplicate".into(), json!(self.skipped_duplicate));
        obj.insert("skipped_max_references".into(), json!(self.skipped_max));
        obj.insert("failed".into(), json!(self.failed));
        obj.insert("current_tag".into(), json!(current_tag));
        obj.insert("failures".into(), json!(self.failures));
        if let Some(first) = self.failures.first() {
            obj.insert(
                "first_failure_reason".into(),
                first.get("error").cloned().unwrap_or_else(|| json!("")),
            );
        }
        obj.insert(
            "imported_character_ids".into(),
            json!(self.imported_character_ids),
        );
    }

    fn sync(&mut self, current_tag: &str) {
        self.last_sync = Instant::now();
        let mut g = import_job_slot().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(obj) = g
            .as_mut()
            .filter(|j| j.value.get("job_id").and_then(Value::as_str) == Some(&self.job_id))
            .and_then(|j| j.value.as_object_mut())
        {
            self.apply_to_obj(obj, self.total.max(self.processed), current_tag);
        }
    }

    fn sync_if_due(&mut self, current_tag: &str) {
        if self.last_sync.elapsed() >= Duration::from_millis(150) {
            self.sync(current_tag);
        }
    }
}

struct TagImportState<'a> {
    conn: &'a Connection,
    tag_name: &'a str,
    char_id: Option<i64>,
    tag_single_count: i64,
    added_for_tag: i64,
    reference_records: Vec<crate::character_cleanup::RefRec>,
    voting_core: Vec<crate::character_cleanup::RefRec>,
    core_locked_by_protected: bool,
}

impl<'a> TagImportState<'a> {
    fn load(conn: &'a Connection, tag_name: &'a str, seed_size: usize) -> Result<Self> {
        let char_id: Option<i64> = query_scalar_opt(
            conn,
            "SELECT id FROM characters WHERE name=?",
            params![tag_name],
        )?;
        let tag_single_count = char_id.map_or(0, |id| {
            conn.query_row(
                "SELECT COUNT(*) FROM character_references
                 WHERE character_id=? AND source_type='tag_single'",
                params![id],
                |r| r.get(0),
            )
            .unwrap_or(0)
        });
        let reference_records = match char_id {
            Some(id) => crate::character_cleanup::load_character_refs(conn, id)?,
            None => Vec::new(),
        };
        let protected_count = reference_records
            .iter()
            .filter(|r| !r.is_auto_tag_single())
            .count();
        let voting_core = crate::character_cleanup::stable_core_records(&reference_records);
        Ok(Self {
            conn,
            tag_name,
            char_id,
            tag_single_count,
            added_for_tag: 0,
            reference_records,
            voting_core,
            core_locked_by_protected: protected_count >= seed_size,
        })
    }

    fn ensure_char_id(&mut self) -> Result<i64> {
        if let Some(id) = self.char_id {
            return Ok(id);
        }
        self.conn.execute(
            "INSERT OR IGNORE INTO characters (name) VALUES (?)",
            params![self.tag_name],
        )?;
        let id: i64 = self.conn.query_row(
            "SELECT id FROM characters WHERE name=?",
            params![self.tag_name],
            |r| r.get(0),
        )?;
        self.char_id = Some(id);
        Ok(id)
    }

    fn insert_candidate(
        &mut self,
        item_id: i64,
        candidate: crate::character_cleanup::RefRec,
        progress: &mut ImportProgress,
        run_guard: &mut ImportJobRunGuard<'_>,
    ) -> Result<bool> {
        let cid = self.ensure_char_id()?;
        match insert_tag_single_reference(self.conn, cid, item_id, &candidate.vector) {
            Ok(()) => {
                progress.added += 1;
                self.added_for_tag += 1;
                self.tag_single_count += 1;
                run_guard.changed = true;
                self.reference_records.push(candidate);
                if !self.core_locked_by_protected {
                    self.voting_core =
                        crate::character_cleanup::stable_core_records(&self.reference_records);
                }
                if !progress.imported_character_ids.contains(&cid) {
                    progress.imported_character_ids.push(cid);
                }
                Ok(true)
            }
            Err(err) => {
                progress.record_failure(item_id, self.tag_name, &err);
                Ok(false)
            }
        }
    }
}

fn recognition_disabled_response() -> Value {
    json!({
        "job_id": "", "status": "skipped", "reason": "character_recognition_disabled",
        "busy": false, "added": 0, "added_references": 0,
    })
}

pub fn start_character_import_job_with_roots(
    conn: &Connection,
    roots: &MediaRoots,
    body: &Value,
) -> Result<Value> {
    start_character_import_job_with_index_changes(conn, roots, body, false)
}

pub fn spawn_character_import_job_with_roots(
    db_path: PathBuf,
    roots: MediaRoots,
    body: Value,
) -> Result<Value> {
    if !character_recognition_enabled() {
        return Ok(recognition_disabled_response());
    }
    let cfg = ImportJobParams::from_body(&body);
    let job = cfg.build_initial_job();
    if let Some(busy) = claim_import_job_or_busy(job.clone()) {
        return Ok(busy);
    }
    let job_id = job
        .get("job_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let worker_job = job.clone();
    let worker_job_id = job_id.clone();
    if let Err(err) = std::thread::Builder::new()
        .name("character-import-job".into())
        .spawn(move || match crate::db::open_writable_db(&db_path) {
            Ok(conn) => {
                if let Err(err) =
                    run_claimed_character_import_job(&conn, &roots, cfg, worker_job, false)
                {
                    log_error!("character import job {worker_job_id} failed: {err:#}");
                }
            }
            Err(err) => {
                log_error!("character import job {worker_job_id} open db failed: {err:#}");
                mark_import_job_failed(&worker_job_id, &err.to_string());
            }
        })
    {
        mark_import_job_failed(&job_id, &err.to_string());
        return Err(err.into());
    }
    Ok(job)
}

fn start_character_import_job_with_index_changes(
    conn: &Connection,
    roots: &MediaRoots,
    body: &Value,
    prior_index_changes: bool,
) -> Result<Value> {
    if !character_recognition_enabled() {
        return Ok(recognition_disabled_response());
    }
    let cfg = ImportJobParams::from_body(body);
    let job = cfg.build_initial_job();
    if let Some(busy) = claim_import_job_or_busy(job.clone()) {
        return Ok(busy);
    }
    run_claimed_character_import_job(conn, roots, cfg, job, prior_index_changes)
}

fn run_claimed_character_import_job(
    conn: &Connection,
    roots: &MediaRoots,
    cfg: ImportJobParams,
    mut job: Value,
    prior_index_changes: bool,
) -> Result<Value> {
    let job_id = job
        .get("job_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut run_guard = ImportJobRunGuard {
        conn,
        job_id: job_id.clone(),
        changed: prior_index_changes,
    };

    let purged_pseudo = purge_pseudo_tag_single_references(conn).unwrap_or(0);
    run_guard.changed |= purged_pseudo > 0;
    let cleanup = match crate::character_cleanup::cleanup_character_references(conn) {
        Ok(c) => c,
        Err(err) => {
            if let Some(obj) = job.as_object_mut() {
                fail_job_obj(obj, &err.to_string());
            }
            *import_job_slot().lock().unwrap_or_else(|e| e.into_inner()) =
                Some(ImportJob { value: job });
            return Err(err);
        }
    };
    let cleanup_deleted = cleanup
        .get("cleanup_deleted_reference_ids")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    run_guard.changed |= cleanup_deleted > 0;

    let content_hash_expr = if table_has_column(conn, "items", "content_hash").unwrap_or(false) {
        "COALESCE(i.content_hash, '') AS content_hash"
    } else {
        "'' AS content_hash"
    };
    let mut sql = format!(
        "SELECT i.id, i.file_path, i.artist_id, t.id AS tag_id, t.name AS tag_name,
                COALESCE(i.media_type, 'image') AS media_type, {content_hash_expr}
         FROM items i
         JOIN item_tags it ON it.item_id = i.id
         JOIN tags t ON t.id = it.tag_id
         LEFT JOIN (
             SELECT c2.name AS char_name, COUNT(*) AS ref_cnt
             FROM character_references cr2
             JOIN characters c2 ON c2.id = cr2.character_id
             WHERE cr2.source_type = 'tag_single'
             GROUP BY c2.name
         ) rc ON rc.char_name = t.name
         WHERE i.missing = 0 AND COALESCE(i.is_archive, 0) = 0
           AND (i.media_type = 'image' OR i.media_type IS NULL OR i.media_type = '')
           AND NOT EXISTS (
             SELECT 1 FROM item_tags it2 WHERE it2.item_id = i.id AND it2.tag_id != it.tag_id
           )"
    );
    let mut bind: Vec<rusqlite::types::Value> = Vec::new();
    if cfg.unreferenced_only {
        sql.push_str(
            " AND NOT EXISTS (SELECT 1 FROM character_references cr WHERE cr.item_id = i.id)",
        );
    }
    if let Some(aid) = cfg.artist_id {
        sql.push_str(" AND i.artist_id = ?");
        bind.push(aid.into());
    }
    if !cfg.tag_ids.is_empty() {
        sql.push_str(&format!(
            " AND t.id IN ({})",
            sql_placeholders(cfg.tag_ids.len())
        ));
        bind.extend(cfg.tag_ids.iter().copied().map(Into::into));
    }
    if !cfg.tag_names.is_empty() {
        sql.push_str(&format!(
            " AND t.name IN ({})",
            sql_placeholders(cfg.tag_names.len())
        ));
        bind.extend(cfg.tag_names.iter().cloned().map(Into::into));
    }
    sql.push_str(" ORDER BY COALESCE(rc.ref_cnt, 0) ASC, t.name, i.id LIMIT ?");
    bind.push(cfg.candidate_limit.into());

    let rows = query_vec(conn, &sql, rusqlite::params_from_iter(bind.iter()), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<i64>>(2)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
        ))
    })?;

    let mut cache = EmbeddingCache::load(conn, rows.iter().map(|r| r.5.as_str()));
    let mut progress = ImportProgress::new(job_id.clone(), rows.len() as i64);
    let mut cancelled = false;
    progress.sync("");

    let mut check_exists_stmt =
        conn.prepare("SELECT 1 FROM character_references WHERE item_id=? LIMIT 1")?;
    let seed_size = crate::character_cleanup::seed_core_size();
    let mut row_index = 0usize;

    'tags: while row_index < rows.len() {
        if cancel_requested(&job_id) {
            cancelled = true;
            break;
        }
        let tag_name = rows[row_index].3.clone();
        let group_start = row_index;
        while row_index < rows.len() && rows[row_index].3 == tag_name {
            row_index += 1;
        }
        let group_len = row_index - group_start;
        let mut visited_in_group = 0usize;
        progress.sync(&tag_name);

        let mut tag = TagImportState::load(conn, &tag_name, seed_size)?;
        let raw_seed_needed = seed_size.saturating_sub(tag.reference_records.len());
        let seed_window_target = if cfg.limit_per_tag > 0 {
            raw_seed_needed.min(cfg.limit_per_tag as usize)
        } else {
            raw_seed_needed
        };
        let seed_window_end = if seed_window_target > 0 {
            row_index.min(group_start + 10)
        } else {
            group_start
        };
        let mut candidates: Vec<(i64, crate::character_cleanup::RefRec)> = Vec::new();

        for (item_id, path, cand_artist_id, _, media_type, content_hash) in
            &rows[group_start..seed_window_end]
        {
            if cancel_requested(&job_id) {
                cancelled = true;
                break 'tags;
            }
            progress.processed += 1;
            visited_in_group += 1;
            if check_exists_stmt
                .query_row(params![item_id], |_| Ok(true))
                .optional()?
                .unwrap_or(false)
            {
                progress.skipped_existing += 1;
                continue;
            }
            if cfg.hard_max > 0 && tag.tag_single_count >= cfg.hard_max {
                progress.skipped_max += 1;
                continue;
            }
            match cache.embed(roots, *item_id, path, media_type, content_hash) {
                Ok(vec) => candidates.push((
                    *item_id,
                    crate::character_cleanup::RefRec::candidate(
                        *item_id,
                        vec,
                        *cand_artist_id,
                        path,
                    ),
                )),
                Err(err) => {
                    progress.record_failure(*item_id, &tag_name, &err);
                    progress.sync(&tag_name);
                    if !fake_import_embedding_enabled()
                        && manual_reference_embedding_blocker().is_some()
                    {
                        break 'tags;
                    }
                }
            }
            progress.sync_if_due(&tag_name);
        }

        let seed_needed = seed_size
            .saturating_sub(tag.reference_records.len())
            .min(candidates.len());
        let seed_target = if cfg.limit_per_tag > 0 {
            seed_needed.min(cfg.limit_per_tag as usize)
        } else {
            seed_needed
        };
        let seed_order = if seed_target > 0 {
            let refs: Vec<_> = candidates.iter().map(|(_, r)| r.clone()).collect();
            crate::character_cleanup::select_diverse_indices(&refs, refs.len())
        } else {
            Vec::new()
        };
        let mut seed_considered = HashSet::new();
        let mut seed_added = 0usize;
        for (pos, &cand_idx) in seed_order.iter().enumerate() {
            if seed_added >= seed_target {
                break;
            }
            seed_considered.insert(cand_idx);
            let cand = &candidates[cand_idx];
            let is_dup =
                crate::character_cleanup::core_vote_records(&cand.1.vector, &tag.voting_core)
                    .duplicate
                    || crate::character_cleanup::is_near_duplicate_of_any(
                        &cand.1.vector,
                        &tag.reference_records,
                    );
            if is_dup {
                let remaining_needed = seed_target - seed_added;
                let replacements = seed_order[pos + 1..]
                    .iter()
                    .filter(|&&i| {
                        let v = &candidates[i].1.vector;
                        !crate::character_cleanup::core_vote_records(v, &tag.voting_core).duplicate
                            && !crate::character_cleanup::is_near_duplicate_of_any(
                                v,
                                &tag.reference_records,
                            )
                    })
                    .count();
                if replacements >= remaining_needed {
                    progress.skipped_duplicate += 1;
                    continue;
                }
            }
            if cfg.hard_max > 0 && tag.tag_single_count >= cfg.hard_max {
                progress.skipped_max += 1;
                continue;
            }
            if tag.insert_candidate(cand.0, cand.1.clone(), &mut progress, &mut run_guard)? {
                seed_added += 1;
            }
        }

        for (cand_idx, cand) in candidates.iter().enumerate() {
            if seed_considered.contains(&cand_idx) {
                continue;
            }
            if cfg.limit_per_tag > 0 && tag.added_for_tag >= cfg.limit_per_tag {
                break;
            }
            let vote =
                crate::character_cleanup::core_vote_records(&cand.1.vector, &tag.voting_core);
            if vote.duplicate
                || crate::character_cleanup::is_near_duplicate_of_any(
                    &cand.1.vector,
                    &tag.reference_records,
                )
            {
                progress.skipped_duplicate += 1;
                continue;
            }
            if !vote.supported {
                progress.skipped_low_similarity += 1;
                continue;
            }
            if cfg.hard_max > 0 && tag.tag_single_count >= cfg.hard_max {
                progress.skipped_max += 1;
                continue;
            }
            tag.insert_candidate(cand.0, cand.1.clone(), &mut progress, &mut run_guard)?;
        }

        for (item_id, path, cand_artist_id, _, media_type, content_hash) in
            &rows[seed_window_end..row_index]
        {
            if cancel_requested(&job_id) {
                cancelled = true;
                break 'tags;
            }
            if cfg.limit_per_tag > 0 && tag.added_for_tag >= cfg.limit_per_tag {
                break;
            }
            if cfg.hard_max > 0 && tag.tag_single_count >= cfg.hard_max {
                progress.skipped_max += 1;
                break;
            }
            progress.processed += 1;
            visited_in_group += 1;
            if check_exists_stmt
                .query_row(params![item_id], |_| Ok(true))
                .optional()?
                .unwrap_or(false)
            {
                progress.skipped_existing += 1;
                continue;
            }
            match cache.embed(roots, *item_id, path, media_type, content_hash) {
                Ok(vec) => {
                    let cand_rec = crate::character_cleanup::RefRec::candidate(
                        *item_id,
                        vec,
                        *cand_artist_id,
                        path,
                    );
                    let vote = crate::character_cleanup::core_vote_records(
                        &cand_rec.vector,
                        &tag.voting_core,
                    );
                    if vote.duplicate
                        || crate::character_cleanup::is_near_duplicate_of_any(
                            &cand_rec.vector,
                            &tag.reference_records,
                        )
                    {
                        progress.skipped_duplicate += 1;
                    } else if !vote.supported {
                        progress.skipped_low_similarity += 1;
                    } else {
                        tag.insert_candidate(*item_id, cand_rec, &mut progress, &mut run_guard)?;
                    }
                }
                Err(err) => {
                    progress.record_failure(*item_id, &tag_name, &err);
                    progress.sync(&tag_name);
                    if !fake_import_embedding_enabled()
                        && manual_reference_embedding_blocker().is_some()
                    {
                        break 'tags;
                    }
                }
            }
            progress.sync_if_due(&tag_name);
        }

        let unvisited = group_len.saturating_sub(visited_in_group) as i64;
        if unvisited > 0 {
            progress.total = (progress.total - unvisited).max(progress.processed);
        }
        progress.sync(&tag_name);
    }

    cache.flush(conn);
    let status = if cancelled {
        "cancelled"
    } else if progress.added == 0 && progress.failed > 0 {
        "failed"
    } else {
        "completed"
    };
    if run_guard.changed {
        rebuild_character_index(conn)?;
        run_guard.changed = false;
    }
    if let Some(obj) = job.as_object_mut() {
        obj.insert("status".into(), json!(status));
        progress.apply_to_obj(obj, progress.processed, "");
        obj.insert("purged_pseudo_tag_single".into(), json!(purged_pseudo));
        obj.insert("finished_at".into(), json!(now()));
        obj.insert("busy".into(), json!(false));
        obj.insert("ok".into(), json!(status == "completed"));
        obj.insert("cleanup".into(), cleanup);
    }
    *import_job_slot().lock().unwrap_or_else(|e| e.into_inner()) =
        Some(ImportJob { value: job.clone() });
    Ok(job)
}

pub fn run_idle_character_import_once(conn: &Connection) -> Result<Value> {
    if !character_import_idle_enabled() {
        return Ok(json!({"status": "skipped", "reason": "idle_disabled"}));
    }
    if !character_recognition_enabled() {
        return Ok(json!({"status": "skipped", "reason": "character_recognition_disabled"}));
    }
    if import_job_busy() {
        return Ok(json!({
            "status": "skipped",
            "reason": "import_job_active",
            "job": get_character_import_job(),
        }));
    }
    if let Ok(scan) = crate::scan::get_scan_state(conn) {
        if scan.get("status").and_then(Value::as_str) == Some("scanning") {
            return Ok(json!({"status": "skipped", "reason": "scan_active"}));
        }
    }
    if let Ok(hash) = crate::hash_status_response(conn) {
        let remaining = hash
            .pointer("/items/remaining")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            + hash
                .pointer("/scan_candidates/remaining")
                .and_then(Value::as_i64)
                .unwrap_or(0);
        if remaining > 0 {
            return Ok(
                json!({"status": "skipped", "reason": "hash_active", "hash_remaining": remaining}),
            );
        }
    }
    let cleaned = cleanup_stale_tag_single_references(
        conn,
        env_i64("CHARACTER_IMPORT_STALE_TAG_SINGLE_REPAIR_BATCH_SIZE", 10),
    )
    .unwrap_or(0);
    let body = json!({
        "unreferenced_only": true,
        "limit_per_tag": 0,
        "max_references_per_character": 0,
        "candidate_limit": env_i64("CHARACTER_IMPORT_IDLE_BATCH", 80).clamp(10, 500),
    });
    let job = start_character_import_job_with_index_changes(
        conn,
        &crate::media_roots::env_media_roots(),
        &body,
        cleaned > 0,
    )?;
    if job.get("status").and_then(Value::as_str) == Some("skipped") {
        return Ok(job);
    }
    let added = job
        .get("added")
        .or_else(|| job.get("added_references"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cleanup_deleted = job
        .pointer("/cleanup/cleanup_deleted_reference_ids")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if added == 0 && cleaned == 0 && cleanup_deleted == 0 {
        return Ok(json!({
            "status": "skipped",
            "reason": "no_candidates",
            "auto_deleted_stale_tag_single": cleaned,
            "job": job,
        }));
    }
    Ok(json!({
        "status": "completed",
        "auto_deleted_stale_tag_single": cleaned,
        "job": job,
        "added": added,
    }))
}

pub fn spawn_character_import_idle_worker(pool: Arc<crate::db::DbPool>) {
    if !character_import_idle_enabled() {
        return;
    }
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    let start_delay = env_i64("CHARACTER_IMPORT_IDLE_START_DELAY", 120).max(0) as u64;
    let interval_i = env_i64("CHARACTER_IMPORT_IDLE_INTERVAL", 60).max(5);
    let interval = interval_i as u64;
    let backoff = env_i64("CHARACTER_IMPORT_IDLE_BACKOFF_INTERVAL", 600).max(interval_i) as u64;
    std::thread::Builder::new()
        .name("character-import-idle".into())
        .spawn(move || {
            std::thread::sleep(Duration::from_secs(start_delay));
            let mut no_progress = 0u32;
            loop {
                let sleep_s = if no_progress <= 1 { interval } else { backoff };
                match pool.get() {
                    Ok(conn) => match run_idle_character_import_once(&conn) {
                        Ok(result) => {
                            let status = result.get("status").and_then(Value::as_str).unwrap_or("");
                            let added = result.get("added").and_then(Value::as_i64).unwrap_or(0);
                            if status == "skipped"
                                && result.get("reason").and_then(Value::as_str)
                                    == Some("no_candidates")
                            {
                                no_progress = no_progress.saturating_add(1);
                            } else if (status == "completed" && added > 0) || status == "skipped" {
                                no_progress = 0;
                            } else {
                                no_progress = no_progress.saturating_add(1);
                            }
                        }
                        Err(e) => {
                            log_error!("character idle import error: {e}");
                            no_progress = 0;
                        }
                    },
                    Err(e) => log_error!("character idle import pool: {e}"),
                }
                std::thread::sleep(Duration::from_secs(sleep_s));
            }
        })
        .ok();
}

//! Folder archive plan list + execute (pure Rust product path).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
#[cfg(not(target_os = "linux"))]
use std::path::Component;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;
use serde_json::{json, Value};

use crate::archive_format::{self, suffixed_target, validate_portable_target, RenderContext};
use crate::archive_profiles;
use crate::db::{
    delete_app_setting, ensure_columns, escape_like, get_app_setting, now_unix_secs, query_opt,
    query_scalar, query_scalar_opt, query_vec, query_vec_cached, set_app_setting, sql_placeholders,
    table_exists,
};
use crate::fs_util::safe_canonicalize;
use crate::item_detail::effective_display_date;
use crate::media_roots::{path_under_authorized_roots, MediaRoots};
use crate::media_serve::{
    move_file_from_authorized_path_no_overwrite, move_file_to_authorized_path_no_overwrite,
};
use crate::organize_primitives::AuditMovedFile;

#[path = "folder_archive_fs.rs"]
mod fs_ops;
#[allow(unused_imports)]
pub(crate) use crate::db_backup::prune_backup_root;
pub use crate::db_backup::{create_db_backup, create_housekeeping_db_backup};
pub(crate) use fs_ops::rename_directory_under_authorized_roots_no_overwrite_expected;
#[cfg(target_os = "linux")]
pub(crate) use fs_ops::{
    create_authorized_directory_no_follow, open_authorized_directory_no_follow, open_dir_at,
};
use fs_ops::{
    rename_artist_dir_no_overwrite, rename_permission_denied_parent, rollback_undo_folder_rename,
};

const RESOLVED_PLAN_STATUSES: [&str; 4] = ["executed", "reverted", "stale", "aligned"];
const IGNORED_FAILURE_REASONS: [&str; 4] =
    ["needs_date", "date_conflict", "stale_target", "stale_state"];
const EXECUTABLE_PLAN_PREDICATE: &str =
    "(target_folder != '' OR (plan_kind='split_by_tag' AND split_actions != '[]'))";
const ACTIVE_FAILURE_PLAN_PREDICATE: &str =
    "(p.execution_log != '[]' OR p.status = 'manual_review')
   AND p.status NOT IN ('executed','reverted','stale','aligned')
   AND (p.status='manual_review' OR p.execution_log LIKE '%failed%'
     OR p.execution_log LIKE '%error%' OR p.execution_log LIKE '%blocked%'
     OR p.execution_log LIKE '%target_exists%' OR p.execution_log LIKE '%source_missing%'
     OR p.execution_log LIKE '%bad_folder_path%' OR p.execution_log LIKE '%db_update_failed%'
     OR p.execution_log LIKE '%outside_artist%' OR p.execution_log LIKE '%permission_denied%')";

fn slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn folder_db_path(artist_path: &str, folder: &str) -> String {
    slash(&PathBuf::from(artist_path).join(folder))
}

fn path_prefix_range(base: &str) -> (&str, String, String) {
    let t = base.trim_end_matches('/');
    // ASCII '0' (0x30) immediately follows '/' (0x2F) under SQLite BINARY collation.
    (t, format!("{t}/"), format!("{t}0"))
}

fn dual_pairs<'a>(
    real: (&'a str, &'a str),
    logical: (&'a str, &'a str),
) -> Vec<(&'a str, &'a str)> {
    if logical.0 != real.0 {
        vec![real, logical]
    } else {
        vec![real]
    }
}

fn audit_file(item_id: i64, from_path: String, to_path: String) -> AuditMovedFile {
    AuditMovedFile {
        item_id,
        from_path,
        to_path,
        from_artist_id: None,
        to_artist_id: None,
        from_folder_name: None,
        from_tag_names: None,
    }
}

fn artist_path_and_name(conn: &Connection, artist_id: i64) -> Result<Option<(String, String)>> {
    query_opt(
        conn,
        "SELECT path, name FROM artists WHERE id=?",
        params![artist_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

pub fn folder_rename_auto_response(conn: &Connection) -> Result<Value> {
    Ok(json!({ "enabled": folder_rename_auto_enabled(conn)? }))
}

/// Reject absolute paths and traversal segments for artist-relative folders.
pub(crate) fn validate_relative_folder(folder: &str) -> Result<String> {
    let norm = folder.replace('\\', "/");
    let raw = norm.trim();
    if raw.is_empty() || raw.starts_with('/') || raw.as_bytes().get(1) == Some(&b':') {
        bail!("Bad folder path");
    }
    let mut parts = Vec::new();
    for part in raw.trim_matches('/').split('/').filter(|p| !p.is_empty()) {
        ensure!(!matches!(part, "." | ".."), "Bad folder path");
        parts.push(part);
    }
    ensure!(!parts.is_empty(), "Bad folder path");
    Ok(parts.join("/"))
}

fn validate_fixed(raw: &str) -> Result<String> {
    validate_portable_target(raw, false, None, "fixed archive target")
        .map_err(|_| anyhow!("bad_folder_path"))
}

pub(crate) fn path_under_artist(path: &Path, artist: &Path) -> bool {
    let canon = safe_canonicalize(artist).unwrap_or_else(|_| artist.to_path_buf());
    path_under_artist_canon(path, &canon)
}

fn path_under_artist_canon(path: &Path, artist_canon: &Path) -> bool {
    safe_canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .starts_with(artist_canon)
}

fn target_parent_under_artist(parent: &Path, artist: &Path) -> bool {
    let canon = safe_canonicalize(artist).unwrap_or_else(|_| artist.to_path_buf());
    path_within_artist_canon(parent, &canon, true)
}

pub(crate) fn path_within_artist_canon(
    path: &Path,
    artist_canon: &Path,
    require_dir: bool,
) -> bool {
    let mut cur = Some(path);
    while let Some(c) = cur {
        if c.exists() {
            return (!require_dir || c.is_dir()) && path_under_artist_canon(c, artist_canon);
        }
        cur = c.parent();
    }
    false
}

fn update_folder_item_paths(
    tx: &Transaction<'_>,
    artist_id: i64,
    logical_source: &str,
    real_source: &str,
    logical_target: &str,
    real_target: &str,
) -> Result<i64> {
    let mut stmt = tx.prepare_cached(
        "UPDATE items SET file_path = ?3 || substr(file_path, length(?1) + 1),
         folder_name = CASE WHEN instr(substr(file_path, length(?2) + 1), '/') = 0 THEN ?5 ELSE folder_name END
         WHERE artist_id=?4 AND (file_path=?1 OR (file_path >= ?2 AND file_path < ?6))",
    )?;
    let mut updated = 0i64;
    for (src, dst) in dual_pairs((real_source, real_target), (logical_source, logical_target)) {
        let (_, prefix, upper) = path_prefix_range(src);
        let leaf = Path::new(dst)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        updated += stmt.execute(params![src, &prefix, dst, artist_id, leaf, &upper])? as i64;
    }
    Ok(updated)
}

fn count_items_under_folder(
    conn: &Connection,
    artist_id: i64,
    real_dir: &str,
    logical_dir: &str,
) -> Result<i64> {
    let mut stmt = conn.prepare_cached(
        "SELECT COUNT(*) FROM items WHERE artist_id=?1 AND (file_path=?2 OR (file_path >= ?3 AND file_path < ?4))",
    )?;
    for (dir, _) in dual_pairs((real_dir, ""), (logical_dir, "")) {
        let (_, prefix, upper) = path_prefix_range(dir);
        let n: i64 = stmt.query_row(params![artist_id, dir, &prefix, &upper], |r| r.get(0))?;
        if n > 0 {
            return Ok(n);
        }
    }
    Ok(0)
}

fn collect_audit_moved_files(
    tx: &Connection,
    artist_id: i64,
    real: (&str, &str),
    logical: (&str, &str),
) -> Result<Vec<AuditMovedFile>> {
    let (mut out, mut seen) = (Vec::new(), HashSet::new());
    let mut stmt = tx.prepare_cached(
        "SELECT id, file_path FROM items
         WHERE artist_id=?1 AND (file_path=?2 OR (file_path >= ?3 AND file_path < ?4))
         ORDER BY id ASC",
    )?;
    for (from_base, to_base) in dual_pairs(real, logical) {
        let (from_t, from_p, from_u) = path_prefix_range(from_base);
        let to_t = to_base.trim_end_matches('/');
        for row in stmt.query_map(params![artist_id, from_t, &from_p, &from_u], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })? {
            let (item_id, from_path) = row?;
            if !seen.insert(item_id) {
                continue;
            }
            let to_path = if from_path == from_t {
                to_t.to_string()
            } else if let Some(suf) = from_path.strip_prefix(&from_p) {
                format!("{to_t}/{suf}")
            } else {
                continue;
            };
            out.push(audit_file(item_id, from_path, to_path));
        }
    }
    Ok(out)
}

fn apply_folder_relocation_in_tx(
    tx: &Transaction<'_>,
    artist_id: i64,
    artist_root: &Path,
    real: (&str, &str),
    logical: (&str, &str),
    op: &str,
) -> Result<i64> {
    let updated = update_folder_item_paths(tx, artist_id, logical.0, real.0, logical.1, real.1)?;
    let ok = if op == "folder_rename" {
        count_items_under_folder(tx, artist_id, real.0, logical.0)? == 0
    } else {
        updated > 0
    };
    ensure!(ok, "path rewrite matched no items for a non-empty plan");
    crate::artist_folder_move::update_recycle_entries_for_move(tx, artist_id, real.0, real.1)?;
    crate::artist_folder_move::update_recycle_entries_for_move(
        tx, artist_id, logical.0, logical.1,
    )?;
    crate::pawchive_groups::relocate_groups_in_tx(
        tx,
        &artist_root.to_string_lossy(),
        &[(real.0.to_string(), real.1.to_string())],
        op,
    )?;
    Ok(updated)
}

/// Verify `adopted_dir` contains the plan's indexed files before adopting an interrupted rename.
fn adoption_names_match_items(
    conn: &Connection,
    artist_id: i64,
    src: &Path,
    adopted_dir: &Path,
) -> Result<bool> {
    let src_norm = slash(src);
    let src_prefix = format!("{}/", src_norm.trim_end_matches('/'));
    let item_names: HashSet<String> = query_vec(
        conn,
        "SELECT file_name FROM items
         WHERE artist_id=?1 AND COALESCE(missing, 0)=0
           AND (file_path=?2 OR instr(replace(file_path,'\\','/'), ?3)=1)",
        params![artist_id, src_norm, src_prefix],
        |r| r.get::<_, Option<String>>(0),
    )?
    .into_iter()
    .flatten()
    .map(|n| n.trim().to_string())
    .filter(|n| !n.is_empty())
    .collect();
    if item_names.is_empty() {
        return Ok(true);
    }
    let disk_names: HashSet<String> = walkdir::WalkDir::new(adopted_dir)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.file_name().to_str().map(|s| s.trim().to_string()))
        .collect();
    let overlap = item_names.intersection(&disk_names).count();
    Ok(overlap > 0 && overlap * 2 >= item_names.len())
}

#[cfg(not(target_os = "linux"))]
fn ensure_target_parent_under_artist(parent: &Path, artist: &Path) -> Result<()> {
    let rel = parent
        .strip_prefix(artist)
        .map_err(|_| anyhow!("target parent is outside the artist directory"))?;
    if !artist.is_dir() || !path_under_artist(artist, artist) {
        bail!("artist directory is unavailable or outside its real path");
    }
    let mut cur = artist.to_path_buf();
    for comp in rel.components() {
        let Component::Normal(c) = comp else {
            bail!("target parent contains an invalid path component");
        };
        cur.push(c);
        if !cur.exists() {
            match std::fs::create_dir(&cur) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        if !cur.is_dir() || !path_under_artist(&cur, artist) {
            bail!("target parent leaves the artist directory");
        }
    }
    Ok(())
}

pub fn ensure_folder_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS folder_rename_plans (
            id INTEGER PRIMARY KEY AUTOINCREMENT, artist_id INTEGER NOT NULL,
            source_folder TEXT NOT NULL, original_folder_name TEXT NOT NULL DEFAULT '',
            original_title TEXT NOT NULL DEFAULT '', parsed_date TEXT NOT NULL DEFAULT '',
            selected_tag_ids TEXT NOT NULL DEFAULT '[]', status TEXT NOT NULL DEFAULT 'needs_tags',
            file_count INTEGER NOT NULL DEFAULT 0, total_size INTEGER NOT NULL DEFAULT 0,
            max_mtime REAL NOT NULL DEFAULT 0,
            created_at REAL NOT NULL DEFAULT (strftime('%s','now')),
            updated_at REAL NOT NULL DEFAULT (strftime('%s','now')),
            confirmed_at REAL, confirmation_source TEXT NOT NULL DEFAULT '',
            target_folder TEXT NOT NULL DEFAULT '', executed_at REAL,
            execution_log TEXT NOT NULL DEFAULT '[]',
            plan_kind TEXT NOT NULL DEFAULT 'rename_folder',
            split_actions TEXT NOT NULL DEFAULT '[]', UNIQUE(artist_id, source_folder)
        );
        CREATE INDEX IF NOT EXISTS idx_folder_rename_plans_active_log
            ON folder_rename_plans(id DESC) WHERE execution_log != '[]' OR status = 'manual_review';
        CREATE TABLE IF NOT EXISTS app_settings (
            key TEXT PRIMARY KEY, value TEXT NOT NULL,
            updated_at REAL NOT NULL DEFAULT (strftime('%s','now'))
        );",
    )?;
    ensure_columns(
        conn,
        "folder_rename_plans",
        &[
            ("format_snapshot", "TEXT NOT NULL DEFAULT '{}'"),
            ("contents_digest", "TEXT NOT NULL DEFAULT ''"),
        ],
    )?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS folder_archive_intents (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            plan_id INTEGER,
            artist_id INTEGER NOT NULL,
            operation TEXT NOT NULL,
            state TEXT NOT NULL DEFAULT 'pending',
            source_folder TEXT NOT NULL DEFAULT '',
            target_folder TEXT NOT NULL DEFAULT '',
            source_path TEXT NOT NULL DEFAULT '',
            target_path TEXT NOT NULL DEFAULT '',
            moves_json TEXT NOT NULL DEFAULT '[]',
            inventory_digest TEXT NOT NULL DEFAULT '',
            plan_snapshot_json TEXT NOT NULL DEFAULT '{}',
            last_error TEXT NOT NULL DEFAULT '',
            attempts INTEGER NOT NULL DEFAULT 0,
            created_at REAL NOT NULL DEFAULT (strftime('%s','now')),
            updated_at REAL NOT NULL DEFAULT (strftime('%s','now'))
        );
        CREATE INDEX IF NOT EXISTS idx_folder_archive_intents_active
            ON folder_archive_intents(state, id ASC)
            WHERE state IN ('pending', 'fs_moved');",
    )?;
    let ts = now_unix_secs();
    conn.execute(
        "UPDATE folder_rename_plans
         SET status='manual_review', confirmed_at=NULL, confirmation_source='', updated_at=?
         WHERE (execution_log != '[]' OR status = 'manual_review') AND status='ready'
           AND (execution_log LIKE '%failed%' OR execution_log LIKE '%source_missing%'
             OR execution_log LIKE '%target_exists%' OR execution_log LIKE '%bad_folder_path%'
             OR execution_log LIKE '%db_update_failed%' OR execution_log LIKE '%outside_artist%'
             OR execution_log LIKE '%\"status\":\"error\"%')",
        params![ts],
    )?;
    conn.execute(
        "UPDATE folder_rename_plans SET execution_log='[]', updated_at=?
         WHERE (execution_log != '[]' OR status = 'manual_review')
           AND status IN ('needs_tags', 'aligned', 'stale') AND execution_log != '[]'
           AND execution_log NOT LIKE '%\"reason\":\"rollback_failed\"%'",
        params![ts],
    )?;
    purge_folder_rename_auto_last_run(conn)
}

pub fn purge_folder_rename_auto_last_run(conn: &Connection) -> Result<()> {
    delete_app_setting(conn, "folder_rename_auto_last_run")
}

pub(crate) fn archive_failure_message(reason: &str) -> &'static str {
    match reason {
        "backup_failed" => "数据库备份失败",
        "source_missing" => "来源文件夹不存在",
        "target_exists" => "目标已存在",
        "target_parent_failed" => "无法创建目标文件夹",
        "target_inside_source" => "目标文件夹不能位于来源文件夹内",
        "bad_folder_path" => "文件夹路径无效",
        "db_update_failed" => "数据库路径更新失败",
        "rollback_failed" => "执行回滚失败，需要人工核对",
        "outside_artist" => "路径不在画师目录内",
        "permission_denied" => "文件夹没有改名权限",
        "stale_split_plan" => "文件日期、标签或路径已变化",
        "missing_split_actions" => "没有可执行的拆分文件",
        "execution_failed" => "执行失败",
        "blocked" => "当前不安全，已跳过",
        "manual_review" => "需要人工处理",
        _ => "整理失败",
    }
}

fn parse_json_array(raw: &str) -> Vec<Value> {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

fn append_execution_log(raw: &str, entry: Value) -> String {
    let mut log = parse_json_array(raw);
    log.push(entry);
    Value::Array(log).to_string()
}

fn failure_log_entry(
    reason: &str,
    source: &str,
    target: &str,
    automatic: bool,
    extra: Option<Value>,
) -> Value {
    let mut entry = json!({
        "at": now_unix_secs(), "status": "failed", "reason": reason,
        "message": archive_failure_message(reason), "source": source,
        "target": target, "automatic": automatic,
    });
    if let (Some(Value::Object(map)), Some(obj)) = (extra, entry.as_object_mut()) {
        obj.extend(map);
    }
    entry
}

fn failure_reason(raw: &str) -> Option<String> {
    const KNOWN: &str = "backup_failed source_missing target_exists target_parent_failed \
        target_inside_source bad_folder_path db_update_failed rollback_failed outside_artist \
        permission_denied stale_split_plan missing_split_actions execution_failed blocked \
        bad_target revalidation_failed";
    parse_json_array(raw).into_iter().rev().find_map(|entry| {
        let status = entry["status"].as_str()?;
        if !matches!(status, "failed" | "error" | "blocked") {
            return None;
        }
        let reason = entry["reason"].as_str().unwrap_or(if status == "blocked" {
            "blocked"
        } else {
            "execution_failed"
        });
        if IGNORED_FAILURE_REASONS.contains(&reason) {
            return None;
        }
        Some(
            if KNOWN.split(' ').any(|k| k == reason) {
                reason
            } else {
                "execution_failed"
            }
            .into(),
        )
    })
}

fn plan_failure(status: &str, execution_log: &str) -> Option<String> {
    if RESOLVED_PLAN_STATUSES.contains(&status) {
        None
    } else if status == "needs_tags" {
        failure_reason(execution_log).filter(|r| r == "rollback_failed")
    } else if status == "manual_review" {
        Some(failure_reason(execution_log).unwrap_or_else(|| "manual_review".into()))
    } else {
        failure_reason(execution_log)
    }
}

pub fn folder_archive_failed_plans_count(conn: &Connection) -> Result<i64> {
    if !table_exists(conn, "folder_rename_plans")? {
        return Ok(0);
    }
    let rows: Vec<(String, String)> = query_vec_cached(
        conn,
        &format!("SELECT p.status, p.execution_log FROM folder_rename_plans p WHERE {ACTIVE_FAILURE_PLAN_PREDICATE}"),
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(rows
        .iter()
        .filter(|(s, l)| plan_failure(s, l).is_some())
        .count() as i64)
}

#[derive(Clone, Serialize)]
struct ErrorArtistEntry {
    artist_id: i64,
    artist_name: String,
    artist_path: String,
    error_count: i64,
    latest_at: f64,
    latest_plan_id: i64,
    reason: String,
    message: &'static str,
}

pub fn folder_error_artists(
    conn: &Connection,
    query: Option<&str>,
    sort: Option<&str>,
    offset: i64,
    limit: i64,
) -> Result<Value> {
    let escaped = escape_like(query.unwrap_or("").trim());
    let pat = format!("%{escaped}%");
    let rows = query_vec(
        conn,
        &format!(
            "SELECT p.id, p.artist_id, p.status, p.execution_log, p.created_at, p.updated_at, a.name, a.path
             FROM folder_rename_plans p JOIN artists a ON a.id=p.artist_id
             WHERE COALESCE(a.missing,0)=0 AND {ACTIVE_FAILURE_PLAN_PREDICATE}
               AND (?1='' OR LOWER(a.name) LIKE LOWER(?2) ESCAPE '\\' OR CAST(a.id AS TEXT) LIKE ?2 ESCAPE '\\')"
        ),
        params![escaped, pat],
        |r| {
            Ok((
                r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?,
                r.get::<_, String>(3)?, r.get::<_, Option<f64>>(4)?, r.get::<_, Option<f64>>(5)?,
                r.get::<_, String>(6)?, r.get::<_, String>(7)?,
            ))
        },
    )?;
    let mut grouped: HashMap<i64, ErrorArtistEntry> = HashMap::new();
    for (plan_id, artist_id, status, log, created, updated, artist_name, artist_path) in rows {
        let Some(reason) = plan_failure(&status, &log) else {
            continue;
        };
        let latest_at = updated.or(created).unwrap_or(0.0);
        grouped
            .entry(artist_id)
            .and_modify(|e| {
                e.error_count += 1;
                if (latest_at, plan_id) > (e.latest_at, e.latest_plan_id) {
                    (e.latest_at, e.latest_plan_id, e.message, e.reason) = (
                        latest_at,
                        plan_id,
                        archive_failure_message(&reason),
                        reason.clone(),
                    );
                }
            })
            .or_insert_with(|| ErrorArtistEntry {
                artist_id,
                artist_name,
                artist_path,
                error_count: 1,
                latest_at,
                latest_plan_id: plan_id,
                message: archive_failure_message(&reason),
                reason,
            });
    }
    let mut artists: Vec<ErrorArtistEntry> = grouped.into_values().collect();
    let by_count = sort.unwrap_or("recent") == "count";
    let key = |e: &ErrorArtistEntry| {
        (
            if by_count { -e.error_count } else { 0 },
            -e.latest_at,
            -e.latest_plan_id,
            -e.error_count,
            e.artist_id,
        )
    };
    artists.sort_by(|a, b| {
        key(a)
            .partial_cmp(&key(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let page_limit = limit.clamp(1, crate::MAX_ITEM_PAGE_LIMIT);
    let total = artists.len() as i64;
    let start = offset.max(0) as usize;
    let end = (start + page_limit as usize).min(artists.len());
    Ok(json!({
        "artists": artists.get(start..end).unwrap_or(&[]),
        "total": total, "offset": offset.max(0), "limit": page_limit, "has_more": end < artists.len(),
    }))
}

fn next_plan_failure_log(
    conn: &Connection,
    plan_id: i64,
    reason: &str,
    source: &str,
    target: &str,
    extra: Option<Value>,
) -> String {
    let existing = query_scalar::<String, _>(
        conn,
        "SELECT execution_log FROM folder_rename_plans WHERE id=?",
        params![plan_id],
    )
    .unwrap_or_else(|_| "[]".into());
    append_execution_log(
        &existing,
        failure_log_entry(reason, source, target, true, extra),
    )
}

fn demote_plan_with_log(
    conn: &Connection,
    plan_id: i64,
    status: &str,
    target: &str,
    reason: &str,
    source: &str,
) -> Result<()> {
    let log = next_plan_failure_log(conn, plan_id, reason, source, target, None);
    conn.execute(
        "UPDATE folder_rename_plans SET status=?, target_folder=?, confirmed_at=NULL, confirmation_source='', execution_log=?, updated_at=? WHERE id=?",
        params![status, target, log, now_unix_secs(), plan_id],
    )?;
    Ok(())
}

/// Record a failed attempt as manual review so automatic runs do not retry it.
pub(crate) fn record_plan_execution_failure(
    conn: &Connection,
    plan_id: i64,
    reason: &str,
    source: &str,
    target: &str,
    extra: Option<Value>,
) -> Result<()> {
    let log = next_plan_failure_log(conn, plan_id, reason, source, target, extra);
    conn.execute(
        "UPDATE folder_rename_plans SET status='manual_review', confirmed_at=NULL, confirmation_source='', execution_log=?, updated_at=? WHERE id=? AND status='confirmed'",
        params![log, now_unix_secs(), plan_id],
    )?;
    Ok(())
}

fn record_plan_failure_or_log(
    conn: &Connection,
    plan_id: i64,
    reason: &str,
    source: &str,
    target: &str,
    extra: Option<Value>,
) {
    if let Err(error) = record_plan_execution_failure(conn, plan_id, reason, source, target, extra)
    {
        log_error!(
            "folder archive: could not record plan {plan_id} failure ({reason}); \
             the plan stays confirmed and an automatic run may retry it: {error:#}"
        );
    }
}

fn record_undo_reconciliation_failure(
    conn: &Connection,
    plan_id: i64,
    source: &str,
    target: &str,
    backup: &str,
    error: &anyhow::Error,
    rollback_error: &std::io::Error,
) -> Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let (status, execution_log): (String, String) = tx.query_row(
        "SELECT status, execution_log FROM folder_rename_plans WHERE id=?",
        params![plan_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if status != "executed" {
        bail!("plan state changed while recording undo reconciliation failure");
    }
    let next_log = append_execution_log(
        &execution_log,
        failure_log_entry(
            "rollback_failed",
            source,
            target,
            false,
            Some(json!({
                "operation": "folder_rename_undo", "backup": backup,
                "error": error.to_string(), "rollback_error": rollback_error.to_string(),
            })),
        ),
    );
    let changed = tx.execute(
        "UPDATE folder_rename_plans SET status='manual_review', confirmed_at=NULL, confirmation_source='', execution_log=?, updated_at=?
         WHERE id=? AND status='executed' AND execution_log=?",
        params![next_log, now_unix_secs(), plan_id, execution_log],
    )?;
    if changed != 1 {
        bail!("plan state changed while recording undo reconciliation failure");
    }
    tx.commit()?;
    Ok(())
}

/// Clear stale confirmation on unexecuted plans whose source folder items had dates/tags changed.
pub fn invalidate_plans_after_item_date_change(
    conn: &Connection,
    artist_id: i64,
    folders: &[String],
) -> Result<i64> {
    if folders.is_empty() {
        return Ok(0);
    }
    let mut vals: Vec<rusqlite::types::Value> = vec![
        rusqlite::types::Value::Real(now_unix_secs()),
        rusqlite::types::Value::Integer(artist_id),
    ];
    vals.extend(
        folders
            .iter()
            .map(|f| rusqlite::types::Value::Text(f.clone())),
    );
    let affected = conn.execute(
        &format!(
            "UPDATE folder_rename_plans SET confirmed_at=NULL, confirmation_source='',
                 status=CASE WHEN status='confirmed' THEN 'ready' ELSE status END,
                 target_folder=CASE WHEN status='confirmed' THEN '' ELSE target_folder END, updated_at=?
             WHERE artist_id=? AND source_folder IN ({}) AND status NOT IN ('executed','reverted')",
            sql_placeholders(folders.len())
        ),
        rusqlite::params_from_iter(vals.iter()),
    )?;
    Ok(affected as i64)
}

fn effective_date_key(raw: &str) -> Option<String> {
    let d: String = raw.trim().chars().filter(char::is_ascii_digit).collect();
    if d.len() >= 8 {
        Some(format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..8]))
    } else if d.len() == 6 {
        Some(format!("{}-{}", &d[..4], &d[4..]))
    } else {
        None
    }
}

fn date_head_from_raw(raw: &str) -> Option<String> {
    let head = raw.get(..10).unwrap_or(raw);
    if head.len() < 7 || !head.chars().all(|c| c.is_ascii_digit() || c == '-') {
        return None;
    }
    crate::media_type::extract_date_value_from_folder(head)
        .or_else(|| {
            (head.len() >= 8 && head.bytes().all(|b| b.is_ascii_digit()))
                .then(|| crate::media_type::extract_date_value_from_folder(&head[..8]))
                .flatten()
        })
        .map(|v| v.raw)
}

fn for_each_artist_item_date(
    conn: &Connection,
    artist_id: i64,
    artist_path: &str,
    mut visit: impl FnMut(String, String),
) -> Result<()> {
    type Row = (String, String, Option<String>, String, String);
    let rows: Vec<Row> = query_vec_cached(
        conn,
        "SELECT file_path, folder_name, manual_date, COALESCE(detected_date, ''), COALESCE(date, '')
         FROM items WHERE artist_id=? AND missing=0",
        params![artist_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    for (fp, fnm, manual, detected, legacy) in rows {
        if let Some(folder) = source_folder_for_item(artist_path, &fp, &fnm) {
            let raw = effective_display_date(&detected, manual.as_deref(), &legacy);
            if let Some(date) = effective_date_key(&raw) {
                visit(folder, date);
            }
        }
    }
    Ok(())
}

fn relocate_folder_map(
    map: &mut HashMap<String, Vec<String>>,
    source: &str,
    target: &str,
    sort: bool,
) {
    let src_p = format!("{source}/");
    let moved: Vec<String> = map
        .keys()
        .filter(|k| k.as_str() == source || k.starts_with(&src_p))
        .cloned()
        .collect();
    for old in moved {
        if let Some(vals) = map.remove(&old) {
            let key = if old == source {
                target.to_string()
            } else {
                format!("{target}{}", &old[source.len()..])
            };
            let dst = map.entry(key).or_default();
            for v in vals {
                if !dst.contains(&v) {
                    dst.push(v);
                }
            }
            if sort {
                dst.sort();
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct ItemDatesByFolder {
    by_folder: HashMap<String, Vec<String>>,
}

impl ItemDatesByFolder {
    pub(crate) fn build(conn: &Connection, artist_id: i64) -> Result<Self> {
        let mut by_folder: HashMap<String, Vec<String>> = HashMap::new();
        if !table_exists(conn, "items")? {
            return Ok(Self { by_folder });
        }
        let artist_path = artist_plan_path(conn, artist_id)?;
        for_each_artist_item_date(conn, artist_id, &artist_path, |folder, date| {
            let dates = by_folder.entry(folder).or_default();
            if !dates.contains(&date) {
                dates.push(date);
            }
        })?;
        Ok(Self { by_folder })
    }

    pub(crate) fn empty() -> Self {
        Self::default()
    }

    pub(crate) fn get(&self, folder: &str) -> Vec<String> {
        self.by_folder.get(folder).cloned().unwrap_or_default()
    }

    pub(crate) fn relocate_folder(&mut self, source: &str, target: &str) {
        relocate_folder_map(&mut self.by_folder, source, target, false);
    }
}

fn load_artist_tag_names(conn: &Connection, artist_id: i64) -> Result<HashMap<i64, String>> {
    Ok(query_vec(
        conn,
        "SELECT id, name FROM tags WHERE artist_id=?",
        params![artist_id],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
    )?
    .into_iter()
    .filter(|(_, n)| !n.is_empty())
    .collect())
}

fn resolve_tag_names(names: &HashMap<i64, String>, ids: &[i64]) -> Vec<String> {
    ids.iter().filter_map(|id| names.get(id).cloned()).collect()
}

#[derive(Default)]
pub(crate) struct FolderTagsByArtist {
    artist_id: Option<i64>,
    tag_names: HashMap<i64, String>,
    by_folder: HashMap<String, Vec<String>>,
}

impl FolderTagsByArtist {
    pub(crate) fn empty() -> Self {
        Self::default()
    }

    pub(crate) fn build(conn: &Connection, artist_id: i64) -> Result<Self> {
        let has_tags = table_exists(conn, "tags")?;
        let tag_names = if has_tags {
            load_artist_tag_names(conn, artist_id)?
        } else {
            HashMap::new()
        };
        if !has_tags || !table_exists(conn, "item_tags")? || !table_exists(conn, "items")? {
            return Ok(Self {
                artist_id: has_tags.then_some(artist_id),
                tag_names,
                by_folder: HashMap::new(),
            });
        }
        let artist_path = artist_plan_path(conn, artist_id)?;
        let rows: Vec<(String, String, String)> = query_vec_cached(
            conn,
            "SELECT i.file_path, i.folder_name, t.name FROM items i
             JOIN item_tags it ON it.item_id=i.id JOIN tags t ON t.id=it.tag_id
             WHERE i.artist_id=? AND i.missing=0 ORDER BY t.name",
            params![artist_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let mut sets: HashMap<String, BTreeSet<String>> = HashMap::new();
        for (fp, fnm, name) in rows {
            if let Some(folder) = source_folder_for_item(&artist_path, &fp, &fnm) {
                sets.entry(folder).or_default().insert(name);
            }
        }
        let by_folder = sets
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect();
        Ok(Self {
            artist_id: Some(artist_id),
            tag_names,
            by_folder,
        })
    }

    pub(crate) fn plan_tags(
        &self,
        artist_id: i64,
        folder: &str,
        selected_json: &str,
    ) -> Vec<String> {
        let ids: Vec<i64> = serde_json::from_str(selected_json).unwrap_or_default();
        if !ids.is_empty() {
            return if self.artist_id == Some(artist_id) {
                resolve_tag_names(&self.tag_names, &ids)
            } else {
                Vec::new()
            };
        }
        self.by_folder.get(folder).cloned().unwrap_or_default()
    }

    pub(crate) fn relocate_folder(&mut self, source: &str, target: &str) {
        relocate_folder_map(&mut self.by_folder, source, target, true);
    }
}

pub(crate) fn source_folder_for_item(
    artist_path: &str,
    file_path: &str,
    folder_name: &str,
) -> Option<String> {
    let from_path = crate::item_dates::item_date_folder_name(artist_path, file_path);
    (!from_path.is_empty())
        .then(|| validate_relative_folder(&from_path).ok())
        .flatten()
        .or_else(|| validate_relative_folder(folder_name).ok())
}

/// The plan key for an artist-relative directory (never its parent).
pub fn source_folder_for_dir(artist_path: &str, dir_path: &str) -> Option<String> {
    let artist_norm = artist_path.replace('\\', "/");
    let artist_base = artist_norm.trim_end_matches('/');
    if artist_base.is_empty() {
        return None;
    }
    let dir_norm = dir_path.replace('\\', "/");
    let rest = dir_norm
        .trim_end_matches('/')
        .strip_prefix(artist_base)?
        .strip_prefix('/')?
        .trim_matches('/');
    (!rest.is_empty())
        .then(|| validate_relative_folder(rest).ok())
        .flatten()
}

fn artist_plan_path(conn: &Connection, artist_id: i64) -> Result<String> {
    Ok(query_scalar_opt(
        conn,
        "SELECT path FROM artists WHERE id=?",
        params![artist_id],
    )?
    .unwrap_or_default())
}

fn archive_profile_for_artist(conn: &Connection, artist_id: i64) -> Result<(Value, String)> {
    archive_format::profile_for_artist(&archive_profiles::load(conn)?, artist_id)
}

fn is_suffixed_archive_target(target: &str, requested_target: &str) -> bool {
    target
        .strip_prefix(requested_target)
        .and_then(|s| s.strip_prefix(" (")?.strip_suffix(')'))
        .and_then(|n| n.parse::<usize>().ok())
        .is_some_and(|n| n >= 2)
}

const DISCOVERED_ITEM_COLS: &str =
    "i.id, i.file_path, i.file_name, i.folder_name, i.manual_date, COALESCE(i.detected_date, ''), COALESCE(i.date, '')";
const ITEM_TAGS_SUBQUERY: &str =
    "(SELECT json_group_array(it.tag_id) FROM (SELECT it.tag_id FROM item_tags it WHERE it.item_id=i.id ORDER BY it.tag_id) it)";

#[derive(Clone, Debug)]
struct DiscoveredFolderItem {
    id: i64,
    file_path: String,
    file_name: String,
    folder_name: String,
    manual_date: Option<String>,
    detected_date: String,
    legacy_date: String,
    tags: Vec<i64>,
}

impl DiscoveredFolderItem {
    fn from_row(r: &rusqlite::Row<'_>, with_tags: bool) -> rusqlite::Result<Self> {
        let tags = if with_tags {
            r.get::<_, Option<String>>(7)?
                .and_then(|v| serde_json::from_str(&v).ok())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        Ok(Self {
            id: r.get(0)?,
            file_path: r.get(1)?,
            file_name: r.get(2)?,
            folder_name: r.get(3)?,
            manual_date: r.get(4)?,
            detected_date: r.get(5)?,
            legacy_date: r.get(6)?,
            tags,
        })
    }

    fn raw_date(&self) -> String {
        effective_display_date(
            &self.detected_date,
            self.manual_date.as_deref(),
            &self.legacy_date,
        )
    }

    fn render_target(
        &self,
        profile: &Value,
        artist: (i64, &str),
        source: &str,
        raw_date: &str,
        tags: Vec<String>,
        index: usize,
    ) -> Result<String> {
        let ext = Path::new(&self.file_name)
            .extension()
            .and_then(|e| e.to_str());
        let ctx =
            RenderContext::for_archive(artist.1, raw_date, tags, &self.file_name, source, index)
                .with_ids(artist.0, self.id)
                .with_ext(ext);
        Ok(archive_format::render_profile(profile, &ctx)?.target_folder)
    }
}

#[derive(Clone, Debug)]
struct SplitFileMove {
    item_id: i64,
    source_db: String,
    target_db: String,
    source: PathBuf,
    target: PathBuf,
    target_folder: String,
    already_moved: bool,
}

fn source_folder_items(
    conn: &Connection,
    artist_id: i64,
    artist_path: &str,
    source_folder: &str,
) -> Result<Vec<DiscoveredFolderItem>> {
    let prefix = format!("{}/", folder_db_path(artist_path, source_folder));
    let tags_sub = if table_exists(conn, "item_tags").unwrap_or(false) {
        ITEM_TAGS_SUBQUERY
    } else {
        "'[]'"
    };
    let rows = query_vec(
        conn,
        &format!(
            "SELECT {DISCOVERED_ITEM_COLS}, {tags_sub} FROM items i
             WHERE i.artist_id=? AND COALESCE(i.missing, 0)=0
               AND instr(REPLACE(i.file_path, '\\', '/'), ?)=1 ORDER BY i.id"
        ),
        params![artist_id, prefix],
        |r| DiscoveredFolderItem::from_row(r, true),
    )?;
    Ok(rows
        .into_iter()
        .filter(|it| {
            source_folder_for_item(artist_path, &it.file_path, &it.folder_name).as_deref()
                == Some(source_folder)
        })
        .collect())
}

fn build_split_actions(
    conn: &Connection,
    artist_id: i64,
    artist: &str,
    profile: &Value,
    source_folder: &str,
    items: &[DiscoveredFolderItem],
) -> Result<(String, bool)> {
    let (mut actions, mut missing_date) = (Vec::new(), false);
    let tag_names_map = load_artist_tag_names(conn, artist_id)?;
    for (index, item) in items.iter().filter(|it| !it.tags.is_empty()).enumerate() {
        let raw_date = item.raw_date();
        if effective_date_key(&raw_date).is_none() {
            missing_date = true;
            continue;
        }
        let tag_names = resolve_tag_names(&tag_names_map, &item.tags);
        if tag_names.is_empty() {
            continue;
        }
        let target_folder = item.render_target(
            profile,
            (artist_id, artist),
            source_folder,
            &raw_date,
            tag_names,
            index + 1,
        )?;
        actions.push(json!({
            "item_id": item.id, "source_file_path": item.file_path,
            "source_relative_path": item.file_name, "target_folder": target_folder,
            "target_relative_path": item.file_name, "format_index": index + 1,
        }));
    }
    actions.sort_by(|l, r| {
        l["target_folder"]
            .as_str()
            .cmp(&r["target_folder"].as_str())
            .then_with(|| {
                l["source_relative_path"]
                    .as_str()
                    .cmp(&r["source_relative_path"].as_str())
            })
    });
    Ok((Value::Array(actions).to_string(), missing_date))
}

fn split_actions_complete(
    conn: &Connection,
    artist_id: i64,
    source_folder: &str,
    split_actions: &str,
) -> Result<bool> {
    let action_ids: HashSet<i64> = parse_json_array(split_actions)
        .into_iter()
        .filter_map(|a| a["item_id"].as_i64())
        .collect();
    if action_ids.is_empty() {
        return Ok(false);
    }
    let artist_path = artist_plan_path(conn, artist_id)?;
    let rows: Vec<(i64, String, String)> = query_vec(
        conn,
        "SELECT i.id, i.file_path, i.folder_name FROM items i
         WHERE i.artist_id=? AND COALESCE(i.missing, 0)=0
           AND EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id=i.id)",
        params![artist_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let tagged_ids: HashSet<i64> = rows
        .into_iter()
        .filter(|(_, fp, fnm)| {
            source_folder_for_item(&artist_path, fp, fnm).as_deref() == Some(source_folder)
        })
        .map(|(id, ..)| id)
        .collect();
    Ok(action_ids == tagged_ids)
}

fn split_failure_reason(error: &anyhow::Error) -> &'static str {
    const REASONS: &str = "backup_failed source_missing target_exists bad_folder_path \
        db_update_failed rollback_failed outside_artist stale_split_plan missing_split_actions";
    let msg = error.to_string();
    REASONS
        .split(' ')
        .find(|r| msg.starts_with(r))
        .unwrap_or("execution_failed")
}

fn prepare_split_file_moves(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    artist_path: &str,
    source_folder: &str,
    split_actions: &str,
) -> Result<Vec<SplitFileMove>> {
    let raw_actions = parse_json_array(split_actions);
    ensure!(!raw_actions.is_empty(), "missing_split_actions");
    let artist_root = roots.map_to_real(artist_path)?;
    ensure!(
        artist_root.is_dir() && path_under_authorized_roots(&artist_root, roots),
        "outside_artist"
    );
    let artist_canon = safe_canonicalize(&artist_root).unwrap_or_else(|_| artist_root.clone());
    let source_folder =
        validate_relative_folder(source_folder).map_err(|_| anyhow!("bad_folder_path"))?;
    let artist: String = query_scalar(
        conn,
        "SELECT name FROM artists WHERE id=?",
        params![artist_id],
    )
    .map_err(|_| anyhow!("stale_split_plan"))?;
    let (profile, _) =
        archive_profile_for_artist(conn, artist_id).map_err(|_| anyhow!("stale_split_plan"))?;
    let tag_names_map = load_artist_tag_names(conn, artist_id)?;
    let (mut targets, mut moves) = (HashSet::new(), Vec::with_capacity(raw_actions.len()));
    let mut item_stmt = conn.prepare_cached(&format!(
        "SELECT {DISCOVERED_ITEM_COLS}, {ITEM_TAGS_SUBQUERY}
         FROM items i WHERE i.id=? AND i.artist_id=? AND COALESCE(i.missing, 0)=0"
    ))?;
    let mut occ_stmt = conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM items WHERE id!=? AND COALESCE(missing, 0)=0 AND file_path IN (?, ?))",
    )?;

    for raw in raw_actions {
        let item_id = raw["item_id"]
            .as_i64()
            .filter(|id| *id > 0)
            .ok_or_else(|| anyhow!("stale_split_plan"))?;
        let target_folder = validate_fixed(
            raw["target_folder"]
                .as_str()
                .ok_or_else(|| anyhow!("bad_folder_path"))?,
        )?;
        let item = item_stmt
            .query_row(params![item_id, artist_id], |r| {
                DiscoveredFolderItem::from_row(r, true)
            })
            .optional()?
            .ok_or_else(|| anyhow!("source_missing"))?;
        if source_folder_for_item(artist_path, &item.file_path, &item.folder_name).as_deref()
            != Some(source_folder.as_str())
            || raw["source_file_path"]
                .as_str()
                .is_some_and(|saved| saved != item.file_path)
        {
            bail!("stale_split_plan");
        }
        let target_rel = validate_fixed(
            raw["target_relative_path"]
                .as_str()
                .unwrap_or(&item.file_name),
        )?;
        let raw_date = item.raw_date();
        effective_date_key(&raw_date).ok_or_else(|| anyhow!("stale_split_plan"))?;
        let tag_names = resolve_tag_names(&tag_names_map, &item.tags);
        let idx = raw["format_index"].as_u64().unwrap_or(1) as usize;
        if tag_names.is_empty()
            || item.render_target(
                &profile,
                (artist_id, &artist),
                &source_folder,
                &raw_date,
                tag_names,
                idx,
            )? != target_folder
        {
            bail!("stale_split_plan");
        }
        let source = roots.map_to_real(&item.file_path)?;
        let target_db = slash(
            &PathBuf::from(artist_path)
                .join(&target_folder)
                .join(&target_rel),
        );
        let target = roots.map_to_real(&target_db)?;
        let already_moved = if source == target {
            source.is_file()
        } else {
            !source.is_file() && std::fs::symlink_metadata(&source).is_err() && target.is_file()
        };
        if !already_moved {
            ensure!(source.is_file(), "source_missing");
            if !path_under_artist_canon(&source, &artist_canon)
                || !path_within_artist_canon(
                    target.parent().unwrap_or(&target),
                    &artist_canon,
                    true,
                )
            {
                bail!("outside_artist");
            }
            ensure!(!target.exists(), "target_exists");
        }
        let target_real = slash(&target);
        let occupied: bool =
            occ_stmt.query_row(params![item_id, target_db, target_real], |r| r.get(0))?;
        ensure!(!occupied && targets.insert(target_real), "target_exists");
        moves.push(SplitFileMove {
            item_id,
            source_db: item.file_path,
            target_db,
            source,
            target,
            target_folder,
            already_moved,
        });
    }
    Ok(moves)
}

/// Remove empty parent directories (pre-checking entries so non-empty dirs are never deleted).
fn remove_empty_parents(paths: impl IntoIterator<Item = PathBuf>, artist_root: &Path) {
    let mut dirs: Vec<PathBuf> = paths
        .into_iter()
        .filter_map(|p| p.parent().map(Path::to_path_buf))
        .collect();
    dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    dirs.dedup();
    for mut dir in dirs {
        while dir != artist_root && dir.starts_with(artist_root) {
            if !directory_is_empty(&dir) || std::fs::remove_dir(&dir).is_err() {
                break;
            }
            let Some(parent) = dir.parent() else { break };
            dir = parent.to_path_buf();
        }
    }
}

fn is_harmless_junk_entry(entry_name: &str) -> bool {
    const JUNK: &str = ".ds_store thumbs.db desktop.ini ehthumbs.db ehthumbs_vista.db \
        @eadir @synoresource @synoeastream .spotlight-v100 .trashes .fseventsd";
    let lower = entry_name.to_ascii_lowercase();
    JUNK.split(' ').any(|k| k == lower) || lower.starts_with("._")
}

fn directory_is_empty(path: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(path) else {
        return false;
    };
    let mut junk = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { return false };
        if is_harmless_junk_entry(&entry.file_name().to_string_lossy()) {
            junk.push(entry.path());
        } else {
            return false;
        }
    }
    for p in junk {
        let _ = if p.is_dir() {
            std::fs::remove_dir_all(&p)
        } else {
            std::fs::remove_file(&p)
        };
    }
    true
}

fn rollback_split_moves(moved: &[SplitFileMove], roots: &MediaRoots) -> Result<()> {
    let failures: Vec<String> = moved
        .iter()
        .rev()
        .filter_map(|f| {
            move_file_from_authorized_path_no_overwrite(&f.target, &f.source, roots)
                .err()
                .map(|e| e.to_string())
        })
        .collect();
    ensure!(
        failures.is_empty(),
        "rollback_failed: {}",
        failures.join("; ")
    );
    Ok(())
}

fn resolve_split_status(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    artist_id: i64,
    artist_path: &str,
    source_folder: &str,
    split_actions: &str,
    all_dated: bool,
) -> Result<&'static str> {
    if !all_dated || !split_actions_complete(conn, artist_id, source_folder, split_actions)? {
        return Ok("needs_date");
    }
    Ok(
        if roots.is_some_and(|r| {
            prepare_split_file_moves(
                conn,
                r,
                artist_id,
                artist_path,
                source_folder,
                split_actions,
            )
            .is_err()
        }) {
            "manual_review"
        } else {
            "ready"
        },
    )
}

pub fn recompute_artist_plan_targets(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    artist_id: i64,
) -> Result<usize> {
    recompute_artist_plan_targets_inner(conn, roots, artist_id, true)
}

fn recompute_artist_plan_targets_inner(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    artist_id: i64,
    ensure_schema: bool,
) -> Result<usize> {
    if ensure_schema {
        ensure_folder_schema(conn)?;
    }
    let (artist_path, artist_name) = artist_path_and_name(conn, artist_id)?.unwrap_or_default();
    let (archive_profile, profile_source) = archive_profile_for_artist(conn, artist_id)?;
    let tag_tables_ready = table_exists(conn, "tags").unwrap_or(false)
        && table_exists(conn, "item_tags").unwrap_or(false);
    let requires_tags = tag_tables_ready
        && archive_profile["template"]
            .as_str()
            .map(|t| t.contains("{tags}"))
            .unwrap_or(true);
    let artist_root = roots.and_then(|r| {
        r.map_to_real(&artist_path)
            .ok()
            .filter(|root| path_under_authorized_roots(root, r))
    });
    let strat = archive_profile["collision_strategy"].as_str();
    let (suffix_col, merge_targets) = (strat == Some("suffix"), strat == Some("merge"));
    type PlanRow = (i64, String, String, String, String, String, String, String);
    let plans: Vec<PlanRow> = query_vec_cached(
        conn,
        "SELECT id, source_folder, original_title, selected_tag_ids, plan_kind, split_actions, format_snapshot, parsed_date
         FROM folder_rename_plans WHERE artist_id=? AND status NOT IN ('confirmed','executed','reverted') ORDER BY id",
        params![artist_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)),
    )?;
    if plans.is_empty() {
        return Ok(0);
    }
    let item_dates = ItemDatesByFolder::build(conn, artist_id)?;
    let folder_tags = FolderTagsByArtist::build(conn, artist_id)?;
    let base_snap = archive_format::rule_snapshot(&archive_profile, &profile_source);
    let mut seen_targets = HashSet::new();
    let mut writes = Vec::with_capacity(plans.len());
    let split_st = |src: &str, act: &str, dated: bool| {
        resolve_split_status(conn, roots, artist_id, &artist_path, src, act, dated)
    };

    for (
        plan_id,
        source_folder,
        original_title,
        selected_json,
        plan_kind,
        split_actions,
        existing_snap,
        parsed_date,
    ) in plans
    {
        let mut snap = base_snap.clone();
        if let Some(keep) = serde_json::from_str::<Value>(&existing_snap)
            .ok()
            .and_then(|v| v.get("keep_together").cloned())
        {
            if let Some(obj) = snap.as_object_mut() {
                obj.insert("keep_together".into(), keep);
            }
        }
        let snapshot = snap.to_string();

        if plan_kind == "split_by_tag" {
            let st = split_st(&source_folder, &split_actions, true)?;
            writes.push((plan_id, String::new(), st, None, None, snapshot, false));
            continue;
        }
        let mut dates = item_dates.get(&source_folder);
        if dates.is_empty() && !parsed_date.is_empty() {
            if let Some(k) = effective_date_key(&parsed_date) {
                dates.push(k);
            }
        }
        let tags = folder_tags.plan_tags(artist_id, &source_folder, &selected_json);
        let mut target = if (requires_tags && tags.is_empty()) || dates.len() != 1 {
            String::new()
        } else {
            let ctx = RenderContext::for_archive(
                &artist_name,
                &dates[0],
                tags.clone(),
                &original_title,
                &source_folder,
                plan_id as usize,
            )
            .with_ids(artist_id, plan_id);
            archive_format::render_profile(&archive_profile, &ctx)?.target_folder
        };
        if suffix_col && !target.is_empty() && target != source_folder {
            let requested = target.clone();
            let mut n = 2usize;
            if is_suffixed_archive_target(&source_folder, &requested) {
                target = suffixed_target(&requested, n);
            }
            while seen_targets.contains(&target.to_ascii_lowercase())
                || (target != source_folder
                    && artist_root
                        .as_ref()
                        .is_some_and(|r| r.join(&target).exists()))
            {
                target = suffixed_target(&requested, n);
                n += 1;
            }
        }
        if tag_tables_ready && merge_targets && !target.is_empty() && target != source_folder {
            let items = source_folder_items(conn, artist_id, &artist_path, &source_folder)?;
            let (merge_actions, missing_date) = build_split_actions(
                conn,
                artist_id,
                &artist_name,
                &archive_profile,
                &source_folder,
                &items,
            )?;
            let st = split_st(&source_folder, &merge_actions, !missing_date)?;
            writes.push((
                plan_id,
                String::new(),
                st,
                Some("split_by_tag"),
                Some(merge_actions),
                snapshot,
                false,
            ));
            continue;
        }
        if !target.is_empty() {
            seen_targets.insert(target.to_ascii_lowercase());
        }
        let status = if requires_tags && tags.is_empty() {
            "needs_tags"
        } else if dates.is_empty() {
            "needs_date"
        } else if dates.len() > 1 {
            "date_conflict"
        } else if let Some(roots) = roots {
            if target.is_empty() {
                "needs_date"
            } else {
                match evaluate_plan_paths(roots, artist_id, &artist_path, &source_folder, &target) {
                    Ok(c) if source_folder == target && c.source_exists => "aligned",
                    Ok(c)
                        if c.reason.as_deref() != Some("bad_folder_path")
                            && !c.source_exists
                            && !c.target_exists
                            && artist_root.is_some() =>
                    {
                        "stale"
                    }
                    Ok(c) if c.reason.is_some() => "manual_review",
                    Ok(_) => "ready",
                    Err(_) => "manual_review",
                }
            }
        } else if source_folder == target {
            "aligned"
        } else {
            "ready"
        };
        writes.push((plan_id, target, status, None, None, snapshot, true));
    }

    let ts = now_unix_secs();
    let tx = crate::db::begin_immediate_tx(conn)?;
    let mut changed = 0usize;
    {
        let mut stmt = tx.prepare_cached(
            "UPDATE folder_rename_plans
             SET target_folder=?1, status=?2, plan_kind=COALESCE(?3, plan_kind), split_actions=COALESCE(?4, split_actions),
                 confirmed_at=NULL, confirmation_source='', format_snapshot=?5,
                 execution_log=CASE WHEN ?6 AND ?2 IN ('needs_tags','aligned','stale')
                      AND execution_log NOT LIKE '%\"reason\":\"rollback_failed\"%' THEN '[]' ELSE execution_log END,
                 updated_at=?7
             WHERE id=?8 AND status NOT IN ('confirmed','executed','reverted')",
        )?;
        for (id, target, status, kind, actions, snap, clear_log) in writes {
            changed += stmt.execute(params![
                target, status, kind, actions, snap, clear_log, ts, id
            ])?;
        }
    }
    tx.commit()?;
    Ok(changed)
}

pub fn auto_discover_artist_folder_plans(conn: &Connection, artist_id: i64) -> Result<()> {
    auto_discover_artist_folder_plans_inner(conn, artist_id, true)
}

fn auto_discover_artist_folder_plans_inner(
    conn: &Connection,
    artist_id: i64,
    ensure_schema: bool,
) -> Result<()> {
    if ensure_schema {
        ensure_folder_schema(conn)?;
    }
    if query_scalar::<i64, _>(conn, "PRAGMA query_only", []).unwrap_or(0) != 0
        || !table_exists(conn, "tags")?
        || !table_exists(conn, "item_tags")?
    {
        return Ok(());
    }
    let (artist_path, artist_name) =
        artist_path_and_name(conn, artist_id)?.ok_or_else(|| anyhow!("artist not found"))?;
    let (archive_profile, _) = archive_profile_for_artist(conn, artist_id)?;

    let mut tags_by_item: HashMap<i64, Vec<i64>> = HashMap::new();
    for (item_id, tag_id) in query_vec_cached(
        conn,
        "SELECT it.item_id, it.tag_id FROM item_tags it JOIN items i ON i.id = it.item_id
         WHERE i.artist_id=? AND i.missing=0 ORDER BY it.item_id, it.tag_id",
        params![artist_id],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
    )? {
        tags_by_item.entry(item_id).or_default().push(tag_id);
    }

    let discovered = query_vec_cached(
        conn,
        &format!("SELECT {DISCOVERED_ITEM_COLS} FROM items i WHERE i.artist_id=? AND i.missing=0 ORDER BY i.id"),
        params![artist_id],
        |r| DiscoveredFolderItem::from_row(r, false),
    )?;
    let mut folders = BTreeMap::<String, (String, Vec<DiscoveredFolderItem>)>::new();
    for mut item in discovered {
        if let Some(tags) = tags_by_item.remove(&item.id) {
            item.tags = tags;
        }
        let Some(folder) = source_folder_for_item(&artist_path, &item.file_path, &item.folder_name)
        else {
            continue;
        };
        let entry = folders
            .entry(folder)
            .or_insert_with(|| (item.legacy_date.clone(), Vec::new()));
        if item.legacy_date < entry.0 {
            entry.0 = item.legacy_date.clone();
        }
        entry.1.push(item);
    }

    let legacy_to_delete: Vec<String> = folders
        .keys()
        .filter(|f| f.contains('/'))
        .filter_map(|f| {
            let leaf = f.rsplit('/').next().unwrap_or(f);
            (!folders.contains_key(leaf)).then(|| leaf.to_string())
        })
        .collect();
    let existing: HashMap<String, (String, String)> = query_vec_cached(
        conn,
        "SELECT source_folder, status, format_snapshot FROM folder_rename_plans WHERE artist_id=?",
        params![artist_id],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                (r.get::<_, String>(1)?, r.get::<_, String>(2)?),
            ))
        },
    )?
    .into_iter()
    .collect();

    let mut upserts = Vec::with_capacity(folders.len());
    for (folder, (min_date, items)) in folders {
        if folder.trim().is_empty() || items.is_empty() {
            continue;
        }
        let ex = existing.get(&folder);
        if ex.is_some_and(|(st, _)| matches!(st.as_str(), "confirmed" | "executed" | "reverted")) {
            continue;
        }
        let parsed_date = Some(crate::media_type::extract_date_from_folder(&folder))
            .filter(|d| !d.is_empty())
            .or_else(|| date_head_from_raw(&min_date))
            .or_else(|| {
                items.iter().find_map(|it| {
                    [
                        it.manual_date.as_deref().unwrap_or(""),
                        &it.detected_date,
                        &it.legacy_date,
                    ]
                    .into_iter()
                    .find(|s| !s.is_empty())
                    .and_then(date_head_from_raw)
                })
            })
            .unwrap_or_default();
        let keep_together = ex
            .and_then(|(_, snap)| serde_json::from_str::<Value>(snap).ok())
            .and_then(|v| v["keep_together"].as_bool())
            .unwrap_or(false);
        let (plan_kind, tag_json, split_actions, initial_status) =
            if !items.iter().any(|it| !it.tags.is_empty()) {
                ("rename_folder", "[]".into(), "[]".into(), "needs_tags")
            } else {
                let (mut groups, mut union_set) = (BTreeSet::new(), BTreeSet::new());
                for it in items.iter().filter(|it| !it.tags.is_empty()) {
                    groups.insert((effective_date_key(&it.raw_date()), it.tags.clone()));
                    union_set.extend(it.tags.iter().copied());
                }
                let split_needed = !keep_together
                    && (items.iter().any(|it| it.tags.is_empty()) || groups.len() > 1);
                let (actions, missing_date) = if split_needed {
                    build_split_actions(
                        conn,
                        artist_id,
                        &artist_name,
                        &archive_profile,
                        &folder,
                        &items,
                    )?
                } else {
                    ("[]".into(), false)
                };
                (
                    if split_needed {
                        "split_by_tag"
                    } else {
                        "rename_folder"
                    },
                    serde_json::to_string(&union_set.into_iter().collect::<Vec<_>>())?,
                    actions,
                    if missing_date { "needs_date" } else { "draft" },
                )
            };
        upserts.push((
            folder,
            parsed_date,
            tag_json,
            initial_status,
            items.len() as i64,
            plan_kind,
            split_actions,
        ));
    }

    if !legacy_to_delete.is_empty() || !upserts.is_empty() {
        let ts = now_unix_secs();
        let tx = crate::db::begin_immediate_tx(conn)?;
        {
            if !legacy_to_delete.is_empty() {
                let mut del = tx.prepare_cached(
                    "DELETE FROM folder_rename_plans
                     WHERE artist_id=?1 AND status NOT IN ('confirmed','executed','reverted') AND source_folder=?2",
                )?;
                for legacy in &legacy_to_delete {
                    del.execute(params![artist_id, legacy])?;
                }
            }
            let mut upsert = tx.prepare_cached(
                "INSERT INTO folder_rename_plans
                 (artist_id, source_folder, original_folder_name, original_title, parsed_date,
                  selected_tag_ids, status, file_count, target_folder, execution_log, plan_kind,
                  split_actions, confirmation_source, updated_at)
                 VALUES (?1, ?2, ?2, ?2, ?3, ?4, ?5, ?6, '', '[]', ?7, ?8, '', ?9)
                 ON CONFLICT(artist_id, source_folder) DO UPDATE SET
                   selected_tag_ids=excluded.selected_tag_ids,
                   parsed_date=CASE WHEN folder_rename_plans.parsed_date='' THEN excluded.parsed_date ELSE folder_rename_plans.parsed_date END,
                   file_count=excluded.file_count, status=excluded.status, target_folder='',
                   plan_kind=excluded.plan_kind, split_actions=excluded.split_actions,
                   execution_log=CASE WHEN excluded.status='needs_tags'
                        AND folder_rename_plans.execution_log NOT LIKE '%\"reason\":\"rollback_failed\"%'
                       THEN '[]' ELSE folder_rename_plans.execution_log END,
                   updated_at=excluded.updated_at
                 WHERE folder_rename_plans.status NOT IN ('confirmed','executed','reverted')",
            )?;
            for (folder, date, tags, status, count, kind, actions) in upserts {
                let _ = upsert.execute(params![
                    artist_id, folder, date, tags, status, count, kind, actions, ts
                ]);
            }
        }
        tx.commit()?;
    }
    Ok(())
}

/// List folder rename plans (`refresh=false` is strictly read-only).
pub fn list_folder_renames(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    artist_id: Option<i64>,
    refresh: bool,
) -> Result<Value> {
    if let Some(aid) = artist_id.filter(|_| refresh) {
        if let Err(e) = auto_discover_artist_folder_plans(conn, aid) {
            log_error!("folder rename auto-discover failed for artist {aid}: {e:#}");
        }
        if let Err(e) = recompute_artist_plan_targets(conn, roots, aid) {
            log_error!("folder rename target recompute failed for artist {aid}: {e:#}");
        }
    }
    const BASE_SELECT: &str =
        "SELECT id, artist_id, source_folder, target_folder, status, plan_kind, file_count,
                selected_tag_ids, parsed_date, execution_log, confirmed_at, executed_at, split_actions
         FROM folder_rename_plans";
    let (mut plans, total, truncated) = if let Some(aid) = artist_id {
        let plans = query_vec_cached(
            conn,
            &format!("{BASE_SELECT} WHERE artist_id=? AND status!='stale' ORDER BY id DESC"),
            params![aid],
            map_plan,
        )?;
        let len = plans.len() as i64;
        (plans, len, false)
    } else {
        let plans = query_vec_cached(
            conn,
            &format!(
                "{BASE_SELECT} WHERE status!='stale' ORDER BY id DESC LIMIT {}",
                crate::MAX_PAGINATION_LIMIT
            ),
            [],
            map_plan,
        )?;
        let total: i64 = query_scalar(
            conn,
            "SELECT COUNT(*) FROM folder_rename_plans WHERE status!='stale'",
            [],
        )?;
        let truncated = total > plans.len() as i64;
        (plans, total, truncated)
    };
    attach_candidate_dates_to_plans(conn, &mut plans)?;
    Ok(
        json!({ "plans": plans, "total": total, "truncated": truncated, "limit": crate::MAX_PAGINATION_LIMIT }),
    )
}

fn plan_date_target(plan: &Value) -> Option<(i64, &str)> {
    matches!(
        plan["status"].as_str(),
        Some("date_conflict" | "needs_date")
    )
    .then(|| {
        Some((
            plan["artist_id"].as_i64()?,
            plan["source_folder"].as_str().filter(|s| !s.is_empty())?,
        ))
    })
    .flatten()
}

fn attach_candidate_dates_to_plans(conn: &Connection, plans: &mut [Value]) -> Result<()> {
    let mut needed: HashMap<i64, HashSet<String>> = HashMap::new();
    for (aid, folder) in plans.iter().filter_map(plan_date_target) {
        needed.entry(aid).or_default().insert(folder.to_string());
    }
    if needed.is_empty() || !table_exists(conn, "items")? {
        return Ok(());
    }
    let mut counts_map: HashMap<(i64, String), BTreeMap<String, usize>> = HashMap::new();
    for (artist_id, folders) in needed {
        let artist_path = artist_plan_path(conn, artist_id)?;
        for_each_artist_item_date(conn, artist_id, &artist_path, |folder, key| {
            if folders.contains(&folder) {
                *counts_map
                    .entry((artist_id, folder))
                    .or_default()
                    .entry(key)
                    .or_insert(0) += 1;
            }
        })?;
    }
    for plan in plans.iter_mut() {
        let Some((aid, folder)) = plan_date_target(plan).map(|(a, f)| (a, f.to_string())) else {
            continue;
        };
        let mut counts = counts_map.remove(&(aid, folder)).unwrap_or_default();
        if let Some(parsed_key) = plan["parsed_date"].as_str().and_then(effective_date_key) {
            counts.entry(parsed_key).or_insert(0);
        }
        let mut cands: Vec<(String, usize)> = counts.into_iter().collect();
        cands.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        if let Some(obj) = plan.as_object_mut() {
            obj.insert(
                "candidate_dates".into(),
                Value::Array(
                    cands
                        .into_iter()
                        .map(|(d, c)| json!({"date": d, "count": c}))
                        .collect(),
                ),
            );
        }
    }
    Ok(())
}

fn map_plan(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let parsed = parse_json_array(&r.get::<_, String>(12)?);
    let split_action_count = parsed.len();
    let target_folders: BTreeSet<String> = parsed
        .into_iter()
        .filter_map(|a| a["target_folder"].as_str().map(str::to_string))
        .collect();
    Ok(json!({
        "id": r.get::<_, i64>(0)?, "artist_id": r.get::<_, i64>(1)?,
        "source_folder": r.get::<_, String>(2)?, "target_folder": r.get::<_, String>(3)?,
        "status": r.get::<_, String>(4)?, "plan_kind": r.get::<_, String>(5)?,
        "file_count": r.get::<_, i64>(6)?, "selected_tag_ids": r.get::<_, String>(7)?,
        "parsed_date": r.get::<_, String>(8)?, "execution_log": r.get::<_, String>(9)?,
        "confirmed_at": r.get::<_, Option<f64>>(10)?, "executed_at": r.get::<_, Option<f64>>(11)?,
        "target_folders": target_folders, "split_action_count": split_action_count,
    }))
}

pub fn upsert_folder_rename_plans(
    conn: &Connection,
    artist_id: i64,
    plans: &[Value],
) -> Result<Value> {
    ensure_folder_schema(conn)?;
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let bad = |msg: &str| anyhow!("invalid folder rename plan: {msg}");
    if !query_scalar::<bool, _>(
        &tx,
        "SELECT EXISTS(SELECT 1 FROM artists WHERE id=?)",
        [artist_id],
    )? {
        return Err(bad("artist does not exist"));
    }
    let check_rel = |raw: &str, name: &str| {
        validate_relative_folder(raw)
            .with_context(|| format!("invalid folder rename plan: invalid {name} {raw:?}"))
    };
    let mut upserted = 0i64;
    for plan in plans {
        let source_raw = plan["source_folder"].as_str().unwrap_or("");
        if source_raw.is_empty() {
            return Err(bad("source_folder is required"));
        }
        let source = check_rel(source_raw, "source_folder")?;
        let target_raw = plan["target_folder"].as_str().unwrap_or("");
        let target = if target_raw.is_empty() {
            String::new()
        } else {
            check_rel(target_raw, "target_folder")?
        };
        let status = plan["status"].as_str().unwrap_or("needs_tags");
        if !matches!(
            status,
            "draft" | "needs_tags" | "ready" | "manual_review" | "inconsistent_tags"
        ) {
            return Err(bad("invalid editable status"));
        }
        let existing_status: Option<String> = query_scalar_opt(
            &tx,
            "SELECT status FROM folder_rename_plans WHERE artist_id=? AND source_folder=?",
            params![artist_id, source],
        )?;
        if existing_status.as_deref() == Some("inconsistent_tags") && !target.is_empty() {
            return Err(bad("folder tags are inconsistent, cannot modify target"));
        }
        let parsed_tags = match plan.get("selected_tag_ids") {
            Some(Value::String(v)) => serde_json::from_str(v)
                .with_context(|| bad("selected_tag_ids must be a JSON array"))?,
            Some(Value::Array(v)) => Value::Array(v.clone()),
            Some(_) => return Err(bad("selected_tag_ids must be an array")),
            None => Value::Array(Vec::new()),
        };
        let tag_values = parsed_tags
            .as_array()
            .ok_or_else(|| bad("selected_tag_ids must be an array"))?;
        let (mut tag_ids, mut seen) = (Vec::with_capacity(tag_values.len()), HashSet::new());
        for value in tag_values {
            let tag_id = value
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or_else(|| bad("selected_tag_ids must contain positive integers"))?;
            if !seen.insert(tag_id) {
                continue;
            }
            if !query_scalar::<bool, _>(
                &tx,
                "SELECT EXISTS(SELECT 1 FROM tags WHERE id=? AND artist_id=?)",
                params![tag_id, artist_id],
            )? {
                bail!("invalid folder rename plan: tag {tag_id} does not belong to artist {artist_id}");
            }
            tag_ids.push(tag_id);
        }
        upserted += tx.execute(
            "INSERT INTO folder_rename_plans (artist_id, source_folder, target_folder, status, selected_tag_ids, updated_at)
             VALUES (?,?,?,?,?,?)
             ON CONFLICT(artist_id, source_folder) DO UPDATE SET
               target_folder=excluded.target_folder, status=excluded.status,
               selected_tag_ids=excluded.selected_tag_ids, updated_at=excluded.updated_at
             WHERE folder_rename_plans.status NOT IN ('confirmed','executed')",
            params![artist_id, source, target, status, serde_json::to_string(&tag_ids)?, now_unix_secs()],
        )? as i64;
    }
    tx.commit()?;
    Ok(json!({"ok": true, "upserted": upserted}))
}

pub fn set_folder_rename_auto(conn: &Connection, enabled: bool) -> Result<Value> {
    ensure_folder_schema(conn)?;
    set_app_setting(
        conn,
        "folder_rename_auto_enabled",
        if enabled { "1" } else { "0" },
    )?;
    delete_app_setting(conn, "folder_rename_auto")?;
    purge_folder_rename_auto_last_run(conn)?;
    Ok(json!({"enabled": enabled}))
}

/// Read-only auto-archive toggle lookup (falls back to legacy key without writing).
pub fn folder_rename_auto_enabled(conn: &Connection) -> Result<bool> {
    let val = match get_app_setting(conn, "folder_rename_auto_enabled")? {
        Some(v) => Some(v),
        None => get_app_setting(conn, "folder_rename_auto")?,
    };
    Ok(val
        .as_deref()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes" | "on")))
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct IntentMoveRecord {
    item_id: i64,
    source_db: String,
    target_db: String,
    source_real: String,
    target_real: String,
    #[serde(default)]
    target_folder: String,
    #[serde(default)]
    file_size: i64,
    #[serde(default)]
    file_mtime: f64,
}

fn collect_folder_items_for_intent(
    conn: &Connection,
    artist_id: i64,
    artist_path: &str,
    artist_root: &Path,
    source_folder: &str,
    target_folder: &str,
) -> Result<(Vec<IntentMoveRecord>, String)> {
    let src_real_base = slash(&artist_root.join(source_folder));
    let dst_real_base = slash(&artist_root.join(target_folder));
    let src_log_base = folder_db_path(artist_path, source_folder);
    let dst_log_base = folder_db_path(artist_path, target_folder);

    let mut by_id: BTreeMap<i64, IntentMoveRecord> = BTreeMap::new();
    let mut stmt = conn.prepare_cached(
        "SELECT id, file_path, COALESCE(file_size, 0), COALESCE(file_mtime, 0.0)
         FROM items
         WHERE artist_id=?1 AND COALESCE(missing, 0)=0
           AND (file_path=?2 OR (file_path >= ?3 AND file_path < ?4))
         ORDER BY id ASC",
    )?;
    for (from_base, to_base) in dual_pairs(
        (&src_real_base, &dst_real_base),
        (&src_log_base, &dst_log_base),
    ) {
        let (from_t, from_p, from_u) = path_prefix_range(from_base);
        let to_t = to_base.trim_end_matches('/');
        for row in stmt.query_map(params![artist_id, from_t, &from_p, &from_u], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, f64>(3)?,
            ))
        })? {
            let (item_id, from_path, file_size, file_mtime) = row?;
            if by_id.contains_key(&item_id) {
                continue;
            }
            let rel_suffix = if from_path == from_t {
                ""
            } else if let Some(suf) = from_path.strip_prefix(&from_p) {
                suf
            } else {
                continue;
            };
            let to_db = if rel_suffix.is_empty() {
                to_t.to_string()
            } else {
                format!("{to_t}/{rel_suffix}")
            };
            let source_real = if rel_suffix.is_empty() {
                src_real_base.clone()
            } else {
                format!("{src_real_base}/{rel_suffix}")
            };
            let target_real = if rel_suffix.is_empty() {
                dst_real_base.clone()
            } else {
                format!("{dst_real_base}/{rel_suffix}")
            };
            by_id.insert(
                item_id,
                IntentMoveRecord {
                    item_id,
                    source_db: from_path,
                    target_db: to_db,
                    source_real,
                    target_real,
                    target_folder: target_folder.to_string(),
                    file_size,
                    file_mtime,
                },
            );
        }
    }
    let moves: Vec<IntentMoveRecord> = by_id.into_values().collect();
    let digest = digest_intent_moves(&moves);
    Ok((moves, digest))
}

fn digest_intent_moves(moves: &[IntentMoveRecord]) -> String {
    let mut sorted: Vec<&IntentMoveRecord> = moves.iter().collect();
    sorted.sort_by_key(|m| m.item_id);
    let mut hasher = blake3::Hasher::new();
    for m in sorted {
        hasher.update(&m.item_id.to_le_bytes());
        hasher.update(b"\0");
        hasher.update(m.source_db.replace('\\', "/").as_bytes());
        hasher.update(b"\0");
        hasher.update(&m.file_size.to_le_bytes());
        hasher.update(&m.file_mtime.to_bits().to_le_bytes());
        hasher.update(b"\n");
    }
    hasher.finalize().to_hex().to_string()
}

fn compute_folder_contents_digest(
    conn: &Connection,
    artist_id: i64,
    artist_path: &str,
    artist_root: &Path,
    source_folder: &str,
) -> Result<String> {
    let (_, digest) = collect_folder_items_for_intent(
        conn,
        artist_id,
        artist_path,
        artist_root,
        source_folder,
        source_folder,
    )?;
    Ok(digest)
}

/// Capture and persist the deterministic BLAKE3 folder-contents OCC digest for a plan.
pub fn capture_plan_contents_digest(
    conn: &Connection,
    roots: &MediaRoots,
    plan_id: i64,
) -> Result<String> {
    ensure_folder_schema(conn)?;
    let (artist_id, source_raw): (i64, String) = query_opt(
        conn,
        "SELECT artist_id, source_folder FROM folder_rename_plans WHERE id=?",
        params![plan_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?
    .ok_or_else(|| anyhow!("plan_not_found"))?;
    let source = validate_relative_folder(&source_raw)?;
    let artist_path = artist_path_and_name(conn, artist_id)?
        .ok_or_else(|| anyhow!("artist_missing"))?
        .0;
    let artist_root = roots.map_to_real(&artist_path)?;
    let digest =
        compute_folder_contents_digest(conn, artist_id, &artist_path, &artist_root, &source)?;
    let tx = crate::db::begin_immediate_tx(conn)?;
    tx.execute(
        "UPDATE folder_rename_plans SET contents_digest=?, updated_at=? WHERE id=?",
        params![digest, now_unix_secs(), plan_id],
    )?;
    tx.commit()?;
    Ok(digest)
}

fn check_plan_contents_occ(
    conn: &Connection,
    artist_id: i64,
    artist_path: &str,
    artist_root: &Path,
    plan_id: i64,
    source_folder: &str,
) -> Result<Option<(String, String)>> {
    let stored: String = query_scalar_opt(
        conn,
        "SELECT contents_digest FROM folder_rename_plans WHERE id=?",
        params![plan_id],
    )?
    .unwrap_or_default();
    if stored.is_empty() {
        return Ok(None);
    }
    let actual =
        compute_folder_contents_digest(conn, artist_id, artist_path, artist_root, source_folder)?;
    if actual != stored {
        Ok(Some((stored, actual)))
    } else {
        Ok(None)
    }
}

#[allow(clippy::too_many_arguments)]
fn begin_folder_archive_intent(
    conn: &Connection,
    plan_id: Option<i64>,
    artist_id: i64,
    operation: &str,
    source_folder: &str,
    target_folder: &str,
    source_path: &str,
    target_path: &str,
    moves: &[IntentMoveRecord],
    inventory_digest: &str,
    snapshot: &Value,
) -> Result<i64> {
    let ts = now_unix_secs();
    let moves_json = serde_json::to_string(moves)?;
    let snapshot_json = serde_json::to_string(snapshot)?;
    let tx = crate::db::begin_immediate_tx(conn)?;
    tx.execute(
        "INSERT INTO folder_archive_intents
         (plan_id, artist_id, operation, state, source_folder, target_folder,
          source_path, target_path, moves_json, inventory_digest, plan_snapshot_json,
          created_at, updated_at)
         VALUES (?1, ?2, ?3, 'pending', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
        params![
            plan_id,
            artist_id,
            operation,
            source_folder,
            target_folder,
            source_path,
            target_path,
            moves_json,
            inventory_digest,
            snapshot_json,
            ts,
        ],
    )?;
    let id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(id)
}

fn mark_folder_archive_intent_fs_moved(conn: &Connection, intent_id: i64) -> Result<()> {
    let tx = crate::db::begin_immediate_tx(conn)?;
    tx.execute(
        "UPDATE folder_archive_intents SET state='fs_moved', updated_at=?1 WHERE id=?2",
        params![now_unix_secs(), intent_id],
    )?;
    tx.commit()?;
    Ok(())
}

fn settle_folder_archive_intent_in_tx(
    tx: &Transaction<'_>,
    intent_id: i64,
    state: &str,
    last_error: &str,
) -> Result<()> {
    tx.execute(
        "UPDATE folder_archive_intents SET state=?1, last_error=?2, updated_at=?3 WHERE id=?4",
        params![state, last_error, now_unix_secs(), intent_id],
    )?;
    Ok(())
}

fn settle_folder_archive_intent(
    conn: &Connection,
    intent_id: i64,
    state: &str,
    last_error: &str,
) -> Result<()> {
    let tx = crate::db::begin_immediate_tx(conn)?;
    settle_folder_archive_intent_in_tx(&tx, intent_id, state, last_error)?;
    tx.commit()?;
    Ok(())
}

struct IntentRow {
    id: i64,
    plan_id: Option<i64>,
    artist_id: i64,
    operation: String,
    state: String,
    source_folder: String,
    target_folder: String,
    source_path: String,
    target_path: String,
    moves_json: String,
    plan_snapshot_json: String,
}

fn load_active_intents(
    conn: &Connection,
    artist_filter: Option<i64>,
    plan_filter: Option<&HashSet<i64>>,
) -> Result<Vec<IntentRow>> {
    let mut rows: Vec<IntentRow> = match artist_filter {
        Some(aid) => query_vec(
            conn,
            "SELECT id, plan_id, artist_id, operation, state, source_folder, target_folder,
                    source_path, target_path, moves_json, plan_snapshot_json
             FROM folder_archive_intents
             WHERE state IN ('pending', 'fs_moved') AND artist_id=?1
             ORDER BY id ASC",
            params![aid],
            |r| {
                Ok(IntentRow {
                    id: r.get(0)?,
                    plan_id: r.get(1)?,
                    artist_id: r.get(2)?,
                    operation: r.get(3)?,
                    state: r.get(4)?,
                    source_folder: r.get(5)?,
                    target_folder: r.get(6)?,
                    source_path: r.get(7)?,
                    target_path: r.get(8)?,
                    moves_json: r.get(9)?,
                    plan_snapshot_json: r.get(10)?,
                })
            },
        )?,
        None => query_vec(
            conn,
            "SELECT id, plan_id, artist_id, operation, state, source_folder, target_folder,
                    source_path, target_path, moves_json, plan_snapshot_json
             FROM folder_archive_intents
             WHERE state IN ('pending', 'fs_moved')
             ORDER BY id ASC",
            [],
            |r| {
                Ok(IntentRow {
                    id: r.get(0)?,
                    plan_id: r.get(1)?,
                    artist_id: r.get(2)?,
                    operation: r.get(3)?,
                    state: r.get(4)?,
                    source_folder: r.get(5)?,
                    target_folder: r.get(6)?,
                    source_path: r.get(7)?,
                    target_path: r.get(8)?,
                    moves_json: r.get(9)?,
                    plan_snapshot_json: r.get(10)?,
                })
            },
        )?,
    };
    if let Some(allowed) = plan_filter {
        rows.retain(|row| row.plan_id.is_some_and(|pid| allowed.contains(&pid)));
    }
    Ok(rows)
}

fn intent_dir_names_match(moves: &[IntentMoveRecord], target_dir: &Path) -> bool {
    if moves.is_empty() {
        return true;
    }
    let expected: HashSet<String> = moves
        .iter()
        .filter_map(|m| {
            Path::new(&m.source_db)
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty())
        .collect();
    if expected.is_empty() {
        return true;
    }
    let present: HashSet<String> = walkdir::WalkDir::new(target_dir)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.file_name().to_str().map(|s| s.trim().to_string()))
        .collect();
    let overlap = expected.intersection(&present).count();
    overlap == expected.len() || (overlap > 0 && overlap * 2 >= expected.len())
}

fn reconcile_one_rename_or_undo(
    conn: &Connection,
    roots: &MediaRoots,
    intent: &IntentRow,
    is_undo: bool,
) -> Result<Value> {
    let snap: Value = serde_json::from_str(&intent.plan_snapshot_json).unwrap_or(Value::Null);
    let moves: Vec<IntentMoveRecord> = serde_json::from_str(&intent.moves_json).unwrap_or_default();
    let artist_path = artist_path_and_name(conn, intent.artist_id)?
        .ok_or_else(|| anyhow!("artist_missing"))?
        .0;
    let artist_root = roots.map_to_real(&artist_path)?;
    if !path_under_authorized_roots(&artist_root, roots) {
        settle_folder_archive_intent(conn, intent.id, "needs_manual", "outside_artist")?;
        return Ok(
            json!({"intent_id": intent.id, "outcome": "needs_manual", "reason": "outside_artist"}),
        );
    }
    let src = PathBuf::from(&intent.source_path);
    let dst = PathBuf::from(&intent.target_path);
    let src_under_artist = if src.exists() {
        path_under_artist(&src, &artist_root)
    } else {
        target_parent_under_artist(src.parent().unwrap_or(&src), &artist_root)
    };
    let dst_under_artist = if dst.exists() {
        path_under_artist(&dst, &artist_root)
    } else {
        target_parent_under_artist(dst.parent().unwrap_or(&dst), &artist_root)
    };
    if !src_under_artist || !dst_under_artist {
        settle_folder_archive_intent(conn, intent.id, "needs_manual", "outside_artist")?;
        return Ok(
            json!({"intent_id": intent.id, "outcome": "needs_manual", "reason": "outside_artist"}),
        );
    }
    let src_exists = src.is_dir();
    let dst_exists = dst.is_dir();
    let src_log = snap["source_log"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| folder_db_path(&artist_path, &intent.source_folder));
    let dst_log = snap["target_log"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| folder_db_path(&artist_path, &intent.target_folder));
    let src_s = slash(&src);
    let dst_s = slash(&dst);

    if src_exists && !dst_exists {
        settle_folder_archive_intent(
            conn,
            intent.id,
            "compensated",
            if intent.state == "fs_moved" {
                "source_present_after_fs_moved"
            } else {
                "not_moved_before_crash"
            },
        )?;
        return Ok(json!({
            "intent_id": intent.id,
            "plan_id": intent.plan_id,
            "operation": intent.operation,
            "outcome": "compensated",
        }));
    }
    if src_exists && dst_exists {
        let msg = "ambiguous: both source and target directories exist";
        settle_folder_archive_intent(conn, intent.id, "needs_manual", msg)?;
        return Ok(
            json!({"intent_id": intent.id, "outcome": "needs_manual", "reason": "ambiguous_both_exist"}),
        );
    }
    if !src_exists && !dst_exists {
        let msg = "missing: neither source nor target directory exists";
        settle_folder_archive_intent(conn, intent.id, "needs_manual", msg)?;
        return Ok(
            json!({"intent_id": intent.id, "outcome": "needs_manual", "reason": "both_missing"}),
        );
    }

    // !src_exists && dst_exists: filesystem move already succeeded.
    if !intent_dir_names_match(&moves, &dst) {
        let msg = "target directory contents do not match recorded move intent";
        settle_folder_archive_intent(conn, intent.id, "needs_manual", msg)?;
        return Ok(
            json!({"intent_id": intent.id, "outcome": "needs_manual", "reason": "adoption_unverified"}),
        );
    }

    if !is_undo {
        crate::organize_primitives::ensure_organize_extra_tables(conn)?;
    }
    let batch_id = snap["batch_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let backup = snap["backup"].as_str().unwrap_or("").to_string();
    let src_raw = snap["source_raw"]
        .as_str()
        .unwrap_or(&intent.source_folder)
        .to_string();
    let dst_raw = snap["target_raw"]
        .as_str()
        .unwrap_or(&intent.target_folder)
        .to_string();

    let src_group_ids: Vec<String> = crate::pawchive_groups::groups_under_path(conn, &src_s)
        .unwrap_or_default()
        .into_iter()
        .map(|g| g.group_id)
        .collect();
    let updated = {
        let tx = crate::db::begin_immediate_tx(conn)?;
        let remaining_src = count_items_under_folder(&tx, intent.artist_id, &src_s, &src_log)?;
        let updated_items = if remaining_src > 0 {
            let audit_files = if !is_undo {
                collect_audit_moved_files(
                    &tx,
                    intent.artist_id,
                    (&src_s, &dst_s),
                    (&src_log, &dst_log),
                )?
            } else {
                Vec::new()
            };
            let n = apply_folder_relocation_in_tx(
                &tx,
                intent.artist_id,
                &artist_root,
                (&src_s, &dst_s),
                (&src_log, &dst_log),
                &intent.operation,
            )?;
            if !is_undo {
                crate::organize_primitives::record_archive_audit_in_tx(
                    &tx,
                    &batch_id,
                    intent.artist_id,
                    crate::organize_primitives::AUDIT_MODE_RENAME_FOLDER,
                    &src_log,
                    &dst_log,
                    &audit_files,
                )?;
            }
            n
        } else {
            0
        };
        if let Some(pid) = intent.plan_id {
            if is_undo {
                let existing_log: Option<String> = query_scalar_opt(
                    &tx,
                    "SELECT execution_log FROM folder_rename_plans WHERE id=? AND status='executed'",
                    params![pid],
                )?;
                if let Some(exec_log) = existing_log {
                    let next_log = append_execution_log(
                        &exec_log,
                        json!({
                            "at": now_unix_secs(), "status": "reverted", "reason": "folder_rename_undo",
                            "source": src_s, "target": dst_s, "updated_items": updated_items,
                            "backup": backup, "recovered_from_intent": intent.id,
                        }),
                    );
                    tx.execute(
                        "UPDATE folder_rename_plans SET status='reverted', executed_at=NULL, execution_log=?, updated_at=?
                         WHERE id=? AND status='executed'",
                        params![next_log, now_unix_secs(), pid],
                    )?;
                }
            } else {
                tx.execute(
                    "DELETE FROM folder_rename_plans WHERE id=? AND status='confirmed'",
                    params![pid],
                )?;
            }
        }
        settle_folder_archive_intent_in_tx(&tx, intent.id, "committed", "")?;
        tx.commit()?;
        updated_items
    };
    remove_empty_parents(Some(src), &artist_root);
    for gid in &src_group_ids {
        let _ = crate::pawchive_groups::finish_group_move_intent(
            conn,
            gid,
            crate::pawchive_groups::GROUP_MOVE_INTENT_APPLIED,
            "",
        );
    }
    if is_undo {
        Ok(json!({
            "ok": true,
            "intent_id": intent.id,
            "operation": intent.operation,
            "outcome": "rolled_forward",
            "status": "reverted",
            "reason": "folder_rename_undo",
            "plan_id": intent.plan_id,
            "source": src_raw,
            "target": dst_raw,
            "updated_items": updated,
            "backup": backup,
            "recovered_from_intent": true,
        }))
    } else {
        Ok(json!({
            "intent_id": intent.id,
            "operation": intent.operation,
            "outcome": "rolled_forward",
            "plan_id": intent.plan_id,
            "status": "executed",
            "source": intent.source_folder,
            "target": intent.target_folder,
            "adopted_rename": true,
            "updated_items": updated,
            "recovered_from_intent": true,
        }))
    }
}

fn reconcile_one_split(conn: &Connection, roots: &MediaRoots, intent: &IntentRow) -> Result<Value> {
    let moves: Vec<IntentMoveRecord> =
        serde_json::from_str(&intent.moves_json).context("decode split intent moves_json")?;
    if moves.is_empty() {
        settle_folder_archive_intent(conn, intent.id, "compensated", "empty_moves")?;
        return Ok(json!({"intent_id": intent.id, "outcome": "compensated"}));
    }
    let artist_path = artist_path_and_name(conn, intent.artist_id)?
        .ok_or_else(|| anyhow!("artist_missing"))?
        .0;
    let artist_root = roots.map_to_real(&artist_path)?;
    if !path_under_authorized_roots(&artist_root, roots) {
        settle_folder_archive_intent(conn, intent.id, "needs_manual", "outside_artist")?;
        return Ok(
            json!({"intent_id": intent.id, "outcome": "needs_manual", "reason": "outside_artist"}),
        );
    }
    let artist_canon = safe_canonicalize(&artist_root).unwrap_or_else(|_| artist_root.clone());

    let mut at_source = Vec::new();
    let mut at_target = Vec::new();
    let mut both = 0usize;
    let mut neither = 0usize;
    for m in &moves {
        let src = PathBuf::from(&m.source_real);
        let dst = PathBuf::from(&m.target_real);
        let src_ok = src.is_file();
        let dst_ok = dst.is_file();
        match (src_ok, dst_ok) {
            (true, false) => at_source.push(m),
            (false, true) => at_target.push(m),
            (true, true) => both += 1,
            (false, false) => neither += 1,
        }
    }
    if both > 0 || neither > 0 {
        let msg = format!("split intent ambiguous: both={both}, neither={neither}");
        settle_folder_archive_intent(conn, intent.id, "needs_manual", &msg)?;
        return Ok(json!({
            "intent_id": intent.id,
            "outcome": "needs_manual",
            "reason": "split_ambiguous",
            "both": both,
            "neither": neither,
        }));
    }
    if at_target.is_empty() {
        settle_folder_archive_intent(conn, intent.id, "compensated", "not_moved_before_crash")?;
        return Ok(json!({
            "intent_id": intent.id,
            "plan_id": intent.plan_id,
            "operation": intent.operation,
            "outcome": "compensated",
        }));
    }
    if at_source.is_empty() {
        let snap: Value = serde_json::from_str(&intent.plan_snapshot_json).unwrap_or(Value::Null);
        let batch_id = snap["batch_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        crate::organize_primitives::ensure_organize_extra_tables(conn)?;
        let split_group_ids: Vec<String> =
            crate::pawchive_groups::groups_under_path(conn, &intent.source_path)
                .unwrap_or_default()
                .into_iter()
                .map(|g| g.group_id)
                .collect();
        let tx = crate::db::begin_immediate_tx(conn)?;
        let mut relocated = Vec::with_capacity(moves.len());
        let mut audit_files = Vec::with_capacity(moves.len());
        let mut target_folders = BTreeSet::new();
        for m in &moves {
            let leaf = Path::new(&m.target_folder)
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| anyhow!("bad_folder_path"))?;
            tx.execute(
                "UPDATE items SET file_path=?, folder_name=? WHERE id=? AND artist_id=? AND file_path=? AND COALESCE(missing, 0)=0",
                params![m.target_db, leaf, m.item_id, intent.artist_id, m.source_db],
            )?;
            relocated.push((m.source_db.clone(), m.target_db.clone()));
            audit_files.push(audit_file(
                m.item_id,
                m.source_db.clone(),
                m.target_db.clone(),
            ));
            target_folders.insert(m.target_folder.clone());
        }
        crate::pawchive_groups::relocate_groups_in_tx(
            &tx,
            &artist_root.to_string_lossy(),
            &relocated,
            "split_by_tag",
        )?;
        if let Some(pid) = intent.plan_id {
            tx.execute(
                "DELETE FROM folder_rename_plans WHERE id=? AND status='confirmed' AND plan_kind='split_by_tag'",
                params![pid],
            )?;
        }
        let target_summary = target_folders
            .iter()
            .map(|tf| folder_db_path(&artist_path, tf))
            .collect::<Vec<_>>()
            .join(", ");
        crate::organize_primitives::record_archive_audit_in_tx(
            &tx,
            &batch_id,
            intent.artist_id,
            crate::organize_primitives::AUDIT_MODE_SPLIT_BY_TAG,
            &folder_db_path(&artist_path, &intent.source_folder),
            &target_summary,
            &audit_files,
        )?;
        settle_folder_archive_intent_in_tx(&tx, intent.id, "committed", "")?;
        tx.commit()?;
        remove_empty_parents(
            moves.iter().map(|m| PathBuf::from(&m.source_real)),
            &artist_root,
        );
        for gid in &split_group_ids {
            let _ = crate::pawchive_groups::finish_group_move_intent(
                conn,
                gid,
                crate::pawchive_groups::GROUP_MOVE_INTENT_APPLIED,
                "",
            );
        }
        return Ok(json!({
            "intent_id": intent.id,
            "plan_id": intent.plan_id,
            "operation": intent.operation,
            "outcome": "rolled_forward",
            "status": "executed",
            "kind": "split_by_tag",
            "source": intent.source_folder,
            "targets": target_folders,
            "updated_items": moves.len(),
            "adopted_rename": true,
            "recovered_from_intent": true,
        }));
    }

    // Partial split move (some at source, some at target): compensate moved files back to source.
    let mut compensated_targets = Vec::new();
    for (step, m) in at_target.iter().rev().enumerate() {
        let src = PathBuf::from(&m.source_real);
        let dst = PathBuf::from(&m.target_real);
        if !path_under_artist_canon(&dst, &artist_canon)
            || !path_within_artist_canon(src.parent().unwrap_or(&src), &artist_canon, true)
        {
            settle_folder_archive_intent(conn, intent.id, "needs_manual", "outside_artist")?;
            return Ok(
                json!({"intent_id": intent.id, "outcome": "needs_manual", "reason": "outside_artist"}),
            );
        }
        if let Err(err) = move_file_from_authorized_path_no_overwrite(&dst, &src, roots) {
            let msg = format!("split compensation failed on {}: {err}", dst.display());
            settle_folder_archive_intent(conn, intent.id, "needs_manual", &msg)?;
            return Ok(json!({
                "intent_id": intent.id,
                "outcome": "needs_manual",
                "reason": "compensation_failed",
                "error": msg,
            }));
        }
        compensated_targets.push(dst);
        let _ = step;
    }
    remove_empty_parents(compensated_targets, &artist_root);
    settle_folder_archive_intent(conn, intent.id, "compensated", "partial_split_reverted")?;
    Ok(json!({
        "intent_id": intent.id,
        "plan_id": intent.plan_id,
        "operation": intent.operation,
        "outcome": "compensated",
        "reverted_files": at_target.len(),
    }))
}

fn reconcile_pending_folder_archive_intents_filtered(
    conn: &Connection,
    roots: &MediaRoots,
    artist_filter: Option<i64>,
    plan_filter: Option<&HashSet<i64>>,
) -> Result<(usize, usize, usize, Vec<Value>)> {
    ensure_folder_schema(conn)?;
    let intents = load_active_intents(conn, artist_filter, plan_filter)?;
    let (mut rolled_forward, mut compensated, mut needs_manual) = (0usize, 0usize, 0usize);
    let mut actions = Vec::with_capacity(intents.len());
    for intent in &intents {
        {
            let tx = crate::db::begin_immediate_tx(conn)?;
            tx.execute(
                "UPDATE folder_archive_intents SET attempts=attempts+1, updated_at=?1 WHERE id=?2",
                params![now_unix_secs(), intent.id],
            )?;
            tx.commit()?;
        }
        let outcome = match intent.operation.as_str() {
            "rename_folder" => reconcile_one_rename_or_undo(conn, roots, intent, false)?,
            "undo_rename" => reconcile_one_rename_or_undo(conn, roots, intent, true)?,
            "split_by_tag" => reconcile_one_split(conn, roots, intent)?,
            other => {
                settle_folder_archive_intent(
                    conn,
                    intent.id,
                    "needs_manual",
                    &format!("unknown operation: {other}"),
                )?;
                json!({"intent_id": intent.id, "outcome": "needs_manual", "reason": "unknown_operation"})
            }
        };
        match outcome["outcome"].as_str() {
            Some("rolled_forward") => rolled_forward += 1,
            Some("compensated") => compensated += 1,
            _ => needs_manual += 1,
        }
        actions.push(outcome);
    }
    Ok((rolled_forward, compensated, needs_manual, actions))
}

/// Deterministically reconcile any interrupted folder-archive, split, undo, and recycle
/// operations left in progress across a crash or restart. Safe to run repeatedly (idempotent).
pub fn reconcile_pending_folder_archive_intents(
    conn: &Connection,
    roots: &MediaRoots,
) -> Result<Value> {
    let (rolled_forward, compensated, needs_manual, actions) =
        reconcile_pending_folder_archive_intents_filtered(conn, roots, None, None)?;
    let (rec_del_finalized, rec_del_dropped, rec_del_missing) =
        crate::recycle::reconcile_moving_recycle_entries_with_roots(conn, Some(roots));
    let (rec_res_finalized, rec_res_reverted, rec_res_missing) =
        crate::recycle::reconcile_pending_recycle_restores(conn, roots);
    Ok(json!({
        "ok": true,
        "rolled_forward": rolled_forward,
        "compensated": compensated,
        "needs_manual": needs_manual,
        "actions": actions,
        "recycle_moving": {
            "finalized": rec_del_finalized,
            "dropped": rec_del_dropped,
            "missing": rec_del_missing,
        },
        "recycle_restoring": {
            "finalized": rec_res_finalized,
            "reverted": rec_res_reverted,
            "missing": rec_res_missing,
        },
    }))
}

struct MoveIntentGuard<'a> {
    conn: &'a Connection,
    groups: Vec<String>,
    finished: bool,
    _operation_lock: Option<std::fs::File>,
}

impl MoveIntentGuard<'_> {
    fn finish(&mut self, state: &str, reason: &str) {
        if !self.finished {
            for gid in &self.groups {
                let _ =
                    crate::pawchive_groups::finish_group_move_intent(self.conn, gid, state, reason);
            }
            self.finished = true;
        }
    }
}

impl Drop for MoveIntentGuard<'_> {
    fn drop(&mut self) {
        self.finish(
            crate::pawchive_groups::GROUP_MOVE_INTENT_FAILED,
            "整理未正常结束",
        );
    }
}

fn register_move_intents<'a>(
    conn: &'a Connection,
    dir: &str,
    source_operation: &str,
) -> Result<MoveIntentGuard<'a>> {
    use crate::pawchive_groups as pg;
    let mut guard = MoveIntentGuard {
        conn,
        groups: Vec::new(),
        finished: false,
        _operation_lock: pg::lock_group_operations(conn, true)?,
    };
    for group in pg::groups_under_path(conn, dir)? {
        let _ = pg::reclaim_orphaned_move_intent(conn, &group.group_id);
        if let Err(err) = pg::begin_group_move_intent(conn, &group.group_id, source_operation) {
            guard.finish(pg::GROUP_MOVE_INTENT_FAILED, "同组整理登记未完成");
            return Err(err);
        }
        guard.groups.push(group.group_id);
    }
    Ok(guard)
}

pub fn execute_folder_renames(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    dry_run: bool,
) -> Result<Value> {
    execute_folder_renames_with_backup_and_filter(conn, roots, artist_id, None, dry_run, None)
}

pub fn execute_folder_renames_selected(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    plan_ids: Option<&[i64]>,
    dry_run: bool,
) -> Result<Value> {
    execute_folder_renames_with_backup_and_filter(conn, roots, artist_id, plan_ids, dry_run, None)
}

pub fn execute_folder_renames_with_backup(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    dry_run: bool,
    backup_override: Option<&str>,
) -> Result<Value> {
    execute_folder_renames_with_backup_and_filter(
        conn,
        roots,
        artist_id,
        None,
        dry_run,
        backup_override,
    )
}

fn plan_error_value(id: i64, reason: &str, extra: Option<Value>) -> Value {
    let mut out = json!({"plan_id": id, "status": "error", "reason": reason});
    if let (Some(Value::Object(map)), Some(obj)) = (extra, out.as_object_mut()) {
        obj.extend(map);
    }
    out
}

struct RenameExecEnv<'a> {
    conn: &'a Connection,
    roots: &'a MediaRoots,
    artist_id: i64,
    artist_name: &'a str,
    artist_path: &'a str,
    artist_root: &'a Path,
    dry_run: bool,
    batch_id: &'a str,
    dates_cache: Option<ItemDatesByFolder>,
    tags_cache: Option<FolderTagsByArtist>,
}

impl RenameExecEnv<'_> {
    fn fail_with(
        &self,
        id: i64,
        reason: &str,
        paths: (&str, &str),
        log_extra: Option<Value>,
        res_extra: Option<Value>,
    ) -> Value {
        if !self.dry_run {
            record_plan_failure_or_log(self.conn, id, reason, paths.0, paths.1, log_extra);
        }
        plan_error_value(id, reason, res_extra)
    }

    fn fail(&self, id: i64, reason: &str, src: &str, dst: &str) -> Value {
        self.fail_with(id, reason, (src, dst), None, None)
    }

    fn fail_err(&self, id: i64, reason: &str, src: &str, dst: &str, err: impl ToString) -> Value {
        let s = err.to_string();
        self.fail_with(
            id,
            reason,
            (src, dst),
            Some(json!({"error": s})),
            Some(json!({"error": s})),
        )
    }

    fn fail_paths_err(
        &self,
        id: i64,
        reason: &str,
        src: &str,
        dst: &str,
        err: impl ToString,
    ) -> Value {
        let s = err.to_string();
        let res = if dst.is_empty() {
            json!({"source": src, "error": s})
        } else {
            json!({"source": src, "target": dst, "error": s})
        };
        self.fail_with(id, reason, (src, dst), Some(json!({"error": s})), Some(res))
    }

    fn prepare_split(&self, source: &str, actions: &str) -> Result<Vec<SplitFileMove>> {
        prepare_split_file_moves(
            self.conn,
            self.roots,
            self.artist_id,
            self.artist_path,
            source,
            actions,
        )
    }

    fn run_split(&mut self, id: i64, source_raw: &str, split_actions: &str) -> Value {
        let res = if self.dry_run {
            self.prepare_split(source_raw, split_actions).map(|files| {
                json!({
                    "plan_id": id, "status": "dry_run", "kind": "split_by_tag", "source": source_raw,
                    "targets": files.iter().map(|f| f.target_folder.clone()).collect::<BTreeSet<_>>(),
                    "file_count": files.len(),
                })
            })
        } else {
            self.execute_split(id, source_raw, split_actions)
        };
        match res {
            Ok(val) => {
                if !self.dry_run {
                    self.dates_cache = None;
                    self.tags_cache = None;
                }
                val
            }
            Err(e) => {
                self.fail_paths_err(id, split_failure_reason(&e), source_raw, "", &e)
            }
        }
    }

    fn execute_split(
        &self,
        plan_id: i64,
        source_folder: &str,
        split_actions: &str,
    ) -> Result<Value> {
        if let Some((expected, actual)) = check_plan_contents_occ(
            self.conn,
            self.artist_id,
            self.artist_path,
            self.artist_root,
            plan_id,
            source_folder,
        )? {
            return Ok(plan_error_value(
                plan_id,
                "stale_state",
                Some(json!({
                    "source": source_folder,
                    "expected_digest": expected,
                    "actual_digest": actual,
                })),
            ));
        }
        let moves = self.prepare_split(source_folder, split_actions)?;
        let intent_moves: Vec<IntentMoveRecord> = moves
            .iter()
            .map(|f| {
                let (file_size, file_mtime): (i64, f64) = self
                    .conn
                    .query_row(
                        "SELECT COALESCE(file_size, 0), COALESCE(file_mtime, 0.0) FROM items WHERE id=?",
                        params![f.item_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap_or((0, 0.0));
                IntentMoveRecord {
                    item_id: f.item_id,
                    source_db: f.source_db.clone(),
                    target_db: f.target_db.clone(),
                    source_real: slash(&f.source),
                    target_real: slash(&f.target),
                    target_folder: f.target_folder.clone(),
                    file_size,
                    file_mtime,
                }
            })
            .collect();
        let inv_digest = digest_intent_moves(&intent_moves);
        let mut intent_guard = register_move_intents(
            self.conn,
            &self.artist_root.join(source_folder).to_string_lossy(),
            "split_by_tag",
        )?;
        let saga_intent_id = begin_folder_archive_intent(
            self.conn,
            Some(plan_id),
            self.artist_id,
            "split_by_tag",
            source_folder,
            "",
            &slash(&self.artist_root.join(source_folder)),
            "",
            &intent_moves,
            &inv_digest,
            &json!({"batch_id": self.batch_id, "split_actions": split_actions}),
        )?;
        let mut moved = Vec::with_capacity(moves.len());
        for (idx, file) in moves.iter().enumerate() {
            if file.already_moved {
                continue;
            }
            if let Err(err) =
                move_file_to_authorized_path_no_overwrite(&file.source, &file.target, self.roots)
            {
                if let Err(rb) = rollback_split_moves(&moved, self.roots) {
                    let msg = format!("rollback_failed: {err}; {rb}");
                    let _ = settle_folder_archive_intent(
                        self.conn,
                        saga_intent_id,
                        "needs_manual",
                        &msg,
                    );
                    bail!("{msg}");
                }
                remove_empty_parents(moved.iter().map(|f| f.target.clone()), self.artist_root);
                let _ = settle_folder_archive_intent(
                    self.conn,
                    saga_intent_id,
                    "compensated",
                    &format!("execution_failed: {err}"),
                );
                bail!("execution_failed: {err}");
            }
            moved.push(file.clone());
            let _ = idx;
        }
        let _ = mark_folder_archive_intent_fs_moved(self.conn, saga_intent_id);
        let db_result = (|| -> Result<i64> {
            let tx = crate::db::begin_immediate_tx(self.conn)?;
            for file in &moves {
                let leaf = Path::new(&file.target_folder)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| anyhow!("bad_folder_path"))?;
                let changed = tx.execute(
                    "UPDATE items SET file_path=?, folder_name=? WHERE id=? AND artist_id=? AND file_path=? AND COALESCE(missing, 0)=0",
                    params![file.target_db, leaf, file.item_id, self.artist_id, file.source_db],
                )?;
                if changed != 1 {
                    let cur: Option<String> = query_scalar_opt(
                        &tx, "SELECT file_path FROM items WHERE id=? AND artist_id=? AND COALESCE(missing, 0)=0",
                        params![file.item_id, self.artist_id],
                    )?;
                    ensure!(
                        cur.as_deref() == Some(file.target_db.as_str()),
                        "stale_state"
                    );
                }
            }
            let relocated: Vec<(String, String)> = moves
                .iter()
                .map(|f| (f.source_db.clone(), f.target_db.clone()))
                .collect();
            crate::pawchive_groups::relocate_groups_in_tx(
                &tx,
                &self.artist_root.to_string_lossy(),
                &relocated,
                "split_by_tag",
            )?;
            let deleted = tx.execute(
                "DELETE FROM folder_rename_plans WHERE id=? AND status='confirmed' AND plan_kind='split_by_tag' AND source_folder=? AND split_actions=?",
                params![plan_id, source_folder, split_actions],
            )?;
            ensure!(deleted == 1, "stale_state");
            let audit_files: Vec<AuditMovedFile> = moves
                .iter()
                .map(|f| audit_file(f.item_id, f.source_db.clone(), f.target_db.clone()))
                .collect();
            let target_summary = moves
                .iter()
                .map(|f| folder_db_path(self.artist_path, &f.target_folder))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
                .join(", ");
            crate::organize_primitives::record_archive_audit_in_tx(
                &tx,
                self.batch_id,
                self.artist_id,
                crate::organize_primitives::AUDIT_MODE_SPLIT_BY_TAG,
                &folder_db_path(self.artist_path, source_folder),
                &target_summary,
                &audit_files,
            )?;
            settle_folder_archive_intent_in_tx(&tx, saga_intent_id, "committed", "")?;
            tx.commit()?;
            Ok(moves.len() as i64)
        })();
        let updated_items = match db_result {
            Ok(n) => n,
            Err(error) => {
                if let Err(rb) = rollback_split_moves(&moved, self.roots) {
                    let msg = format!("rollback_failed: database update failed: {error}; {rb}");
                    let _ = settle_folder_archive_intent(
                        self.conn,
                        saga_intent_id,
                        "needs_manual",
                        &msg,
                    );
                    bail!("{msg}");
                }
                remove_empty_parents(moved.iter().map(|f| f.target.clone()), self.artist_root);
                let _ = settle_folder_archive_intent(
                    self.conn,
                    saga_intent_id,
                    "compensated",
                    &format!("db_update_failed: {error}"),
                );
                bail!("db_update_failed: {error}");
            }
        };
        remove_empty_parents(
            moves
                .iter()
                .filter(|f| !f.already_moved)
                .map(|f| f.source.clone()),
            self.artist_root,
        );
        intent_guard.finish(crate::pawchive_groups::GROUP_MOVE_INTENT_APPLIED, "");
        Ok(json!({
            "plan_id": plan_id, "status": "executed", "kind": "split_by_tag",
            "batch_id": self.batch_id, "source": source_folder,
            "targets": moves.iter().map(|f| f.target_folder.clone()).collect::<BTreeSet<_>>(),
            "updated_items": updated_items,
        }))
    }

    fn revalidate_rename(
        &mut self,
        id: i64,
        source_raw: &str,
        target_raw: &str,
        target: &str,
    ) -> Option<Value> {
        let res = (|| -> Result<Option<Value>> {
            let dates_ref = match &self.dates_cache {
                Some(c) => c,
                None => self
                    .dates_cache
                    .insert(ItemDatesByFolder::build(self.conn, self.artist_id)?),
            };
            let mut dates = dates_ref.get(source_raw);
            let (selected, snapshot, parsed_date, title): (String, String, String, String) = self.conn.query_row(
                "SELECT selected_tag_ids, format_snapshot, parsed_date, original_title FROM folder_rename_plans WHERE id=?",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            if dates.is_empty() && !parsed_date.is_empty() {
                if let Some(k) = effective_date_key(&parsed_date) {
                    dates.push(k);
                }
            }
            if dates.len() != 1 {
                let reason = if dates.is_empty() {
                    "needs_date"
                } else {
                    "date_conflict"
                };
                demote_plan_with_log(self.conn, id, reason, "", reason, source_raw)?;
                return Ok(Some(plan_error_value(
                    id,
                    reason,
                    Some(json!({"source": source_raw, "target": target_raw})),
                )));
            }
            if let Some(profile) = serde_json::from_str::<Value>(&snapshot)
                .ok()
                .and_then(|s| s.get("profile").cloned())
            {
                let tags_ref = match &self.tags_cache {
                    Some(c) => c,
                    None => self
                        .tags_cache
                        .insert(FolderTagsByArtist::build(self.conn, self.artist_id)?),
                };
                let tags = tags_ref.plan_tags(self.artist_id, source_raw, &selected);
                let ctx = RenderContext::for_archive(
                    self.artist_name,
                    &dates[0],
                    tags,
                    &title,
                    source_raw,
                    id as usize,
                )
                .with_ids(self.artist_id, id);
                match archive_format::render_profile(&profile, &ctx) {
                    Ok(r)
                        if r.target_folder == target
                            || (profile["collision_strategy"].as_str() == Some("suffix")
                                && is_suffixed_archive_target(target, &r.target_folder)) => {}
                    Ok(r) => {
                        demote_plan_with_log(
                            self.conn,
                            id,
                            "ready",
                            &r.target_folder,
                            "stale_target",
                            source_raw,
                        )?;
                        return Ok(Some(plan_error_value(
                            id,
                            "stale_target",
                            Some(
                                json!({"source": source_raw, "target": target_raw, "target_folder": r.target_folder}),
                            ),
                        )));
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        record_plan_execution_failure(
                            self.conn,
                            id,
                            "bad_target",
                            source_raw,
                            target_raw,
                            Some(json!({"error": msg})),
                        )?;
                        return Ok(Some(plan_error_value(
                            id,
                            "bad_target",
                            Some(json!({"source": source_raw, "target": target_raw, "error": msg})),
                        )));
                    }
                }
            }
            Ok(None)
        })();
        match res {
            Ok(outcome) => outcome,
            Err(err) => {
                Some(self.fail_paths_err(id, "revalidation_failed", source_raw, target_raw, err))
            }
        }
    }

    fn run_rename(&mut self, id: i64, source_raw: &str, target_raw: &str) -> Result<Value> {
        let Ok(source) = validate_relative_folder(source_raw) else {
            return Ok(self.fail(id, "bad_folder_path", source_raw, target_raw));
        };
        let Ok(target) = validate_relative_folder(target_raw) else {
            return Ok(self.fail(id, "bad_folder_path", &source, target_raw));
        };
        let (src, dst) = (
            self.artist_root.join(&source),
            self.artist_root.join(&target),
        );
        let (src_s, dst_s) = (slash(&src), slash(&dst));
        let (src_log, dst_log) = (
            folder_db_path(self.artist_path, &source),
            folder_db_path(self.artist_path, &target),
        );

        if !self.dry_run {
            if let Some(err_val) = self.revalidate_rename(id, source_raw, target_raw, &target) {
                return Ok(err_val);
            }
            if let Some((expected, actual)) = check_plan_contents_occ(
                self.conn,
                self.artist_id,
                self.artist_path,
                self.artist_root,
                id,
                &source,
            )? {
                return Ok(plan_error_value(
                    id,
                    "stale_state",
                    Some(json!({
                        "source": source,
                        "target": target,
                        "expected_digest": expected,
                        "actual_digest": actual,
                    })),
                ));
            }
        }
        let adopted = !src.is_dir() && dst.is_dir();
        let precheck = if !src.is_dir() && !adopted {
            Some("source_missing")
        } else if dst.exists() && !adopted {
            Some("target_exists")
        } else if target == source || target.starts_with(&format!("{source}/")) {
            Some("target_inside_source")
        } else if (!adopted && !path_under_artist(&src, self.artist_root))
            || !target_parent_under_artist(dst.parent().unwrap_or(&dst), self.artist_root)
        {
            Some("outside_artist")
        } else {
            None
        };
        if let Some(reason) = precheck {
            return Ok(self.fail(id, reason, &source, &target));
        }
        if let Some(perm_path) = rename_permission_denied_parent(&src, &dst) {
            let p = slash(&perm_path);
            return Ok(self.fail_with(
                id,
                "permission_denied",
                (&source, &target),
                Some(json!({"permission_path": p})),
                Some(json!({"permission_path": p})),
            ));
        }
        if self.dry_run {
            return Ok(
                json!({"plan_id": id, "status": "dry_run", "source": source, "target": target}),
            );
        }
        if adopted && !adoption_names_match_items(self.conn, self.artist_id, &src, &dst)? {
            return Ok(self.fail(id, "adoption_unverified", &source, &target));
        }
        let (intent_moves, inv_digest) = collect_folder_items_for_intent(
            self.conn,
            self.artist_id,
            self.artist_path,
            self.artist_root,
            &source,
            &target,
        )?;
        let mut intent_guard =
            match register_move_intents(self.conn, &src.to_string_lossy(), "folder_rename") {
                Ok(g) => g,
                Err(e) => return Ok(self.fail_err(id, "publish_in_progress", &source, &target, e)),
            };
        let saga_intent_id = begin_folder_archive_intent(
            self.conn,
            Some(id),
            self.artist_id,
            "rename_folder",
            &source,
            &target,
            &src_s,
            &dst_s,
            &intent_moves,
            &inv_digest,
            &json!({
                "batch_id": self.batch_id,
                "source_log": src_log,
                "target_log": dst_log,
                "source_raw": source_raw,
                "target_raw": target_raw,
            }),
        )?;
        if !adopted {
            if let Err(e) =
                rename_artist_dir_no_overwrite(self.artist_root, self.roots, &source, &target)
            {
                let reason = if e.kind() == std::io::ErrorKind::PermissionDenied {
                    "permission_denied"
                } else {
                    "execution_failed"
                };
                let _ = settle_folder_archive_intent(
                    self.conn,
                    saga_intent_id,
                    "compensated",
                    &format!("{reason}: {e}"),
                );
                return Ok(self.fail_err(id, reason, &source, &target, e));
            }
        }
        let _ = mark_folder_archive_intent_fs_moved(self.conn, saga_intent_id);
        let db_result = (|| -> Result<i64> {
            let tx = crate::db::begin_immediate_tx(self.conn)?;
            let audit_files = collect_audit_moved_files(
                &tx,
                self.artist_id,
                (&src_s, &dst_s),
                (&src_log, &dst_log),
            )?;
            let updated = apply_folder_relocation_in_tx(
                &tx,
                self.artist_id,
                self.artist_root,
                (&src_s, &dst_s),
                (&src_log, &dst_log),
                "folder_rename",
            )?;
            let deleted = tx.execute(
                "DELETE FROM folder_rename_plans WHERE id=? AND status='confirmed' AND source_folder=? AND target_folder=?",
                params![id, source_raw, target_raw],
            )?;
            ensure!(deleted == 1, "stale_state");
            crate::organize_primitives::record_archive_audit_in_tx(
                &tx,
                self.batch_id,
                self.artist_id,
                crate::organize_primitives::AUDIT_MODE_RENAME_FOLDER,
                &src_log,
                &dst_log,
                &audit_files,
            )?;
            settle_folder_archive_intent_in_tx(&tx, saga_intent_id, "committed", "")?;
            tx.commit()?;
            Ok(updated)
        })();
        if let Err(err) = db_result {
            let err_s = err.to_string();
            if adopted {
                let _ =
                    settle_folder_archive_intent(self.conn, saga_intent_id, "needs_manual", &err_s);
                return Ok(self.fail_with(
                    id,
                    "db_update_failed",
                    (&source, &target),
                    Some(json!({"error": err_s, "adopted_rename": true})),
                    Some(json!({"error": err_s})),
                ));
            }
            if let Err(rb_err) =
                rename_artist_dir_no_overwrite(self.artist_root, self.roots, &target, &source)
            {
                let detail = json!({"error": err_s, "rollback_error": rb_err.to_string()});
                let _ = settle_folder_archive_intent(
                    self.conn,
                    saga_intent_id,
                    "needs_manual",
                    &detail.to_string(),
                );
                return Ok(self.fail_with(
                    id,
                    "rollback_failed",
                    (&source, &target),
                    Some(detail.clone()),
                    Some(json!({"error": detail})),
                ));
            }
            let _ = settle_folder_archive_intent(
                self.conn,
                saga_intent_id,
                "compensated",
                &format!("db_update_failed: {err_s}"),
            );
            return Ok(if err_s.contains("stale_state") {
                plan_error_value(id, "stale_state", Some(json!({"error": err_s})))
            } else {
                self.fail_err(id, "db_update_failed", &source, &target, &err_s)
            });
        }
        intent_guard.finish(crate::pawchive_groups::GROUP_MOVE_INTENT_APPLIED, "");
        remove_empty_parents(Some(src), self.artist_root);
        if let Some(c) = self.dates_cache.as_mut() {
            c.relocate_folder(source_raw, &target);
        }
        if let Some(c) = self.tags_cache.as_mut() {
            c.relocate_folder(source_raw, &target);
        }
        Ok(
            json!({"plan_id": id, "status": "executed", "source": source, "target": target, "adopted_rename": adopted}),
        )
    }
}

fn execute_folder_renames_with_backup_and_filter(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    plan_ids: Option<&[i64]>,
    dry_run: bool,
    backup_override: Option<&str>,
) -> Result<Value> {
    ensure_folder_schema(conn)?;
    let mut reconciled_results = Vec::new();
    if !dry_run {
        crate::organize_primitives::ensure_organize_extra_tables(conn)?;
        let allowed_set: Option<HashSet<i64>> = plan_ids.map(|ids| ids.iter().copied().collect());
        let (_, _, _, actions) = reconcile_pending_folder_archive_intents_filtered(
            conn,
            roots,
            Some(artist_id),
            allowed_set.as_ref(),
        )?;
        for act in actions {
            if act["outcome"] == "rolled_forward" && act["operation"] != "undo_rename" {
                reconciled_results.push(act);
            }
        }
    }
    let batch_id = uuid::Uuid::new_v4().to_string();
    let (artist_path, artist_name) =
        artist_path_and_name(conn, artist_id)?.ok_or_else(|| anyhow!("artist not found"))?;
    let artist_root = roots.map_to_real(&artist_path)?;
    type ExecPlan = (i64, String, String, String, String);
    let mut plans: Vec<ExecPlan> = query_vec(
        conn,
        &format!(
            "SELECT id, source_folder, target_folder, plan_kind, split_actions
             FROM folder_rename_plans WHERE artist_id=? AND status='confirmed' AND {EXECUTABLE_PLAN_PREDICATE}"
        ),
        params![artist_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    if let Some(ids) = plan_ids {
        let allowed: HashSet<i64> = ids.iter().copied().collect();
        plans.retain(|(id, ..)| allowed.contains(id));
    }
    let mut env = RenameExecEnv {
        conn,
        roots,
        artist_id,
        artist_name: &artist_name,
        artist_path: &artist_path,
        artist_root: &artist_root,
        dry_run,
        batch_id: &batch_id,
        dates_cache: None,
        tags_cache: None,
    };

    if !path_under_authorized_roots(&artist_root, roots) {
        let results: Vec<Value> = plans
            .iter()
            .map(|(id, src, dst, ..)| {
                env.fail_with(
                    *id,
                    "outside_artist",
                    (src, dst),
                    None,
                    Some(json!({"source": src, "target": dst})),
                )
            })
            .collect();
        return Ok(json!({"ok": false, "dry_run": dry_run, "backup": "", "results": results}));
    }

    let mut backup_path = backup_override.unwrap_or("").to_string();
    if !dry_run && !plans.is_empty() && backup_path.is_empty() {
        match create_db_backup(conn) {
            Ok(path) => backup_path = path,
            Err(error) => {
                let err_s = error.to_string();
                let results: Vec<Value> = plans
                    .into_iter()
                    .map(|(id, src, dst, ..)| {
                        env.fail_paths_err(id, "backup_failed", &src, &dst, &err_s)
                    })
                    .collect();
                return Ok(
                    json!({"ok": false, "dry_run": false, "backup": "", "results": results}),
                );
            }
        }
    }

    let mut executed = reconciled_results;
    executed.reserve(plans.len());
    for (id, src, dst, kind, actions) in plans {
        executed.push(if kind == "split_by_tag" {
            env.run_split(id, &src, &actions)
        } else {
            env.run_rename(id, &src, &dst)?
        });
    }
    Ok(json!({
        "ok": true, "dry_run": dry_run, "backup": backup_path,
        "batch_id": if dry_run { "" } else { batch_id.as_str() }, "results": executed,
    }))
}

pub fn undo_folder_rename_plan(
    conn: &Connection,
    roots: &MediaRoots,
    plan_id: i64,
) -> Result<Value> {
    ensure_folder_schema(conn)?;
    let plan_filter: HashSet<i64> = [plan_id].into_iter().collect();
    let (_, _, _, recovered) =
        reconcile_pending_folder_archive_intents_filtered(conn, roots, None, Some(&plan_filter))?;
    if let Some(done) = recovered
        .into_iter()
        .find(|v| v["operation"] == "undo_rename" && v["outcome"] == "rolled_forward")
    {
        return Ok(done);
    }
    type UndoRow = (i64, String, String, String, String, String);
    let (artist_id, source_raw, target_raw, status, execution_log, plan_kind): UndoRow = query_opt(
        conn,
        "SELECT artist_id, source_folder, target_folder, status, execution_log, plan_kind FROM folder_rename_plans WHERE id=?",
        params![plan_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
    )?
    .ok_or_else(|| anyhow!("plan_not_found"))?;
    ensure!(status == "executed", "plan_not_executed");
    ensure!(plan_kind != "split_by_tag", "split_undo_not_supported");
    let artist_path = artist_path_and_name(conn, artist_id)?
        .ok_or_else(|| anyhow!("artist_missing"))?
        .0;
    let artist_root = roots.map_to_real(&artist_path)?;
    ensure!(artist_root.is_dir(), "artist_missing");
    ensure!(
        path_under_authorized_roots(&artist_root, roots),
        "outside_artist"
    );
    let source = validate_relative_folder(&source_raw).map_err(|_| anyhow!("outside_artist"))?;
    let target = validate_relative_folder(&target_raw).map_err(|_| anyhow!("outside_artist"))?;
    let (source_path, target_path) = (artist_root.join(&source), artist_root.join(&target));
    ensure!(target_path.exists(), "target_missing");
    ensure!(target_path.is_dir(), "target_not_directory");
    ensure!(!source_path.exists(), "source_exists");
    if !path_under_artist(&target_path, &artist_root)
        || !target_parent_under_artist(source_path.parent().unwrap_or(&source_path), &artist_root)
    {
        bail!("outside_artist");
    }

    let (target_db, source_db) = (slash(&target_path), slash(&source_path));
    let (target_log, source_log) = (
        folder_db_path(&artist_path, &target),
        folder_db_path(&artist_path, &source),
    );
    ensure!(
        count_items_under_folder(conn, artist_id, &target_db, &target_log)? > 0,
        "no_items_under_target"
    );

    let backup = create_db_backup(conn)?;
    let (intent_moves, inv_digest) = collect_folder_items_for_intent(
        conn,
        artist_id,
        &artist_path,
        &artist_root,
        &target,
        &source,
    )?;
    let mut intent_guard =
        register_move_intents(conn, &target_path.to_string_lossy(), "folder_rename_undo")?;
    let saga_intent_id = begin_folder_archive_intent(
        conn,
        Some(plan_id),
        artist_id,
        "undo_rename",
        &target,
        &source,
        &target_db,
        &source_db,
        &intent_moves,
        &inv_digest,
        &json!({
            "source_log": target_log,
            "target_log": source_log,
            "source_raw": target,
            "target_raw": source,
            "backup": backup,
            "execution_log": execution_log,
        }),
    )?;
    if let Err(e) = rename_artist_dir_no_overwrite(&artist_root, roots, &target, &source) {
        let _ = settle_folder_archive_intent(
            conn,
            saga_intent_id,
            "compensated",
            &format!("undo_fs_failed: {e}"),
        );
        return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
            anyhow!("source_exists")
        } else {
            e.into()
        });
    }
    let _ = mark_folder_archive_intent_fs_moved(conn, saga_intent_id);

    let db_result = (|| -> Result<i64> {
        let tx = crate::db::begin_immediate_tx(conn)?;
        let updated = apply_folder_relocation_in_tx(
            &tx,
            artist_id,
            &artist_root,
            (&target_db, &source_db),
            (&target_log, &source_log),
            "folder_rename_undo",
        )?;
        let next_log = append_execution_log(
            &execution_log,
            json!({
                "at": now_unix_secs(), "status": "reverted", "reason": "folder_rename_undo",
                "source": target_db, "target": source_db, "updated_items": updated, "backup": backup,
            }),
        );
        let changed = tx.execute(
            "UPDATE folder_rename_plans SET status='reverted', executed_at=NULL, execution_log=?, updated_at=?
             WHERE id=? AND status='executed' AND source_folder=? AND target_folder=? AND execution_log=?",
            params![next_log, now_unix_secs(), plan_id, source_raw, target_raw, execution_log],
        )?;
        ensure!(changed == 1, "stale_state");
        settle_folder_archive_intent_in_tx(&tx, saga_intent_id, "committed", "")?;
        tx.commit()?;
        Ok(updated)
    })();

    match db_result {
        Ok(updated_items) => {
            intent_guard.finish(crate::pawchive_groups::GROUP_MOVE_INTENT_APPLIED, "");
            Ok(json!({
                "ok": true, "status": "reverted", "reason": "folder_rename_undo",
                "plan_id": plan_id, "source": target, "target": source,
                "updated_items": updated_items, "backup": backup,
            }))
        }
        Err(error) => match rollback_undo_folder_rename(&artist_root, roots, &source, &target) {
            Ok(()) => {
                let _ = settle_folder_archive_intent(
                    conn,
                    saga_intent_id,
                    "compensated",
                    &format!("undo_db_failed: {error}"),
                );
                Err(error)
            }
            Err(rb_err) => {
                let _ = settle_folder_archive_intent(
                    conn,
                    saga_intent_id,
                    "needs_manual",
                    &format!("undo_rollback_failed: db={error}; rb={rb_err}"),
                );
                record_undo_reconciliation_failure(conn, plan_id, &target_db, &source_db, &backup, &error, &rb_err)
                    .with_context(|| {
                        format!("reconciliation_required: database update failed: {error}; filesystem rollback failed: {rb_err}; failure state could not be persisted")
                    })?;
                bail!("reconciliation_required: database update failed: {error}; filesystem rollback failed: {rb_err}")
            }
        },
    }
}

pub fn auto_name_artist_draft_plans(
    conn: &Connection,
    roots: &MediaRoots,
    artists: &[i64],
) -> Result<usize> {
    if artists.is_empty() {
        return Ok(0);
    }
    ensure_folder_schema(conn)?;
    let mut recomputed = 0usize;
    for &artist_id in artists {
        auto_discover_artist_folder_plans_inner(conn, artist_id, false)?;
        recomputed += recompute_artist_plan_targets_inner(conn, Some(roots), artist_id, false)?;
    }
    Ok(recomputed)
}

pub fn run_folder_rename_auto_after_full_scan(
    conn: &Connection,
    roots: &MediaRoots,
) -> Result<Value> {
    run_folder_rename_all(conn, roots, false)
}

pub fn run_folder_rename_all_now(conn: &Connection, roots: &MediaRoots) -> Result<Value> {
    run_folder_rename_all(conn, roots, true)
}

#[derive(Default, Serialize)]
struct BatchRunSummary {
    ok: bool,
    status: &'static str,
    scope: &'static str,
    artist_id: Value,
    at: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
    backup: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    auto_named: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retried_count: Option<usize>,
    executed_count: i64,
    skipped_count: i64,
    failed_count: i64,
    actions: Vec<Value>,
    skipped: Vec<Value>,
    failed: Vec<Value>,
    errors: Vec<Value>,
}

impl BatchRunSummary {
    fn new(status: &'static str, reason: Option<&'static str>) -> Self {
        Self {
            ok: true,
            status,
            scope: "full",
            artist_id: Value::Null,
            at: now_unix_secs(),
            reason,
            ..Default::default()
        }
    }

    fn push_error(&mut self, entry: Value) {
        self.failed_count += 1;
        self.errors.push(entry.clone());
        self.failed.push(entry);
    }

    fn finish(mut self, status: &'static str) -> Value {
        if self.skipped_count > 0 {
            self.skipped
                .push(json!({"reason": "no_confirmed_plans", "count": self.skipped_count}));
        }
        self.status = status;
        self.at = now_unix_secs();
        json!(self)
    }
}

fn confirm_plans_for_run(
    conn: &Connection,
    roots: &MediaRoots,
    from_status: &str,
    extra_where: &str,
    source: &str,
) -> Result<usize> {
    let ts = now_unix_secs();
    let count = conn.execute(
        &format!(
            "UPDATE folder_rename_plans SET status='confirmed', confirmed_at=?1, confirmation_source=?2, updated_at=?1
             WHERE status=?3 AND {EXECUTABLE_PLAN_PREDICATE} {extra_where}
               AND EXISTS (SELECT 1 FROM artists WHERE artists.id=folder_rename_plans.artist_id AND COALESCE(artists.missing, 0)=0)"
        ),
        params![ts, source, from_status],
    )?;
    if count > 0 {
        let plan_ids: Vec<i64> = query_vec(
            conn,
            "SELECT id FROM folder_rename_plans WHERE status='confirmed' AND contents_digest='' AND confirmed_at=?1",
            params![ts],
            |r| r.get(0),
        )?;
        for pid in plan_ids {
            let _ = capture_plan_contents_digest(conn, roots, pid);
        }
    }
    Ok(count)
}

fn run_folder_rename_all(
    conn: &Connection,
    roots: &MediaRoots,
    retry_failed: bool,
) -> Result<Value> {
    ensure_folder_schema(conn)?;
    purge_folder_rename_auto_last_run(conn)?;
    if !retry_failed && !folder_rename_auto_enabled(conn)? {
        return Ok(json!(BatchRunSummary::new("disabled", Some("disabled"))));
    }
    let artists: Vec<i64> = query_vec(
        conn,
        "SELECT id FROM artists WHERE COALESCE(missing, 0)=0 ORDER BY id",
        [],
        |r| r.get(0),
    )?;
    if artists.is_empty() {
        return Ok(json!(BatchRunSummary::new(
            "no_actions",
            Some("no_artists")
        )));
    }
    let retried_count = if retry_failed {
        confirm_plans_for_run(
            conn,
            roots,
            "manual_review",
            "AND execution_log NOT LIKE '%\"reason\":\"rollback_failed\"%'",
            "manual",
        )?
    } else {
        0
    };
    let auto_named = auto_name_artist_draft_plans(conn, roots, &artists)?;
    let auto_confirmed = confirm_plans_for_run(
        conn,
        roots,
        "ready",
        "",
        if retry_failed { "manual" } else { "auto" },
    )?;
    let confirmed_ids: HashSet<i64> = query_vec_cached(
        conn,
        &format!("SELECT DISTINCT artist_id FROM folder_rename_plans WHERE status='confirmed' AND {EXECUTABLE_PLAN_PREDICATE}"),
        [],
        |r| r.get(0),
    )?
    .into_iter()
    .collect();

    let mut summary = BatchRunSummary::new("no_actions", None);
    let mut executable = Vec::new();
    for artist_id in artists {
        if confirmed_ids.contains(&artist_id) {
            executable.push(artist_id);
        } else {
            summary.skipped_count += 1;
        }
    }

    if !executable.is_empty() {
        match create_db_backup(conn) {
            Ok(path) => summary.backup = path,
            Err(error) => {
                let err_s = error.to_string();
                let plans: Vec<(i64, i64, String, String)> = query_vec(
                    conn,
                    &format!(
                        "SELECT p.id, p.artist_id, p.source_folder, p.target_folder
                         FROM folder_rename_plans p JOIN artists a ON a.id=p.artist_id
                         WHERE COALESCE(a.missing, 0)=0 AND p.status='confirmed' AND {EXECUTABLE_PLAN_PREDICATE}
                         ORDER BY p.artist_id, p.id"
                    ),
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?;
                for (plan_id, artist_id, source, target) in plans {
                    record_plan_execution_failure(
                        conn,
                        plan_id,
                        "backup_failed",
                        &source,
                        &target,
                        Some(json!({"error": err_s})),
                    )?;
                    summary.push_error(json!({
                        "artist_id": artist_id, "plan_id": plan_id, "status": "error",
                        "reason": "backup_failed", "source": source, "target": target, "error": err_s,
                    }));
                }
                return Ok(summary.finish("failed"));
            }
        }
    }

    for artist_id in executable {
        match execute_folder_renames_with_backup(
            conn,
            roots,
            artist_id,
            false,
            Some(&summary.backup),
        ) {
            Ok(executed) => {
                for row in executed["results"].as_array().into_iter().flatten() {
                    if row["status"] == "executed" {
                        summary.executed_count += 1;
                        summary.actions.push(row.clone());
                    } else {
                        summary.push_error(row.clone());
                    }
                }
            }
            Err(error) => {
                summary.push_error(json!({"artist_id": artist_id, "auto_confirmed": auto_confirmed, "error": error.to_string()}));
            }
        }
    }
    summary.auto_named = Some(auto_named);
    summary.retried_count = Some(retried_count);
    let status = match (
        summary.failed_count > 0,
        summary.executed_count > 0,
        summary.skipped_count > 0,
    ) {
        (true, true, _) => "partial",
        (true, false, _) => "failed",
        (false, true, _) => "executed",
        (false, false, true) => "skipped",
        (false, false, false) => "no_actions",
    };
    Ok(summary.finish(status))
}

#[derive(Default)]
pub(crate) struct PlanPathCheck {
    pub artist_id: i64,
    pub source_folder: String,
    pub target_folder: String,
    pub source_exists: bool,
    pub target_exists: bool,
    pub permission_path: Option<String>,
    pub reason: Option<String>,
}

pub(crate) fn evaluate_plan_paths(
    roots: &MediaRoots,
    artist_id: i64,
    artist_path: &str,
    source_raw: &str,
    target_raw: &str,
) -> Result<PlanPathCheck> {
    let bad = |src: String, dst: String| PlanPathCheck {
        artist_id,
        source_folder: src,
        target_folder: dst,
        reason: Some("bad_folder_path".into()),
        ..Default::default()
    };
    let Ok(source) = validate_relative_folder(source_raw) else {
        return Ok(bad(source_raw.into(), target_raw.into()));
    };
    let Ok(target) = validate_relative_folder(target_raw) else {
        return Ok(bad(source, target_raw.into()));
    };
    let artist_root = roots.map_to_real(artist_path)?;
    let artist_canon = safe_canonicalize(&artist_root).unwrap_or_else(|_| artist_root.clone());
    let (source_path, target_path) = (artist_root.join(&source), artist_root.join(&target));
    let (source_exists, target_exists) = (source_path.is_dir(), target_path.exists());
    let within = path_under_authorized_roots(&artist_root, roots)
        && path_under_artist_canon(&source_path, &artist_canon)
        && path_within_artist_canon(
            target_path.parent().unwrap_or(&target_path),
            &artist_canon,
            true,
        );
    let permission_path = (source_exists && !target_exists && within)
        .then(|| rename_permission_denied_parent(&source_path, &target_path))
        .flatten()
        .map(|p| slash(&p));
    let reason = if target == source || target.starts_with(&format!("{source}/")) {
        Some("target_inside_source".into())
    } else if !within {
        Some("outside_artist".into())
    } else if !source_exists {
        Some("source_missing".into())
    } else if target_exists {
        Some("target_exists".into())
    } else if permission_path.is_some() {
        Some("permission_denied".into())
    } else {
        None
    };
    Ok(PlanPathCheck {
        artist_id,
        source_folder: source,
        target_folder: target,
        source_exists,
        target_exists,
        permission_path,
        reason,
    })
}

pub(crate) fn check_plan_paths(
    conn: &Connection,
    roots: &MediaRoots,
    plan_id: i64,
) -> Result<PlanPathCheck> {
    type Row = (i64, String, String, String, String, String);
    let (artist_id, artist_path, source_raw, target_raw, plan_kind, split_actions): Row = query_opt(
        conn,
        "SELECT p.artist_id, a.path, p.source_folder, p.target_folder, p.plan_kind, p.split_actions
         FROM folder_rename_plans p JOIN artists a ON a.id=p.artist_id WHERE p.id=?",
        params![plan_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
    )?
    .ok_or_else(|| anyhow!("plan not found"))?;
    if plan_kind == "split_by_tag" {
        let reason = prepare_split_file_moves(
            conn,
            roots,
            artist_id,
            &artist_path,
            &source_raw,
            &split_actions,
        )
        .err()
        .map(|e| split_failure_reason(&e).to_string());
        return Ok(PlanPathCheck {
            artist_id,
            source_folder: source_raw,
            source_exists: reason.as_deref() != Some("source_missing"),
            target_exists: reason.as_deref() == Some("target_exists"),
            reason,
            ..Default::default()
        });
    }
    evaluate_plan_paths(roots, artist_id, &artist_path, &source_raw, &target_raw)
}

pub fn recheck_plan(conn: &Connection, roots: &MediaRoots, plan_id: i64) -> Result<Value> {
    ensure_folder_schema(conn)?;
    let c = check_plan_paths(conn, roots, plan_id)?;
    Ok(json!({
        "id": plan_id, "artist_id": c.artist_id,
        "status": if c.reason.is_none() { "ready" } else { "blocked" },
        "source_folder": c.source_folder, "target_folder": c.target_folder,
        "source_exists": c.source_exists, "target_exists": c.target_exists,
        "permission_path": c.permission_path, "error": c.reason, "rechecked": true,
    }))
}

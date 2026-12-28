use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use axum::http::StatusCode;
use rusqlite::{params, types::Value as SqlVal, Connection};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::archive_ops::{inspect_archive, stream_archive_entry};
use crate::db::{
    ensure_app_settings_table, ensure_columns, get_app_setting, query_opt, query_scalar,
    query_scalar_opt, query_vec, query_vec_cached, set_app_setting, sql_placeholders,
    table_columns, table_exists, table_has_column,
};
use crate::folder_archive::{invalidate_plans_after_item_date_change, source_folder_for_item};
use crate::image_preview as img_prev;
use crate::media_roots::{normalize_slashes, path_under_authorized_roots, MediaRoots};
use crate::media_serve::{
    candidate_recycle_targets, gallery_recycle_dir, is_fnos_system_trash_path,
    is_fnos_trash_namespace, move_file_from_authorized_path_no_overwrite as move_from_nr,
    move_file_to_authorized_path_no_overwrite as move_to_nr, recycle_name_matches_base,
    recycle_source_is_trusted,
};
use crate::media_type;

const ITEM_COLUMNS_CSV: &str = "id,artist_id,file_path,file_name,file_size,file_mtime,folder_name,\
date,detected_date,manual_date,auto_role,manual_role,tags,is_archive,media_type,content_hash,\
hash_status,hash_updated_at,st_dev,st_ino,missing,missing_at,scanned_at,width,height";

fn item_column_default(col: &str) -> Option<Value> {
    Some(match col {
        "file_name" | "folder_name" | "date" | "detected_date" | "auto_role" | "content_hash" => {
            json!("")
        }
        "tags" => json!("[]"),
        "media_type" => json!("image"),
        "hash_status" => json!("pending"),
        "file_size" | "is_archive" | "missing" | "scanned_at" | "width" | "height" => json!(0),
        "file_mtime" => json!(0.0),
        _ => return None,
    })
}

/// Finalize or drop recycle rows left in `'moving'` by an interrupted delete.
pub fn reconcile_moving_recycle_entries(conn: &Connection) -> (usize, usize, usize) {
    reconcile_moving_recycle_entries_with_roots(conn, None)
}

/// Root-aware variant of `reconcile_moving_recycle_entries` that resolves virtual
/// media-root aliases before checking original paths on disk.
pub fn reconcile_moving_recycle_entries_with_roots(
    conn: &Connection,
    roots: Option<&MediaRoots>,
) -> (usize, usize, usize) {
    let rows: Vec<(i64, i64, String, String)> = match query_vec(
        conn,
        "SELECT id, original_item_id, original_path, recycled_path FROM recycle_entries WHERE status='moving'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    ) {
        Ok(rows) => rows,
        Err(err) => {
            if !err.to_string().contains("no such table") {
                log_error!("recycle reconciliation: failed to list 'moving' rows: {err}");
            }
            return (0, 0, 0);
        }
    };
    let (mut finalized, mut dropped, mut missing) = (0, 0, 0);
    let finalize = |id: i64, item_id: i64, note: &str| -> bool {
        (|| -> Result<()> {
            let tx = crate::db::begin_immediate_tx(conn)?;
            tx.execute("DELETE FROM character_references WHERE item_id=? AND source_type='tag_single'", [item_id])?;
            tx.execute("DELETE FROM items WHERE id=?", [item_id])?;
            tx.execute("UPDATE recycle_entries SET status='recycled', last_error=? WHERE id=? AND status='moving'", params![note, id])?;
            tx.commit()?;
            Ok(())
        })().is_ok()
    };

    for (id, item_id, original, recycled) in rows {
        let orig_path = roots
            .and_then(|r| r.map_to_real(&original).ok())
            .unwrap_or_else(|| PathBuf::from(&original));
        // Check original before destination so a rolled-back system-trash delete is never finalized.
        let orig_present = orig_path.is_file();
        if !orig_present
            && !recycled.is_empty()
            && (Path::new(&recycled).is_file() || is_fnos_system_trash_path(Path::new(&recycled)))
        {
            finalized += usize::from(finalize(id, item_id, "finalized after interrupted delete"));
        } else if orig_present {
            dropped += usize::from(
                conn.execute(
                    "DELETE FROM recycle_entries WHERE id=? AND status='moving'",
                    [id],
                )
                .is_ok(),
            );
        } else if let Some(found) = find_recycled_file_for(&orig_path) {
            let ok = conn
                .execute(
                    "UPDATE recycle_entries SET recycled_path=? WHERE id=? AND status='moving'",
                    params![found.to_string_lossy().as_ref(), id],
                )
                .is_ok();
            finalized += usize::from(ok && finalize(id, item_id, "finalized after interrupted delete; destination recovered from recycle storage"));
        } else {
            missing += usize::from(
                conn.execute(
                    "UPDATE recycle_entries SET status='recycled', last_error='interrupted delete: file missing from original and recycle locations' WHERE id=? AND status='moving'",
                    [id],
                ).is_ok(),
            );
        }
    }
    if finalized > 0 || missing > 0 {
        crate::artists::invalidate_artists_cache();
    }
    (finalized, dropped, missing)
}

/// Reconcile recycle entries left in `'restoring'` by an interrupted restore.
/// Returns `(finalized, reverted, missing)`.
pub fn reconcile_pending_recycle_restores(
    conn: &Connection,
    roots: &MediaRoots,
) -> (usize, usize, usize) {
    type PendingRestoreRow = (
        i64,
        i64,
        i64,
        String,
        String,
        String,
        String,
        String,
        String,
    );
    let rows: Vec<PendingRestoreRow> = match query_vec(
        conn,
        "SELECT id, original_item_id, artist_id, original_path, recycled_path, item_snapshot,
                tag_ids_snapshot, tag_single_refs_snapshot, non_tag_single_ref_ids
         FROM recycle_entries WHERE status='restoring'",
        [],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
            ))
        },
    ) {
        Ok(rows) => rows,
        Err(err) => {
            if !err.to_string().contains("no such table") {
                log_error!(
                    "recycle restore reconciliation: failed to list 'restoring' rows: {err}"
                );
            }
            return (0, 0, 0);
        }
    };
    let (mut finalized, mut reverted, mut missing) = (0, 0, 0);
    let set_recycled = |id: i64, note: &str| -> bool {
        (|| -> Result<()> {
            let tx = crate::db::begin_immediate_tx(conn)?;
            tx.execute(
                "UPDATE recycle_entries SET status='recycled', last_error=? WHERE id=? AND status='restoring'",
                params![note, id],
            )?;
            tx.commit()?;
            Ok(())
        })()
        .is_ok()
    };

    for (
        entry_id,
        item_id,
        artist_id,
        original,
        recycled,
        snap_raw,
        tags_raw,
        tag_refs_raw,
        non_tag_raw,
    ) in rows
    {
        let Ok(target) = roots.map_to_real(&original) else {
            missing += usize::from(set_recycled(
                entry_id,
                "interrupted restore: invalid original path",
            ));
            continue;
        };
        if !path_under_authorized_roots(&target, roots) {
            missing += usize::from(set_recycled(
                entry_id,
                "interrupted restore: target outside configured media roots",
            ));
            continue;
        }
        let recycled_path = PathBuf::from(&recycled);
        let target_exists = target.is_file();
        let recycled_exists = recycled_path.is_file();
        if target_exists && !recycled_exists {
            // File already moved back to target before crash -> roll forward DB atomically.
            let ok = (|| -> Result<()> {
                let snapshot: Value = serde_json::from_str(&snap_raw)?;
                let tags: Vec<i64> = serde_json::from_str(&tags_raw)?;
                let tag_refs: Vec<RecycledTagReference> = serde_json::from_str(&tag_refs_raw)?;
                let non_tag_refs: Vec<i64> = serde_json::from_str(&non_tag_raw)?;
                let restored_path = normalize_slashes(&target.to_string_lossy());
                let tx = crate::db::begin_immediate_tx(conn)?;
                let existing: i64 = query_scalar(
                    &tx,
                    "SELECT COUNT(*) FROM items WHERE id=? OR file_path=?",
                    params![item_id, restored_path],
                )?;
                if existing == 0 {
                    let cols: Vec<&str> = ITEM_COLUMNS_CSV.split(',').collect();
                    let vals: Vec<SqlVal> = cols
                        .iter()
                        .map(|&c| {
                            if c == "file_path" {
                                return SqlVal::Text(restored_path.clone());
                            }
                            let val = snapshot.get(c).cloned().unwrap_or(Value::Null);
                            json_to_sql_value(if val.is_null() {
                                item_column_default(c).unwrap_or(Value::Null)
                            } else {
                                val
                            })
                        })
                        .collect();
                    tx.execute(
                        &format!(
                            "INSERT INTO items ({ITEM_COLUMNS_CSV}) VALUES ({})",
                            sql_placeholders(cols.len())
                        ),
                        rusqlite::params_from_iter(vals.iter()),
                    )?;
                    let new_id = tx.last_insert_rowid();
                    for tag_id in tags {
                        if reference_target_exists(&tx, "SELECT 1 FROM tags WHERE id=?1", [tag_id])? {
                            insert_restored_reference(
                                &tx,
                                "INSERT INTO item_tags (item_id, tag_id) VALUES (?1, ?2)",
                                params![new_id, tag_id],
                            )?;
                        }
                    }
                    restore_character_refs(&tx, new_id, &tag_refs, &non_tag_refs)?;
                    if snapshot["favorite"].as_bool().unwrap_or(false) {
                        insert_restored_reference(
                            &tx,
                            "INSERT INTO item_favorites (item_id) VALUES (?1)",
                            [new_id],
                        )?;
                    }
                }
                tx.execute(
                    "UPDATE recycle_entries SET status='restored', restored_at=strftime('%s','now'), restore_path=?, last_error='finalized after interrupted restore' WHERE id=? AND status='restoring'",
                    params![target.to_string_lossy().as_ref(), entry_id],
                )?;
                tx.commit()?;
                Ok(())
            })()
            .is_ok();
            if ok {
                finalized += 1;
            } else {
                missing += usize::from(set_recycled(
                    entry_id,
                    "interrupted restore: failed to finalize DB record",
                ));
            }
            let _ = artist_id;
        } else if !target_exists && recycled_exists {
            reverted += usize::from(set_recycled(entry_id, ""));
        } else if target_exists && recycled_exists {
            reverted += usize::from(set_recycled(
                entry_id,
                "interrupted restore: both original and recycled files exist",
            ));
        } else {
            missing += usize::from(set_recycled(
                entry_id,
                "interrupted restore: file missing from original and recycle locations",
            ));
        }
    }
    if finalized > 0 {
        crate::artists::invalidate_artists_cache();
    }
    (finalized, reverted, missing)
}

/// Recover a unique recycled copy when an interrupted delete never recorded `recycled_path`.
fn find_recycled_file_for(original: &Path) -> Option<PathBuf> {
    let base = original.file_name()?.to_string_lossy().to_string();
    let roots = crate::media_roots::env_media_roots();
    let mut stack: Vec<(PathBuf, bool)> = vec![(gallery_recycle_dir(), true)];
    for (trash, rel) in candidate_recycle_targets(original, Some(&roots)) {
        if !trash.exists() {
            continue;
        }
        if let Some(parent) = trash
            .join(&rel)
            .parent()
            .filter(|p| *p != trash && p.exists())
        {
            stack.push((parent.to_path_buf(), false));
        }
        stack.push((trash, false));
    }
    let mut matches: Vec<PathBuf> = Vec::new();
    while let Some((dir, recurse)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if recurse && kind.is_dir() {
                stack.push((path, true));
            } else if kind.is_file()
                && recycle_name_matches_base(&base, &entry.file_name().to_string_lossy())
                && !matches.contains(&path)
            {
                matches.push(path);
            }
        }
    }
    (matches.len() == 1).then(|| matches.pop()).flatten()
}

pub fn ensure_recycle_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS recycle_entries (
            id INTEGER PRIMARY KEY AUTOINCREMENT, original_item_id INTEGER NOT NULL, artist_id INTEGER NOT NULL,
            original_path TEXT NOT NULL, recycled_path TEXT NOT NULL, item_snapshot TEXT NOT NULL,
            tag_ids_snapshot TEXT NOT NULL DEFAULT '[]', status TEXT NOT NULL DEFAULT 'recycled',
            created_at REAL NOT NULL DEFAULT (strftime('%s','now')), restored_at REAL,
            restore_path TEXT NOT NULL DEFAULT '', last_error TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS idx_recycle_entries_status_created ON recycle_entries(status, created_at DESC, id DESC);",
    )?;
    ensure_columns(
        conn,
        "recycle_entries",
        &[
            ("tag_single_refs_snapshot", "TEXT NOT NULL DEFAULT '[]'"),
            ("non_tag_single_ref_ids", "TEXT NOT NULL DEFAULT '[]'"),
        ],
    )?;
    ensure_app_settings_table(conn)
}

pub fn get_recycle_target_setting(conn: &Connection) -> String {
    let _ = ensure_recycle_schema(conn);
    get_app_setting(conn, "recycle_target")
        .ok()
        .flatten()
        .unwrap_or_else(|| "system".to_string())
}

pub fn set_recycle_target_setting(conn: &Connection, target: &str) -> Result<String> {
    let _ = ensure_recycle_schema(conn);
    let val = if target == "app" { "app" } else { "system" };
    set_app_setting(conn, "recycle_target", val)?;
    Ok(val.to_string())
}

pub(crate) fn recycle_path_lexical_key(path: &Path) -> String {
    let norm = normalize_slashes(&path.to_string_lossy());
    let plain = norm
        .strip_prefix("//?/")
        .unwrap_or(&norm)
        .trim_end_matches('/');
    #[cfg(windows)]
    {
        plain.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        plain.to_string()
    }
}

fn recycle_file_name_key(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy();
    #[cfg(windows)]
    {
        Some(name.to_lowercase())
    }
    #[cfg(not(windows))]
    {
        Some(name.into_owned())
    }
}

fn recycle_paths_match(a: &Path, a_lex: &str, a_canon: Option<&str>, b: &Path) -> bool {
    let b_lex = recycle_path_lexical_key(b);
    if b_lex == a_lex || a_canon == Some(b_lex.as_str()) {
        return true;
    }
    if recycle_file_name_key(a) != recycle_file_name_key(b) {
        return false;
    }
    if let Ok(b_canon_path) = crate::fs_util::safe_canonicalize(b) {
        let b_canon = recycle_path_lexical_key(&b_canon_path);
        if b_canon == a_lex || a_canon == Some(b_canon.as_str()) {
            return true;
        }
    }
    false
}

fn path_matches_any(target: &Path, candidates: &[PathBuf]) -> bool {
    if candidates.is_empty() {
        return false;
    }
    let a_lex = recycle_path_lexical_key(target);
    if a_lex.is_empty() {
        return false;
    }
    let a_canon = crate::fs_util::safe_canonicalize(target)
        .ok()
        .map(|p| recycle_path_lexical_key(&p))
        .filter(|c| c != &a_lex);
    candidates
        .iter()
        .any(|other| recycle_paths_match(target, &a_lex, a_canon.as_deref(), other))
}

fn other_active_entry_references_path(
    conn: &Connection,
    exclude_id: i64,
    target: &Path,
) -> Result<bool> {
    let a_lex = recycle_path_lexical_key(target);
    if a_lex.is_empty() {
        return Ok(false);
    }
    let others: Vec<PathBuf> = query_vec(
        conn,
        "SELECT recycled_path FROM recycle_entries
         WHERE id != ? AND status IN ('recycled', 'moving') AND recycled_path != ''",
        [exclude_id],
        |r| Ok(PathBuf::from(r.get::<_, String>(0)?)),
    )?;
    Ok(path_matches_any(target, &others))
}

pub struct RecycleBatchContext {
    pub(crate) prefer_system: bool,
    selected_columns: Vec<&'static str>,
    missing_columns: Vec<&'static str>,
    select_item_sql: String,
    has_favorites: bool,
    recorded_recycled_keys: HashSet<String>,
}

impl RecycleBatchContext {
    fn for_snapshot(conn: &Connection, prefer_system: bool) -> Result<Self> {
        let available: HashSet<String> = table_columns(conn, "items")?.into_iter().collect();
        let (selected_columns, missing_columns): (Vec<_>, Vec<_>) = ITEM_COLUMNS_CSV
            .split(',')
            .partition(|c| available.contains(*c));
        let select_item_sql = format!(
            "SELECT {} FROM items WHERE id=?",
            selected_columns.join(",")
        );
        let has_favorites = table_exists(conn, "item_favorites")
            .context("check favorites schema for recycle snapshot")?;
        Ok(Self {
            prefer_system,
            selected_columns,
            missing_columns,
            select_item_sql,
            has_favorites,
            recorded_recycled_keys: HashSet::new(),
        })
    }

    pub fn prepare(conn: &Connection) -> Result<Self> {
        ensure_recycle_schema(conn)?;
        let prefer_system = get_app_setting(conn, "recycle_target")
            .ok()
            .flatten()
            .as_deref()
            != Some("app");
        let mut ctx = Self::for_snapshot(conn, prefer_system)?;
        ctx.recorded_recycled_keys = query_vec(
            conn,
            "SELECT recycled_path FROM recycle_entries WHERE recycled_path != ''",
            [],
            |r| r.get::<_, String>(0),
        )?
        .into_iter()
        .map(|p| recycle_path_lexical_key(Path::new(&p)))
        .collect();
        Ok(ctx)
    }

    pub(crate) fn path_is_recorded(&self, path: &Path) -> bool {
        self.recorded_recycled_keys
            .contains(&recycle_path_lexical_key(path))
    }
}

pub fn capture_item_snapshot(conn: &Connection, item_id: i64) -> Result<(Value, Vec<i64>, bool)> {
    capture_item_snapshot_with_ctx(
        conn,
        item_id,
        &RecycleBatchContext::for_snapshot(conn, true)?,
    )
}

pub(crate) fn capture_item_snapshot_with_ctx(
    conn: &Connection,
    item_id: i64,
    ctx: &RecycleBatchContext,
) -> Result<(Value, Vec<i64>, bool)> {
    let mut stmt = conn.prepare_cached(&ctx.select_item_sql)?;
    let snapshot = stmt.query_row([item_id], |row| {
        let mut map = serde_json::Map::new();
        for (i, &col) in ctx.selected_columns.iter().enumerate() {
            let v = match row.get::<_, SqlVal>(i)? {
                SqlVal::Null => Value::Null,
                SqlVal::Integer(v) => json!(v),
                SqlVal::Real(v) => json!(v),
                SqlVal::Text(v) => json!(v),
                SqlVal::Blob(v) => json!(v),
            };
            map.insert(col.to_string(), v);
        }
        for &c in &ctx.missing_columns {
            map.insert(c.to_string(), Value::Null);
        }
        Ok(Value::Object(map))
    })?;
    let tags = query_vec_cached(
        conn,
        "SELECT tag_id FROM item_tags WHERE item_id=? ORDER BY tag_id",
        [item_id],
        |r| r.get(0),
    )?;
    let favorite = if ctx.has_favorites {
        conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM item_favorites WHERE item_id=?)")?
            .query_row([item_id], |r| r.get(0))
            .context("read favorite for recycle snapshot")?
    } else {
        false
    };
    Ok((snapshot, tags, favorite))
}

pub fn recycle_entries_response(
    conn: &Connection,
    roots: &MediaRoots,
    status: Option<&str>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<Value> {
    let status = status.unwrap_or("recycled");
    if !matches!(status, "recycled" | "restored") {
        return Err(anyhow!("invalid recycle status"));
    }
    if !table_has_column(conn, "recycle_entries", "tag_single_refs_snapshot")?
        || !table_has_column(conn, "recycle_entries", "non_tag_single_ref_ids")?
    {
        return Ok(json!({"entries": [], "total": 0, "next_offset": Value::Null}));
    }
    let limit = limit
        .unwrap_or(crate::DEFAULT_PREVIEW_RECYCLE_LIMIT)
        .clamp(1, crate::MAX_PREVIEW_RECYCLE_LIMIT);
    let offset = offset.unwrap_or(0).max(0);
    let total: i64 = query_scalar(
        conn,
        "SELECT COUNT(*) FROM recycle_entries WHERE status=?",
        [status],
    )?;
    let entries = query_vec(
        conn,
        "SELECT id, original_path, recycled_path, item_snapshot, status, created_at, last_error
         FROM recycle_entries WHERE status=? ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
        params![status, limit, offset],
        |r| {
            let (orig, rec, snap_raw): (String, String, String) = (r.get(1)?, r.get(2)?, r.get(3)?);
            let snap = serde_json::from_str::<Value>(&snap_raw).unwrap_or(Value::Null);
            let rec_p = Path::new(&rec);
            let sys = is_fnos_system_trash_path(rec_p);
            let rec_exists = if status == "restored" {
                false
            } else if sys {
                rec_p.exists()
            } else {
                rec_p.is_file() && recycle_source_is_trusted(rec_p, Path::new(&orig), Some(roots))
            };
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "status": r.get::<_, String>(4)?,
                "original_path": orig, "recycled_path": rec,
                "file_name": snap["file_name"].as_str().unwrap_or_default(),
                "file_size": snap["file_size"].as_i64().unwrap_or(0),
                "media_type": snap["media_type"].as_str(),
                "system_trash": sys, "created_at": r.get::<_, f64>(5)?, "last_error": r.get::<_, String>(6)?,
                "recycled_file_exists": rec_exists,
                "original_file_exists": roots.map_to_real(&orig).is_ok_and(|p| p.exists()),
            }))
        },
    )?;
    let next = (offset + (entries.len() as i64) < total).then_some(offset + entries.len() as i64);
    Ok(json!({"entries": entries, "total": total, "next_offset": next}))
}

fn reference_target_exists(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<bool> {
    Ok(query_opt(conn, sql, params, |_| Ok(()))?.is_some())
}

/// Insert a restored relationship, ignoring only PRIMARYKEY/UNIQUE duplicates.
fn insert_restored_reference(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<()> {
    match conn.execute(sql, params) {
        Ok(_) => Ok(()),
        Err(rusqlite::Error::SqliteFailure(inner, _))
            if matches!(
                inner.extended_code,
                rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY
                    | rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
            ) =>
        {
            Ok(())
        }
        Err(other) => Err(other.into()),
    }
}

#[derive(Deserialize)]
struct RecycledTagReference {
    character_id: i64,
    embedding: Vec<u8>,
    #[serde(default)]
    embedding_dim: i64,
    #[serde(default)]
    embedding_model_repo_id: String,
    #[serde(default)]
    embedding_model_variant: String,
    #[serde(default)]
    embedding_model_file: String,
    embedding_updated_at: Option<f64>,
    #[serde(default)]
    created_at: f64,
}

fn restore_character_refs(
    conn: &Connection,
    item_id: i64,
    tag_refs: &[RecycledTagReference],
    non_tag_ids: &[i64],
) -> Result<()> {
    for r in tag_refs {
        if r.character_id <= 0
            || r.embedding.is_empty()
            || !reference_target_exists(
                conn,
                "SELECT 1 FROM characters WHERE id=?",
                [r.character_id],
            )?
        {
            continue;
        }
        conn.execute(
            "INSERT INTO character_references (character_id, embedding, embedding_dim, embedding_model_repo_id,
              embedding_model_variant, embedding_model_file, embedding_updated_at, source_type, item_id, created_at)
             VALUES (?,?,?,?,?,?,?,?,?,?)",
            params![r.character_id, r.embedding, r.embedding_dim, r.embedding_model_repo_id,
                    r.embedding_model_variant, r.embedding_model_file, r.embedding_updated_at, "tag_single", item_id, r.created_at],
        )?;
    }
    for id in non_tag_ids {
        conn.execute(
            "UPDATE character_references SET item_id=? WHERE id=? AND item_id IS NULL",
            params![item_id, id],
        )?;
    }
    Ok(())
}

fn json_to_sql_value(value: Value) -> SqlVal {
    match value {
        Value::Bool(v) => SqlVal::Integer(v as i64),
        Value::Number(n) => n
            .as_i64()
            .map(SqlVal::Integer)
            .unwrap_or_else(|| SqlVal::Real(n.as_f64().unwrap_or(0.0))),
        Value::String(v) => SqlVal::Text(v),
        _ => SqlVal::Null,
    }
}

pub fn restore_recycle_entry(
    conn: &Connection,
    roots: &MediaRoots,
    entry_id: i64,
) -> Result<Value, (StatusCode, Value)> {
    let (
        item_id,
        artist_id,
        original,
        recycled,
        snap_raw,
        tags_raw,
        tag_refs_raw,
        non_tag_raw,
        status,
    ): (
        i64,
        i64,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
    ) = query_opt(
        conn,
        "SELECT original_item_id, artist_id, original_path, recycled_path, item_snapshot,
                tag_ids_snapshot, tag_single_refs_snapshot, non_tag_single_ref_ids, status
         FROM recycle_entries WHERE id=?",
        [entry_id],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
            ))
        },
    )
    .map_err(internal)?
    .ok_or_else(|| err_json(StatusCode::NOT_FOUND, "recycle entry not found"))?;
    if !matches!(status.as_str(), "recycled" | "restoring") {
        return Err(conflict("recycle entry is no longer recoverable"));
    }
    let recycled_path = PathBuf::from(&recycled);
    if is_fnos_system_trash_path(&recycled_path) {
        return Err(conflict(
            "item is in fnOS system trash; please restore from system trash on desktop",
        ));
    }
    let target = roots
        .map_to_real(&original)
        .map_err(|e| conflict(e.to_string()))?;
    if !path_under_authorized_roots(&target, roots) {
        return Err(conflict("restore path is outside configured media roots"));
    }
    // Recover from an interrupted restore where the file moved back before the DB commit.
    let interrupted = target.is_file() && !recycled_path.exists();
    if target.exists() && !interrupted {
        return Err(conflict("original path is already occupied"));
    }
    if !interrupted
        && (!recycled_path.is_file()
            || !recycle_source_is_trusted(&recycled_path, Path::new(&original), Some(roots)))
    {
        return Err(conflict("recycled file is missing or untrusted"));
    }
    let snapshot: Value = serde_json::from_str(&snap_raw).map_err(internal)?;
    let snap_path = snapshot["file_path"]
        .as_str()
        .ok_or_else(|| conflict("recycle item snapshot has no file path"))?;
    let snap_target = roots
        .map_to_real(snap_path)
        .map_err(|e| conflict(e.to_string()))?;
    if snapshot["id"].as_i64() != Some(item_id)
        || snapshot["artist_id"].as_i64() != Some(artist_id)
        || snap_target != target
    {
        return Err(conflict("recycle item snapshot does not match its record"));
    }
    let tags: Vec<i64> = serde_json::from_str(&tags_raw)
        .context("decode recycle tag IDs")
        .map_err(internal)?;
    let tag_refs: Vec<RecycledTagReference> = serde_json::from_str(&tag_refs_raw)
        .context("decode recycle character references")
        .map_err(internal)?;
    let non_tag_refs: Vec<i64> = serde_json::from_str(&non_tag_raw)
        .context("decode recycle reference IDs")
        .map_err(internal)?;

    let restored_path = normalize_slashes(&target.to_string_lossy());
    if query_scalar::<i64, _>(
        conn,
        "SELECT COUNT(*) FROM items WHERE id=? OR file_path=? OR file_path=?",
        params![item_id, snap_path, restored_path],
    )
    .map_err(internal)?
        > 0
    {
        return Err(conflict("an active library item already uses this record"));
    }
    if !interrupted {
        let tx = crate::db::begin_immediate_tx(conn).map_err(internal)?;
        let claimed = tx
            .execute(
                "UPDATE recycle_entries SET status='restoring', last_error='' WHERE id=? AND status IN ('recycled','restoring')",
                [entry_id],
            )
            .map_err(internal)?;
        tx.commit().map_err(internal)?;
        if claimed != 1 {
            return Err(conflict("recycle entry changed while starting restore"));
        }
        if let Err(err) = move_to_nr(&recycled_path, &target, roots) {
            if let Ok(tx) = crate::db::begin_immediate_tx(conn) {
                let _ = tx.execute(
                    "UPDATE recycle_entries SET status='recycled', last_error=? WHERE id=? AND status='restoring'",
                    params![err.to_string(), entry_id],
                );
                let _ = tx.commit();
            }
            return Err(internal(err));
        }
    }

    let restored = (|| -> Result<()> {
        let tx = crate::db::begin_immediate_tx(conn)?;
        let cols: Vec<&str> = ITEM_COLUMNS_CSV.split(',').collect();
        let vals: Vec<SqlVal> = cols
            .iter()
            .map(|&c| {
                if c == "file_path" {
                    return SqlVal::Text(restored_path.clone());
                }
                let val = snapshot.get(c).cloned().unwrap_or(Value::Null);
                json_to_sql_value(if val.is_null() {
                    item_column_default(c).unwrap_or(Value::Null)
                } else {
                    val
                })
            })
            .collect();
        tx.execute(
            &format!(
                "INSERT INTO items ({ITEM_COLUMNS_CSV}) VALUES ({})",
                sql_placeholders(cols.len())
            ),
            rusqlite::params_from_iter(vals.iter()),
        )?;
        let new_id = tx.last_insert_rowid();
        for tag_id in tags {
            if reference_target_exists(&tx, "SELECT 1 FROM tags WHERE id=?1", [tag_id])? {
                insert_restored_reference(
                    &tx,
                    "INSERT INTO item_tags (item_id, tag_id) VALUES (?1, ?2)",
                    params![new_id, tag_id],
                )?;
            }
        }
        restore_character_refs(&tx, new_id, &tag_refs, &non_tag_refs)?;
        if let Some(artist_path) =
            query_scalar_opt::<String, _>(&tx, "SELECT path FROM artists WHERE id=?", [artist_id])?
        {
            let folder_name = snapshot["folder_name"].as_str().unwrap_or_default();
            if let Some(folder) = source_folder_for_item(&artist_path, &restored_path, folder_name)
                .filter(|f| !f.is_empty())
            {
                invalidate_plans_after_item_date_change(&tx, artist_id, &[folder])?;
            }
        }
        if snapshot["favorite"].as_bool().unwrap_or(false) {
            insert_restored_reference(
                &tx,
                "INSERT INTO item_favorites (item_id) VALUES (?1)",
                [new_id],
            )?;
        }
        if tx.execute(
            "UPDATE recycle_entries SET status='restored', restored_at=strftime('%s','now'), restore_path=?, last_error='' WHERE id=? AND status IN ('recycled','restoring')",
            params![target.to_string_lossy().as_ref(), entry_id],
        )? != 1 {
            return Err(anyhow!("restore conflict: recycle entry changed during restore"));
        }
        tx.commit()?;
        Ok(())
    })();

    let record_err = |msg: &str| {
        (|| -> Result<()> {
            let tx = crate::db::begin_immediate_tx(conn)?;
            tx.execute(
                "UPDATE recycle_entries SET status='recycled', last_error=? WHERE id=? AND status IN ('recycled','restoring')",
                params![msg, entry_id],
            )?;
            tx.commit()?;
            Ok(())
        })()
        .is_ok()
    };
    match restored {
        Ok(()) => {
            crate::artists::invalidate_artists_cache();
            Ok(
                json!({"ok": true, "id": entry_id, "item_id": item_id, "restored_to": target.to_string_lossy()}),
            )
        }
        Err(err) => match move_from_nr(&target, &recycled_path, roots) {
            Ok(()) => {
                let msg = format!("database restore failed; file returned to recycle: {err}");
                let _ = record_err(&msg);
                Err(internal(msg))
            }
            Err(rb) => {
                let msg = format!(
                    "database restore failed and file rollback failed: db={err}; rollback={rb}"
                );
                let recorded = record_err(&msg);
                Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": msg, "needs_reconciliation": true, "recycle_entry_id": entry_id, "reconciliation_recorded": recorded}),
                ))
            }
        },
    }
}

fn is_recycle_store_root(dir: &Path) -> bool {
    dir == gallery_recycle_dir().as_path()
        || is_fnos_trash_namespace(dir)
        || dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
            matches!(
                n,
                ".Recycle_bin" | ".recycle" | ".gallery_recycle" | "#recycle"
            )
        })
}

fn prune_empty_system_trash_parents(recycled: &Path) {
    let mut cur = recycled.parent();
    while let Some(dir) = cur {
        if is_fnos_trash_namespace(dir) || std::fs::remove_dir(dir).is_err() {
            return;
        }
        cur = dir.parent();
    }
}

enum RecycleFileRemoval {
    Removed,
    Gone(bool),
    SystemManaged,
    Untrusted,
    IoError(std::io::Error),
}

fn remove_recycled_file(
    recycled_path: &Path,
    original: &str,
    roots: &MediaRoots,
) -> RecycleFileRemoval {
    use RecycleFileRemoval::*;
    if is_fnos_system_trash_path(recycled_path) {
        return if recycled_path.exists() {
            SystemManaged
        } else {
            Gone(true)
        };
    }
    if std::fs::symlink_metadata(recycled_path).is_err() {
        return Gone(false);
    }
    if !recycled_path.is_file()
        || !recycle_source_is_trusted(recycled_path, Path::new(original), Some(roots))
    {
        return Untrusted;
    }
    match std::fs::remove_file(recycled_path) {
        Ok(()) => {
            if let Some(p) = recycled_path.parent().filter(|p| !is_recycle_store_root(p)) {
                let _ = std::fs::remove_dir(p);
            }
            Removed
        }
        Err(err) => IoError(err),
    }
}

pub fn purge_recycle_entry(
    conn: &Connection,
    roots: &MediaRoots,
    entry_id: i64,
    drop_record_only: bool,
) -> Result<Value, (StatusCode, Value)> {
    use RecycleFileRemoval::*;
    let (original, recycled, status): (String, String, String) = query_opt(
        conn,
        "SELECT original_path, recycled_path, status FROM recycle_entries WHERE id=?",
        [entry_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .map_err(internal)?
    .ok_or_else(|| err_json(StatusCode::NOT_FOUND, "recycle entry not found"))?;
    if status == "moving" {
        return Err(conflict("a delete is still in progress for this entry"));
    }
    let recycled_path = PathBuf::from(&recycled);
    if drop_record_only && !is_fnos_system_trash_path(&recycled_path) {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "record-only removal applies to fnOS system-trash entries only",
        ));
    }
    let (mut file_removed, mut prune_sys) = (false, false);
    // Only active 'recycled' entries own a file on disk: 'restored' history rows
    // keep their historical recycled_path and must never delete a reused path.
    // Also refuse to unlink if another active ('recycled'/'moving') row points here.
    let owns_disk_file = status == "recycled"
        && !drop_record_only
        && !recycled.is_empty()
        && !other_active_entry_references_path(conn, entry_id, &recycled_path).map_err(internal)?;
    if owns_disk_file {
        match remove_recycled_file(&recycled_path, &original, roots) {
            Removed => file_removed = true,
            Gone(p) => prune_sys = p,
            SystemManaged => {
                return Err(conflict(
                    "item is in fnOS system trash; please empty from system trash on desktop",
                ))
            }
            Untrusted => return Err(conflict("recycled file is missing or untrusted")),
            IoError(e) => {
                return Err(internal(anyhow!(
                    "could not remove '{}': {e}; the recycle record was kept",
                    recycled_path.display()
                )))
            }
        }
    }
    conn.execute("DELETE FROM recycle_entries WHERE id=?", [entry_id])
        .map_err(internal)?;
    if prune_sys {
        prune_empty_system_trash_parents(&recycled_path);
    }
    Ok(json!({
        "ok": true, "id": entry_id, "file_removed": file_removed, "record_only": drop_record_only,
        "message": if drop_record_only { "record_dropped" } else { "purged_from_recycle" },
    }))
}

#[derive(Default)]
struct ClearStats {
    cleared: usize,
    failed: usize,
    failed_paths: Vec<String>,
}

impl ClearStats {
    fn push_err(&mut self, msg: String) {
        self.failed += 1;
        if self.failed_paths.len() < 5 {
            self.failed_paths.push(msg);
        }
    }

    fn flush(&mut self, conn: &Connection, batch: &mut Vec<(i64, PathBuf, bool)>) {
        if batch.is_empty() {
            return;
        }
        let batch_ok = (|| -> rusqlite::Result<()> {
            let tx = crate::db::begin_immediate_tx(conn)?;
            {
                let mut stmt = tx.prepare_cached("DELETE FROM recycle_entries WHERE id=?")?;
                for (id, _, _) in batch.iter() {
                    stmt.execute([id])?;
                }
            }
            tx.commit()
        })()
        .is_ok();
        for (id, path, prune_sys) in batch.drain(..) {
            if batch_ok
                || conn
                    .execute("DELETE FROM recycle_entries WHERE id=?", [id])
                    .is_ok()
            {
                self.cleared += 1;
                if prune_sys {
                    prune_empty_system_trash_parents(&path);
                }
            } else {
                self.push_err(format!("{}: record delete failed", path.display()));
            }
        }
    }
}

pub fn clear_recycle_entries(
    conn: &Connection,
    roots: &MediaRoots,
    status: Option<&str>,
) -> Result<Value, (StatusCode, Value)> {
    use RecycleFileRemoval::*;
    let filter = status.unwrap_or("recycled");
    if !matches!(filter, "recycled" | "all") {
        return Err(err_json(StatusCode::BAD_REQUEST, "invalid status filter"));
    }
    let where_clause = if filter == "all" {
        "status != 'moving'"
    } else {
        "status='recycled'"
    };
    let rows: Vec<(i64, String, String, String)> = query_vec(
        conn,
        &format!(
            "SELECT id, original_path, recycled_path, status FROM recycle_entries WHERE {where_clause}"
        ),
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .map_err(internal)?;
    let protected_moving_paths: Vec<PathBuf> = query_vec(
        conn,
        "SELECT recycled_path FROM recycle_entries WHERE status='moving' AND recycled_path != ''",
        [],
        |r| Ok(PathBuf::from(r.get::<_, String>(0)?)),
    )
    .map_err(internal)?;

    let (mut files_removed, mut system_kept) = (0usize, 0usize);
    let (mut stats, mut pending) = (ClearStats::default(), Vec::with_capacity(200));
    for (id, original, recycled, row_status) in rows {
        let path = PathBuf::from(&recycled);
        if row_status != "recycled"
            || recycled.is_empty()
            || path_matches_any(&path, &protected_moving_paths)
        {
            pending.push((id, path, false));
            if pending.len() >= 200 {
                stats.flush(conn, &mut pending);
            }
            continue;
        }
        let prune_sys = match remove_recycled_file(&path, &original, roots) {
            Removed => {
                files_removed += 1;
                false
            }
            Gone(p) => p,
            SystemManaged => {
                system_kept += 1;
                continue;
            }
            Untrusted => {
                stats.push_err(format!(
                    "{}: recycled file is missing or untrusted",
                    path.display()
                ));
                continue;
            }
            IoError(e) => {
                stats.push_err(format!("{}: {e}", path.display()));
                continue;
            }
        };
        pending.push((id, path, prune_sys));
        if pending.len() >= 200 {
            stats.flush(conn, &mut pending);
        }
    }
    stats.flush(conn, &mut pending);
    Ok(json!({
        "ok": true, "cleared_count": stats.cleared, "files_removed": files_removed, "system_kept": system_kept,
        "failed": stats.failed, "failed_paths": stats.failed_paths, "message": "cleared_from_recycle",
    }))
}

pub fn recycle_entry_preview(
    conn: &Connection,
    roots: &MediaRoots,
    entry_id: i64,
    max_edge: Option<u32>,
) -> Result<Vec<u8>, (StatusCode, Value)> {
    let (path, original, status): (String, String, String) = query_opt(
        conn,
        "SELECT recycled_path, original_path, status FROM recycle_entries WHERE id=?",
        [entry_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .map_err(internal)?
    .ok_or_else(|| err_json(StatusCode::NOT_FOUND, "entry not found"))?;
    if status != "recycled" {
        return Err(err_json(
            StatusCode::NOT_FOUND,
            "recycle entry is not previewable",
        ));
    }
    let recycled_path = PathBuf::from(&path);
    if !recycled_path.is_file()
        || !recycle_source_is_trusted(&recycled_path, Path::new(&original), Some(roots))
    {
        return Err(err_json(StatusCode::NOT_FOUND, "recycled file not found"));
    }
    let edge = img_prev::clamp_max_edge(max_edge);
    let cache = img_prev::preview_cache_path_for_source(&recycled_path, edge);
    if let Some(bytes) = cache
        .as_ref()
        .filter(|p| p.is_file())
        .and_then(|p| std::fs::read(p).ok())
        .filter(|b| img_prev::looks_like_jpeg(b))
    {
        return Ok(bytes);
    }

    fn fname(p: &Path) -> &str {
        p.file_name().and_then(|n| n.to_str()).unwrap_or("")
    }
    let (orig_name, rec_name) = (fname(Path::new(&original)), fname(&recycled_path));
    let detected = media_type::media_type_for_file(orig_name)
        .or_else(|| media_type::media_type_for_file(rec_name));
    let is_archive = detected == Some("archive")
        || media_type::is_archive_volume_filename(orig_name)
        || media_type::is_archive_volume_filename(rec_name);

    let generated = if is_archive {
        generate_archive_recycle_preview(&recycled_path, edge).map_err(|e| {
            err_json(
                StatusCode::BAD_REQUEST,
                format!("archive preview failed: {e}"),
            )
        })?
    } else if detected == Some("video") {
        let jpeg = crate::media_serve::extract_video_frame_jpeg_blocking(&recycled_path, 0.1)
            .map_err(|e| {
                err_json(
                    StatusCode::BAD_REQUEST,
                    format!("video preview failed: {e}"),
                )
            })?;
        img_prev::image_preview_bytes_from_memory(&jpeg, edge)
            .map_err(|e| err_json(StatusCode::BAD_REQUEST, e.to_string()))?
    } else {
        return img_prev::image_preview_bytes(&path, edge)
            .map_err(|e| err_json(StatusCode::BAD_REQUEST, e.to_string()));
    };
    if let Some(cache_p) = cache.as_ref() {
        img_prev::write_preview_cache(cache_p, &generated);
    }
    Ok(generated)
}

fn generate_archive_recycle_preview(archive_path: &Path, edge: u32) -> Result<Vec<u8>> {
    let inspect = inspect_archive(archive_path, None)?;
    if inspect.is_encrypted {
        anyhow::bail!("archive is encrypted");
    }
    let has_cover = |s: &str| {
        s.as_bytes()
            .windows(5)
            .any(|w| w.eq_ignore_ascii_case(b"cover"))
    };
    let best = inspect
        .entries
        .iter()
        .filter(|e| {
            let p = e.path.replace('\\', "/");
            !e.is_dir
                && e.size > 0
                && !e.encrypted
                && !p.contains("__MACOSX/")
                && !p.split('/').any(|s| s.starts_with("._"))
                && Path::new(&p)
                    .extension()
                    .and_then(|x| x.to_str())
                    .is_some_and(|ext| {
                        matches!(
                            ext.to_ascii_lowercase().as_str(),
                            "jpg" | "jpeg" | "png" | "webp" | "bmp" | "avif"
                        )
                    })
        })
        .min_by(|a, b| {
            has_cover(&b.path)
                .cmp(&has_cover(&a.path))
                .then_with(|| a.path.cmp(&b.path))
        })
        .ok_or_else(|| anyhow!("no previewable image entry in archive"))?;
    let bytes = stream_archive_entry(archive_path, &best.path, None)?;
    img_prev::image_preview_bytes_from_memory(&bytes, edge)
}

fn err_json(status: StatusCode, msg: impl Into<String>) -> (StatusCode, Value) {
    (status, json!({"error": msg.into()}))
}
fn conflict(msg: impl Into<String>) -> (StatusCode, Value) {
    err_json(StatusCode::CONFLICT, msg)
}
fn internal(err: impl std::fmt::Display) -> (StatusCode, Value) {
    err_json(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
}

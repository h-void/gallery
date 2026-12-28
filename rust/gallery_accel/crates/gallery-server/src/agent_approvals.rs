//! Persistent agent approval queue and execution engine for native MCP tools.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use chrono::{SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::routes::AppState;
use gallery_accel::db::{
    load_json_setting, query_opt, query_scalar, query_scalar_opt, query_vec, save_json_setting,
    table_exists_bool,
};
use gallery_accel::mcp_schema::compute_precondition_digest;
use gallery_accel::media_roots::MediaRoots;
use gallery_accel::scan::ScanControl;

pub const KEY_MCP_SETTINGS: &str = "mcp_settings_v1";

pub const ACTION_TAG_ITEMS: &str = "tag_items";
pub const ACTION_SET_ITEM_DATE: &str = "set_item_date";
pub const ACTION_RECYCLE_ITEMS: &str = "recycle_items";
pub const ACTION_CLUSTER_COMMIT: &str = "cluster_commit";
pub const ACTION_ARCHIVE_EXECUTE: &str = "archive_execute";

/// Destructive disk-mutating actions that MUST always pass through the human approval queue.
pub const ENFORCED_APPROVAL_ACTIONS: &[&str] = &[ACTION_RECYCLE_ITEMS, ACTION_ARCHIVE_EXECUTE];

pub const STATUS_PENDING: &str = "pending";
pub const STATUS_APPROVED: &str = "approved";
pub const STATUS_REJECTED: &str = "rejected";
pub const STATUS_EXECUTED: &str = "executed";
pub const STATUS_FAILED: &str = "failed";

const MAX_RECYCLE_BATCH_ITEMS: usize = 500;
const DEFAULT_APPROVAL_LIST_LIMIT: i64 = 50;
const MAX_APPROVAL_LIST_LIMIT: i64 = 200;
const APPROVAL_SELECT_COLS: &str = "id, action_type, summary, payload_json, preview_json, status, \
    requested_by, created_at, decided_at, executed_at, result_json, error_message, \
    precondition_digest, precondition_snapshot_json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct McpSettings {
    pub enabled: bool,
    pub require_approval_for_tags: bool,
    pub require_approval_for_moves: bool,
    pub require_approval_for_recycle: bool,
    pub require_approval_for_archive: bool,
}

impl Default for McpSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            require_approval_for_tags: true,
            require_approval_for_moves: true,
            require_approval_for_recycle: true,
            require_approval_for_archive: true,
        }
    }
}

impl McpSettings {
    pub fn requires_approval(&self, action_type: &str) -> bool {
        if is_enforced_approval_action(action_type) {
            return true;
        }
        match action_type {
            ACTION_TAG_ITEMS | ACTION_SET_ITEM_DATE | ACTION_CLUSTER_COMMIT => {
                self.require_approval_for_tags
            }
            "move_items" | "move_folder" => self.require_approval_for_moves,
            _ => true,
        }
    }
}

pub fn is_enforced_approval_action(action_type: &str) -> bool {
    ENFORCED_APPROVAL_ACTIONS.contains(&action_type)
}

pub fn is_valid_approval_status(status: &str) -> bool {
    matches!(
        status,
        STATUS_PENDING | STATUS_APPROVED | STATUS_REJECTED | STATUS_EXECUTED | STATUS_FAILED
    )
}

fn utc_now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub use gallery_accel::mcp_schema::ensure_mcp_approval_tables;

pub fn load_mcp_settings(conn: &Connection) -> Result<McpSettings> {
    load_json_setting(conn, KEY_MCP_SETTINGS)
}

pub fn save_mcp_settings(conn: &Connection, settings: &McpSettings) -> Result<()> {
    ensure_mcp_approval_tables(conn)?;
    save_json_setting(conn, KEY_MCP_SETTINGS, settings)
}

pub fn merge_mcp_settings_update(
    existing: &McpSettings,
    patch: &Value,
) -> std::result::Result<McpSettings, String> {
    let obj = patch
        .as_object()
        .ok_or_else(|| "MCP settings payload must be a JSON object".to_string())?;
    let mut next = existing.clone();
    for (key, target) in [
        ("enabled", &mut next.enabled),
        (
            "require_approval_for_tags",
            &mut next.require_approval_for_tags,
        ),
        (
            "require_approval_for_moves",
            &mut next.require_approval_for_moves,
        ),
        (
            "require_approval_for_recycle",
            &mut next.require_approval_for_recycle,
        ),
        (
            "require_approval_for_archive",
            &mut next.require_approval_for_archive,
        ),
    ] {
        if let Some(val) = obj.get(key) {
            *target = val
                .as_bool()
                .ok_or_else(|| format!("field '{key}' must be a boolean"))?;
        }
    }
    Ok(next)
}

pub fn mcp_settings_value(settings: &McpSettings) -> Value {
    json!({
        "ok": true,
        "enabled": settings.enabled,
        "require_approval_for_tags": settings.require_approval_for_tags,
        "require_approval_for_moves": settings.require_approval_for_moves,
        "require_approval_for_recycle": settings.require_approval_for_recycle,
        "require_approval_for_archive": settings.require_approval_for_archive,
        "enforced_approval_actions": ENFORCED_APPROVAL_ACTIONS,
        "protocol_version": crate::mcp_server::MCP_PROTOCOL_VERSION_LATEST,
        "endpoint": "/mcp",
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRecord {
    pub id: i64,
    pub action_type: String,
    pub summary: String,
    pub payload: Value,
    pub preview: Value,
    pub status: String,
    pub requested_by: String,
    pub created_at: String,
    pub decided_at: Option<String>,
    pub executed_at: Option<String>,
    pub result: Option<Value>,
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precondition_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precondition_snapshot_json: Option<String>,
}

#[derive(Debug)]
pub enum ApprovalError {
    NotFound(String),
    Conflict(String),
    PreconditionConflict { message: String, drift: Value },
    BadRequest(String),
    WritesDisabled(String),
    Busy(String),
    Internal(anyhow::Error),
}

impl std::fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(m)
            | Self::Conflict(m)
            | Self::PreconditionConflict { message: m, .. }
            | Self::BadRequest(m)
            | Self::WritesDisabled(m)
            | Self::Busy(m) => f.write_str(m),
            Self::Internal(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for ApprovalError {}

fn map_approval_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApprovalRecord> {
    let payload_raw: String = row.get(3)?;
    let preview_raw: String = row.get(4)?;
    let result_raw: Option<String> = row.get(10)?;
    Ok(ApprovalRecord {
        id: row.get(0)?,
        action_type: row.get(1)?,
        summary: row.get(2)?,
        payload: serde_json::from_str(&payload_raw).unwrap_or_else(|_| json!({})),
        preview: serde_json::from_str(&preview_raw).unwrap_or_else(|_| json!({})),
        status: row.get(5)?,
        requested_by: row.get(6)?,
        created_at: row.get(7)?,
        decided_at: row.get(8)?,
        executed_at: row.get(9)?,
        result: result_raw
            .as_deref()
            .map(|s| serde_json::from_str(s).unwrap_or_else(|_| json!({ "raw": s }))),
        error_message: row.get(11)?,
        precondition_digest: row.get(12)?,
        precondition_snapshot_json: row.get(13)?,
    })
}

fn mtime_to_micros(mtime: Option<f64>) -> i64 {
    mtime
        .filter(|v| v.is_finite())
        .map(|v| (v * 1_000_000.0).round() as i64)
        .unwrap_or(0)
}

fn sorted_unique_i64(values: &[i64]) -> Vec<i64> {
    let mut out = values.to_vec();
    out.sort_unstable();
    out.dedup();
    out
}

fn sorted_unique_strings(values: &[String]) -> Vec<String> {
    let mut out: Vec<String> = values
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn query_item_tags_sorted(conn: &Connection, item_id: i64) -> Result<Vec<String>> {
    if !table_exists_bool(conn, "item_tags") || !table_exists_bool(conn, "tags") {
        return Ok(Vec::new());
    }
    let mut tags = query_vec(
        conn,
        "SELECT t.name
         FROM item_tags it
         JOIN tags t ON t.id = it.tag_id
         WHERE it.item_id = ?1
         ORDER BY t.name ASC",
        params![item_id],
        |r| r.get::<_, String>(0),
    )?;
    tags.sort();
    tags.dedup();
    Ok(tags)
}

fn snapshot_item_entry(
    conn: &Connection,
    item_id: i64,
    include_tags: bool,
    include_dates: bool,
) -> Result<Value> {
    let row = conn
        .query_row(
            "SELECT artist_id, file_path, COALESCE(file_size, 0), file_mtime,
                    COALESCE(missing, 0), manual_date, COALESCE(date, ''), COALESCE(detected_date, '')
             FROM items WHERE id = ?1",
            params![item_id],
            |r| {
                Ok((
                    r.get::<_, Option<i64>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<f64>>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                ))
            },
        )
        .optional()?;
    let Some((artist_id, file_path, file_size, file_mtime, missing, manual_date, date, detected)) =
        row
    else {
        return Ok(json!({ "id": item_id, "exists": false }));
    };
    let mut entry = json!({
        "id": item_id,
        "exists": true,
        "artist_id": artist_id,
        "file_path": file_path,
        "file_size": file_size,
        "file_mtime_us": mtime_to_micros(file_mtime),
        "missing": missing,
    });
    if include_tags {
        entry["tags"] = json!(query_item_tags_sorted(conn, item_id)?);
    }
    if include_dates {
        entry["manual_date"] = json!(manual_date);
        entry["date"] = json!(date);
        entry["detected_date"] = json!(detected);
    }
    Ok(entry)
}

fn snapshot_path_disk_entry(path: &str, roots: Option<&MediaRoots>) -> Value {
    let Some(roots) = roots else {
        return json!({ "checked": false });
    };
    let Ok(resolved) = gallery_accel::media_serve::resolve_allowed_path(path, roots) else {
        return json!({ "checked": false });
    };
    match std::fs::symlink_metadata(&resolved) {
        Ok(meta) => json!({
            "checked": true,
            "exists": true,
            "file_size": meta.len() as i64,
            "file_mtime_us": mtime_to_micros(Some(gallery_accel::fs_util::metadata_mtime_secs(&meta))),
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => json!({
            "checked": true,
            "exists": false,
        }),
        Err(_) => json!({ "checked": false }),
    }
}

fn snapshot_path_entry(conn: &Connection, roots: Option<&MediaRoots>, path: &str) -> Result<Value> {
    let db_item = if table_exists_bool(conn, "items") {
        conn.query_row(
            "SELECT id, artist_id, COALESCE(file_size, 0), file_mtime, COALESCE(missing, 0)
             FROM items WHERE file_path = ?1 ORDER BY id ASC LIMIT 1",
            params![path],
            |r| {
                Ok(json!({
                    "id": r.get::<_, i64>(0)?,
                    "artist_id": r.get::<_, Option<i64>>(1)?,
                    "file_size": r.get::<_, i64>(2)?,
                    "file_mtime_us": mtime_to_micros(r.get::<_, Option<f64>>(3)?),
                    "missing": r.get::<_, i64>(4)?,
                }))
            },
        )
        .optional()?
    } else {
        None
    };
    Ok(json!({
        "path": path,
        "db_item": db_item,
        "disk": snapshot_path_disk_entry(path, roots),
    }))
}

fn has_column(conn: &Connection, table: &str, column: &str) -> bool {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info(\"{table}\")")) else {
        return false;
    };
    stmt.query_map([], |r| r.get::<_, String>(1))
        .map(|rows| {
            rows.filter_map(std::result::Result::ok)
                .any(|name| name == column)
        })
        .unwrap_or(false)
}

fn snapshot_folder_rename_plans(
    conn: &Connection,
    artist_id: Option<i64>,
    plan_ids: Option<&[i64]>,
    all_artists: bool,
) -> Result<Value> {
    let id_filter: Option<HashSet<i64>> = plan_ids.map(|ids| ids.iter().copied().collect());
    let has_split_actions = has_column(conn, "folder_rename_plans", "split_actions");
    let has_updated_at = has_column(conn, "folder_rename_plans", "updated_at");
    let split_expr = if has_split_actions {
        "COALESCE(split_actions, '[]')"
    } else {
        "'[]'"
    };
    let updated_expr = if has_updated_at { "updated_at" } else { "NULL" };
    let sql = if all_artists || artist_id.is_none() {
        format!(
            "SELECT id, artist_id, source_folder, target_folder, status, plan_kind,
                    COALESCE(file_count, 0), {updated_expr}, {split_expr}
             FROM folder_rename_plans ORDER BY id ASC"
        )
    } else {
        format!(
            "SELECT id, artist_id, source_folder, target_folder, status, plan_kind,
                    COALESCE(file_count, 0), {updated_expr}, {split_expr}
             FROM folder_rename_plans WHERE artist_id = ?1 ORDER BY id ASC"
        )
    };
    let mut plans = Vec::new();
    let mut folder_scopes: Vec<(i64, String)> = Vec::new();
    let mapper = |r: &rusqlite::Row<'_>| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, i64>(6)?,
            r.get::<_, Option<f64>>(7)?,
            r.get::<_, String>(8)?,
        ))
    };
    let rows = if all_artists || artist_id.is_none() {
        query_vec(conn, &sql, [], mapper)?
    } else {
        query_vec(conn, &sql, params![artist_id.unwrap_or(0)], mapper)?
    };
    for (id, aid, source_folder, target_folder, status, plan_kind, file_count, updated_at, split) in
        rows
    {
        if id_filter.as_ref().is_some_and(|set| !set.contains(&id)) {
            continue;
        }
        folder_scopes.push((aid, source_folder.clone()));
        plans.push(json!({
            "id": id,
            "artist_id": aid,
            "source_folder": source_folder,
            "target_folder": target_folder,
            "status": status,
            "plan_kind": plan_kind,
            "file_count": file_count,
            "updated_at_us": mtime_to_micros(updated_at),
            "split_actions": split,
        }));
    }
    folder_scopes.sort();
    folder_scopes.dedup();
    let mut scope_items = Vec::new();
    if table_exists_bool(conn, "items") {
        let mut seen_item_ids = HashSet::new();
        for (aid, folder) in folder_scopes {
            let rows = query_vec(
                conn,
                "SELECT id FROM items WHERE artist_id = ?1 AND folder_name = ?2 ORDER BY id ASC",
                params![aid, folder],
                |r| r.get::<_, i64>(0),
            )?;
            for item_id in rows {
                if seen_item_ids.insert(item_id) {
                    scope_items.push(snapshot_item_entry(conn, item_id, false, false)?);
                }
            }
        }
        scope_items.sort_by_key(|v| v["id"].as_i64().unwrap_or(0));
    }
    Ok(json!({
        "action_type": ACTION_ARCHIVE_EXECUTE,
        "all_artists": all_artists,
        "artist_id": artist_id,
        "plan_ids": plan_ids.map(sorted_unique_i64),
        "plans": plans,
        "items": scope_items,
    }))
}

pub(crate) fn compute_precondition_snapshot(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    action_type: &str,
    payload: &Value,
) -> Result<Option<(String, String)>> {
    let snapshot = match action_type {
        ACTION_TAG_ITEMS => {
            if !table_exists_bool(conn, "items") {
                return Ok(None);
            }
            let parsed: TagItemsPayload = match serde_json::from_value(payload.clone()) {
                Ok(p) => p,
                Err(_) => return Ok(None),
            };
            let ids = sorted_unique_i64(&parsed.item_ids);
            let mut items = Vec::with_capacity(ids.len());
            for id in ids {
                items.push(snapshot_item_entry(conn, id, true, false)?);
            }
            json!({
                "action_type": ACTION_TAG_ITEMS,
                "items": items,
            })
        }
        ACTION_SET_ITEM_DATE => {
            if !table_exists_bool(conn, "items") {
                return Ok(None);
            }
            let parsed: SetItemDatePayload = match serde_json::from_value(payload.clone()) {
                Ok(p) => p,
                Err(_) => return Ok(None),
            };
            let ids = sorted_unique_i64(&parsed.item_ids);
            let mut items = Vec::with_capacity(ids.len());
            for id in ids {
                items.push(snapshot_item_entry(conn, id, false, true)?);
            }
            json!({
                "action_type": ACTION_SET_ITEM_DATE,
                "items": items,
            })
        }
        ACTION_RECYCLE_ITEMS => {
            if !table_exists_bool(conn, "items") {
                return Ok(None);
            }
            let parsed: RecycleItemsPayload = match serde_json::from_value(payload.clone()) {
                Ok(p) => p,
                Err(_) => return Ok(None),
            };
            let ids = sorted_unique_i64(&parsed.item_ids);
            let paths = sorted_unique_strings(&parsed.paths);
            let mut items = Vec::with_capacity(ids.len());
            for id in ids {
                items.push(snapshot_item_entry(conn, id, false, false)?);
            }
            let mut path_entries = Vec::with_capacity(paths.len());
            for p in &paths {
                path_entries.push(snapshot_path_entry(conn, roots, p)?);
            }
            json!({
                "action_type": ACTION_RECYCLE_ITEMS,
                "items": items,
                "paths": path_entries,
            })
        }
        ACTION_CLUSTER_COMMIT => {
            if !table_exists_bool(conn, "items") || !table_exists_bool(conn, "artists") {
                return Ok(None);
            }
            let parsed: ClusterCommitPayload = match serde_json::from_value(payload.clone()) {
                Ok(p) => p,
                Err(_) => return Ok(None),
            };
            let artist = conn
                .query_row(
                    "SELECT name, path, COALESCE(missing, 0) FROM artists WHERE id = ?1",
                    params![parsed.artist_id],
                    |r| {
                        Ok(json!({
                            "id": parsed.artist_id,
                            "exists": true,
                            "name": r.get::<_, String>(0)?,
                            "path": r.get::<_, String>(1)?,
                            "missing": r.get::<_, i64>(2)?,
                        }))
                    },
                )
                .optional()?
                .unwrap_or_else(|| json!({ "id": parsed.artist_id, "exists": false }));
            let mut target_ids = Vec::new();
            for dec in &parsed.decisions {
                if let Some(arr) = dec.get("item_ids").and_then(Value::as_array) {
                    for id in arr.iter().filter_map(Value::as_i64) {
                        target_ids.push(id);
                    }
                }
            }
            for nd in &parsed.noise_decisions {
                if let Some(id) = nd.get("item_id").and_then(Value::as_i64) {
                    target_ids.push(id);
                }
            }
            let ids = sorted_unique_i64(&target_ids);
            let mut items = Vec::with_capacity(ids.len());
            for id in ids {
                items.push(snapshot_item_entry(conn, id, true, false)?);
            }
            json!({
                "action_type": ACTION_CLUSTER_COMMIT,
                "artist": artist,
                "items": items,
            })
        }
        ACTION_ARCHIVE_EXECUTE => {
            if !table_exists_bool(conn, "folder_rename_plans") {
                return Ok(None);
            }
            let parsed: ArchiveExecutePayload = match serde_json::from_value(payload.clone()) {
                Ok(p) => p,
                Err(_) => return Ok(None),
            };
            snapshot_folder_rename_plans(
                conn,
                parsed.artist_id,
                parsed.plan_ids.as_deref(),
                parsed.all_artists,
            )?
        }
        _ => return Ok(None),
    };
    let canonical = serde_json::to_string(&snapshot).context("serialize precondition snapshot")?;
    let digest = compute_precondition_digest(&canonical);
    Ok(Some((digest, canonical)))
}

fn diff_keyed_arrays(expected: &[Value], current: &[Value], key: &str) -> Vec<Value> {
    let exp_map: BTreeMap<String, &Value> = expected
        .iter()
        .filter_map(|v| v.get(key).map(|k| (k.to_string(), v)))
        .collect();
    let cur_map: BTreeMap<String, &Value> = current
        .iter()
        .filter_map(|v| v.get(key).map(|k| (k.to_string(), v)))
        .collect();
    let mut keys: Vec<String> = exp_map.keys().chain(cur_map.keys()).cloned().collect();
    keys.sort();
    keys.dedup();
    let mut changed = Vec::new();
    for k in keys {
        let ev = exp_map.get(&k).copied();
        let cv = cur_map.get(&k).copied();
        if ev != cv {
            changed.push(json!({
                key: k,
                "expected": ev.cloned().unwrap_or(Value::Null),
                "current": cv.cloned().unwrap_or(Value::Null),
            }));
        }
    }
    changed
}

fn build_drift_details(
    action_type: &str,
    expected_digest: &str,
    current_digest: &str,
    expected_snapshot_raw: Option<&str>,
    current_snapshot_raw: &str,
) -> Value {
    let expected: Value = expected_snapshot_raw
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| json!({}));
    let current: Value = serde_json::from_str(current_snapshot_raw).unwrap_or_else(|_| json!({}));
    let changed_items = diff_keyed_arrays(
        expected
            .get("items")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        current
            .get("items")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        "id",
    );
    let changed_paths = diff_keyed_arrays(
        expected
            .get("paths")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        current
            .get("paths")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        "path",
    );
    let changed_plans = diff_keyed_arrays(
        expected
            .get("plans")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        current
            .get("plans")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        "id",
    );
    let artist_changed = expected.get("artist") != current.get("artist");
    json!({
        "action_type": action_type,
        "expected_digest": expected_digest,
        "current_digest": current_digest,
        "artist_changed": artist_changed,
        "changed_items": changed_items,
        "changed_paths": changed_paths,
        "changed_plans": changed_plans,
    })
}

fn resolve_enforced_artist_scope(
    conn: &Connection,
    action_type: &str,
    payload: &Value,
) -> Option<i64> {
    match action_type {
        ACTION_ARCHIVE_EXECUTE => {
            let parsed: ArchiveExecutePayload = serde_json::from_value(payload.clone()).ok()?;
            if !parsed.all_artists {
                parsed.artist_id.filter(|&id| id > 0)
            } else {
                None
            }
        }
        ACTION_RECYCLE_ITEMS => {
            let parsed: RecycleItemsPayload = serde_json::from_value(payload.clone()).ok()?;
            if !table_exists_bool(conn, "items") {
                return None;
            }
            let mut single_artist: Option<i64> = None;
            for item_id in parsed.item_ids {
                let aid = conn
                    .query_row(
                        "SELECT artist_id FROM items WHERE id = ?1",
                        params![item_id],
                        |r| r.get::<_, Option<i64>>(0),
                    )
                    .optional()
                    .ok()??;
                let aid = aid.filter(|&id| id > 0)?;
                match single_artist {
                    None => single_artist = Some(aid),
                    Some(prev) if prev == aid => {}
                    Some(_) => return None,
                }
            }
            for raw_path in parsed.paths {
                let trimmed = raw_path.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let aid = conn
                    .query_row(
                        "SELECT artist_id FROM items WHERE file_path = ?1 ORDER BY id ASC LIMIT 1",
                        params![trimmed],
                        |r| r.get::<_, Option<i64>>(0),
                    )
                    .optional()
                    .ok()??;
                let aid = aid.filter(|&id| id > 0)?;
                match single_artist {
                    None => single_artist = Some(aid),
                    Some(prev) if prev == aid => {}
                    Some(_) => return None,
                }
            }
            single_artist
        }
        _ => None,
    }
}

pub fn enqueue_approval_with_roots(
    conn: &Connection,
    roots: Option<&MediaRoots>,
    action_type: &str,
    summary: &str,
    payload: &Value,
    preview: &Value,
    requested_by: &str,
) -> Result<ApprovalRecord> {
    ensure_mcp_approval_tables(conn)?;
    let requester = match requested_by.trim() {
        "" => "mcp-agent",
        s => s,
    };
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("begin immediate tx for enqueue approval")?;
    let (precondition_digest, precondition_snapshot_json) =
        match compute_precondition_snapshot(&tx, roots, action_type, payload)? {
            Some((d, s)) => (Some(d), Some(s)),
            None => (None, None),
        };
    tx.execute(
        "INSERT INTO agent_approval_queue (
            action_type, summary, payload_json, preview_json, status, requested_by, created_at,
            precondition_digest, precondition_snapshot_json
         ) VALUES (?1, ?2, ?3, ?4, 'pending', ?5, ?6, ?7, ?8)",
        params![
            action_type,
            summary,
            serde_json::to_string(payload).context("serialize approval payload")?,
            serde_json::to_string(preview).context("serialize approval preview")?,
            requester,
            utc_now_iso(),
            precondition_digest,
            precondition_snapshot_json,
        ],
    )
    .context("insert agent approval queue entry")?;
    let id = tx.last_insert_rowid();
    tx.commit().context("commit enqueue approval")?;
    get_approval(conn, id)?.ok_or_else(|| anyhow!("failed to reload inserted approval {id}"))
}

pub fn enqueue_approval(
    conn: &Connection,
    action_type: &str,
    summary: &str,
    payload: &Value,
    preview: &Value,
    requested_by: &str,
) -> Result<ApprovalRecord> {
    enqueue_approval_with_roots(
        conn,
        None,
        action_type,
        summary,
        payload,
        preview,
        requested_by,
    )
}

pub fn get_approval(conn: &Connection, approval_id: i64) -> Result<Option<ApprovalRecord>> {
    if !table_exists_bool(conn, "agent_approval_queue") {
        return Ok(None);
    }
    query_opt(
        conn,
        &format!("SELECT {APPROVAL_SELECT_COLS} FROM agent_approval_queue WHERE id = ?1"),
        params![approval_id],
        map_approval_row,
    )
    .context("query agent approval by id")
}

pub fn pending_approvals_count(conn: &Connection) -> Result<i64> {
    if !table_exists_bool(conn, "agent_approval_queue") {
        return Ok(0);
    }
    query_scalar(
        conn,
        "SELECT COUNT(*) FROM agent_approval_queue WHERE status = 'pending'",
        [],
    )
    .context("count pending agent approvals")
}

pub fn list_approvals(
    conn: &Connection,
    status: Option<&str>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> std::result::Result<Value, ApprovalError> {
    let filter_status = match status.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("all") => None,
        Some(valid) if is_valid_approval_status(valid) => Some(valid),
        Some(other) => {
            return Err(ApprovalError::BadRequest(format!(
                "invalid approval status '{other}'; expected one of pending, approved, rejected, executed, failed, all"
            )));
        }
    };
    let limit = limit
        .unwrap_or(DEFAULT_APPROVAL_LIST_LIMIT)
        .clamp(1, MAX_APPROVAL_LIST_LIMIT);
    let offset = offset.unwrap_or(0).max(0);
    if !table_exists_bool(conn, "agent_approval_queue") {
        return Ok(json!({
            "ok": true, "approvals": [], "pending_count": 0, "total": 0, "limit": limit, "offset": offset,
        }));
    }

    let pending_count = pending_approvals_count(conn).map_err(ApprovalError::Internal)?;
    let (total, approvals) = if let Some(st) = filter_status {
        let total: i64 = query_scalar(
            conn,
            "SELECT COUNT(*) FROM agent_approval_queue WHERE status = ?1",
            params![st],
        )
        .map_err(ApprovalError::Internal)?;
        let rows = query_vec(
            conn,
            &format!(
                "SELECT {APPROVAL_SELECT_COLS} FROM agent_approval_queue WHERE status = ?1 ORDER BY id DESC LIMIT ?2 OFFSET ?3"
            ),
            params![st, limit, offset],
            map_approval_row,
        )
        .map_err(ApprovalError::Internal)?;
        (total, rows)
    } else {
        let total: i64 = query_scalar(conn, "SELECT COUNT(*) FROM agent_approval_queue", [])
            .map_err(ApprovalError::Internal)?;
        let rows = query_vec(
            conn,
            &format!(
                "SELECT {APPROVAL_SELECT_COLS} FROM agent_approval_queue ORDER BY id DESC LIMIT ?1 OFFSET ?2"
            ),
            params![limit, offset],
            map_approval_row,
        )
        .map_err(ApprovalError::Internal)?;
        (total, rows)
    };
    Ok(json!({
        "ok": true,
        "approvals": approvals,
        "pending_count": pending_count,
        "total": total,
        "limit": limit,
        "offset": offset,
    }))
}

fn transition_pending_approval(
    conn: &Connection,
    approval_id: i64,
    next_status: &str,
    error_message: Option<String>,
    conflict_verb: &str,
) -> std::result::Result<ApprovalRecord, ApprovalError> {
    ensure_mcp_approval_tables(conn).map_err(ApprovalError::Internal)?;
    let now = utc_now_iso();
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .map_err(|e| ApprovalError::Internal(e.into()))?;
    let changed = tx
        .execute(
            "UPDATE agent_approval_queue
             SET status = ?1, decided_at = ?2, error_message = COALESCE(?3, error_message)
             WHERE id = ?4 AND status = 'pending'",
            params![next_status, now, error_message, approval_id],
        )
        .map_err(|e| ApprovalError::Internal(e.into()))?;
    if changed == 0 {
        let existing: Option<String> = query_scalar_opt(
            &tx,
            "SELECT status FROM agent_approval_queue WHERE id = ?1",
            params![approval_id],
        )
        .map_err(ApprovalError::Internal)?;
        return match existing {
            None => Err(ApprovalError::NotFound(format!(
                "approval {approval_id} not found"
            ))),
            Some(status) => Err(ApprovalError::Conflict(format!(
                "approval {approval_id} {conflict_verb} (status: '{status}')"
            ))),
        };
    }
    tx.commit().map_err(|e| ApprovalError::Internal(e.into()))?;
    get_approval(conn, approval_id)
        .map_err(ApprovalError::Internal)?
        .ok_or_else(|| ApprovalError::NotFound(format!("approval {approval_id} not found")))
}

pub fn reject_action(
    conn: &Connection,
    approval_id: i64,
    reason: Option<&str>,
) -> std::result::Result<ApprovalRecord, ApprovalError> {
    if approval_id <= 0 {
        return Err(ApprovalError::BadRequest(
            "approval id must be positive".to_string(),
        ));
    }
    let trimmed = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    transition_pending_approval(
        conn,
        approval_id,
        STATUS_REJECTED,
        trimmed,
        "cannot be rejected",
    )
}

pub async fn approve_and_execute_action(
    state: &AppState,
    approval_id: i64,
) -> std::result::Result<ApprovalRecord, ApprovalError> {
    if approval_id <= 0 {
        return Err(ApprovalError::BadRequest(
            "approval id must be positive".to_string(),
        ));
    }
    if !(state.capabilities.writes && !state.capabilities.read_only) {
        return Err(ApprovalError::WritesDisabled(
            "write capability is disabled".to_string(),
        ));
    }

    let pool = Arc::clone(&state.pool);
    let (peeked, scoped_artist_id) = tokio::task::spawn_blocking(
        move || -> std::result::Result<(ApprovalRecord, Option<i64>), ApprovalError> {
            let conn = pool.get().map_err(ApprovalError::Internal)?;
            ensure_mcp_approval_tables(&conn).map_err(ApprovalError::Internal)?;
            let record = get_approval(&conn, approval_id)
                .map_err(ApprovalError::Internal)?
                .ok_or_else(|| {
                    ApprovalError::NotFound(format!("approval {approval_id} not found"))
                })?;
            let artist_scope = if is_enforced_approval_action(&record.action_type) {
                resolve_enforced_artist_scope(&conn, &record.action_type, &record.payload)
            } else {
                None
            };
            Ok((record, artist_scope))
        },
    )
    .await
    .map_err(|e| ApprovalError::Internal(anyhow!("approval lookup task failed: {e}")))??;

    if peeked.status != STATUS_PENDING {
        return Err(ApprovalError::Conflict(format!(
            "approval {approval_id} has already been processed (status: '{}')",
            peeked.status
        )));
    }
    let file_slot = if is_enforced_approval_action(&peeked.action_type) {
        let guard = match scoped_artist_id {
            Some(aid) => state.scan.try_claim_artist(aid),
            None => state.scan.try_claim(),
        };
        Some(guard.ok_or_else(|| {
            ApprovalError::Busy(
                "another scan or file operation is running; retry approval shortly".to_string(),
            )
        })?)
    } else {
        None
    };

    let pool_claim = Arc::clone(&state.pool);
    let roots_claim = state.roots.clone();
    let claimed = tokio::task::spawn_blocking(move || {
        let conn = pool_claim.get().map_err(ApprovalError::Internal)?;
        ensure_mcp_approval_tables(&conn).map_err(ApprovalError::Internal)?;
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)
            .map_err(|e| ApprovalError::Internal(e.into()))?;
        let current_row = query_opt(
            &tx,
            &format!("SELECT {APPROVAL_SELECT_COLS} FROM agent_approval_queue WHERE id = ?1"),
            params![approval_id],
            map_approval_row,
        )
        .map_err(ApprovalError::Internal)?
        .ok_or_else(|| ApprovalError::NotFound(format!("approval {approval_id} not found")))?;
        if current_row.status != STATUS_PENDING {
            return Err(ApprovalError::Conflict(format!(
                "approval {approval_id} has already been processed (status: '{}')",
                current_row.status
            )));
        }
        // Optimistic Concurrency Control (OCC): re-compute canonical precondition digest
        // inside BEGIN IMMEDIATE before transitioning pending -> approved. Legacy rows with
        // NULL or empty precondition_digest stay backward-compatible.
        if let Some(expected_digest) = current_row
            .precondition_digest
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let roots_opt = if current_row.action_type == ACTION_RECYCLE_ITEMS {
                Some(&roots_claim)
            } else {
                None
            };
            let current_snapshot = compute_precondition_snapshot(
                &tx,
                roots_opt,
                &current_row.action_type,
                &current_row.payload,
            )
            .map_err(ApprovalError::Internal)?;
            match current_snapshot {
                Some((current_digest, current_snapshot_json))
                    if current_digest != expected_digest =>
                {
                    let drift = build_drift_details(
                        &current_row.action_type,
                        expected_digest,
                        &current_digest,
                        current_row.precondition_snapshot_json.as_deref(),
                        &current_snapshot_json,
                    );
                    // Drop tx without commit: ZERO DB or disk mutations!
                    return Err(ApprovalError::PreconditionConflict {
                        message: format!(
                            "approval {approval_id} precondition drifted since proposal; no changes were applied"
                        ),
                        drift,
                    });
                }
                None => {
                    let drift = json!({
                        "action_type": current_row.action_type,
                        "expected_digest": expected_digest,
                        "current_digest": Value::Null,
                        "reason": "target schema unavailable during precondition check",
                    });
                    return Err(ApprovalError::PreconditionConflict {
                        message: format!(
                            "approval {approval_id} precondition could not be verified; no changes were applied"
                        ),
                        drift,
                    });
                }
                _ => {}
            }
        }
        let now = utc_now_iso();
        let changed = tx
            .execute(
                "UPDATE agent_approval_queue
                 SET status = 'approved', decided_at = ?1
                 WHERE id = ?2 AND status = 'pending'",
                params![now, approval_id],
            )
            .map_err(|e| ApprovalError::Internal(e.into()))?;
        if changed == 0 {
            return Err(ApprovalError::Conflict(format!(
                "approval {approval_id} has already been processed"
            )));
        }
        tx.commit().map_err(|e| ApprovalError::Internal(e.into()))?;
        get_approval(&conn, approval_id)
            .map_err(ApprovalError::Internal)?
            .ok_or_else(|| ApprovalError::NotFound(format!("approval {approval_id} not found")))
    })
    .await
    .map_err(|e| ApprovalError::Internal(anyhow!("approval claim task failed: {e}")))??;

    let pool_exec = Arc::clone(&state.pool);
    let db_path = state.db_path.clone();
    let roots = state.roots.clone();
    let scan = Arc::clone(&state.scan);
    let action_type = claimed.action_type.clone();
    let payload = claimed.payload.clone();
    let summary = claimed.summary.clone();

    let exec_outcome = tokio::task::spawn_blocking(move || {
        let _file_slot = file_slot;
        let result = if action_type == ACTION_CLUSTER_COMMIT {
            let conn_holder = open_dedicated_or_pooled(&pool_exec, &db_path)?;
            execute_action_payload(conn_holder.as_ref(), &roots, &scan, &action_type, &payload)
        } else {
            let conn = pool_exec.get()?;
            execute_action_payload(&conn, &roots, &scan, &action_type, &payload)
        };
        let finalize_conn = pool_exec.get()?;
        finalize_approval_execution(&finalize_conn, approval_id, result)
    })
    .await;

    let final_record = match exec_outcome {
        Ok(Ok(record)) => record,
        other => {
            let err = match other {
                Ok(Err(e)) => e,
                Err(join_err) => {
                    anyhow!("approval execution task panicked or cancelled: {join_err}")
                }
                Ok(Ok(_)) => unreachable!(),
            };
            let pool_fallback = Arc::clone(&state.pool);
            let msg = err.to_string();
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(conn) = pool_fallback.get() {
                    let _ = finalize_approval_execution(&conn, approval_id, Err(anyhow!(msg)));
                }
            })
            .await;
            return Err(ApprovalError::Internal(err));
        }
    };

    state.event_bus.publish_task(json!({
        "kind": "mcp_approval",
        "approval_id": final_record.id,
        "action_type": final_record.action_type,
        "status": final_record.status,
        "summary": summary,
        "error_message": final_record.error_message,
    }));
    let event_name = if final_record.status == STATUS_EXECUTED {
        "mcp_approval_executed"
    } else {
        "mcp_approval_failed"
    };
    state.event_bus.publish_notification(json!({
        "event": event_name,
        "approval_id": final_record.id,
        "action_type": final_record.action_type,
        "status": final_record.status,
        "summary": final_record.summary,
        "error_message": final_record.error_message,
    }));
    Ok(final_record)
}

fn finalize_approval_execution(
    conn: &Connection,
    approval_id: i64,
    outcome: Result<Value>,
) -> Result<ApprovalRecord> {
    let now = utc_now_iso();
    match outcome {
        Ok(val) => {
            let encoded =
                serde_json::to_string(&val).context("serialize approval execution result")?;
            conn.execute(
                "UPDATE agent_approval_queue
                 SET status = 'executed', executed_at = ?1, result_json = ?2, error_message = NULL
                 WHERE id = ?3 AND status = 'approved'",
                params![now, encoded, approval_id],
            )
            .context("mark approval executed")?;
        }
        Err(err) => {
            conn.execute(
                "UPDATE agent_approval_queue
                 SET status = 'failed', executed_at = ?1, error_message = ?2
                 WHERE id = ?3 AND status = 'approved'",
                params![now, err.to_string(), approval_id],
            )
            .context("mark approval failed")?;
        }
    }
    get_approval(conn, approval_id)?
        .ok_or_else(|| anyhow!("approval {approval_id} disappeared during finalization"))
}

enum ConnGuard {
    Dedicated(Connection),
    Pooled(gallery_accel::db::PooledConn),
}

impl AsRef<Connection> for ConnGuard {
    fn as_ref(&self) -> &Connection {
        match self {
            Self::Dedicated(c) => c,
            Self::Pooled(c) => c,
        }
    }
}

fn open_dedicated_or_pooled(
    pool: &Arc<gallery_accel::db::DbPool>,
    db_path: &Path,
) -> Result<ConnGuard> {
    if !pool.config().read_only && db_path != Path::new(":memory:") {
        gallery_accel::db::open_writable_db(db_path).map(ConnGuard::Dedicated)
    } else {
        pool.get().map(ConnGuard::Pooled)
    }
}

pub(crate) fn execute_action_payload(
    conn: &Connection,
    roots: &MediaRoots,
    scan: &ScanControl,
    action_type: &str,
    payload: &Value,
) -> Result<Value> {
    match action_type {
        ACTION_TAG_ITEMS => execute_tag_items(conn, payload),
        ACTION_SET_ITEM_DATE => execute_set_item_date(conn, payload),
        ACTION_RECYCLE_ITEMS => execute_recycle_items(conn, roots, scan, payload),
        ACTION_CLUSTER_COMMIT => execute_cluster_commit(conn, roots, payload),
        ACTION_ARCHIVE_EXECUTE => execute_archive_execute(conn, roots, payload),
        other => Err(anyhow!("unsupported approval action_type: '{other}'")),
    }
}

#[derive(Deserialize)]
struct TagItemsPayload {
    item_ids: Vec<i64>,
    #[serde(default)]
    tag_names: Option<Vec<String>>,
    #[serde(default)]
    artist_id: Option<i64>,
    #[serde(default)]
    tag_ids: Option<Vec<i64>>,
    #[serde(default = "default_tag_mode")]
    mode: String,
}

fn default_tag_mode() -> String {
    "add".to_string()
}

fn execute_tag_items(conn: &Connection, payload: &Value) -> Result<Value> {
    let parsed: TagItemsPayload =
        serde_json::from_value(payload.clone()).context("invalid tag_items payload")?;
    if parsed.item_ids.is_empty() {
        return Err(anyhow!("item_ids must not be empty"));
    }
    if let Some(tag_names) = parsed.tag_names {
        return gallery_accel::tags_write::update_item_tags_by_name_response(
            conn,
            &parsed.item_ids,
            &tag_names,
            &parsed.mode,
        );
    }
    if let (Some(artist_id), Some(tag_ids)) = (parsed.artist_id, parsed.tag_ids) {
        return gallery_accel::tags_write::update_item_tags_response(
            conn,
            artist_id,
            &parsed.item_ids,
            &tag_ids,
            &parsed.mode,
        );
    }
    Err(anyhow!(
        "tag_items payload requires tag_names (or artist_id + tag_ids)"
    ))
}

#[derive(Deserialize)]
struct SetItemDatePayload {
    #[serde(default)]
    artist_id: Option<i64>,
    item_ids: Vec<i64>,
    #[serde(default)]
    manual_date: Option<String>,
}

fn execute_set_item_date(conn: &Connection, payload: &Value) -> Result<Value> {
    let parsed: SetItemDatePayload =
        serde_json::from_value(payload.clone()).context("invalid set_item_date payload")?;
    if parsed.item_ids.is_empty() {
        return Err(anyhow!("item_ids must not be empty"));
    }
    let normalized_date = parsed
        .manual_date
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(artist_id) = parsed.artist_id {
        return gallery_accel::item_dates::update_item_dates_response(
            conn,
            artist_id,
            &parsed.item_ids,
            normalized_date,
        );
    }
    let mut by_artist: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    let mut seen_ids = HashSet::new();
    let mut missing_ids = Vec::new();
    let mut stmt = conn.prepare("SELECT artist_id FROM items WHERE id = ?1")?;
    for &item_id in &parsed.item_ids {
        if item_id <= 0 {
            return Err(anyhow!("item_ids must be positive"));
        }
        if !seen_ids.insert(item_id) {
            return Err(anyhow!("item_ids must not contain duplicates"));
        }
        match stmt
            .query_row([item_id], |r| r.get::<_, i64>(0))
            .optional()?
        {
            Some(aid) => by_artist.entry(aid).or_default().push(item_id),
            None => missing_ids.push(item_id),
        }
    }
    if !missing_ids.is_empty() {
        return Err(anyhow!(
            "{} item(s) do not exist: {missing_ids:?}",
            missing_ids.len()
        ));
    }
    let mut all_updated = Vec::new();
    let mut total_count = 0i64;
    for (aid, ids) in by_artist {
        let res = gallery_accel::item_dates::update_item_dates_response(
            conn,
            aid,
            &ids,
            normalized_date,
        )?;
        total_count += res.get("count").and_then(Value::as_i64).unwrap_or(0);
        if let Some(items) = res.get("updated").and_then(Value::as_array) {
            all_updated.extend(items.iter().cloned());
        }
    }
    Ok(json!({
        "ok": true,
        "count": total_count,
        "manual_date": normalized_date,
        "updated": all_updated,
    }))
}

#[derive(Deserialize)]
struct RecycleItemsPayload {
    #[serde(default)]
    item_ids: Vec<i64>,
    #[serde(default)]
    paths: Vec<String>,
}

fn execute_recycle_items(
    conn: &Connection,
    roots: &MediaRoots,
    scan: &ScanControl,
    payload: &Value,
) -> Result<Value> {
    let parsed: RecycleItemsPayload =
        serde_json::from_value(payload.clone()).context("invalid recycle_items payload")?;
    let total_requested = parsed.item_ids.len() + parsed.paths.len();
    if total_requested == 0 {
        return Err(anyhow!("paths or item_ids must not be empty"));
    }
    if total_requested > MAX_RECYCLE_BATCH_ITEMS {
        return Err(anyhow!(
            "recycle batch exceeds maximum of {MAX_RECYCLE_BATCH_ITEMS} items"
        ));
    }

    let mut target_paths: Vec<(Option<i64>, String)> = Vec::with_capacity(total_requested);
    let mut seen = HashSet::new();
    let mut failed = Vec::new();
    for raw_path in parsed.paths {
        let trimmed = raw_path.trim().to_string();
        if !trimmed.is_empty() && seen.insert(trimmed.clone()) {
            target_paths.push((None, trimmed));
        }
    }
    if !parsed.item_ids.is_empty() {
        let mut stmt = conn.prepare("SELECT file_path FROM items WHERE id = ?1 AND missing = 0")?;
        for item_id in parsed.item_ids {
            match stmt
                .query_row([item_id], |r| r.get::<_, String>(0))
                .optional()?
            {
                Some(path) if seen.insert(path.clone()) => target_paths.push((Some(item_id), path)),
                Some(_) => {}
                None => failed.push(
                    json!({"item_id": item_id, "error": "item not found or already missing"}),
                ),
            }
        }
    }

    let batch_ctx = (!target_paths.is_empty())
        .then(|| gallery_accel::recycle::RecycleBatchContext::prepare(conn))
        .transpose()?;
    let (mut deleted, mut deleted_item_ids, mut recycled_entries) = (
        Vec::with_capacity(target_paths.len()),
        Vec::new(),
        Vec::new(),
    );
    let (mut deleted_auto_refs, mut interrupted) = (0i64, false);

    for (item_id_opt, path) in target_paths {
        if scan.is_shutting_down() {
            interrupted = true;
            break;
        }
        let result = match batch_ctx.as_ref() {
            Some(ctx) => gallery_accel::media_serve::delete_item_to_recycle_with_ctx(
                conn, &path, roots, ctx, true,
            ),
            None => gallery_accel::media_serve::delete_to_recycle(&path, roots, conn),
        };
        match result {
            Ok(mut val) => {
                deleted_auto_refs += val
                    .get("deleted_auto_character_refs")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if let Some(id) = item_id_opt {
                    deleted_item_ids.push(id);
                    if let Some(obj) = val.as_object_mut() {
                        obj.entry("item_id").or_insert_with(|| json!(id));
                    }
                }
                recycled_entries.push(json!({
                    "item_id": val.get("item_id").cloned().unwrap_or(Value::Null),
                    "recycle_entry_id": val.get("recycle_entry_id").cloned().unwrap_or(Value::Null),
                    "restorable": val.get("restorable").and_then(Value::as_bool).unwrap_or(false),
                }));
                deleted.push(val);
            }
            Err((status, val)) => {
                let mut entry = json!({
                    "path": path,
                    "status": status.as_u16(),
                    "error": val.get("error").cloned().unwrap_or(val),
                });
                if let Some(id) = item_id_opt {
                    entry["item_id"] = json!(id);
                }
                failed.push(entry);
            }
        }
    }
    if !deleted.is_empty() {
        gallery_accel::artists::invalidate_artists_cache();
        if deleted_auto_refs > 0 {
            let _ = gallery_accel::product_ui::rebuild_character_index(conn);
        }
    }
    if deleted.is_empty() && !failed.is_empty() {
        let first_err = failed
            .first()
            .and_then(|v| v.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("recycle failed");
        return Err(anyhow!(
            "all {} recycle item(s) failed (first error: {first_err})",
            failed.len()
        ));
    }
    Ok(json!({
        "ok": failed.is_empty() && !interrupted,
        "deleted_count": deleted.len(),
        "failed_count": failed.len(),
        "interrupted": interrupted,
        "deleted_item_ids": deleted_item_ids,
        "recycled_entries": recycled_entries,
        "deleted": deleted,
        "failed": failed,
    }))
}

#[derive(Deserialize)]
struct ClusterCommitPayload {
    artist_id: i64,
    #[serde(default)]
    decisions: Vec<Value>,
    #[serde(default)]
    noise_decisions: Vec<Value>,
    #[serde(default)]
    after_item_id: Option<i64>,
    #[serde(default)]
    ignore_tags: Vec<String>,
}

fn execute_cluster_commit(conn: &Connection, roots: &MediaRoots, payload: &Value) -> Result<Value> {
    let parsed: ClusterCommitPayload =
        serde_json::from_value(payload.clone()).context("invalid cluster_commit payload")?;
    gallery_accel::character_organize::commit_cluster_and_noise_decisions_with_options(
        conn,
        roots,
        parsed.artist_id,
        &parsed.decisions,
        &parsed.noise_decisions,
        parsed.after_item_id,
        &parsed.ignore_tags,
    )
}

#[derive(Deserialize)]
struct ArchiveExecutePayload {
    #[serde(default)]
    artist_id: Option<i64>,
    #[serde(default)]
    plan_ids: Option<Vec<i64>>,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    all_artists: bool,
}

fn execute_archive_execute(
    conn: &Connection,
    roots: &MediaRoots,
    payload: &Value,
) -> Result<Value> {
    let parsed: ArchiveExecutePayload =
        serde_json::from_value(payload.clone()).context("invalid archive_execute payload")?;
    if parsed.all_artists {
        return gallery_accel::folder_archive::run_folder_rename_all_now(conn, roots);
    }
    let artist_id = parsed
        .artist_id
        .ok_or_else(|| anyhow!("archive_execute requires artist_id or all_artists=true"))?;
    if artist_id <= 0 {
        return Err(anyhow!("artist_id must be positive"));
    }
    if parsed
        .plan_ids
        .as_ref()
        .is_some_and(|ids| ids.iter().any(|id| *id <= 0))
    {
        return Err(anyhow!("plan_ids must be positive"));
    }
    gallery_accel::folder_archive::execute_folder_renames_selected(
        conn,
        roots,
        artist_id,
        parsed.plan_ids.as_deref(),
        parsed.dry_run,
    )
}

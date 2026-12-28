use std::cmp::Ordering;
use std::collections::HashMap;

use anyhow::Result;
use rusqlite::Connection;
use serde_json::{json, Map, Value};

use crate::db::query_vec_cached;
use crate::fs_util::display_path;
use crate::media_roots::MediaRoots;

pub fn operation_history_response(
    conn: &Connection,
    roots: &MediaRoots,
    limit: Option<i64>,
) -> Result<Value> {
    let limit = match limit {
        Some(v) if v > 0 => v.min(crate::MAX_OPERATION_LOG_LIMIT),
        _ => crate::DEFAULT_PREVIEW_RECYCLE_LIMIT,
    };
    let artist_names: HashMap<i64, String> =
        query_vec_cached(conn, "SELECT id, name FROM artists", [], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?
        .into_iter()
        .collect();
    let mut history = operation_move_history(conn, roots, limit, &artist_names)?;
    history.extend(operation_folder_rename_history(
        conn,
        roots,
        limit,
        &artist_names,
    )?);
    history.sort_by(|left, right| {
        let r_at = right.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        let l_at = left.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        r_at.partial_cmp(&l_at)
            .unwrap_or(Ordering::Equal)
            .then_with(|| {
                let r_id = right.get("id").and_then(Value::as_str).unwrap_or("");
                let l_id = left.get("id").and_then(Value::as_str).unwrap_or("");
                r_id.cmp(l_id)
            })
    });
    let total: i64 = conn.query_row(
        "SELECT
            (SELECT COUNT(*) FROM move_history)
            + COALESCE(
                (SELECT SUM(MAX(1, json_array_length(
                    CASE WHEN json_valid(COALESCE(execution_log, ''))
                         THEN COALESCE(execution_log, '[]') ELSE '[]' END
                 )))
                 FROM folder_rename_plans
                 WHERE (executed_at IS NOT NULL OR execution_log != '[]')
                   AND (executed_at IS NOT NULL OR COALESCE(execution_log, '') != '[]')),
                0
            )",
        [],
        |row| row.get(0),
    )?;
    history.truncate(limit as usize);
    Ok(json!({ "history": history, "total": total, "limit": limit }))
}

fn operation_move_history(
    conn: &Connection,
    roots: &MediaRoots,
    limit: i64,
    artist_names: &HashMap<i64, String>,
) -> Result<Vec<Value>> {
    let rows = query_vec_cached(
        conn,
        "SELECT id, item_id, artist_id, old_path, new_path, reason, status,
                COALESCE(details, ''), created_at, applied_at, reverted_at
         FROM move_history
         ORDER BY COALESCE(reverted_at, applied_at, created_at) DESC, id DESC
         LIMIT ?",
        [limit],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, f64>(8)?,
                r.get::<_, Option<f64>>(9)?,
                r.get::<_, Option<f64>>(10)?,
            ))
        },
    )?;
    Ok(rows
        .into_iter()
        .map(
            |(
                id,
                item_id,
                artist_id,
                old_path,
                new_path,
                reason,
                status,
                details,
                created_at,
                applied_at,
                reverted_at,
            )| {
                let (source, target) = if status == "reverted" {
                    (new_path, old_path)
                } else {
                    (old_path, new_path)
                };
                let display_source = if source.is_empty() {
                    String::new()
                } else {
                    display_path(&source, roots)
                };
                let display_target = if target.is_empty() {
                    String::new()
                } else {
                    display_path(&target, roots)
                };
                let empty_folders = serde_json::from_str::<Value>(&details)
                    .ok()
                    .and_then(|v| v.as_object().and_then(|o| o.get("empty_folders").cloned()))
                    .map(|v| operation_empty_folders(Some(&v)))
                    .unwrap_or_else(|| json!([]));
                json!({
                    "id": format!("move:{id}"),
                    "kind": "move",
                    "status": status,
                    "at": reverted_at.or(applied_at).unwrap_or(created_at),
                    "artist_id": artist_id,
                    "artist_name": artist_names.get(&artist_id).cloned().unwrap_or_default(),
                    "source": source,
                    "target": target,
                    "display_source": display_source,
                    "display_target": display_target,
                    "reason": reason,
                    "item_id": item_id,
                    "updated_items": i64::from(matches!(status.as_str(), "applied" | "reverted")),
                    "empty_folders": empty_folders,
                })
            },
        )
        .collect())
}

pub(crate) fn operation_folder_rename_history(
    conn: &Connection,
    roots: &MediaRoots,
    limit: i64,
    artist_names: &HashMap<i64, String>,
) -> Result<Vec<Value>> {
    let rows = query_vec_cached(
        conn,
        "SELECT id, artist_id, COALESCE(source_folder, ''), COALESCE(target_folder, ''),
                COALESCE(status, ''), executed_at, COALESCE(execution_log, ''),
                COALESCE(plan_kind, '')
         FROM folder_rename_plans
         WHERE executed_at IS NOT NULL OR execution_log != '[]'
         ORDER BY MAX(COALESCE(executed_at, 0.0), COALESCE(updated_at, 0.0), COALESCE(created_at, 0.0)) DESC, id DESC
         LIMIT ?",
        [limit],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<f64>>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
            ))
        },
    )?;
    let mut history = Vec::new();
    for (
        id,
        artist_id,
        source_folder,
        target_folder,
        status,
        executed_at,
        execution_log,
        plan_kind,
    ) in rows
    {
        let mut entries: Vec<Map<String, Value>> = serde_json::from_str::<Value>(&execution_log)
            .ok()
            .and_then(|v| {
                v.as_array()
                    .map(|arr| arr.iter().filter_map(|e| e.as_object().cloned()).collect())
            })
            .unwrap_or_default();
        if entries.is_empty() {
            entries.push(Map::new());
        }
        for (index, entry) in entries.iter().enumerate() {
            let source = entry_str(entry.get("source"))
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| source_folder.clone());
            let target = entry_str(entry.get("target"))
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| target_folder.clone());
            let at = entry_f64(entry.get("at")).or(executed_at).unwrap_or(0.0);
            let updated_items = entry_i64(entry.get("updated_items")).unwrap_or(0);
            let display_source = if source.is_empty() {
                source_folder.clone()
            } else {
                display_path(&source, roots)
            };
            let display_target = if target.is_empty() {
                target_folder.clone()
            } else {
                display_path(&target, roots)
            };
            let event_status = entry_str(entry.get("status"))
                .filter(|v| !v.is_empty())
                .or_else(|| (!status.is_empty()).then(|| status.clone()))
                .unwrap_or_else(|| "executed".to_string());
            let reason = entry_str(entry.get("reason"))
                .filter(|v| !v.is_empty())
                .or_else(|| (!plan_kind.is_empty()).then(|| plan_kind.clone()))
                .unwrap_or_else(|| "folder_rename".to_string());
            let message = entry_str(entry.get("message"))
                .filter(|v| !v.is_empty())
                .or_else(|| {
                    matches!(
                        reason.as_str(),
                        "backup_failed"
                            | "source_missing"
                            | "target_exists"
                            | "bad_folder_path"
                            | "db_update_failed"
                            | "outside_artist"
                            | "permission_denied"
                            | "execution_failed"
                            | "manual_review"
                    )
                    .then(|| crate::folder_archive::archive_failure_message(&reason).to_string())
                })
                .unwrap_or_default();
            let target_folders: Vec<String> = entry
                .get("targets")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| entry_str(Some(item)))
                        .collect()
                })
                .unwrap_or_default();
            history.push(json!({
                "id": format!("folder_rename:{id}:{index}"),
                "kind": "folder_rename",
                "status": event_status,
                "at": at,
                "artist_id": artist_id,
                "artist_name": artist_names.get(&artist_id).cloned().unwrap_or_default(),
                "source": source,
                "target": target,
                "display_source": display_source,
                "display_target": display_target,
                "target_folders": target_folders,
                "reason": reason,
                "message": message,
                "plan_id": id,
                "updated_items": updated_items,
                "backup": entry_str(entry.get("backup")).unwrap_or_default(),
                "empty_folders": operation_empty_folders(entry.get("empty_folders")),
            }));
        }
    }
    Ok(history)
}

fn operation_empty_folders(value: Option<&Value>) -> Value {
    Value::Array(
        value
            .and_then(Value::as_array)
            .map(|items| items.iter().filter(|i| i.is_object()).cloned().collect())
            .unwrap_or_default(),
    )
}

fn entry_str(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn entry_f64(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse::<f64>().ok(),
        _ => None,
    }
}

fn entry_i64(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse::<i64>().ok(),
        _ => None,
    }
}

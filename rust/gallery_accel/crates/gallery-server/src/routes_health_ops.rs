//! HTTP handlers for health, capabilities, scans, hashing, backups, and operational logs.

use std::collections::HashMap;
use std::path::Path as FsPath;

use axum::extract::ws::{Message as WsMessage, WebSocketUpgrade};
use axum::response::sse::Event as SseEvent;
use axum::routing::{get, post};
use axum::Router;
use serde::Deserialize;

use crate::route_kit::{
    bus_sse_response, db_get, db_get_q_roots, open_ml_conn, ApiError, ApiResult, BUSY_FILE_OP,
    BUSY_SCAN_OP,
};
use gallery_accel::product_ui::{read_log_tail as read_bounded_log_tail, recent_log_errors};
use gallery_accel::route_params::LimitQuery;

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/favicon.ico", get(api_favicon))
        .route("/metrics", get(api_metrics))
        .route("/api/health", get(api_health))
        .route(
            "/api/tasks/summary",
            get(|State(s): State<AppState>| async move {
                collect_task_summary_value(&s).await.map(Json)
            }),
        )
        .route("/api/events/stream", get(api_events_stream))
        .route(
            "/api/notifications/settings",
            get(api_notifications_settings_get).put(api_notifications_settings_put),
        )
        .route("/api/notifications/test", post(api_notifications_test))
        .route(
            "/api/workers/schedule",
            get(api_workers_schedule_get).put(api_workers_schedule_put),
        )
        .route("/api/capabilities", get(api_capabilities))
        .route("/api/hash/status", db_get(hash_status_response))
        .route(
            "/api/operation-log",
            db_get_q_roots(|c, r, q: HashMap<String, String>| {
                let limit = q.get("limit").and_then(|v| v.parse().ok());
                let error_limit = q.get("error_limit").and_then(|v| v.parse().ok());
                operation_log_response(c, r, limit, error_limit)
            }),
        )
        .route(
            "/api/operation-log/history",
            db_get_q_roots(|c, r, q: LimitQuery| operation_history_response(c, r, q.limit)),
        )
        .route("/ws/scan", get(api_ws_scan))
        .route(
            "/api/scan",
            post(|State(s): State<AppState>| async move { spawn_background_scan(&s, None) }),
        )
        .route("/api/scan/folder", post(api_scan_folder))
        .route(
            "/api/scan/stop",
            post(|State(s): State<AppState>| async move {
                if !s.scan.is_running() {
                    return Json(json!({"ok": false, "message": "Not scanning"}));
                }
                s.scan.request_stop();
                s.event_bus
                    .publish_task(json!({"id": "scan", "kind": "scan", "status": "stopping"}));
                Json(json!({"ok": true}))
            }),
        )
        .route("/api/scan/state", db_get(get_scan_state))
        .route("/api/hash/run", post(api_hash_run))
        .route("/api/backup", post(api_backup))
        .route("/api/ui-log", post(api_ui_log))
        .route("/api/logs/tail", get(api_logs_tail))
}

async fn api_capabilities(State(state): State<AppState>) -> Json<Value> {
    let c = state.capabilities;
    Json(json!({
        "read_only": c.read_only,
        "writes": c.writes,
        "media": c.media,
        "ml": c.ml,
        "db_mode": if c.read_only { "read-only" } else { "read-write" },
    }))
}

/// Blocking portion of `/api/health`: SQLite reads, backup-dir listing,
/// per-root `is_dir` probes, and bounded log tails.
pub(super) fn health_body(
    pool: &Arc<DbPool>,
    db_path: &FsPath,
    data_dir: &FsPath,
    roots: &MediaRoots,
    workers: &Value,
) -> Value {
    let conn = pool.get().ok();
    let mut body = health_summary(Some(db_path), conn.as_deref());
    body["workers"] = workers.clone();
    for name in ["scan", "hash", "backup"] {
        if workers[name]["last"]["error"].as_str().is_some() {
            mark_degraded(&mut body, &format!("worker_{name}"));
        }
    }
    let scan = match conn.as_deref() {
        Some(conn) => match get_scan_state(conn) {
            Ok(scan) => scan,
            Err(error) => {
                let message = error.to_string();
                body["scan_error"] = json!(message);
                mark_degraded(&mut body, "database_error");
                json!({"status": "error", "phase": message})
            }
        },
        None => {
            mark_degraded(&mut body, "database_connection_unavailable");
            json!({"status": "unknown", "phase": "database connection unavailable"})
        }
    };
    body["scan"] = scan;
    body["scan_schedule"] = worker_schedule(
        workers,
        "scan",
        env_positive_u64("SCAN_INTERVAL", 0),
        false,
        "next_auto_scan_at",
    );
    body["backups"] = backup_summary(&data_dir.join("db-backups"));
    if body["backups"]["error"].as_str().is_some() {
        mark_degraded(&mut body, "backup_error");
    }
    let media_root_count = roots.real_paths.len().max(roots.roots.len());
    let accessible = (0..roots.roots.len())
        .filter(|&i| {
            roots
                .real_root_at(i)
                .is_some_and(|p| FsPath::new(p).is_dir())
        })
        .count();
    let per_root_artists: Vec<Value> = if let Some(conn) = conn.as_deref() {
        let artist_paths: Vec<String> = conn
            .prepare("SELECT path FROM artists WHERE missing = 0")
            .and_then(|mut stmt| {
                stmt.query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap_or_default();
        (0..roots.roots.len())
            .map(|i| {
                let virtual_root = &roots.roots[i];
                let real_root = roots.real_root_at(i).unwrap_or(virtual_root);
                let label = roots.labels.get(i).cloned().unwrap_or_default();
                let count = artist_paths
                    .iter()
                    .filter(|path| {
                        stored_path_is_under_root(path, virtual_root)
                            || stored_path_is_under_root(path, real_root)
                    })
                    .count();
                json!({
                    "root_index": i,
                    "label": label,
                    "artist_count": count as i64,
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    body["media_roots"] = json!({
        "count": media_root_count as i64,
        "accessible": accessible as i64,
        "per_root_artists": per_root_artists,
    });
    body["backups"]["last_backup_time"] = body["backups"]["latest"]["updated_at"].clone();
    let hk_summary = backup_summary(&data_dir.join("db-backups").join("housekeeping"));
    body["backups"]["last_housekeeping_backup_time"] = hk_summary["latest"]["updated_at"].clone();
    body["logs"] = health_logs_summary(data_dir);
    body["recent_errors"] = json!(recent_log_errors(&data_dir.join("logs"), 8));
    body["backup_schedule"] = worker_schedule(
        workers,
        "backup",
        env_positive_u64("DB_BACKUP_INTERVAL", 0),
        env_flag("DB_BACKUP_ON_START"),
        "next_run_at",
    );
    if let Some(conn) = conn.as_deref() {
        let recycle_moving: Option<i64> = conn
            .query_row(
                "SELECT COUNT(*) FROM recycle_entries WHERE status = 'moving'",
                [],
                |row| row.get(0),
            )
            .ok();
        body["recycle"] = json!({"awaiting_reconciliation": recycle_moving});
        match folder_archive_failed_plans_count(conn) {
            Ok(count) => {
                body["folder_archive"] = json!({"failed_plans": count});
                if count > 0 {
                    mark_degraded(&mut body, "folder_archive_failed_plans");
                }
            }
            Err(error) => {
                body["folder_archive"] = json!({
                    "failed_plans": Value::Null,
                    "error": error.to_string()
                });
                mark_degraded(&mut body, "database_error");
            }
        }
    } else {
        body["recycle"] = json!({"awaiting_reconciliation": Value::Null});
        body["folder_archive"] = json!({"failed_plans": Value::Null});
    }
    body
}

async fn api_health(State(state): State<AppState>) -> Json<Value> {
    let workers = state.workers.snapshot();
    let pool = Arc::clone(&state.pool);
    let db_path = state.db_path.clone();
    let data_dir = state.data_dir.clone();
    let roots = state.roots.clone();
    let mut body = tokio::task::spawn_blocking(move || {
        health_body(&pool, &db_path, &data_dir, &roots, &workers)
    })
    .await
    .unwrap_or_else(|error| {
        let mut body = json!({"error": error.to_string()});
        mark_degraded(&mut body, "health_worker_failed");
        body
    });
    if state.workers.recovered_from_poison() {
        mark_degraded(&mut body, "worker_status_mutex_poisoned");
    }
    if body["degraded"] == json!(true) {
        let reasons: Vec<String> = body["degraded_reasons"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let summary_text = if reasons.is_empty() {
            "health_degraded".to_string()
        } else {
            reasons.join(", ")
        };
        gallery_accel::spawn_background_notification(
            Arc::clone(&state.pool),
            state.notifications.clone(),
            state.event_bus.clone(),
            gallery_accel::NotificationEventKind::HealthDegraded,
            format!("health:{summary_text}"),
            "系统健康状态降级",
            format!("检测到降级项：{summary_text}"),
            json!({"degraded_reasons": reasons}),
        );
    }
    Json(body)
}

pub(super) async fn api_favicon() -> StatusCode {
    StatusCode::NO_CONTENT
}

fn mark_degraded(body: &mut Value, reason: &str) {
    if let Some(reasons) = body["degraded_reasons"].as_array_mut() {
        if !reasons.iter().any(|value| value.as_str() == Some(reason)) {
            reasons.push(json!(reason));
        }
    } else {
        body["degraded_reasons"] = json!([reason]);
    }
    body["degraded"] = json!(true);
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn worker_schedule(
    workers: &Value,
    name: &str,
    interval: u64,
    on_start: bool,
    next_key: &str,
) -> Value {
    let worker = workers.get(name).cloned().unwrap_or_else(|| json!({}));
    let next_at = worker.get("next_at").and_then(Value::as_f64).unwrap_or(0.0);
    let enabled = interval > 0 || on_start || worker["running"].as_bool().unwrap_or(false);
    let now = now_seconds();
    let overdue = enabled && next_at > 0.0 && next_at <= now;
    let seconds_until_next = (enabled && next_at > 0.0).then(|| {
        if overdue {
            0.0
        } else {
            (next_at - now).max(0.0)
        }
    });
    let mut schedule = json!({
        "enabled": enabled,
        "interval": interval,
        "on_start": on_start,
        next_key: next_at,
        "seconds_until_next": seconds_until_next,
        "overdue": overdue,
        "deferred_by_manual": false,
    });
    if let Some(error) = worker["last"]["error"].as_str() {
        schedule["last_error"] = json!(error);
    }
    schedule
}

fn metadata_updated_at(metadata: &std::fs::Metadata) -> Option<f64> {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs_f64())
}

fn health_file_summary(path: &FsPath) -> Value {
    let mut summary = json!({
        "path": path.display().to_string(),
        "exists": false,
        "size_bytes": 0,
        "updated_at": Value::Null,
    });
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => {
            summary["exists"] = json!(true);
            summary["size_bytes"] = json!(meta.len());
            summary["updated_at"] = json!(metadata_updated_at(&meta));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            summary["error"] = json!(error.to_string());
        }
    }
    summary
}

fn health_logs_summary(data_dir: &FsPath) -> Value {
    let root = data_dir.join("logs");
    json!({
        "root": root.display().to_string(),
        "gallery_log": health_file_summary(&root.join("gallery.log")),
        "ui_actions_log": health_file_summary(&root.join("ui-actions.log")),
    })
}

pub(super) fn backup_timestamp(path: &FsPath, db_path: &FsPath) -> Option<f64> {
    if let Ok(raw) = std::fs::read_to_string(path.join("metadata.json")) {
        if let Some(value) = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|metadata| metadata.get("created_at").and_then(Value::as_f64))
        {
            return Some(value);
        }
    }
    // Parse directory label in local time to match `db_backup::create_db_backup_in`.
    use chrono::TimeZone;
    if let Some(value) = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| chrono::NaiveDateTime::parse_from_str(name, "%Y%m%d-%H%M%S").ok())
        .and_then(|value| {
            chrono::Local
                .from_local_datetime(&value)
                .earliest()
                .map(|local| local.timestamp() as f64)
        })
    {
        return Some(value);
    }
    std::fs::metadata(db_path)
        .or_else(|_| std::fs::metadata(path))
        .ok()
        .and_then(|metadata| metadata_updated_at(&metadata))
}

pub(super) fn backup_summary(root: &FsPath) -> Value {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            let zero = if error.kind() == std::io::ErrorKind::NotFound {
                json!(0)
            } else {
                Value::Null
            };
            let mut val = json!({
                "root": root.display().to_string(),
                "count": zero,
                "retained_count": zero,
                "total_size_bytes": zero,
                "latest": Value::Null,
                "recent": [],
            });
            if error.kind() != std::io::ErrorKind::NotFound {
                val["error"] = json!(error.to_string());
            }
            return val;
        }
    };
    let mut backups = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_hidden = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_none_or(|n| n.starts_with('.'));
        if is_hidden || !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let db_path = path.join("gallery.db");
        if !db_path.is_file() && !path.join("metadata.json").is_file() {
            continue;
        }
        let size_bytes = std::fs::metadata(&db_path)
            .ok()
            .filter(|m| m.is_file())
            .map_or(0, |m| m.len());
        let Some(updated_at) = backup_timestamp(&path, &db_path) else {
            continue;
        };
        backups.push(json!({
            "name": path.file_name().and_then(|n| n.to_str()).unwrap_or_default(),
            "path": path.display().to_string(),
            "size_bytes": size_bytes,
            "updated_at": updated_at,
        }));
    }
    backups.sort_by(|left, right| {
        right["updated_at"]
            .as_f64()
            .partial_cmp(&left["updated_at"].as_f64())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let count = backups.len();
    let total_size_bytes = backups
        .iter()
        .filter_map(|backup| backup["size_bytes"].as_u64())
        .sum::<u64>();
    let recent = backups.into_iter().take(5).collect::<Vec<_>>();
    json!({
        "root": root.display().to_string(),
        "count": count,
        "retained_count": count,
        "total_size_bytes": total_size_bytes,
        "latest": recent.first().cloned().unwrap_or(Value::Null),
        "recent": recent,
    })
}

fn spawn_background_scan(state: &AppState, scope: Option<(i64, Option<String>)>) -> ApiResult {
    let guard = state.require_scan_slot(BUSY_SCAN_OP)?;
    let db_path = state.db_path.clone();
    let roots = state.roots.clone();
    let control = Arc::clone(&state.scan);
    let stats_gate = Arc::clone(&state.stats_gate);
    let pool = Arc::clone(&state.pool);
    let event_bus = state.event_bus.clone();
    let notifications = state.notifications.clone();
    event_bus.publish_task(json!({"id": "scan", "kind": "scan", "status": "running"}));
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let _io_prio = gallery_accel::IoPriorityIdleGuard::enter();
        let conn = match open_writable_db(&db_path) {
            Ok(c) => c,
            Err(err) => {
                log_error!("scan open db failed: {err}");
                event_bus.publish_task(json!({"id": "scan", "kind": "scan", "status": "failed"}));
                return;
            }
        };
        let is_full = scope.is_none();
        let outcome = match scope {
            None => run_full_library_scan_claimed(&conn, &roots, &control),
            Some((artist_id, folder)) => {
                run_scan_claimed(&conn, &roots, &control, Some(artist_id), folder.as_deref())
            }
        };
        stats_gate.refresh_after_work(&conn);
        match outcome {
            Ok(outcome) => {
                let phase = outcome.get("phase").and_then(Value::as_str).unwrap_or("");
                if phase == "partial" || phase == "failed" {
                    let label = if is_full { "scan" } else { "scan folder" };
                    log_warn!(
                        "{label} finished with {phase}: {}",
                        outcome.get("errors").unwrap_or(&json!([]))
                    );
                }
                let status = if phase == "failed" {
                    "failed"
                } else {
                    "completed"
                };
                if is_full {
                    let scanned = outcome["scanned"].as_u64().unwrap_or(0);
                    let added = outcome["added"].as_u64().unwrap_or(0);
                    let candidates = outcome["candidates"].as_u64().unwrap_or(0);
                    event_bus.publish_task(json!({
                        "id": "scan", "kind": "scan", "status": status, "current": scanned,
                    }));
                    gallery_accel::spawn_background_notification(
                        Arc::clone(&pool),
                        notifications.clone(),
                        event_bus.clone(),
                        gallery_accel::NotificationEventKind::ScanDone,
                        "manual_scan",
                        "全库扫描完成",
                        format!("已扫描 {scanned} 项，新增 {added} 项"),
                        json!({"scanned": scanned, "added": added, "candidates": candidates}),
                    );
                    if candidates > 0 {
                        gallery_accel::spawn_background_notification(
                            Arc::clone(&pool),
                            notifications,
                            event_bus,
                            gallery_accel::NotificationEventKind::ManualReview,
                            "manual_scan_candidates",
                            "发现待人工核对项",
                            format!("本次扫描产生 {candidates} 条待处理候选项"),
                            json!({"candidates": candidates}),
                        );
                    }
                } else {
                    event_bus.publish_task(json!({"id": "scan", "kind": "scan", "status": status}));
                }
            }
            Err(err) => {
                log_error!("scan failed: {err}");
                event_bus.publish_task(json!({"id": "scan", "kind": "scan", "status": "failed"}));
            }
        }
    });
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
pub(super) struct ScanFolderQuery {
    artist_id: i64,
    folder: Option<String>,
}

pub(super) async fn api_scan_folder(
    State(state): State<AppState>,
    Query(q): Query<ScanFolderQuery>,
) -> ApiResult {
    // Reject traversal/escape before claiming the scan slot.
    let artist_id = q.artist_id;
    let folder = q.folder.clone();
    state
        .spawn_blocking_read_roots(move |conn, roots| {
            let artist_path: String = conn
                .query_row(
                    "SELECT path FROM artists WHERE id=? AND COALESCE(missing,0)=0",
                    rusqlite::params![artist_id],
                    |r| r.get(0),
                )
                .map_err(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => ApiError::not_found("artist not found"),
                    other => ApiError::from(other),
                })?;
            resolve_scan_scope(&artist_path, folder.as_deref(), roots).map_err(|e| {
                let msg = e.to_string();
                let code = if msg.contains("outside") {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::BAD_REQUEST
                };
                ApiError::json(code, json!({"error": msg, "ok": false}))
            })?;
            Ok(())
        })
        .await?;
    spawn_background_scan(&state, Some((q.artist_id, q.folder)))
}

async fn api_hash_run(State(state): State<AppState>) -> ApiResult {
    let guard = state.require_scan_slot(BUSY_FILE_OP)?;
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let stats_gate = Arc::clone(&state.stats_gate);
    let max_mbps = state.workers.schedule_snapshot().hash_max_mbps;
    let value = tokio::task::spawn_blocking(move || -> ApiResult<Value> {
        let _slot = guard;
        let _io_prio = gallery_accel::IoPriorityIdleGuard::enter();
        let conn = pool.get()?;
        let result = gallery_accel::run_hash_batch_with_budget_and_mbps(
            &conn,
            &roots,
            32,
            gallery_accel::HashCommitBudget::default(),
            Some(max_mbps),
        );
        stats_gate.refresh_after_work(&conn);
        Ok(result?)
    })
    .await??;
    state
        .event_bus
        .publish_task(json!({"id": "hash", "kind": "hash", "status": "updated"}));
    Ok(Json(value))
}

pub(super) async fn api_backup(State(state): State<AppState>) -> ApiResult {
    let Some(guard) = state.workers.try_claim_backup() else {
        return Err(ApiError::conflict("a database backup is already running"));
    };
    let pool = Arc::clone(&state.pool);
    let db_path = state.db_path.clone();
    let event_bus = state.event_bus.clone();
    let notifications = state.notifications.clone();
    event_bus.publish_task(json!({"id": "backup", "kind": "backup", "status": "running"}));
    let outcome = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let _guard = guard;
        let conn = open_ml_conn(&pool, &db_path)?;
        create_db_backup(&conn).map(|path| json!({"ok": true, "path": path}))
    })
    .await?;
    match outcome {
        Ok(value) => {
            event_bus
                .publish_task(json!({"id": "backup", "kind": "backup", "status": "completed"}));
            Ok(Json(value))
        }
        Err(error) => {
            event_bus.publish_task(json!({"id": "backup", "kind": "backup", "status": "failed"}));
            gallery_accel::spawn_background_notification(
                Arc::clone(&state.pool),
                notifications,
                event_bus,
                gallery_accel::NotificationEventKind::BackupFailed,
                "manual_backup",
                "手动数据库备份失败",
                error.to_string(),
                json!({"trigger": "manual"}),
            );
            Err(ApiError::from(error))
        }
    }
}

pub(super) const UI_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;
pub(super) const UI_LOG_BACKUP_COUNT: usize = 3;
const UI_LOG_LINE_MAX_BYTES: usize = 8 * 1024;
const LOG_TAIL_DEFAULT_BYTES: u64 = 256 * 1024;
const LOG_TAIL_MAX_BYTES: u64 = 256 * 1024;
const LOG_TAIL_DEFAULT_LINES: usize = 200;
const LOG_TAIL_MAX_LINES: usize = 2_000;
static UI_LOG_LOCK: Mutex<()> = Mutex::new(());

fn log_path(data_dir: &FsPath, name: &str) -> PathBuf {
    data_dir.join("logs").join(name)
}

pub(super) fn env_positive_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

fn rotated_log_path(path: &FsPath, number: usize) -> PathBuf {
    PathBuf::from(format!("{}.{}", path.display(), number))
}

fn rotate_log(path: &FsPath, backups: usize) -> std::io::Result<()> {
    for number in (1..=backups).rev() {
        let source = if number == 1 {
            path.to_path_buf()
        } else {
            rotated_log_path(path, number - 1)
        };
        if !source.is_file() {
            continue;
        }
        let target = rotated_log_path(path, number);
        if target.exists() {
            std::fs::remove_file(&target)?;
        }
        std::fs::rename(source, target)?;
    }
    Ok(())
}

fn append_ui_log(path: &FsPath, line: &str, max_bytes: u64, backups: usize) -> std::io::Result<()> {
    use std::io::Write;
    let _guard = UI_LOG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if path
        .metadata()
        .is_ok_and(|metadata| metadata.len().saturating_add(line.len() as u64) > max_bytes)
    {
        rotate_log(path, backups)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(line.as_bytes())
}

async fn api_ui_log(State(state): State<AppState>, Json(body): Json<Value>) -> Json<Value> {
    let payload = body.to_string();
    let payload = if payload.len() > UI_LOG_LINE_MAX_BYTES {
        json!({"truncated": true, "payload_bytes": payload.len()}).to_string()
    } else {
        payload
    };
    let line = format!("{} {}\n", gallery_accel::logging::log_timestamp(), payload);
    let path = log_path(&state.data_dir, "ui-actions.log");
    let max_bytes = state.ui_log_max_bytes;
    let backups = state.ui_log_backups;
    let ok = tokio::task::spawn_blocking(move || append_ui_log(&path, &line, max_bytes, backups))
        .await
        .is_ok_and(|result| result.is_ok());
    Json(json!({ "ok": ok }))
}

async fn api_logs_tail(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Json<Value> {
    let source = q.get("source").cloned().unwrap_or_else(|| "ui".into());
    let name = match source.as_str() {
        "gallery" => "gallery.log",
        "startup" => "startup.log",
        _ => "ui-actions.log",
    };
    let line_limit = q
        .get("lines")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(LOG_TAIL_DEFAULT_LINES)
        .clamp(1, LOG_TAIL_MAX_LINES);
    let max_bytes = q
        .get("max_bytes")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(LOG_TAIL_DEFAULT_BYTES)
        .clamp(1, LOG_TAIL_MAX_BYTES);
    let path = log_path(&state.data_dir, name);
    let (exists, updated_at, lines, truncated) = tokio::task::spawn_blocking(move || {
        let exists = path.is_file();
        let updated_at = path
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|v| v.duration_since(UNIX_EPOCH).ok())
            .map(|v| v.as_millis().min(i64::MAX as u128) as i64)
            .unwrap_or(0);
        let (lines, truncated) =
            read_bounded_log_tail(&path, line_limit, max_bytes).unwrap_or_default();
        (exists, updated_at, lines, truncated)
    })
    .await
    .unwrap_or_else(|_| (false, 0, Vec::new(), false));
    Json(json!({
        "source": source,
        "exists": exists,
        "updated_at": updated_at,
        "lines": lines,
        "truncated": truncated,
        "max_bytes": max_bytes
    }))
}

async fn api_ws_scan(State(state): State<AppState>, ws: WebSocketUpgrade) -> Response {
    let pool = Arc::clone(&state.pool);
    ws.on_upgrade(move |mut socket| async move {
        let mut last = String::new();
        loop {
            let poll_pool = Arc::clone(&pool);
            let state_json = tokio::task::spawn_blocking(move || {
                poll_pool
                    .get()
                    .ok()
                    .and_then(|conn| get_scan_state(&conn).ok())
                    .unwrap_or_else(|| json!({"status": "idle"}))
                    .to_string()
            })
            .await
            .unwrap_or_else(|_| json!({"status": "idle"}).to_string());
            if state_json != last {
                if socket
                    .send(WsMessage::Text(state_json.clone().into()))
                    .await
                    .is_err()
                {
                    break;
                }
                last = state_json;
            }
            tokio::select! {
                msg = socket.recv() => match msg {
                    Some(Ok(WsMessage::Close(_))) | None => break,
                    Some(Ok(WsMessage::Ping(p))) => {
                        let _ = socket.send(WsMessage::Pong(p)).await;
                    }
                    _ => {}
                },
                _ = tokio::time::sleep(Duration::from_millis(400)) => {}
            }
        }
    })
}

fn dimension_backfill_snapshot(state: &AppState) -> gallery_accel::DimensionBackfillSnapshot {
    let guard = state
        .dimension_backfill
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    gallery_accel::DimensionBackfillSnapshot {
        running: guard.running,
        processed: guard.processed,
        updated: guard.updated,
        failed: guard.failed,
        remaining: guard.remaining,
        complete: guard.complete,
        error: guard.error.clone(),
    }
}

async fn collect_task_summary_value(state: &AppState) -> ApiResult<Value> {
    let pool = Arc::clone(&state.pool);
    let scan_running = state.scan.is_running();
    let workers = state.workers.clone();
    let dim_snapshot = dimension_backfill_snapshot(state);
    let include_ml_runtime = state.capabilities.ml;
    state
        .spawn_blocking_raw(move || {
            let conn = pool.get().ok();
            let summary = gallery_accel::build_task_summary(
                conn.as_deref(),
                scan_running,
                &workers,
                &dim_snapshot,
                include_ml_runtime,
            );
            Ok(gallery_accel::task_summary_value(&summary))
        })
        .await
}

/// Read-only Prometheus exposition (`GET /metrics`).
async fn api_metrics(State(state): State<AppState>) -> Response {
    let pool = Arc::clone(&state.pool);
    let db_path = state.db_path.clone();
    let uptime_seconds = state.started_at.elapsed().as_secs_f64();
    let scan_running = state.scan.is_running();
    let workers = state.workers.clone();
    let dim_snapshot = dimension_backfill_snapshot(&state);
    let event_bus = state.event_bus.clone();
    let notifications = state.notifications.clone();
    let include_ml_runtime = state.capabilities.ml;

    let body = tokio::task::spawn_blocking(move || {
        let conn = pool.get().ok();
        let snap = gallery_accel::collect_metrics(
            conn.as_deref(),
            &db_path,
            uptime_seconds,
            scan_running,
            &workers,
            &dim_snapshot,
            &event_bus,
            &notifications,
            include_ml_runtime,
        );
        gallery_accel::render_prometheus(&snap)
    })
    .await
    .unwrap_or_else(|_| {
        "# HELP gallery_metrics_scrape_errors_total Non-fatal internal query errors encountered while collecting metrics.\n\
         # TYPE gallery_metrics_scrape_errors_total gauge\n\
         gallery_metrics_scrape_errors_total 1\n"
            .to_string()
    });

    let mut response = (StatusCode::OK, body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(gallery_accel::PROMETHEUS_CONTENT_TYPE),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn api_events_stream(State(state): State<AppState>) -> Response {
    // Subscribe before building the initial snapshot so concurrent events buffer.
    let rx = state.event_bus.subscribe();
    let initial_json = collect_task_summary_value(&state)
        .await
        .map(|val| val.to_string())
        .unwrap_or_else(|_| {
            json!({"ok": true, "active_count": 0, "paused": false, "tasks": []}).to_string()
        });
    let first = SseEvent::default()
        .event(gallery_accel::EVENT_TASK)
        .data(initial_json);
    bus_sse_response(state.event_bus.clone(), rx, first, |ev| {
        Some(
            SseEvent::default()
                .event(ev.event_type.as_str())
                .id(ev.id.to_string())
                .data(ev.payload.to_string()),
        )
    })
}

async fn api_notifications_settings_get(State(state): State<AppState>) -> ApiResult {
    let stats = state.notifications.stats();
    state
        .spawn_blocking_json(move |conn| {
            let settings = gallery_accel::load_notification_settings(conn)?;
            Ok(gallery_accel::redacted_settings_value(
                &settings,
                gallery_accel::allow_private_webhooks_from_env(),
                stats,
            ))
        })
        .await
}

async fn api_notifications_settings_put(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> ApiResult {
    let stats = state.notifications.stats();
    state
        .spawn_blocking_write_json(move |conn| {
            let existing = gallery_accel::load_notification_settings(conn)?;
            let allow_private = gallery_accel::allow_private_webhooks_from_env();
            let updated =
                gallery_accel::merge_notification_settings_update(&existing, &body, allow_private)
                    .map_err(ApiError::bad_request)?;
            gallery_accel::save_notification_settings(conn, &updated)?;
            Ok(gallery_accel::redacted_settings_value(
                &updated,
                allow_private,
                stats,
            ))
        })
        .await
}

async fn api_notifications_test(
    State(state): State<AppState>,
    body: Option<Json<Value>>,
) -> ApiResult {
    state.require_writes()?;
    let payload = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let channel = payload
        .get("channel")
        .and_then(Value::as_str)
        .map(str::to_string);
    let title = payload
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Gallery 测试通知")
        .to_string();
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("这是一条来自 Gallery 通知中心的连通性测试消息。")
        .to_string();

    let settings = state
        .spawn_blocking_read(|conn| Ok(gallery_accel::load_notification_settings(conn)?))
        .await?;
    let summary = state
        .notifications
        .send_test(
            &settings,
            Some(&state.event_bus),
            channel.as_deref(),
            &title,
            &message,
        )
        .await;
    Ok(Json(summary))
}

async fn api_workers_schedule_get(State(state): State<AppState>) -> ApiResult {
    let workers = state.workers.clone();
    state
        .spawn_blocking_json(move |conn| {
            let schedule = gallery_accel::load_worker_schedule(conn)?;
            workers.set_schedule(schedule.clone());
            Ok(schedule.status_json())
        })
        .await
}

async fn api_workers_schedule_put(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> ApiResult {
    let workers = state.workers.clone();
    let updated = state
        .spawn_blocking_write(move |conn| {
            let existing = gallery_accel::load_worker_schedule(conn)?;
            let next = gallery_accel::merge_worker_schedule_update(&existing, &body)
                .map_err(ApiError::bad_request)?;
            gallery_accel::save_worker_schedule(conn, &next)?;
            workers.set_schedule(next.clone());
            gallery_accel::set_runtime_hash_max_mbps(next.hash_max_mbps);
            Ok(next)
        })
        .await?;
    state.event_bus.publish_task(json!({
        "id": "workers_schedule",
        "kind": "schedule",
        "paused": updated.paused,
        "quiet_hours": updated.quiet_hours,
        "quiet_hours_mode": updated.quiet_hours_mode,
        "hash_max_mbps": updated.hash_max_mbps,
    }));
    Ok(Json(updated.status_json()))
}

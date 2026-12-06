//! HTTP handlers for health, capabilities, scans, hashing, backups, and operational logs.

use super::*;

/// Blocking portion of `/api/health`: SQLite reads, backup-dir listing,
/// per-root `is_dir` probes, and bounded log tails. Runs on the blocking
/// pool so a slow NAS mount cannot stall async workers.
pub(super) fn health_body(
    pool: &std::sync::Arc<DbPool>,
    db_path: &std::path::Path,
    data_dir: &std::path::Path,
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
        env_positive_interval("SCAN_INTERVAL"),
        false,
        "next_auto_scan_at",
    );
    body["backups"] = backup_summary(&data_dir.join("db-backups"));
    if body["backups"]["error"].as_str().is_some() {
        mark_degraded(&mut body, "backup_error");
    }
    // Count of authorized real media roots only — never dump untrusted host paths.
    let media_root_count = roots.real_paths.len().max(roots.roots.len());
    let accessible = (0..roots.roots.len())
        .filter(|&i| {
            roots
                .real_root_at(i)
                .map(|p| std::path::Path::new(p).is_dir())
                .unwrap_or(false)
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
        env_positive_interval("DB_BACKUP_INTERVAL"),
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
        body["recycle"] = json!({
            "awaiting_reconciliation": recycle_moving,
        });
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
pub(super) async fn api_health(State(state): State<AppState>) -> Json<Value> {
    let workers = state.workers.snapshot();
    let mut body = {
        let pool = std::sync::Arc::clone(&state.pool);
        let db_path = state.db_path.clone();
        let data_dir = state.data_dir.clone();
        let roots = state.roots.clone();
        tokio::task::spawn_blocking(move || {
            health_body(&pool, &db_path, &data_dir, &roots, &workers)
        })
        .await
        .unwrap_or_else(|error| {
            let mut body = json!({"error": error.to_string()});
            mark_degraded(&mut body, "health_worker_failed");
            body
        })
    };
    // A poisoned worker-status mutex means a background loop panicked; the
    // loop recovered, but health must stay degraded until restart.
    if state.workers.recovered_from_poison() {
        mark_degraded(&mut body, "worker_status_mutex_poisoned");
    }
    Json(body)
}
pub(super) async fn api_favicon() -> StatusCode {
    StatusCode::NO_CONTENT
}
pub(super) fn mark_degraded(body: &mut Value, reason: &str) {
    let reasons = body["degraded_reasons"].as_array_mut();
    if let Some(reasons) = reasons {
        if !reasons.iter().any(|value| value.as_str() == Some(reason)) {
            reasons.push(json!(reason));
        }
    } else {
        body["degraded_reasons"] = json!([reason]);
    }
    body["degraded"] = json!(true);
}
pub(super) fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}
pub(super) fn env_positive_interval(name: &str) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(0)
}
pub(super) fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}
pub(super) fn worker_schedule(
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
    let seconds_until_next = if enabled && next_at > 0.0 {
        Some(if overdue {
            0.0
        } else {
            (next_at - now).max(0.0)
        })
    } else {
        None
    };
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
pub(super) fn metadata_updated_at(metadata: &std::fs::Metadata) -> Option<f64> {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs_f64())
}
pub(super) fn health_file_summary(path: &std::path::Path) -> Value {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => json!({
            "path": path.display().to_string(),
            "exists": true,
            "size_bytes": metadata.len(),
            "updated_at": metadata_updated_at(&metadata),
        }),
        Ok(_) => json!({
            "path": path.display().to_string(),
            "exists": false,
            "size_bytes": 0,
            "updated_at": Value::Null,
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({
            "path": path.display().to_string(),
            "exists": false,
            "size_bytes": 0,
            "updated_at": Value::Null,
        }),
        Err(error) => json!({
            "path": path.display().to_string(),
            "exists": false,
            "size_bytes": 0,
            "updated_at": Value::Null,
            "error": error.to_string(),
        }),
    }
}
pub(super) fn health_logs_summary(data_dir: &std::path::Path) -> Value {
    let root = data_dir.join("logs");
    json!({
        "root": root.display().to_string(),
        "gallery_log": health_file_summary(&root.join("gallery.log")),
        "ui_actions_log": health_file_summary(&root.join("ui-actions.log")),
    })
}
pub(super) fn backup_timestamp(path: &std::path::Path, db_path: &std::path::Path) -> Option<f64> {
    if let Ok(raw) = std::fs::read_to_string(path.join("metadata.json")) {
        if let Some(value) = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|metadata| metadata.get("created_at").and_then(Value::as_f64))
        {
            return Some(value);
        }
    }
    // The directory label is written by `db_backup::create_db_backup_in` as
    // `chrono::Local::now().format("%Y%m%d-%H%M%S")`, i.e. LOCAL wall-clock
    // time without an offset. Reading it back as UTC (the previous
    // `and_utc()`) shifted every snapshot without a `metadata.json` by the
    // host offset — on a +08:00 NAS the health panel dated backups eight hours
    // into the future. Interpret the label in the same timezone that wrote it.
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
pub(super) fn backup_summary(root: &std::path::Path) -> Value {
    let mut backups = Vec::new();
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return json!({
                "root": root.display().to_string(),
                "count": 0,
                "retained_count": 0,
                "total_size_bytes": 0,
                "latest": Value::Null,
                "recent": [],
            });
        }
        Err(error) => {
            return json!({
                "root": root.display().to_string(),
                "count": Value::Null,
                "retained_count": Value::Null,
                "total_size_bytes": Value::Null,
                "latest": Value::Null,
                "recent": [],
                "error": error.to_string(),
            });
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.starts_with('.'))
            .unwrap_or(true)
        {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let db_path = path.join("gallery.db");
        // A snapshot is a directory holding the copied database. The
        // `db-backups/housekeeping/` subtree is a *container* for lifecycle
        // snapshots, not one itself; listed as a backup it showed up as a
        // 0-byte entry named "housekeeping", and because taking a lifecycle
        // backup bumps its directory mtime it could even become "latest".
        // Directories without a snapshot file are not backup entries at all.
        if !db_path.is_file() && !path.join("metadata.json").is_file() {
            continue;
        }
        let size_bytes = std::fs::metadata(&db_path)
            .ok()
            .filter(|metadata| metadata.is_file())
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let Some(updated_at) = backup_timestamp(&path, &db_path) else {
            continue;
        };
        backups.push(json!({
            "name": path.file_name().and_then(|name| name.to_str()).unwrap_or_default(),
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
pub(super) async fn api_capabilities(State(state): State<AppState>) -> Json<Value> {
    let caps = state.capabilities;
    Json(json!({
        "read_only": caps.read_only,
        "writes": caps.writes,
        "media": caps.media,
        "ml": caps.ml,
        "db_mode": if caps.read_only { "read-only" } else { "read-write" },
    }))
}
pub(super) async fn api_hash_status(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // Reports a per-status COUNT over every non-missing item, which walks the
    // whole `idx_items_hash_queue` index (measured 51ms on a 755k-item
    // library). Keep it on the blocking pool like the other aggregate
    // endpoints: on an async worker it stalls unrelated requests while it runs.
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        hash_status_response(&conn).map(Json).map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_operation_history(
    State(state): State<AppState>,
    Query(query): Query<OperationHistoryQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        operation_history_response(&conn, &roots, query.limit)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_operation_log(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let limit = q.get("limit").and_then(|v| v.parse().ok());
    let error_limit = q.get("error_limit").and_then(|v| v.parse().ok());
    // Bounded log reads (several hundred KB) are blocking file I/O.
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = state.pool.get().map_err(to_http_error)?;
        operation_log_response(&conn, &roots, limit, error_limit)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_scan_start(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let guard = match state.scan.try_claim() {
        Some(g) => g,
        None => {
            return Err((
                StatusCode::CONFLICT,
                Json(json!({"error": "a scan or file operation is already running"})),
            ));
        }
    };
    let db_path = state.db_path.clone();
    let roots = state.roots.clone();
    let control = Arc::clone(&state.scan);
    let stats_gate = Arc::clone(&state.stats_gate);
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        // Dedicated connection avoids borrowing the request pool during long walks.
        let conn = match open_writable_db(&db_path) {
            Ok(c) => c,
            Err(err) => {
                log_error!("scan open db failed: {err}");
                return;
            }
        };
        let outcome = run_full_library_scan_claimed(&conn, &roots, &control);
        // A scan is the main way a library grows, which is exactly why the scan
        // loop refreshes statistics after one. The manual path does the same work,
        // so it must not leave the planner on the cardinalities the startup
        // bootstrap collected until the next restart.
        stats_gate.refresh_after_work(&conn);
        match outcome {
            Ok(outcome) => {
                let phase = outcome.get("phase").and_then(|v| v.as_str()).unwrap_or("");
                if phase == "partial" || phase == "failed" {
                    log_warn!(
                        "scan finished with {phase}: {}",
                        outcome.get("errors").unwrap_or(&json!([]))
                    );
                }
            }
            Err(err) => {
                log_error!("scan failed: {err}");
            }
        }
    });
    Ok(Json(json!({"ok": true})))
}
#[derive(serde::Deserialize)]
pub(super) struct ScanFolderQuery {
    artist_id: i64,
    folder: Option<String>,
}
pub(super) async fn api_scan_folder(
    State(state): State<AppState>,
    Query(q): Query<ScanFolderQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // Offloaded precheck: reject traversal/escape before claiming the scan slot.
    {
        let pool = Arc::clone(&state.pool);
        let roots = state.roots.clone();
        let artist_id = q.artist_id;
        let folder = q.folder.clone();
        tokio::task::spawn_blocking(move || -> Result<(), (StatusCode, Json<Value>)> {
            let conn = pool.get().map_err(to_http_error)?;
            let artist_path: String = conn
                .query_row(
                    "SELECT path FROM artists WHERE id=? AND COALESCE(missing,0)=0",
                    rusqlite::params![artist_id],
                    |r| r.get(0),
                )
                .map_err(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => (
                        StatusCode::NOT_FOUND,
                        Json(json!({"error": "artist not found"})),
                    ),
                    other => to_http_error(other.into()),
                })?;
            resolve_scan_scope(&artist_path, folder.as_deref(), &roots).map_err(|e| {
                let msg = e.to_string();
                let code = if msg.contains("outside") {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::BAD_REQUEST
                };
                (code, Json(json!({"error": msg, "ok": false})))
            })?;
            Ok(())
        })
        .await
        .map_err(blocking_http_error)??;
    }
    let guard = match state.scan.try_claim() {
        Some(g) => g,
        None => {
            return Err((
                StatusCode::CONFLICT,
                Json(json!({"error": "a scan or file operation is already running"})),
            ));
        }
    };
    let db_path = state.db_path.clone();
    let roots = state.roots.clone();
    let control = Arc::clone(&state.scan);
    let stats_gate = Arc::clone(&state.stats_gate);
    let folder = q.folder.clone();
    let artist_id = q.artist_id;
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let conn = match open_writable_db(&db_path) {
            Ok(c) => c,
            Err(err) => {
                log_error!("scan open db failed: {err}");
                return;
            }
        };
        let outcome = run_scan_claimed(&conn, &roots, &control, Some(artist_id), folder.as_deref());
        stats_gate.refresh_after_work(&conn);
        match outcome {
            Ok(outcome) => {
                let phase = outcome.get("phase").and_then(|v| v.as_str()).unwrap_or("");
                if phase == "partial" || phase == "failed" {
                    log_warn!(
                        "scan folder finished with {phase}: {}",
                        outcome.get("errors").unwrap_or(&json!([]))
                    );
                }
            }
            Err(err) => {
                log_error!("scan failed: {err}");
            }
        }
    });
    Ok(Json(json!({"ok": true})))
}
pub(super) async fn api_scan_stop(State(state): State<AppState>) -> Json<Value> {
    if !state.scan.is_running() {
        return Json(json!({"ok": false, "message": "Not scanning"}));
    }
    state.scan.request_stop();
    Json(json!({"ok": true}))
}
pub(super) async fn api_scan_state(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        get_scan_state(&conn).map(Json).map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_hash_run(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // Hashing reads the same media files that scans, moves, and archive
    // executions rewrite; share their operation slot instead of racing them.
    let Some(guard) = state.scan.try_claim() else {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "another file operation is running"})),
        ));
    };
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let stats_gate = Arc::clone(&state.stats_gate);
    let result = tokio::task::spawn_blocking(move || {
        // The operation lock lives inside the blocking task: a client
        // disconnect drops only the response, never the mutex early.
        let _slot = guard;
        let conn = pool.get()?;
        let result = run_hash_batch_with_roots(&conn, &roots, 32);
        // The hash loop is the half of the ingestion path that promotes scan
        // candidates into items, and it refreshes statistics for exactly that
        // reason. The manual run must close the same gap.
        stats_gate.refresh_after_work(&conn);
        result
    })
    .await
    .map_err(blocking_http_error)?
    .map(Json)
    .map_err(to_http_error);
    result
}
pub(super) async fn api_backup(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let Some(guard) = state.workers.try_claim_backup() else {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "a database backup is already running"})),
        ));
    };
    let pool = Arc::clone(&state.pool);
    let db_path = state.db_path.clone();
    tokio::task::spawn_blocking(move || {
        // Hold the single-flight guard inside the blocking task so a client
        // disconnect cannot release the slot before the backup finishes.
        let _guard = guard;
        // Dedicated writable connection keeps multi-GB online backups from
        // pinning a slot in the 6-connection HTTP pool.
        if !pool.config().read_only && db_path != std::path::Path::new(":memory:") {
            let conn = open_writable_db(&db_path)?;
            create_db_backup(&conn).map(|path| json!({"ok": true, "path": path}))
        } else {
            let conn = pool.get()?;
            create_db_backup(&conn).map(|path| json!({"ok": true, "path": path}))
        }
    })
    .await
    .map_err(blocking_http_error)?
    .map(Json)
    .map_err(to_http_error)
}
pub(super) const UI_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;
pub(super) const UI_LOG_BACKUP_COUNT: usize = 3;
pub(super) const UI_LOG_LINE_MAX_BYTES: usize = 8 * 1024;
pub(super) const LOG_TAIL_DEFAULT_BYTES: u64 = 256 * 1024;
pub(super) const LOG_TAIL_MAX_BYTES: u64 = 256 * 1024;
pub(super) const LOG_TAIL_DEFAULT_LINES: usize = 200;
pub(super) const LOG_TAIL_MAX_LINES: usize = 2_000;
static UI_LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
pub(super) fn log_path(data_dir: &std::path::Path, name: &str) -> PathBuf {
    data_dir.join("logs").join(name)
}
pub(super) fn env_positive_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}
pub(super) fn rotated_log_path(path: &std::path::Path, number: usize) -> PathBuf {
    PathBuf::from(format!("{}.{}", path.display(), number))
}
pub(super) fn rotate_log(path: &std::path::Path, backups: usize) -> std::io::Result<()> {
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
pub(super) fn append_ui_log(
    path: &std::path::Path,
    line: &str,
    max_bytes: u64,
    backups: usize,
) -> std::io::Result<()> {
    use std::io::Write;

    let _guard = UI_LOG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if path
        .metadata()
        .map(|metadata| metadata.len().saturating_add(line.len() as u64) > max_bytes)
        .unwrap_or(false)
    {
        rotate_log(path, backups)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(line.as_bytes())
}
pub(super) async fn api_ui_log(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Json<Value> {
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
pub(super) async fn api_logs_tail(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
    let source = q.get("source").cloned().unwrap_or_else(|| "ui".into());
    let name = match source.as_str() {
        "gallery" => "gallery.log",
        "startup" => "startup.log",
        _ => "ui-actions.log",
    };
    let line_limit = q
        .get("lines")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(LOG_TAIL_DEFAULT_LINES)
        .clamp(1, LOG_TAIL_MAX_LINES);
    let max_bytes = q
        .get("max_bytes")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(LOG_TAIL_DEFAULT_BYTES)
        .clamp(1, LOG_TAIL_MAX_BYTES);
    let path = log_path(&state.data_dir, name);
    let (exists, updated_at, lines, truncated) = tokio::task::spawn_blocking(move || {
        let exists = path.is_file();
        let updated_at = path
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|value| value.as_millis().min(i64::MAX as u128) as i64)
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
pub(super) async fn api_ws_scan(State(state): State<AppState>, ws: WebSocketUpgrade) -> Response {
    // Prefer native scan_state polling from the local DB (pure Rust product).
    let pool = Arc::clone(&state.pool);
    ws.on_upgrade(move |mut socket| async move {
        let mut last = String::new();
        loop {
            // pool.get() + scan-state query are blocking SQLite work: keep
            // the 400ms poll off the async workers.
            let state_json = {
                let pool = Arc::clone(&pool);
                match tokio::task::spawn_blocking(move || {
                    pool.get()
                        .map(|conn| {
                            get_scan_state(&conn).unwrap_or_else(|_| json!({"status": "idle"}))
                        })
                        .map_err(|_| json!({"status": "idle"}))
                })
                .await
                {
                    Ok(Ok(scan)) => scan.to_string(),
                    _ => json!({"status": "idle"}).to_string(),
                }
            };
            if state_json != last {
                if socket
                    .send(axum::extract::ws::Message::Text(state_json.clone().into()))
                    .await
                    .is_err()
                {
                    break;
                }
                last = state_json;
            }
            tokio::select! {
                msg = socket.recv() => {
                    match msg {
                        Some(Ok(axum::extract::ws::Message::Close(_))) | None => break,
                        Some(Ok(axum::extract::ws::Message::Ping(p))) => {
                            let _ = socket.send(axum::extract::ws::Message::Pong(p)).await;
                        }
                        _ => {}
                    }
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(400)) => {}
            }
        }
    })
}

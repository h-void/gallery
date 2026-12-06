//! HTTP handlers for ML runtime readiness, item dimension backfill, character library, and recognition.

use super::*;

struct BackfillRunningGuard(Arc<Mutex<DimensionBackfillStatus>>);

impl Drop for BackfillRunningGuard {
    fn drop(&mut self) {
        if let Ok(mut current) = self.0.lock() {
            current.running = false;
        }
    }
}

enum DedicatedOrPooledConn {
    Dedicated(rusqlite::Connection),
    Pooled(crate::db::PooledConn),
}

impl std::ops::Deref for DedicatedOrPooledConn {
    type Target = rusqlite::Connection;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Dedicated(conn) => conn,
            Self::Pooled(conn) => conn,
        }
    }
}

/// Long-running ML inference handlers open a dedicated writable connection so
/// multi-second ONNX passes never pin a slot in the 6-connection HTTP `DbPool`.
/// Read-only or in-memory pools fall back to `pool.get()`.
fn open_ml_conn(
    pool: &Arc<DbPool>,
    db_path: &std::path::Path,
) -> anyhow::Result<DedicatedOrPooledConn> {
    if !pool.config().read_only && db_path != std::path::Path::new(":memory:") {
        open_writable_db(db_path).map(DedicatedOrPooledConn::Dedicated)
    } else {
        pool.get().map(DedicatedOrPooledConn::Pooled)
    }
}

pub(super) async fn api_backfill_item_dimensions(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write mode not enabled"})),
        ));
    }
    let status = Arc::clone(&state.dimension_backfill);
    {
        let mut current = status.lock().map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("dimension backfill state unavailable: {error}")})),
            )
        })?;
        if current.running {
            return Ok(Json(dimension_backfill_value(&current)));
        }
        *current = DimensionBackfillStatus {
            running: true,
            ..DimensionBackfillStatus::default()
        };
    }

    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let control = Arc::clone(&state.scan);
    let task_status = Arc::clone(&status);
    tokio::spawn(async move {
        let _running_guard = BackfillRunningGuard(Arc::clone(&task_status));
        let initial_remaining = {
            let count_pool = Arc::clone(&pool);
            tokio::task::spawn_blocking(move || -> anyhow::Result<i64> {
                let conn = count_pool.get()?;
                crate::dimensions::count_missing_item_dimensions(&conn)
            })
            .await
            .ok()
            .and_then(|res| res.ok())
            .unwrap_or(0)
            .max(0) as u64
        };
        if let Ok(mut current) = task_status.lock() {
            current.remaining = initial_remaining;
        }
        let mut after_id = 0_i64;
        loop {
            let slot = loop {
                if control.is_shutting_down() {
                    if let Ok(mut current) = task_status.lock() {
                        current.running = false;
                        current.complete = false;
                    }
                    return;
                }
                if let Some(guard) = control.try_claim() {
                    break guard;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            };
            let batch_pool = Arc::clone(&pool);
            let batch_roots = roots.clone();
            let batch = tokio::task::spawn_blocking(move || {
                let _slot = slot;
                let conn = batch_pool.get()?;
                crate::dimensions::backfill_item_dimensions_with_count(
                    &conn,
                    &batch_roots,
                    after_id,
                    32,
                    false,
                )
            })
            .await;

            let value = match batch {
                Ok(Ok(value)) => value,
                Ok(Err(error)) => {
                    if let Ok(mut current) = task_status.lock() {
                        current.running = false;
                        current.complete = false;
                        current.error = Some(error.to_string());
                    }
                    break;
                }
                Err(error) => {
                    if let Ok(mut current) = task_status.lock() {
                        current.running = false;
                        current.complete = false;
                        current.error = Some(error.to_string());
                    }
                    break;
                }
            };

            let processed = value.get("processed").and_then(Value::as_u64).unwrap_or(0);
            let updated = value.get("updated").and_then(Value::as_u64).unwrap_or(0);
            let failed = value.get("failed").and_then(Value::as_u64).unwrap_or(0);
            let remaining = value.get("remaining").and_then(Value::as_i64);
            let next_after_id = value
                .get("next_after_id")
                .and_then(Value::as_i64)
                .unwrap_or(after_id);
            let cursor_done = value
                .get("cursor_done")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            if let Ok(mut current) = task_status.lock() {
                current.processed += processed;
                current.updated += updated;
                current.failed += failed;
                if let Some(exact) = remaining {
                    current.remaining = exact.max(0) as u64;
                } else {
                    current.remaining = current.remaining.saturating_sub(updated);
                }
                current.next_after_id = next_after_id;
                current.cursor_done = cursor_done;
            }
            if cursor_done {
                if let Ok(mut current) = task_status.lock() {
                    current.running = false;
                    current.complete = remaining == Some(0);
                }
                break;
            }
            if next_after_id <= after_id {
                if let Ok(mut current) = task_status.lock() {
                    current.running = false;
                    current.complete = false;
                    current.error = Some("dimension backfill cursor did not advance".to_string());
                }
                break;
            }
            after_id = next_after_id;
        }
    });

    let current = status.lock().map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("dimension backfill state unavailable: {error}")})),
        )
    })?;
    Ok(Json(dimension_backfill_value(&current)))
}
pub(super) async fn api_backfill_item_dimensions_status(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let current = state.dimension_backfill.lock().map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("dimension backfill state unavailable: {error}")})),
        )
    })?;
    Ok(Json(dimension_backfill_value(&current)))
}
pub(super) fn dimension_backfill_value(status: &DimensionBackfillStatus) -> Value {
    json!({
        "running": status.running,
        "processed": status.processed,
        "updated": status.updated,
        "failed": status.failed,
        "remaining": status.remaining,
        "next_after_id": status.next_after_id,
        "cursor_done": status.cursor_done,
        "complete": status.complete,
        "error": status.error,
    })
}
pub(super) async fn api_characters(
    State(state): State<AppState>,
    Query(query): Query<CharactersQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        characters_response(&conn, query.search.as_deref())
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_character(
    State(state): State<AppState>,
    Path(character_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        character_response(&conn, character_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_character_summary(
    State(state): State<AppState>,
    Query(query): Query<CharacterSummaryQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // The tag rollup amplifies through item_tags x items; keep it off the
    // async workers.
    let pool = Arc::clone(&state.pool);
    let result = tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        character_summary_response(
            &conn,
            query.artist_id,
            query.model_repo_id.as_deref().unwrap_or(""),
            query.model_variant.as_deref().unwrap_or(""),
            query.model_file.as_deref().unwrap_or(""),
        )
        .map(Json)
        .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?;
    result
}
pub(super) async fn api_character_references(
    State(state): State<AppState>,
    Path(character_id): Path<i64>,
    Query(query): Query<ReferenceQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        character_references_response(&conn, character_id, query.limit)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_artist_reference_scores(
    State(state): State<AppState>,
    Json(payload): Json<ArtistReferenceScoreRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // Full-table embedding scan + dot products: run on the blocking pool.
    let pool = Arc::clone(&state.pool);
    let result = tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        artist_reference_scores_response(
            &conn,
            &payload.dino_embedding,
            &payload.wd14_embedding,
            payload.dino_weight.unwrap_or(0.65),
            payload.wd14_weight.unwrap_or(0.35),
            payload.limit,
        )
        .map(Json)
        .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?;
    result
}
#[derive(serde::Deserialize)]
pub(super) struct ClusterScoresRequest {
    vectors: Vec<Vec<f32>>,
}
pub(super) async fn api_cluster_scores(
    Json(payload): Json<ClusterScoresRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if payload.vectors.len() > MAX_CLUSTER_SCORE_VECTORS {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"error": format!("too many vectors (max {MAX_CLUSTER_SCORE_VECTORS})")})),
        ));
    }
    // The O(n^2 x dim) matrix must not occupy a Tokio worker.
    tokio::task::spawn_blocking(move || cluster_scores_response(&payload.vectors))
        .await
        .map_err(|error| to_similarity_http_error(anyhow::Error::new(error)))?
        .map(Json)
        .map_err(to_similarity_http_error)
}
pub(super) async fn api_character_status(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        character_recognition_status(&conn)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_character_signature() -> Json<Value> {
    Json(character_model_signature())
}
pub(super) async fn api_artist_status() -> Json<Value> {
    Json(artist_recognition_status())
}
pub(super) async fn api_ml_runtime_status(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // GPU detection scans /dev and /sys; keep it off the async workers.
    let status = tokio::task::spawn_blocking(move || {
        let mut status = {
            let conn = state.pool.get().map_err(to_http_error)?;
            gallery_accel::runtime_prepare::ml_runtime_status(&conn)
        };
        if state.capabilities.ml || state.primary {
            let recognition = gallery_accel::character_ccip::session_status();
            status["actual_provider"] = recognition
                .get("actual_provider")
                .cloned()
                .unwrap_or_else(|| json!("not_initialized"));
            status["provider_error"] = recognition
                .get("fallback_reason")
                .cloned()
                .or_else(|| recognition.get("error").cloned())
                .unwrap_or(Value::Null);
            status["character_recognition"] = recognition;
        }
        Ok(status)
    })
    .await
    .map_err(|error| to_http_error(anyhow::anyhow!(error.to_string())))?;
    status.map(Json)
}
pub(super) async fn api_ml_runtime_settings_get(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        Ok(Json(gallery_accel::runtime_prepare::runtime_settings(
            &conn,
        )))
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_ml_runtime_settings_put(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write mode not enabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        gallery_accel::runtime_prepare::update_runtime_settings(&conn, &body)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_ml_runtime_retry(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        Ok(Json(
            gallery_accel::runtime_prepare::retry_missing_runtimes(&conn),
        ))
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_artist_suggestions(
    State(state): State<AppState>,
    Path(item_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        suggest_artists_native(&conn, item_id, 3)
            .map(Json)
            .map_err(to_artist_suggestion_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_character_recognize(
    State(state): State<AppState>,
    Path(item_id): Path<i64>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let top_k = q.get("top_k").and_then(|v| v.parse().ok()).unwrap_or(3);
    let pool = Arc::clone(&state.pool);
    let db_path = state.db_path.clone();
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = open_ml_conn(&pool, &db_path).map_err(to_http_error)?;
        recognize_character_native_topk_with_roots(&conn, &roots, item_id, top_k)
            .map(Json)
            .map_err(to_character_recognition_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct CharacterClusterBacklogQuery {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    ignore_tags: Option<String>,
}
/// Pure-SQLite backlog summary of artists with unorganized media items.
pub(super) async fn api_character_clusters_backlog(
    State(state): State<AppState>,
    Query(query): Query<CharacterClusterBacklogQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    let ignore_tags: Vec<String> = query
        .ignore_tags
        .unwrap_or_default()
        .split([',', '，', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        gallery_accel::character_organize::cluster_backlog_summary(&conn, query.limit, &ignore_tags)
            .map(Json)
            .map_err(to_character_cluster_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct CharacterClusterDiscoverRequest {
    artist_id: i64,
    #[serde(default)]
    min_similarity: Option<f32>,
    #[serde(default)]
    max_clusters: Option<usize>,
    #[serde(default)]
    after_item_id: Option<i64>,
    #[serde(default)]
    ignore_tags: Vec<String>,
}
/// RFC-2026-AUTONOMOUS-ORGANIZE chapter 5.1: pre-filter + complete-linkage
/// clustering over one artist's unorganized items.
pub(super) async fn api_character_clusters_discover(
    State(state): State<AppState>,
    Json(request): Json<CharacterClusterDiscoverRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    let db_path = state.db_path.clone();
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = open_ml_conn(&pool, &db_path).map_err(to_http_error)?;
        gallery_accel::character_organize::discover_character_clusters_with_options(
            &conn,
            &roots,
            request.artist_id,
            request.min_similarity,
            request.max_clusters,
            request.after_item_id,
            &request.ignore_tags,
        )
        .map(Json)
        .map_err(to_character_cluster_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct CharacterClusterCommitRequest {
    artist_id: i64,
    #[serde(default)]
    decisions: Vec<serde_json::Value>,
    #[serde(default)]
    noise_decisions: Vec<serde_json::Value>,
    #[serde(default)]
    after_item_id: Option<i64>,
    #[serde(default)]
    ignore_tags: Vec<String>,
}
/// RFC-2026-AUTONOMOUS-ORGANIZE chapter 5.2: batch atomic tagging plus
/// anti-poisoning-gated prototype enrollment.
pub(super) async fn api_character_clusters_commit(
    State(state): State<AppState>,
    Json(request): Json<CharacterClusterCommitRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let db_path = state.db_path.clone();
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = open_ml_conn(&pool, &db_path).map_err(to_http_error)?;
        gallery_accel::character_organize::commit_cluster_and_noise_decisions_with_options(
            &conn,
            &roots,
            request.artist_id,
            &request.decisions,
            &request.noise_decisions,
            request.after_item_id,
            &request.ignore_tags,
        )
        .map(Json)
        .map_err(to_character_cluster_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct CreateCharacterBody {
    name: String,
    #[serde(default)]
    series: Option<String>,
}
pub(super) async fn api_create_character(
    State(state): State<AppState>,
    Json(body): Json<CreateCharacterBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let name = body.name.trim().to_string();
    if name.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "name required"})),
        ));
    }
    let series = body
        .series
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        match conn.execute(
            "INSERT INTO characters (name, series) VALUES (?, ?)",
            rusqlite::params![&name, &series],
        ) {
            Ok(_) => {
                let id = conn.last_insert_rowid();
                Ok(Json(json!({"id": id, "name": name, "series": series})))
            }
            Err(rusqlite::Error::SqliteFailure(inner, _))
                if inner.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE =>
            {
                Err((
                    StatusCode::CONFLICT,
                    Json(json!({"error": "character already exists"})),
                ))
            }
            Err(e) => Err(to_http_error(e.into())),
        }
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct UpdateCharacterBody {
    name: Option<String>,
    series: Option<String>,
}
pub(super) async fn api_update_character(
    State(state): State<AppState>,
    Path(character_id): Path<i64>,
    Json(body): Json<UpdateCharacterBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        let existing: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT name, series FROM characters WHERE id = ?",
                rusqlite::params![character_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| to_http_error(e.into()))?;
        let Some((current_name, current_series)) = existing else {
            return Err((
                StatusCode::NOT_FOUND,
                Json(json!({"error": "character not found"})),
            ));
        };
        let next_name = match body.name.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": "name required"})),
                    ));
                }
                trimmed.to_string()
            }
            None => current_name,
        };
        let next_series = match body.series.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            None => current_series
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        };
        match conn.execute(
            "UPDATE characters SET name = ?, series = ? WHERE id = ?",
            rusqlite::params![&next_name, &next_series, character_id],
        ) {
            Ok(_) => Ok(Json(json!({
                "ok": true,
                "id": character_id,
                "name": next_name,
                "series": next_series,
            }))),
            Err(rusqlite::Error::SqliteFailure(inner, _))
                if inner.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE =>
            {
                Err((
                    StatusCode::CONFLICT,
                    Json(json!({"error": "character already exists"})),
                ))
            }
            Err(e) => Err(to_http_error(e.into())),
        }
    })
    .await
    .map_err(blocking_http_error)?
}
fn delete_character_in_tx_and_cleanup_files(
    conn: &rusqlite::Connection,
    character_id: i64,
) -> anyhow::Result<usize> {
    conn.execute("BEGIN IMMEDIATE", [])?;
    let res = (|| -> anyhow::Result<(usize, Vec<String>)> {
        let mut stmt = conn.prepare(
            "SELECT image_path FROM character_references
             WHERE character_id=? AND image_path IS NOT NULL",
        )?;
        let image_paths = stmt
            .query_map(rusqlite::params![character_id], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        conn.execute(
            "DELETE FROM character_references WHERE character_id=?",
            rusqlite::params![character_id],
        )?;
        let n = conn.execute(
            "DELETE FROM characters WHERE id=?",
            rusqlite::params![character_id],
        )?;
        Ok((n, image_paths))
    })();
    let (count, image_paths) = match res {
        Ok(outcome) => {
            conn.execute("COMMIT", [])?;
            outcome
        }
        Err(e) => {
            let _ = conn.execute("ROLLBACK", []);
            return Err(e);
        }
    };
    // Uploaded reference photos live on disk, so dropping the rows is not
    // enough. Run best-effort unlinking strictly AFTER the DB commit succeeds
    // so a DB failure never destroys reference images on disk.
    for path in image_paths {
        gallery_accel::product_ui::remove_reference_image_file(&path);
    }
    if count > 0 {
        let _ = std::fs::remove_dir(
            gallery_accel::product_ui::character_references_dir().join(character_id.to_string()),
        );
    }
    Ok(count)
}

pub(super) async fn api_delete_character(
    State(state): State<AppState>,
    Path(character_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        let n =
            delete_character_in_tx_and_cleanup_files(&conn, character_id).map_err(to_http_error)?;
        Ok(Json(json!({"ok": n > 0, "id": character_id})))
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_delete_character_reference(
    State(state): State<AppState>,
    Path((character_id, reference_id)): Path<(i64, i64)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        delete_character_reference(&conn, character_id, reference_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_verify_character_reference(
    State(state): State<AppState>,
    Path((character_id, reference_id)): Path<(i64, i64)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        verify_character_reference(&conn, character_id, reference_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_verify_all_character_references(
    State(state): State<AppState>,
    Path(character_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        verify_all_character_references(&conn, character_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_discover_character_reference_candidates(
    State(state): State<AppState>,
    Path(character_id): Path<i64>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    if let Some(blocker) = gallery_accel::product_ui::manual_reference_embedding_blocker() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": blocker})),
        ));
    }
    let limit = q
        .get("limit")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(10)
        .clamp(1, 24);
    let pool = Arc::clone(&state.pool);
    let db_path = state.db_path.clone();
    let roots = state.roots.clone();
    let outcome =
        tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, Json<Value>)> {
            let conn = open_ml_conn(&pool, &db_path).map_err(to_http_error)?;
            gallery_accel::discover_character_reference_candidates(
                &conn,
                &roots,
                character_id,
                limit,
            )
            .map_err(to_http_error)
        })
        .await
        .map_err(blocking_http_error)?;
    outcome.map(Json)
}
/// Manual reference photo upload (角色库 → 参考图 → 添加照片). The body is the raw
/// image. The type is sniffed from the bytes rather than trusted from the file
/// name or `Content-Type`, and the stored name is generated server-side.
pub(super) async fn api_upload_character_reference(
    State(state): State<AppState>,
    Path(character_id): Path<i64>,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    if body.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "empty image body"})),
        ));
    }
    if body.len() > gallery_accel::product_ui::REFERENCE_IMAGE_MAX_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"error": "image exceeds the upload limit"})),
        ));
    }
    let Some(extension) = gallery_accel::product_ui::reference_image_extension_for_bytes(&body)
    else {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "unsupported image type"})),
        ));
    };
    // Refuse before storing anything when the recognizer could never embed it.
    // A merely idle (unloaded) session is deliberately not a refusal.
    if let Some(blocker) = gallery_accel::product_ui::manual_reference_embedding_blocker() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": blocker})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let outcome =
        tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, Json<Value>)> {
            // Release the pooled connection before disk writes and ONNX inference
            // so concurrent uploads never starve the HTTP DbPool.
            let exists: Option<i64> = {
                let conn = pool.get().map_err(to_http_error)?;
                conn.query_row(
                    "SELECT id FROM characters WHERE id=?",
                    rusqlite::params![character_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| to_http_error(error.into()))?
            };
            if exists.is_none() {
                return Err((
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": "character not found"})),
                ));
            }
            let stored = gallery_accel::product_ui::store_manual_reference_image(
                character_id,
                extension,
                &body,
            )
            .map_err(to_http_error)?;
            let embedding = match gallery_accel::product_ui::embed_manual_reference_image(&stored) {
                Ok(embedding) => embedding,
                Err(error) => {
                    // A failed embed must not leave an orphaned upload behind.
                    gallery_accel::product_ui::remove_reference_image_file(
                        &stored.to_string_lossy(),
                    );
                    log_error!("character reference upload embed failed: {error:#}");
                    return Err((
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error": "识别失败，请稍后重试"})),
                    ));
                }
            };
            let conn = match pool.get() {
                Ok(conn) => conn,
                Err(error) => {
                    gallery_accel::product_ui::remove_reference_image_file(
                        &stored.to_string_lossy(),
                    );
                    return Err(to_http_error(error));
                }
            };
            let reference_id =
                insert_manual_reference_or_cleanup(&conn, character_id, &stored, &embedding)
                    .map_err(to_http_error)?;
            Ok(json!({
                "ok": true,
                "character_id": character_id,
                "reference_id": reference_id,
            }))
        })
        .await
        .map_err(blocking_http_error)?;
    outcome.map(Json)
}
/// Serve one manually uploaded reference photo. The database row is the
/// authorization: only the stored `image_path` of that character's reference is
/// ever read, so no client-supplied path reaches the filesystem.
pub(super) async fn api_character_reference_image(
    State(state): State<AppState>,
    Path((character_id, reference_id)): Path<(i64, i64)>,
) -> Result<Response, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    let (bytes, content_type) = tokio::task::spawn_blocking(move || {
        let image_path: Option<String> = {
            let conn = pool.get().map_err(to_http_error)?;
            conn.query_row(
                "SELECT image_path FROM character_references
                 WHERE id=? AND character_id=? AND image_path IS NOT NULL",
                rusqlite::params![reference_id, character_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| to_http_error(error.into()))?
        };
        let Some(image_path) = image_path else {
            return Err((
                StatusCode::NOT_FOUND,
                Json(json!({"error": "reference image not found"})),
            ));
        };
        if !gallery_accel::product_ui::is_safe_character_reference_path(std::path::Path::new(
            &image_path,
        )) {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({"error": "access denied"})),
            ));
        }
        let bytes = std::fs::read(&image_path).map_err(|error| {
            log_error!("character reference image read failed: {image_path}: {error}");
            (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "reference image is missing"})),
            )
        })?;
        let content_type = mime_guess::from_path(&image_path)
            .first_or_octet_stream()
            .to_string();
        Ok((bytes, content_type))
    })
    .await
    .map_err(blocking_http_error)??;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=86400"),
        )
        .header(header::CONTENT_LENGTH, bytes.len())
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
}
pub(super) async fn api_character_import_job_current() -> Json<Value> {
    Json(get_character_import_job())
}
pub(super) async fn api_character_import_job_start(
    State(state): State<AppState>,
    body: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    // A malformed body must not silently fall back to `{}`: that maps to the
    // most expensive scope ("all" — full-library import).
    let payload = body.map(|j| j.0).map_err(|err| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("invalid JSON body: {err}")})),
        )
    })?;
    let db_path = state.db_path.clone();
    let roots = state.roots.clone();
    spawn_character_import_job_with_roots(db_path, roots, payload)
        .map(Json)
        .map_err(to_http_error)
}
pub(super) async fn api_character_import_job_cancel(Path(job_id): Path<String>) -> Json<Value> {
    Json(cancel_character_import_job(&job_id))
}
pub(super) async fn api_rebuild_character_index(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        rebuild_character_index(&conn)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_confirm_artist_suggestion(
    State(state): State<AppState>,
    Path((item_id, artist_id)): Path<(i64, i64)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        confirm_artist_suggestion(&conn, item_id, artist_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) fn to_artist_suggestion_http_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
    if message == "item not found" {
        return (StatusCode::NOT_FOUND, Json(json!({"error": message})));
    }
    to_http_error(error)
}
/// Character recognition answers 404 for a missing item and 400 for an item
/// whose media cannot be recognized. Both used to become a generic 500, so the
/// editor showed "识别不可用" and the log said "request failed" instead of the
/// actual reason (deleted/moved row, unsupported media type, file outside the
/// authorized roots).
pub(super) fn to_character_recognition_http_error(
    error: anyhow::Error,
) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
    if message == "item not found" {
        return (StatusCode::NOT_FOUND, Json(json!({"error": message})));
    }
    if message == "Item media type is not supported for character recognition"
        || message == "item media path is not allowed"
    {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": message})));
    }
    to_http_error(error)
}
fn insert_manual_reference_or_cleanup(
    conn: &rusqlite::Connection,
    character_id: i64,
    stored: &std::path::Path,
    embedding: &[f32],
) -> anyhow::Result<i64> {
    match gallery_accel::product_ui::insert_manual_reference(conn, character_id, stored, embedding)
    {
        Ok(reference_id) => Ok(reference_id),
        Err(error) => {
            // A failed DB insert must not leave an orphaned upload behind.
            gallery_accel::product_ui::remove_reference_image_file(&stored.to_string_lossy());
            Err(error)
        }
    }
}

pub(super) fn to_character_cluster_http_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
    if message == "artist not found" {
        return (StatusCode::NOT_FOUND, Json(json!({"error": message})));
    }
    if message == "decisions must not be empty"
        || message.starts_with("invalid decision:")
        || message.starts_with("invalid noise decision:")
        || message == "min_similarity must be within 0.0..=1.0"
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": message})),
        );
    }
    to_http_error(error)
}
pub(super) fn to_similarity_http_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
    if message == "vectors must be non-empty"
        || message == "all vectors must have the same dimension"
        || message == "vectors must contain only finite values"
    {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": message})));
    }
    to_http_error(error)
}

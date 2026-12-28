//! HTTP handlers for ML runtime readiness, item dimension backfill, character library, and recognition.

use std::collections::HashMap;
use std::path::Path as FsPath;

use axum::extract::rejection::JsonRejection;
use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post};
use axum::Router;
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;

use crate::route_kit::{
    bytes_response, db_del_p, db_get, db_get_p, db_get_pq, db_get_q, db_post, db_post_j, db_post_p,
    db_post_read_j, db_post_read_p, db_put_pj, ApiError, ApiResponse, ApiResult,
};
use gallery_accel::character_organize;
use gallery_accel::product_ui;
use gallery_accel::route_params::{
    ArtistReferenceScoreRequest, CharacterSummaryQuery, CharactersQuery, LimitQuery,
};
use gallery_accel::runtime_prepare;

use super::*;

#[derive(Deserialize)]
struct ClusterScoresRequest {
    vectors: Vec<Vec<f32>>,
}

#[derive(Deserialize)]
struct CharacterClusterBacklogQuery {
    limit: Option<usize>,
    ignore_tags: Option<String>,
    #[serde(
        default,
        deserialize_with = "gallery_accel::route_params::deserialize_bool_lenient"
    )]
    include_cooled: Option<bool>,
}

#[derive(Deserialize)]
struct DuplicateReferencesQuery {
    min_similarity: Option<f32>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct CharacterClusterDiscoverRequest {
    artist_id: i64,
    min_similarity: Option<f32>,
    max_clusters: Option<usize>,
    order_mode: Option<String>,
    after_item_id: Option<i64>,
    after_folder: Option<String>,
    #[serde(default)]
    ignore_tags: Vec<String>,
    include_cooled: Option<bool>,
}

#[derive(Deserialize)]
struct CharacterClusterCommitRequest {
    artist_id: i64,
    #[serde(default)]
    decisions: Vec<Value>,
    #[serde(default)]
    noise_decisions: Vec<Value>,
    order_mode: Option<String>,
    after_item_id: Option<i64>,
    after_folder: Option<String>,
    #[serde(default)]
    ignore_tags: Vec<String>,
    include_cooled: Option<bool>,
}

#[derive(Deserialize)]
struct CreateCharacterBody {
    name: String,
    series: Option<String>,
}

#[derive(Deserialize)]
struct UpdateCharacterBody {
    name: Option<String>,
    series: Option<String>,
}

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/items/dimensions/backfill",
            post(api_backfill_item_dimensions),
        )
        .route(
            "/api/items/dimensions/backfill/status",
            get(|State(s): State<AppState>| async move {
                let current = lock_backfill(&s.dimension_backfill)?;
                Ok::<Json<Value>, ApiError>(Json(dimension_backfill_value(&current)))
            }),
        )
        .route(
            "/api/characters",
            db_get_q(|c, q: CharactersQuery| characters_response(c, q.search.as_deref())).merge(
                db_post_j(|c, body: CreateCharacterBody| -> ApiResult<Value> {
                    let name = body.name.trim().to_string();
                    if name.is_empty() {
                        return Err(ApiError::bad_request("name required"));
                    }
                    let series = body
                        .series
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    c.execute(
                        "INSERT INTO characters (name, series) VALUES (?, ?)",
                        params![&name, &series],
                    )
                    .map_err(map_character_db_err)?;
                    Ok(json!({"id": c.last_insert_rowid(), "name": name, "series": series}))
                }),
            ),
        )
        .route(
            "/api/characters/summary",
            db_get_q(|c, q: CharacterSummaryQuery| {
                character_summary_response(
                    c,
                    q.artist_id,
                    q.model_repo_id.as_deref().unwrap_or(""),
                    q.model_variant.as_deref().unwrap_or(""),
                    q.model_file.as_deref().unwrap_or(""),
                )
            }),
        )
        .route(
            "/api/characters/{character_id}",
            db_get_p(character_response)
                .merge(db_put_pj(update_character))
                .merge(db_del_p(|c, id| -> ApiResult<Value> {
                    let n = delete_character_in_tx_and_cleanup_files(c, id)?;
                    Ok(json!({"ok": n > 0, "id": id}))
                })),
        )
        .route(
            "/api/characters/{character_id}/references",
            db_get_pq(|c, id, q: LimitQuery| character_references_response(c, id, q.limit)),
        )
        .route(
            "/api/artist-reference-scores",
            db_post_read_j(|c, p: ArtistReferenceScoreRequest| {
                artist_reference_scores_response(
                    c,
                    &p.dino_embedding,
                    &p.wd14_embedding,
                    p.dino_weight.unwrap_or(0.65),
                    p.wd14_weight.unwrap_or(0.35),
                    p.limit,
                )
            }),
        )
        .route("/api/cluster-scores", post(api_cluster_scores))
        .route(
            "/api/character-recognition/status",
            db_get(character_recognition_status),
        )
        .route(
            "/api/character-recognition/model-signature",
            get(|| async { Json(character_model_signature()) }),
        )
        .route(
            "/api/artist-recognition/status",
            get(|| async { Json(artist_recognition_status()) }),
        )
        .route("/api/ml-runtime/status", get(api_ml_runtime_status))
        .route(
            "/api/ml-runtime/settings",
            get(api_ml_runtime_settings_get).put(api_ml_runtime_settings_put),
        )
        .route("/api/ml-runtime/retry", post(api_ml_runtime_retry))
        .route(
            "/api/items/{item_id}/artist-suggestions",
            db_post_read_p(|c, id| {
                suggest_artists_native(c, id, 3).map_err(to_artist_suggestion_http_error)
            }),
        )
        .route(
            "/api/items/{item_id}/character-recognition",
            post(
                |State(s): State<AppState>,
                 Path(item_id): Path<i64>,
                 Query(q): Query<HashMap<String, String>>| async move {
                    let top_k = q.get("top_k").and_then(|v| v.parse().ok()).unwrap_or(3);
                    let scoring_mode = q.get("scoring_mode").cloned();
                    s.spawn_blocking_ml_json(move |c, r| {
                        gallery_accel::character_ccip::recognize_character_native_with_roots_and_scoring(
                            c,
                            r,
                            item_id,
                            top_k,
                            scoring_mode.as_deref(),
                        )
                        .map_err(|e| to_character_recognition_http_error(e).into())
                    })
                    .await
                },
            ),
        )
        .route(
            "/api/characters/references/duplicates",
            db_get_q(|c, q: DuplicateReferencesQuery| {
                gallery_accel::character_ccip::find_duplicate_character_references(
                    c,
                    q.min_similarity,
                    q.limit,
                )
                .map_err(ApiError::from)
            }),
        )
        .route(
            "/api/items/{item_id}/artist-suggestions/{artist_id}/confirm",
            db_post_p(|c, (item_id, artist_id): (i64, i64)| {
                confirm_artist_suggestion(c, item_id, artist_id)
            }),
        )
        .route(
            "/api/characters/clusters/backlog",
            db_get_q(|c, q: CharacterClusterBacklogQuery| {
                let ignore_tags: Vec<String> = q
                    .ignore_tags
                    .unwrap_or_default()
                    .split([',', '，', ';'])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                character_organize::cluster_backlog_summary_with_options(
                    c,
                    q.limit,
                    &ignore_tags,
                    q.include_cooled.unwrap_or(false),
                )
                .map_err(to_character_cluster_http_error)
            }),
        )
        .route(
            "/api/characters/clusters/discover",
            post(
                |State(s): State<AppState>, Json(req): Json<CharacterClusterDiscoverRequest>| async move {
                    s.spawn_blocking_ml_json(move |c, r| {
                        character_organize::discover_character_clusters_v2(
                            c,
                            r,
                            req.artist_id,
                            req.min_similarity,
                            req.max_clusters,
                            req.order_mode.as_deref(),
                            req.after_item_id,
                            req.after_folder.as_deref(),
                            &req.ignore_tags,
                            req.include_cooled.unwrap_or(false),
                        )
                        .map_err(|e| to_character_cluster_http_error(e).into())
                    })
                    .await
                },
            ),
        )
        .route(
            "/api/characters/clusters/commit",
            post(
                |State(s): State<AppState>, Json(req): Json<CharacterClusterCommitRequest>| async move {
                    s.spawn_blocking_ml_write_json(move |c, r| {
                        character_organize::commit_cluster_and_noise_decisions_v2(
                            c,
                            r,
                            req.artist_id,
                            &req.decisions,
                            &req.noise_decisions,
                            req.order_mode.as_deref(),
                            req.after_item_id,
                            req.after_folder.as_deref(),
                            &req.ignore_tags,
                            req.include_cooled.unwrap_or(false),
                        )
                        .map_err(|e| to_character_cluster_http_error(e).into())
                    })
                    .await
                },
            ),
        )
        .route(
            "/api/characters/{character_id}/references/{reference_id}",
            db_del_p(|c, (cid, rid): (i64, i64)| delete_character_reference(c, cid, rid)),
        )
        .route(
            "/api/characters/{character_id}/references/{reference_id}/verify",
            db_post_p(|c, (cid, rid): (i64, i64)| verify_character_reference(c, cid, rid)),
        )
        .route(
            "/api/characters/{character_id}/references/verify-all",
            db_post_p(verify_all_character_references),
        )
        .route(
            "/api/characters/{character_id}/references/discover-candidates",
            post(api_discover_character_reference_candidates),
        )
        // Manual reference photo: raw image bytes, cap exceeds axum's 2 MB default.
        .route(
            "/api/characters/{character_id}/references/upload",
            post(api_upload_character_reference)
                .layer(DefaultBodyLimit::max(product_ui::REFERENCE_IMAGE_MAX_BYTES)),
        )
        .route(
            "/api/characters/{character_id}/references/{reference_id}/image",
            get(api_character_reference_image),
        )
        .route(
            "/api/characters/import-from-tags/jobs/current",
            get(|| async { Json(get_character_import_job()) }),
        )
        .route(
            "/api/characters/import-from-tags/jobs",
            post(api_character_import_job_start),
        )
        .route(
            "/api/characters/import-from-tags/jobs/{job_id}/cancel",
            post(|Path(job_id): Path<String>| async move { Json(cancel_character_import_job(&job_id)) }),
        )
        .route(
            "/api/admin/rebuild-character-index",
            db_post(rebuild_character_index),
        )
}

struct BackfillRunningGuard(Arc<Mutex<DimensionBackfillStatus>>);

impl Drop for BackfillRunningGuard {
    fn drop(&mut self) {
        if let Ok(mut current) = self.0.lock() {
            current.running = false;
        }
    }
}

fn lock_backfill(
    status: &Mutex<DimensionBackfillStatus>,
) -> ApiResult<std::sync::MutexGuard<'_, DimensionBackfillStatus>> {
    status.lock().map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("dimension backfill state unavailable: {error}"),
        )
    })
}

fn map_character_db_err(err: rusqlite::Error) -> ApiError {
    match err {
        rusqlite::Error::SqliteFailure(inner, _)
            if inner.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE =>
        {
            ApiError::conflict("character already exists")
        }
        other => ApiError::from(other),
    }
}

pub(super) async fn api_backfill_item_dimensions(State(state): State<AppState>) -> ApiResult {
    state.require_writes()?;
    let status = Arc::clone(&state.dimension_backfill);
    {
        let mut current = lock_backfill(&status)?;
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
        let count_pool = Arc::clone(&pool);
        let initial_remaining = tokio::task::spawn_blocking(move || -> anyhow::Result<i64> {
            let conn = count_pool.get()?;
            gallery_accel::dimensions::count_missing_item_dimensions(&conn)
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(0)
        .max(0) as u64;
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
                gallery_accel::dimensions::backfill_item_dimensions_with_count(
                    &conn,
                    &batch_roots,
                    after_id,
                    32,
                    false,
                )
            })
            .await
            .map_err(anyhow::Error::new)
            .and_then(|res| res);

            let value = match batch {
                Ok(value) => value,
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
                current.remaining = remaining
                    .map(|exact| exact.max(0) as u64)
                    .unwrap_or_else(|| current.remaining.saturating_sub(updated));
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

    let current = lock_backfill(&status)?;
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

async fn api_cluster_scores(Json(payload): Json<ClusterScoresRequest>) -> ApiResult {
    if payload.vectors.len() > MAX_CLUSTER_SCORE_VECTORS {
        return Err(ApiError::payload_too_large(format!(
            "too many vectors (max {MAX_CLUSTER_SCORE_VECTORS})"
        )));
    }
    let res = tokio::task::spawn_blocking(move || cluster_scores_response(&payload.vectors))
        .await
        .map_err(|err| to_similarity_http_error(anyhow::Error::new(err)))?
        .map_err(to_similarity_http_error)?;
    Ok(Json(res))
}

async fn api_ml_runtime_status(State(state): State<AppState>) -> ApiResult {
    let include_ccip = state.capabilities.ml || state.primary;
    state
        .spawn_blocking_json(move |conn| {
            let mut status = runtime_prepare::ml_runtime_status(conn);
            if include_ccip {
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
}

async fn api_ml_runtime_settings_get(State(state): State<AppState>) -> ApiResult {
    state
        .spawn_blocking_json(|conn| Ok(runtime_prepare::runtime_settings(conn)))
        .await
}

async fn api_ml_runtime_settings_put(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> ApiResult {
    state
        .spawn_blocking_write_json(move |conn| {
            Ok(runtime_prepare::update_runtime_settings(conn, &body)?)
        })
        .await
}

async fn api_ml_runtime_retry(State(state): State<AppState>) -> ApiResult {
    state
        .spawn_blocking_json(|conn| Ok(runtime_prepare::retry_missing_runtimes(conn)))
        .await
}

fn update_character(
    conn: &rusqlite::Connection,
    character_id: i64,
    body: UpdateCharacterBody,
) -> ApiResult<Value> {
    let existing: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT name, series FROM characters WHERE id = ?",
            params![character_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((current_name, current_series)) = existing else {
        return Err(ApiError::not_found("character not found"));
    };
    let next_name = match body.name.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(ApiError::bad_request("name required"));
            }
            trimmed.to_string()
        }
        None => current_name,
    };
    let next_series = match body.series.as_deref() {
        Some(raw) => Some(raw.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        None => current_series
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
    };
    conn.execute(
        "UPDATE characters SET name = ?, series = ? WHERE id = ?",
        params![&next_name, &next_series, character_id],
    )
    .map_err(map_character_db_err)?;
    Ok(json!({
        "ok": true,
        "id": character_id,
        "name": next_name,
        "series": next_series,
    }))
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
            .query_map(params![character_id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        conn.execute(
            "DELETE FROM character_references WHERE character_id=?",
            params![character_id],
        )?;
        let n = conn.execute("DELETE FROM characters WHERE id=?", params![character_id])?;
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
    // Unlink uploaded reference files strictly after DB commit succeeds.
    for path in image_paths {
        product_ui::remove_reference_image_file(&path);
    }
    if count > 0 {
        let _ = std::fs::remove_dir(
            product_ui::character_references_dir().join(character_id.to_string()),
        );
    }
    Ok(count)
}

async fn api_discover_character_reference_candidates(
    State(state): State<AppState>,
    Path(character_id): Path<i64>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    state.require_writes()?;
    if let Some(blocker) = product_ui::manual_reference_embedding_blocker() {
        return Err(ApiError::service_unavailable(blocker));
    }
    let limit = q
        .get("limit")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(10)
        .clamp(1, 24);
    state
        .spawn_blocking_ml_write_json(move |conn, roots| {
            Ok(gallery_accel::discover_character_reference_candidates(
                conn,
                roots,
                character_id,
                limit,
            )?)
        })
        .await
}

/// Manual reference photo upload. Image type is sniffed from bytes and the
/// stored file name is generated server-side.
async fn api_upload_character_reference(
    State(state): State<AppState>,
    Path(character_id): Path<i64>,
    body: Bytes,
) -> ApiResult {
    state.require_writes()?;
    if body.is_empty() {
        return Err(ApiError::bad_request("empty image body"));
    }
    if body.len() > product_ui::REFERENCE_IMAGE_MAX_BYTES {
        return Err(ApiError::payload_too_large(
            "image exceeds the upload limit",
        ));
    }
    let Some(extension) = product_ui::reference_image_extension_for_bytes(&body) else {
        return Err(ApiError::bad_request("unsupported image type"));
    };
    if let Some(blocker) = product_ui::manual_reference_embedding_blocker() {
        return Err(ApiError::service_unavailable(blocker));
    }
    let pool = Arc::clone(&state.pool);
    state
        .spawn_blocking_raw(move || {
            // Release pooled connection before disk write & ONNX inference.
            let exists: Option<i64> = {
                let conn = pool.get()?;
                conn.query_row(
                    "SELECT id FROM characters WHERE id=?",
                    params![character_id],
                    |row| row.get(0),
                )
                .optional()?
            };
            if exists.is_none() {
                return Err(ApiError::not_found("character not found"));
            }
            let stored = product_ui::store_manual_reference_image(character_id, extension, &body)?;
            let embedding = match product_ui::embed_manual_reference_image(&stored) {
                Ok(embedding) => embedding,
                Err(error) => {
                    product_ui::remove_reference_image_file(&stored.to_string_lossy());
                    log_error!("character reference upload embed failed: {error:#}");
                    return Err(ApiError::service_unavailable("识别失败，请稍后重试"));
                }
            };
            let conn = match pool.get() {
                Ok(conn) => conn,
                Err(error) => {
                    product_ui::remove_reference_image_file(&stored.to_string_lossy());
                    return Err(ApiError::from(error));
                }
            };
            let reference_id =
                insert_manual_reference_or_cleanup(&conn, character_id, &stored, &embedding)?;
            Ok(Json(json!({
                "ok": true,
                "character_id": character_id,
                "reference_id": reference_id,
            })))
        })
        .await
}

/// Serve one manually uploaded reference photo using only the DB-stored `image_path`.
async fn api_character_reference_image(
    State(state): State<AppState>,
    Path((character_id, reference_id)): Path<(i64, i64)>,
) -> ApiResponse {
    let pool = Arc::clone(&state.pool);
    let (bytes, content_type) = state
        .spawn_blocking_raw(move || {
            let image_path: Option<String> = {
                let conn = pool.get()?;
                conn.query_row(
                    "SELECT image_path FROM character_references
                     WHERE id=? AND character_id=? AND image_path IS NOT NULL",
                    params![reference_id, character_id],
                    |row| row.get(0),
                )
                .optional()?
            };
            let Some(image_path) = image_path else {
                return Err(ApiError::not_found("reference image not found"));
            };
            if !product_ui::is_safe_character_reference_path(FsPath::new(&image_path)) {
                return Err(ApiError::forbidden("access denied"));
            }
            let bytes = std::fs::read(&image_path).map_err(|error| {
                log_error!("character reference image read failed: {image_path}: {error}");
                ApiError::not_found("reference image is missing")
            })?;
            let content_type = mime_guess::from_path(&image_path)
                .first_or_octet_stream()
                .to_string();
            Ok((bytes, content_type))
        })
        .await?;
    Ok(bytes_response(
        StatusCode::OK,
        &content_type,
        "private, max-age=86400",
        None,
        None,
        bytes,
    ))
}

async fn api_character_import_job_start(
    State(state): State<AppState>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    state.require_writes()?;
    // Malformed JSON must not fall back to `{}` (which maps to full-library scope "all").
    let payload = body
        .map(|j| j.0)
        .map_err(|err| ApiError::bad_request(format!("invalid JSON body: {err}")))?;
    Ok(Json(spawn_character_import_job_with_roots(
        state.db_path.clone(),
        state.roots.clone(),
        payload,
    )?))
}

fn to_artist_suggestion_http_error(error: anyhow::Error) -> ApiError {
    let message = error.to_string();
    if message == "item not found" {
        return ApiError::not_found(message);
    }
    ApiError::from(error)
}

pub(super) fn to_character_recognition_http_error(
    error: anyhow::Error,
) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
    if message == "item not found" {
        return ApiError::not_found(message).into_tuple();
    }
    if message == "Item media type is not supported for character recognition"
        || message == "item media path is not allowed"
    {
        return ApiError::bad_request(message).into_tuple();
    }
    ApiError::from(error).into_tuple()
}

fn insert_manual_reference_or_cleanup(
    conn: &rusqlite::Connection,
    character_id: i64,
    stored: &FsPath,
    embedding: &[f32],
) -> anyhow::Result<i64> {
    match product_ui::insert_manual_reference(conn, character_id, stored, embedding) {
        Ok(reference_id) => Ok(reference_id),
        Err(error) => {
            product_ui::remove_reference_image_file(&stored.to_string_lossy());
            Err(error)
        }
    }
}

pub(super) fn to_character_cluster_http_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
    if message == "artist not found" {
        return ApiError::not_found(message).into_tuple();
    }
    if message == "decisions must not be empty"
        || message.starts_with("invalid decision:")
        || message.starts_with("invalid noise decision:")
        || message == "min_similarity must be within 0.0..=1.0"
    {
        return ApiError::unprocessable(message).into_tuple();
    }
    ApiError::from(error).into_tuple()
}

fn to_similarity_http_error(error: anyhow::Error) -> ApiError {
    let message = error.to_string();
    if message == "vectors must be non-empty"
        || message == "all vectors must have the same dimension"
        || message == "vectors must contain only finite values"
    {
        return ApiError::bad_request(message);
    }
    ApiError::from(error)
}

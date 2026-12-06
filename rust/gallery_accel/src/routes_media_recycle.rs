//! HTTP handlers for media streaming, previews, content hashing, video transcoding, deletion, and recycle bin.

use super::*;

#[derive(serde::Deserialize)]
pub(super) struct ContentHashQuery {
    path: String,
}
pub(super) async fn api_content_hash(
    State(state): State<AppState>,
    Query(query): Query<ContentHashQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // Always allowlist client paths (same choke-point as media serve).
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || content_hash_allowed(&query.path, &roots))
        .await
        .map_err(blocking_http_error)?
        .map(Json)
        .map_err(to_media_path_http_error)
}
#[derive(serde::Deserialize)]
pub(super) struct ImagePreviewQuery {
    path: String,
    #[serde(default)]
    max_edge: Option<u32>,
    #[serde(default)]
    v: Option<String>,
}
pub(super) async fn api_image_preview(
    State(state): State<AppState>,
    Query(query): Query<ImagePreviewQuery>,
) -> Result<Response, (StatusCode, Json<Value>)> {
    let roots = state.roots.clone();
    let versioned = query.v.is_some();
    let result = tokio::task::spawn_blocking(move || {
        preview_jpeg_allowed(&query.path, &roots, query.max_edge)
    })
    .await
    .map_err(blocking_http_error)?;
    match result {
        Ok(bytes) => Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/jpeg")
            .header(header::CACHE_CONTROL, preview_cache_control(versioned))
            .header(header::CONTENT_LENGTH, bytes.len())
            .body(Body::from(bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())),
        Err((code, body)) => Err((code, Json(body))),
    }
}
/// Public product path used by the static UI (`API.previewUrl` → `/api/file/preview`).
/// `path` and `item_id` are mutually exclusive: `item_id` lets external agents
/// (character cluster pipeline, RFC chapter 5.1) preview library items without
/// ever seeing media paths.
#[derive(serde::Deserialize)]
pub(super) struct FilePreviewQuery {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    item_id: Option<i64>,
    #[serde(default)]
    max: Option<u32>,
    #[serde(default)]
    max_edge: Option<u32>,
    #[serde(default)]
    v: Option<String>,
}
pub(super) async fn api_file_preview(
    State(state): State<AppState>,
    Query(query): Query<FilePreviewQuery>,
) -> Result<Response, (StatusCode, Json<Value>)> {
    if state.capabilities.media || state.primary {
        let trimmed_path = query
            .path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(str::to_string);
        if trimmed_path.is_some() && query.item_id.is_some() {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "path and item_id are mutually exclusive"})),
            ));
        }
        if trimmed_path.is_none() && query.item_id.is_none() {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "path or item_id is required"})),
            ));
        }
        let roots = state.roots.clone();
        let pool = Arc::clone(&state.pool);
        let versioned = query.v.is_some();
        let item_id = query.item_id;
        let max_edge = query.max.or(query.max_edge);
        let result =
            tokio::task::spawn_blocking(move || -> Result<Vec<u8>, (StatusCode, Json<Value>)> {
                let path = match trimmed_path {
                    Some(path) => path,
                    None => {
                        let item_id = item_id.ok_or_else(|| {
                            (
                                StatusCode::BAD_REQUEST,
                                Json(json!({"error": "path or item_id is required"})),
                            )
                        })?;
                        let conn = pool.get().map_err(to_http_error)?;
                        let row: Option<(String, i64)> = conn
                            .query_row(
                                "SELECT file_path, COALESCE(missing, 0) FROM items WHERE id = ?",
                                rusqlite::params![item_id],
                                |r| Ok((r.get(0)?, r.get(1)?)),
                            )
                            .optional()
                            .map_err(|e| to_http_error(e.into()))?;
                        match row {
                            Some((file_path, 0)) => file_path,
                            _ => {
                                return Err((
                                    StatusCode::NOT_FOUND,
                                    Json(json!({"error": "item not found"})),
                                ));
                            }
                        }
                    }
                };
                preview_jpeg_allowed(&path, &roots, max_edge)
                    .map_err(|(code, body)| (code, Json(body)))
            })
            .await
            .map_err(blocking_http_error)?;
        let bytes = result?;
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/jpeg")
            .header(header::CACHE_CONTROL, preview_cache_control(versioned))
            .header(header::CONTENT_LENGTH, bytes.len())
            .body(Body::from(bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()));
    }
    Err((
        StatusCode::FORBIDDEN,
        Json(json!({"error": "media capability is disabled"})),
    ))
}
pub(super) async fn api_serve_file(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let path = q.get("path").cloned().unwrap_or_default();
    match crate::media_serve::serve_file_response_offloaded(&path, &state.roots, &headers).await {
        Ok(r) => r,
        Err((code, body)) => (code, Json(body)).into_response(),
    }
}
pub(super) async fn api_file_text(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let path = q.get("path").cloned().unwrap_or_default();
    crate::media_serve::serve_text_offloaded(&path, &state.roots)
        .await
        .map(Json)
        .map_err(|(c, v)| (c, Json(v)))
}
pub(super) async fn api_file_delete(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let path = q.get("path").cloned().unwrap_or_default();
    // A recycle delete moves real files; share the operation slot with scans,
    // moves, and archive executions instead of racing them.
    let Some(guard) = state.scan.try_claim() else {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "another file operation is running"})),
        ));
    };
    let roots = state.roots.clone();
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let _slot = guard;
        let conn = pool.get().map_err(to_http_error)?;
        delete_to_recycle(&path, &roots, &conn)
            .map(Json)
            .map_err(|(c, v)| (c, Json(v)))
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) const FILE_DELETE_BATCH_MAX_ITEMS: usize = 500;
#[derive(serde::Deserialize)]
pub(super) struct FileDeleteBatchRequest {
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    item_ids: Vec<i64>,
}
pub(super) async fn api_file_delete_batch(
    State(state): State<AppState>,
    Json(body): Json<FileDeleteBatchRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let total_requested = body.paths.len() + body.item_ids.len();
    if total_requested == 0 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "paths or item_ids must not be empty"})),
        ));
    }
    if total_requested > FILE_DELETE_BATCH_MAX_ITEMS {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("batch delete exceeds maximum of {FILE_DELETE_BATCH_MAX_ITEMS} items")
            })),
        ));
    }
    let Some(guard) = state.scan.try_claim() else {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "another file operation is running"})),
        ));
    };
    let roots = state.roots.clone();
    let pool = Arc::clone(&state.pool);
    let scan = Arc::clone(&state.scan);
    tokio::task::spawn_blocking(move || {
        let _slot = guard;
        let conn = pool.get().map_err(to_http_error)?;
        let mut target_paths: Vec<(Option<i64>, String)> = Vec::with_capacity(total_requested);
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut failed: Vec<Value> = Vec::new();
        for raw_path in body.paths {
            let trimmed = raw_path.trim().to_string();
            if !trimmed.is_empty() && seen.insert(trimmed.clone()) {
                target_paths.push((None, trimmed));
            }
        }
        if !body.item_ids.is_empty() {
            let mut stmt = conn
                .prepare("SELECT file_path FROM items WHERE id = ?1 AND missing = 0")
                .map_err(|e| to_http_error(e.into()))?;
            for item_id in body.item_ids {
                use rusqlite::OptionalExtension;
                match stmt
                    .query_row([item_id], |r| r.get::<_, String>(0))
                    .optional()
                {
                    Ok(Some(path)) => {
                        if seen.insert(path.clone()) {
                            target_paths.push((Some(item_id), path));
                        }
                    }
                    Ok(None) => {
                        failed.push(json!({
                            "item_id": item_id,
                            "status": StatusCode::NOT_FOUND.as_u16(),
                            "error": "item not found or already missing",
                        }));
                    }
                    Err(e) => {
                        log_error!("batch delete item lookup failed for item {item_id}: {e}");
                        failed.push(json!({
                            "item_id": item_id,
                            "status": StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                            "error": "internal server error",
                        }));
                    }
                }
            }
        }
        let mut deleted: Vec<Value> = Vec::with_capacity(target_paths.len());
        let mut deleted_item_ids: Vec<i64> = Vec::new();
        let mut deleted_auto_refs = 0i64;
        let mut interrupted = false;
        let batch_ctx = if !target_paths.is_empty() {
            Some(crate::recycle::RecycleBatchContext::prepare(&conn).map_err(to_http_error)?)
        } else {
            None
        };
        for (item_id_opt, path) in target_paths {
            if scan.is_shutting_down() {
                interrupted = true;
                break;
            }
            let result = match batch_ctx.as_ref() {
                Some(ctx) => crate::media_serve::delete_item_to_recycle_with_ctx(
                    &conn, &path, &roots, ctx, true,
                ),
                None => delete_to_recycle(&path, &roots, &conn),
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
            crate::artists::invalidate_artists_cache();
            if deleted_auto_refs > 0 {
                let _ = crate::product_ui::rebuild_character_index(&conn);
            }
        }
        Ok(Json(json!({
            "ok": failed.is_empty() && !interrupted,
            "deleted_count": deleted.len(),
            "failed_count": failed.len(),
            "interrupted": interrupted,
            "deleted_item_ids": deleted_item_ids,
            "deleted": deleted,
            "failed": failed,
        })))
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct RecycleQuery {
    status: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}
pub(super) async fn api_recycle_entries(
    State(state): State<AppState>,
    Query(query): Query<RecycleQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !matches!(
        query.status.as_deref().unwrap_or("recycled"),
        "recycled" | "restored"
    ) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid recycle status"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        recycle_entries_response(
            &conn,
            &roots,
            query.status.as_deref(),
            query.limit,
            query.offset,
        )
        .map(Json)
        .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_recycle_restore(
    State(state): State<AppState>,
    Path(entry_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    // A restore writes real files back into the library; share the operation
    // slot with scans, moves, and archive executions.
    let Some(guard) = state.scan.try_claim() else {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "another file operation is running"})),
        ));
    };
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let _slot = guard;
        let conn = pool.get().map_err(to_http_error)?;
        restore_recycle_entry(&conn, &roots, entry_id)
            .map(Json)
            .map_err(|(status, body)| (status, Json(body)))
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(Debug, Deserialize, Default)]
pub(super) struct RecyclePurgeQuery {
    // `?record_only=1` is what the frontend sends; a bare `Option<bool>` is
    // parsed with `str::parse::<bool>()`, which only accepts `true`/`false`, so
    // the record-only exit for fnOS system-trash entries answered 400.
    #[serde(
        default,
        deserialize_with = "crate::route_params::deserialize_bool_lenient"
    )]
    record_only: Option<bool>,
}
pub(super) async fn api_recycle_purge(
    State(state): State<AppState>,
    Path(entry_id): Path<i64>,
    Query(query): Query<RecyclePurgeQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    // Purging deletes a real file (or drops the only pointer to one), so it
    // shares the operation slot with scans, moves, restores and archive
    // executions: a purge racing a restore of the same entry would remove the
    // file the restore is moving back into the library.
    let Some(guard) = state.scan.try_claim() else {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "another file operation is running"})),
        ));
    };
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let record_only = query.record_only.unwrap_or(false);
    tokio::task::spawn_blocking(move || {
        let _slot = guard;
        let conn = pool.get().map_err(to_http_error)?;
        purge_recycle_entry(&conn, &roots, entry_id, record_only)
            .map(Json)
            .map_err(|(status, body)| (status, Json(body)))
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(Debug, Deserialize)]
pub(super) struct RecycleRestoreBatchRequest {
    #[serde(default)]
    entry_ids: Vec<i64>,
}
pub(super) async fn api_recycle_restore_batch(
    State(state): State<AppState>,
    Json(body): Json<RecycleRestoreBatchRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    if body.entry_ids.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "entry_ids must not be empty"})),
        ));
    }
    if body.entry_ids.len() > FILE_DELETE_BATCH_MAX_ITEMS {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("batch restore exceeds maximum of {FILE_DELETE_BATCH_MAX_ITEMS} items")
            })),
        ));
    }
    let Some(guard) = state.scan.try_claim() else {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "another file operation is running"})),
        ));
    };
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let scan = Arc::clone(&state.scan);
    tokio::task::spawn_blocking(move || {
        let _slot = guard;
        let conn = pool.get().map_err(to_http_error)?;
        let mut seen = std::collections::HashSet::new();
        let mut restored = Vec::new();
        let mut restored_ids = Vec::new();
        let mut failed = Vec::new();
        let mut interrupted = false;
        for entry_id in body.entry_ids {
            if !seen.insert(entry_id) {
                continue;
            }
            if scan.is_shutting_down() {
                interrupted = true;
                break;
            }
            match restore_recycle_entry(&conn, &roots, entry_id) {
                Ok(val) => {
                    restored_ids.push(entry_id);
                    restored.push(val);
                }
                Err((status, err_body)) => {
                    failed.push(json!({
                        "id": entry_id,
                        "status": status.as_u16(),
                        "error": err_body.get("error").cloned().unwrap_or(err_body),
                    }));
                }
            }
        }
        Ok(Json(json!({
            "ok": failed.is_empty() && !interrupted,
            "restored_count": restored_ids.len(),
            "failed_count": failed.len(),
            "interrupted": interrupted,
            "restored_ids": restored_ids,
            "restored": restored,
            "failed": failed,
        })))
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(Debug, Deserialize)]
pub(super) struct RecyclePurgeBatchRequest {
    #[serde(default)]
    entry_ids: Vec<i64>,
    #[serde(default)]
    record_only_ids: Vec<i64>,
}
pub(super) async fn api_recycle_purge_batch(
    State(state): State<AppState>,
    Json(body): Json<RecyclePurgeBatchRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let total_requested = body.entry_ids.len() + body.record_only_ids.len();
    if total_requested == 0 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "entry_ids or record_only_ids must not be empty"})),
        ));
    }
    if total_requested > FILE_DELETE_BATCH_MAX_ITEMS {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("batch purge exceeds maximum of {FILE_DELETE_BATCH_MAX_ITEMS} items")
            })),
        ));
    }
    let Some(guard) = state.scan.try_claim() else {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "another file operation is running"})),
        ));
    };
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let scan = Arc::clone(&state.scan);
    tokio::task::spawn_blocking(move || {
        let _slot = guard;
        let conn = pool.get().map_err(to_http_error)?;
        let mut seen = std::collections::HashSet::new();
        let mut purged_ids = Vec::new();
        let mut dropped_ids = Vec::new();
        let mut failed = Vec::new();
        let mut interrupted = false;
        let mut ops: Vec<(i64, bool)> = Vec::with_capacity(total_requested);
        for id in body.entry_ids {
            if seen.insert(id) {
                ops.push((id, false));
            }
        }
        for id in body.record_only_ids {
            if seen.insert(id) {
                ops.push((id, true));
            }
        }
        for (entry_id, record_only) in ops {
            if scan.is_shutting_down() {
                interrupted = true;
                break;
            }
            match purge_recycle_entry(&conn, &roots, entry_id, record_only) {
                Ok(_) => {
                    if record_only {
                        dropped_ids.push(entry_id);
                    } else {
                        purged_ids.push(entry_id);
                    }
                }
                Err((status, err_body)) => {
                    failed.push(json!({
                        "id": entry_id,
                        "record_only": record_only,
                        "status": status.as_u16(),
                        "error": err_body.get("error").cloned().unwrap_or(err_body),
                    }));
                }
            }
        }
        Ok(Json(json!({
            "ok": failed.is_empty() && !interrupted,
            "purged_count": purged_ids.len(),
            "dropped_count": dropped_ids.len(),
            "failed_count": failed.len(),
            "interrupted": interrupted,
            "purged_ids": purged_ids,
            "dropped_ids": dropped_ids,
            "failed": failed,
        })))
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(Debug, Deserialize)]
pub(super) struct RecycleClearQuery {
    status: Option<String>,
}
pub(super) async fn api_recycle_clear(
    State(state): State<AppState>,
    Query(query): Query<RecycleClearQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    // Emptying the bin deletes real files, so it takes the same operation slot
    // as the per-entry purge and restore.
    let Some(guard) = state.scan.try_claim() else {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "another file operation is running"})),
        ));
    };
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let status = query.status;
    tokio::task::spawn_blocking(move || {
        let _slot = guard;
        let conn = pool.get().map_err(to_http_error)?;
        clear_recycle_entries(&conn, &roots, status.as_deref())
            .map(Json)
            .map_err(|(status, body)| (status, Json(body)))
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(Debug, Deserialize, Default)]
pub(super) struct RecyclePreviewQuery {
    max: Option<u32>,
    max_edge: Option<u32>,
}
pub(super) async fn api_recycle_preview(
    State(state): State<AppState>,
    Path(entry_id): Path<i64>,
    Query(query): Query<RecyclePreviewQuery>,
) -> Result<Response, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let max = query.max.or(query.max_edge);
    let bytes =
        tokio::task::spawn_blocking(move || -> Result<Vec<u8>, (StatusCode, Json<Value>)> {
            let conn = pool.get().map_err(to_http_error)?;
            recycle_entry_preview(&conn, &roots, entry_id, max)
                .map_err(|(code, body)| (code, Json(body)))
        })
        .await
        .map_err(blocking_http_error)??;

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/jpeg")
        // Private: this is deletable user content, not a shareable asset.
        .header(header::CACHE_CONTROL, "private, max-age=3600")
        .header(header::CONTENT_LENGTH, bytes.len())
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
}
#[derive(Debug, Deserialize)]
pub(super) struct RecycleSettingsPayload {
    target: String,
}
pub(super) async fn api_recycle_settings_get(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    let target =
        tokio::task::spawn_blocking(move || -> Result<String, (StatusCode, Json<Value>)> {
            let conn = pool.get().map_err(to_http_error)?;
            Ok(get_recycle_target_setting(&conn))
        })
        .await
        .map_err(blocking_http_error)??;

    let system_supported = cfg!(target_os = "linux");
    Ok(Json(json!({
        "ok": true,
        "target": target,
        "system_supported": system_supported,
    })))
}
pub(super) async fn api_recycle_settings_put(
    State(state): State<AppState>,
    Json(payload): Json<RecycleSettingsPayload>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write mode not enabled"})),
        ));
    }
    let target = payload.target.trim().to_lowercase();
    if target != "system" && target != "app" {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid recycle target; expected 'system' or 'app'"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let saved =
        tokio::task::spawn_blocking(move || -> Result<String, (StatusCode, Json<Value>)> {
            let conn = pool.get().map_err(to_http_error)?;
            set_recycle_target_setting(&conn, &target).map_err(to_http_error)
        })
        .await
        .map_err(blocking_http_error)??;

    let system_supported = cfg!(target_os = "linux");
    Ok(Json(json!({
        "ok": true,
        "target": saved,
        "system_supported": system_supported,
    })))
}
pub(super) async fn api_video_frame(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let path = q.get("path").cloned().unwrap_or_default();
    let t = match q.get("t") {
        None => 0.1,
        Some(raw) => match raw
            .trim()
            .parse::<f64>()
            .ok()
            .and_then(crate::media_serve::validate_video_frame_timestamp)
        {
            Some(valid) => valid,
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": "invalid t parameter; expected finite number in 0..=86400"
                    })),
                )
                    .into_response();
            }
        },
    };
    let cache_control = if q.contains_key("v") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    match video_frame_jpeg(&path, &state.roots, t).await {
        Ok(bytes) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/jpeg")
            .header(header::CACHE_CONTROL, cache_control)
            .header(header::CONTENT_LENGTH, bytes.len())
            .body(Body::from(bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Err((code, body)) => (code, Json(body)).into_response(),
    }
}
pub(super) async fn api_video_transcode(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let path = q.get("path").cloned().unwrap_or_default();
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || start_video_transcode(&path, &roots))
        .await
        .map_err(blocking_http_error)?
        .map(Json)
        .map_err(to_media_path_http_error)
}
pub(super) async fn api_video_transcode_status(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let path = q.get("path").cloned().unwrap_or_default();
    let roots = state.roots.clone();
    let status = tokio::task::spawn_blocking(move || video_transcode_status(&path, &roots))
        .await
        .map_err(blocking_http_error)?;
    if status.get("status") == Some(&json!("error")) {
        let message = status
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if matches!(
            message,
            "path not allowed" | "file not found or not allowed"
        ) {
            return Err((StatusCode::NOT_FOUND, Json(status)));
        }
    }
    Ok(Json(status))
}
pub(super) async fn api_video_compatible(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let path = q.get("path").cloned().unwrap_or_default();
    match serve_video_compatible(&path, &state.roots, &headers).await {
        Ok(r) => r,
        Err((code, body)) => (code, Json(body)).into_response(),
    }
}
pub(super) async fn api_video_hls(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let path = q.get("path").cloned().unwrap_or_default();
    match serve_video_hls(&path, &state.roots, &headers).await {
        Ok(r) => r,
        Err((code, body)) => (code, Json(body)).into_response(),
    }
}
pub(super) async fn api_video_transcoded(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let path = q.get("path").cloned().unwrap_or_default();
    match serve_transcoded_hls(&path, &state.roots, &headers).await {
        Ok(r) => r,
        Err((code, body)) => (code, Json(body)).into_response(),
    }
}
pub(super) async fn api_video_transcoded_segment(
    Path((key, segment)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
) -> Response {
    match serve_transcoded_hls_segment(&key, &segment, &headers).await {
        Ok(response) => response,
        Err((code, body)) => (code, Json(body)).into_response(),
    }
}
pub(super) fn preview_cache_control(versioned: bool) -> &'static str {
    if versioned {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    }
}

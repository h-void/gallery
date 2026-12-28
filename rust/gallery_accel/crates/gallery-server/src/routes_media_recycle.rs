//! HTTP handlers for media streaming, previews, content hashing, video transcoding, deletion, and recycle bin.

use std::collections::{HashMap, HashSet};

use super::*;
use crate::route_kit::{
    bytes_response, db_get, db_get_q_roots, db_slot_post_p, load_active_item_sfw,
    map_media_path_error, ApiError, ApiResponse, ApiResult, BUSY_FILE_OP,
};
use gallery_accel::route_params::StatusPageQuery;

fn recycle_settings_json(target: String) -> Value {
    json!({
        "ok": true,
        "target": target,
        "system_supported": cfg!(target_os = "linux"),
    })
}

fn sfw_path_from_query(q: &HashMap<String, String>) -> String {
    q.get("path").cloned().unwrap_or_default()
}

pub(super) fn routes() -> Router<AppState> {
    macro_rules! sfw_stream_get {
        ($serve:path) => {
            get(
                |State(s): State<AppState>,
                 Query(q): Query<HashMap<String, String>>,
                 h: HeaderMap| async move {
                    let path = sfw_path_from_query(&q);
                    s.ensure_sfw_path_allowed(&path).await?;
                    Ok::<Response, ApiError>($serve(&path, &s.roots, &h).await?)
                },
            )
        };
    }
    macro_rules! sfw_json_get {
        ($serve:path) => {
            get(
                |State(s): State<AppState>, Query(q): Query<HashMap<String, String>>| async move {
                    let path = sfw_path_from_query(&q);
                    s.ensure_sfw_path_allowed(&path).await?;
                    Ok::<Json<Value>, ApiError>(Json($serve(&path, &s.roots).await?))
                },
            )
        };
    }
    Router::new()
        .route("/api/content-hash", get(api_content_hash))
        .route("/api/image-preview", get(api_image_preview))
        .route("/api/file/preview", get(api_file_preview))
        .route(
            "/api/file",
            sfw_stream_get!(gallery_accel::media_serve::serve_file_response_offloaded),
        )
        .route(
            "/api/file/stream",
            sfw_stream_get!(gallery_accel::media_serve::serve_file_response_offloaded),
        )
        .route(
            "/api/file/text",
            sfw_json_get!(gallery_accel::media_serve::serve_text_offloaded),
        )
        .route(
            "/api/file/delete",
            delete(
                |State(s): State<AppState>, Query(q): Query<HashMap<String, String>>| async move {
                    let path = sfw_path_from_query(&q);
                    s.require_writes()?;
                    let path_lookup = path.clone();
                    let artist_id = s
                        .spawn_blocking_read(move |c| {
                            Ok(c.query_row(
                                "SELECT artist_id FROM items WHERE file_path = ?1 AND COALESCE(missing,0)=0 LIMIT 1",
                                [&path_lookup],
                                |r| r.get::<_, Option<i64>>(0),
                            )
                            .optional()?
                            .flatten()
                            .filter(|&id| id > 0))
                        })
                        .await?;
                    match artist_id {
                        Some(aid) => {
                            s.spawn_blocking_artist_slot_json(aid, BUSY_FILE_OP, move |c, r| {
                                Ok(delete_to_recycle(&path, r, c)?)
                            })
                            .await
                        }
                        None => {
                            s.spawn_blocking_slot_json(BUSY_FILE_OP, move |c, r| {
                                Ok(delete_to_recycle(&path, r, c)?)
                            })
                            .await
                        }
                    }
                },
            ),
        )
        .route("/api/file/delete-batch", post(api_file_delete_batch))
        .route(
            "/api/recycle",
            db_get_q_roots(|c, r, q: StatusPageQuery| {
                if !matches!(
                    q.status.as_deref().unwrap_or("recycled"),
                    "recycled" | "restored"
                ) {
                    return Err(ApiError::bad_request("invalid recycle status"));
                }
                Ok(recycle_entries_response(
                    c,
                    r,
                    q.status.as_deref(),
                    q.limit,
                    q.offset,
                )?)
            })
            .delete(api_recycle_clear),
        )
        .route("/api/recycle/clear", post(api_recycle_clear))
        .route(
            "/api/recycle/restore-batch",
            post(api_recycle_restore_batch),
        )
        .route("/api/recycle/purge-batch", post(api_recycle_purge_batch))
        .route(
            "/api/recycle/settings",
            db_get(|c| Ok::<_, ApiError>(recycle_settings_json(get_recycle_target_setting(c))))
                .put(api_recycle_settings_put)
                .post(api_recycle_settings_put),
        )
        .route("/api/recycle/{entry_id}", delete(api_recycle_purge))
        .route("/api/recycle/{entry_id}/delete", post(api_recycle_purge))
        .route(
            "/api/recycle/{entry_id}/restore",
            db_slot_post_p(BUSY_FILE_OP, restore_recycle_entry),
        )
        .route("/api/recycle/{entry_id}/preview", get(api_recycle_preview))
        .route("/api/file/video-frame", get(api_video_frame))
        .route(
            "/api/file/video-stream-info",
            sfw_json_get!(gallery_accel::media_serve::get_video_stream_info),
        )
        .route(
            "/api/file/video-subtitle",
            get(
                |State(s): State<AppState>, Query(q): Query<HashMap<String, String>>| async move {
                    let path = sfw_path_from_query(&q);
                    s.ensure_sfw_path_allowed(&path).await?;
                    Ok::<Response, ApiError>(
                        gallery_accel::media_serve::serve_video_subtitle(
                            &path,
                            &s.roots,
                            q.get("file").map(String::as_str),
                        )
                        .await?,
                    )
                },
            ),
        )
        .route(
            "/api/file/video-compatible",
            sfw_stream_get!(serve_video_compatible),
        )
        .route("/api/file/video-hls", sfw_stream_get!(serve_video_hls))
        .route(
            "/api/file/video-transcoded",
            sfw_stream_get!(serve_transcoded_hls),
        )
        .route(
            "/api/file/video-transcoded-segment/{key}/{segment}",
            get(
                |Path((key, segment)): Path<(String, String)>, h: HeaderMap| async move {
                    Ok::<Response, ApiError>(
                        serve_transcoded_hls_segment(&key, &segment, &h).await?,
                    )
                },
            ),
        )
        .route("/api/file/video-transcode", post(api_video_transcode))
        .route(
            "/api/file/video-transcode-status",
            get(api_video_transcode_status),
        )
}

#[derive(Deserialize)]
pub(super) struct ContentHashQuery {
    path: String,
}

pub(super) async fn api_content_hash(
    State(state): State<AppState>,
    Query(query): Query<ContentHashQuery>,
) -> ApiResult {
    let roots = state.roots.clone();
    state
        .spawn_blocking_raw(move || {
            content_hash_allowed(&query.path, &roots)
                .map(Json)
                .map_err(map_media_path_error)
        })
        .await
}

#[derive(Deserialize)]
pub(super) struct ImagePreviewQuery {
    path: String,
    #[serde(default)]
    max_edge: Option<u32>,
    #[serde(default)]
    v: Option<String>,
}

pub(super) async fn api_image_preview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ImagePreviewQuery>,
) -> ApiResponse {
    let versioned = query.v.is_some();
    let format = gallery_accel::preview_format_from_env_and_accept(
        headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()),
    );
    let bytes = state
        .spawn_blocking_read_roots(move |conn, roots| {
            gallery_accel::media_serve::check_media_path_sfw(conn, &query.path, roots)?;
            let out = match format {
                gallery_accel::PreviewFormat::Jpeg => {
                    preview_jpeg_allowed(&query.path, roots, query.max_edge)?
                }
                gallery_accel::PreviewFormat::Webp => {
                    gallery_accel::preview_webp_allowed(&query.path, roots, query.max_edge)?
                }
            };
            Ok(out)
        })
        .await?;
    let mut resp = bytes_response(
        StatusCode::OK,
        format.content_type(),
        preview_cache_control(versioned),
        None,
        None,
        bytes,
    );
    resp.headers_mut()
        .insert(header::VARY, HeaderValue::from_static("Accept"));
    Ok(resp)
}

#[derive(Deserialize)]
#[serde(default)]
#[derive(Default)]
pub(super) struct FilePreviewQuery {
    path: Option<String>,
    item_id: Option<i64>,
    max: Option<u32>,
    max_edge: Option<u32>,
    v: Option<String>,
}

pub(super) async fn api_file_preview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FilePreviewQuery>,
) -> ApiResponse {
    if !(state.capabilities.media || state.primary) {
        return Err(ApiError::media_disabled());
    }
    let trimmed_path = query
        .path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string);
    if trimmed_path.is_some() && query.item_id.is_some() {
        return Err(ApiError::bad_request(
            "path and item_id are mutually exclusive",
        ));
    }
    if trimmed_path.is_none() && query.item_id.is_none() {
        return Err(ApiError::bad_request("path or item_id is required"));
    }
    let versioned = query.v.is_some();
    let max_edge = query.max.or(query.max_edge);
    let item_id = query.item_id;
    let format = gallery_accel::preview_format_from_env_and_accept(
        headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()),
    );
    let bytes = state
        .spawn_blocking_read_roots(move |conn, roots| {
            let path = match trimmed_path {
                Some(path) => {
                    gallery_accel::media_serve::check_media_path_sfw(conn, &path, roots)?;
                    path
                }
                None => {
                    let id = item_id
                        .ok_or_else(|| ApiError::bad_request("path or item_id is required"))?;
                    load_active_item_sfw(conn, roots, id)?.file_path
                }
            };
            let out = match format {
                gallery_accel::PreviewFormat::Jpeg => preview_jpeg_allowed(&path, roots, max_edge)?,
                gallery_accel::PreviewFormat::Webp => {
                    gallery_accel::preview_webp_allowed(&path, roots, max_edge)?
                }
            };
            Ok(out)
        })
        .await?;
    let mut resp = bytes_response(
        StatusCode::OK,
        format.content_type(),
        preview_cache_control(versioned),
        None,
        None,
        bytes,
    );
    resp.headers_mut()
        .insert(header::VARY, HeaderValue::from_static("Accept"));
    Ok(resp)
}

const FILE_DELETE_BATCH_MAX_ITEMS: usize = 500;

#[derive(Deserialize)]
pub(super) struct FileDeleteBatchRequest {
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    item_ids: Vec<i64>,
}

fn validate_batch_count(total: usize, empty_msg: &str, verb: &str) -> ApiResult<()> {
    if total == 0 {
        return Err(ApiError::bad_request(empty_msg));
    }
    if total > FILE_DELETE_BATCH_MAX_ITEMS {
        return Err(ApiError::bad_request(format!(
            "batch {verb} exceeds maximum of {FILE_DELETE_BATCH_MAX_ITEMS} items"
        )));
    }
    Ok(())
}

pub(super) async fn api_file_delete_batch(
    State(state): State<AppState>,
    Json(body): Json<FileDeleteBatchRequest>,
) -> ApiResult {
    let total_requested = body.paths.len() + body.item_ids.len();
    validate_batch_count(
        total_requested,
        "paths or item_ids must not be empty",
        "delete",
    )?;
    let scan = Arc::clone(&state.scan);
    let scoped_artist_id = {
        let paths_peek = body.paths.clone();
        let ids_peek = body.item_ids.clone();
        state
            .spawn_blocking_read(move |conn| {
                let mut single: Option<i64> = None;
                for id in ids_peek {
                    let aid = conn
                        .query_row("SELECT artist_id FROM items WHERE id = ?1", [id], |r| {
                            r.get::<_, Option<i64>>(0)
                        })
                        .optional()?
                        .flatten()
                        .filter(|&v| v > 0);
                    match (single, aid) {
                        (None, Some(v)) => single = Some(v),
                        (Some(prev), Some(v)) if prev == v => {}
                        _ => return Ok(None),
                    }
                }
                for raw in paths_peek {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let aid = conn
                        .query_row(
                            "SELECT artist_id FROM items WHERE file_path = ?1 ORDER BY id ASC LIMIT 1",
                            [trimmed],
                            |r| r.get::<_, Option<i64>>(0),
                        )
                        .optional()?
                        .flatten()
                        .filter(|&v| v > 0);
                    match (single, aid) {
                        (None, Some(v)) => single = Some(v),
                        (Some(prev), Some(v)) if prev == v => {}
                        _ => return Ok(None),
                    }
                }
                Ok(single)
            })
            .await?
    };
    let work = move |conn: &rusqlite::Connection, roots: &MediaRoots| {
        let mut target_paths: Vec<(Option<i64>, String)> = Vec::with_capacity(total_requested);
        let mut seen: HashSet<String> = HashSet::new();
        let mut failed: Vec<Value> = Vec::new();
        for raw_path in body.paths {
            let trimmed = raw_path.trim().to_string();
            if !trimmed.is_empty() && seen.insert(trimmed.clone()) {
                target_paths.push((None, trimmed));
            }
        }
        if !body.item_ids.is_empty() {
            let mut stmt =
                conn.prepare("SELECT file_path FROM items WHERE id = ?1 AND missing = 0")?;
            for item_id in body.item_ids {
                match stmt
                    .query_row([item_id], |r| r.get::<_, String>(0))
                    .optional()
                {
                    Ok(Some(path)) if seen.insert(path.clone()) => {
                        target_paths.push((Some(item_id), path));
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => failed.push(json!({
                        "item_id": item_id,
                        "status": StatusCode::NOT_FOUND.as_u16(),
                        "error": "item not found or already missing",
                    })),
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
        let mut deleted = Vec::with_capacity(target_paths.len());
        let mut recycled_entries = Vec::with_capacity(target_paths.len());
        let mut deleted_item_ids = Vec::new();
        let mut deleted_auto_refs = 0i64;
        let mut interrupted = false;
        let batch_ctx = if !target_paths.is_empty() {
            Some(gallery_accel::recycle::RecycleBatchContext::prepare(conn)?)
        } else {
            None
        };
        for (item_id_opt, path) in target_paths {
            if scan.is_shutting_down() {
                interrupted = true;
                break;
            }
            let result = match batch_ctx.as_ref() {
                Some(ctx) => gallery_accel::media_serve::delete_item_to_recycle_with_ctx(
                    conn, &path, roots, ctx, true,
                ),
                None => delete_to_recycle(&path, roots, conn),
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
        Ok(json!({
            "ok": failed.is_empty() && !interrupted,
            "deleted_count": deleted.len(),
            "failed_count": failed.len(),
            "interrupted": interrupted,
            "deleted_item_ids": deleted_item_ids,
            "deleted": deleted,
            "recycled_entries": recycled_entries,
            "failed": failed,
        }))
    };
    match scoped_artist_id {
        Some(aid) => {
            state
                .spawn_blocking_artist_slot_json(aid, BUSY_FILE_OP, work)
                .await
        }
        None => state.spawn_blocking_slot_json(BUSY_FILE_OP, work).await,
    }
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct RecyclePurgeQuery {
    #[serde(
        default,
        deserialize_with = "gallery_accel::route_params::deserialize_bool_lenient"
    )]
    record_only: Option<bool>,
}

pub(super) async fn api_recycle_purge(
    State(state): State<AppState>,
    Path(entry_id): Path<i64>,
    Query(query): Query<RecyclePurgeQuery>,
) -> ApiResult {
    let record_only = query.record_only.unwrap_or(false);
    state
        .spawn_blocking_slot_json(BUSY_FILE_OP, move |conn, roots| {
            Ok(purge_recycle_entry(conn, roots, entry_id, record_only)?)
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct RecycleRestoreBatchRequest {
    #[serde(default)]
    entry_ids: Vec<i64>,
}

pub(super) async fn api_recycle_restore_batch(
    State(state): State<AppState>,
    Json(body): Json<RecycleRestoreBatchRequest>,
) -> ApiResult {
    validate_batch_count(
        body.entry_ids.len(),
        "entry_ids must not be empty",
        "restore",
    )?;
    let scan = Arc::clone(&state.scan);
    state
        .spawn_blocking_slot_json(BUSY_FILE_OP, move |conn, roots| {
            let mut seen = HashSet::new();
            let (mut restored, mut restored_ids, mut failed) = (Vec::new(), Vec::new(), Vec::new());
            let mut interrupted = false;
            for entry_id in body.entry_ids {
                if !seen.insert(entry_id) {
                    continue;
                }
                if scan.is_shutting_down() {
                    interrupted = true;
                    break;
                }
                match restore_recycle_entry(conn, roots, entry_id) {
                    Ok(val) => {
                        restored_ids.push(entry_id);
                        restored.push(val);
                    }
                    Err((status, err_body)) => failed.push(json!({
                        "id": entry_id,
                        "status": status.as_u16(),
                        "error": err_body.get("error").cloned().unwrap_or(err_body),
                    })),
                }
            }
            Ok(json!({
                "ok": failed.is_empty() && !interrupted,
                "restored_count": restored_ids.len(),
                "failed_count": failed.len(),
                "interrupted": interrupted,
                "restored_ids": restored_ids,
                "restored": restored,
                "failed": failed,
            }))
        })
        .await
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
) -> ApiResult {
    validate_batch_count(
        body.entry_ids.len() + body.record_only_ids.len(),
        "entry_ids or record_only_ids must not be empty",
        "purge",
    )?;
    let scan = Arc::clone(&state.scan);
    state
        .spawn_blocking_slot_json(BUSY_FILE_OP, move |conn, roots| {
            let mut seen = HashSet::new();
            let (mut purged_ids, mut dropped_ids, mut failed) =
                (Vec::new(), Vec::new(), Vec::new());
            let mut interrupted = false;
            let ops = body
                .entry_ids
                .into_iter()
                .map(|id| (id, false))
                .chain(body.record_only_ids.into_iter().map(|id| (id, true)));
            for (entry_id, record_only) in ops {
                if !seen.insert(entry_id) {
                    continue;
                }
                if scan.is_shutting_down() {
                    interrupted = true;
                    break;
                }
                match purge_recycle_entry(conn, roots, entry_id, record_only) {
                    Ok(_) if record_only => dropped_ids.push(entry_id),
                    Ok(_) => purged_ids.push(entry_id),
                    Err((status, err_body)) => failed.push(json!({
                        "id": entry_id,
                        "record_only": record_only,
                        "status": status.as_u16(),
                        "error": err_body.get("error").cloned().unwrap_or(err_body),
                    })),
                }
            }
            Ok(json!({
                "ok": failed.is_empty() && !interrupted,
                "purged_count": purged_ids.len(),
                "dropped_count": dropped_ids.len(),
                "failed_count": failed.len(),
                "interrupted": interrupted,
                "purged_ids": purged_ids,
                "dropped_ids": dropped_ids,
                "failed": failed,
            }))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct RecycleClearQuery {
    status: Option<String>,
}

pub(super) async fn api_recycle_clear(
    State(state): State<AppState>,
    Query(query): Query<RecycleClearQuery>,
) -> ApiResult {
    state
        .spawn_blocking_slot_json(BUSY_FILE_OP, move |conn, roots| {
            Ok(clear_recycle_entries(conn, roots, query.status.as_deref())?)
        })
        .await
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
) -> ApiResponse {
    let max = query.max.or(query.max_edge);
    let bytes = state
        .spawn_blocking_read_roots(move |conn, roots| {
            Ok(recycle_entry_preview(conn, roots, entry_id, max)?)
        })
        .await?;
    Ok(bytes_response(
        StatusCode::OK,
        "image/jpeg",
        "private, max-age=3600",
        None,
        None,
        bytes,
    ))
}

#[derive(Debug, Deserialize)]
pub(super) struct RecycleSettingsPayload {
    target: String,
}

async fn api_recycle_settings_put(
    State(state): State<AppState>,
    Json(payload): Json<RecycleSettingsPayload>,
) -> ApiResult {
    state.require_writes()?;
    let target = payload.target.trim().to_lowercase();
    if target != "system" && target != "app" {
        return Err(ApiError::bad_request(
            "invalid recycle target; expected 'system' or 'app'",
        ));
    }
    state
        .spawn_blocking_json(move |conn| {
            Ok(recycle_settings_json(set_recycle_target_setting(
                conn, &target,
            )?))
        })
        .await
}

pub(super) async fn api_video_frame(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResponse {
    let path = q.get("path").cloned().unwrap_or_default();
    let t = match q.get("t") {
        None => 0.1,
        Some(raw) => raw
            .trim()
            .parse::<f64>()
            .ok()
            .and_then(gallery_accel::media_serve::validate_video_frame_timestamp)
            .ok_or_else(|| {
                ApiError::bad_request("invalid t parameter; expected finite number in 0..=86400")
            })?,
    };
    state.ensure_sfw_path_allowed(&path).await?;
    let cache_control = if q.contains_key("v") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let bytes = video_frame_jpeg(&path, &state.roots, t).await?;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/jpeg")
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::CONTENT_LENGTH, bytes.len())
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
}

pub(super) async fn api_video_transcode(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    let path = q.get("path").cloned().unwrap_or_default();
    state.ensure_sfw_path_allowed(&path).await?;
    let roots = state.roots.clone();
    state
        .spawn_blocking_raw(move || {
            start_video_transcode(&path, &roots)
                .map(Json)
                .map_err(map_media_path_error)
        })
        .await
}

pub(super) async fn api_video_transcode_status(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    let path = q.get("path").cloned().unwrap_or_default();
    state.ensure_sfw_path_allowed(&path).await?;
    let roots = state.roots.clone();
    let status = state
        .spawn_blocking_raw(move || Ok(video_transcode_status(&path, &roots)))
        .await?;
    if status.get("status") == Some(&json!("error"))
        && matches!(
            status
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            "path not allowed" | "file not found or not allowed"
        )
    {
        return Err(ApiError::json(StatusCode::NOT_FOUND, status));
    }
    Ok(Json(status))
}

fn preview_cache_control(versioned: bool) -> &'static str {
    if versioned {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    }
}

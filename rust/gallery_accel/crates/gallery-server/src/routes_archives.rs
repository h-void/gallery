//! HTTP handlers for archive inspection, entry extraction, cold storage, and archive passwords.

use std::collections::{BTreeSet, HashSet};

use super::*;
use crate::route_kit::{
    bytes_response, db_get_p, db_post_pj, extract_archive_password, map_media_path_error, ApiError,
    ApiResponse, ApiResult, BUSY_SCAN_OP,
};
use gallery_accel::archive_ops::{
    self, ArchiveInspectResponse, ColdStorageCompressItemResult, ColdStorageCompressResponse,
    ExtractResponse,
};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/archives/inspect", post(api_archive_inspect))
        .route(
            "/api/archives/entry",
            get(api_archive_entry).post(api_archive_entry_post),
        )
        .route("/api/archives/extract", post(api_archive_extract))
        .route(
            "/api/sources/compress-cold-storage",
            post(api_sources_compress_cold_storage),
        )
        .route(
            "/api/artists/{artist_id}/archive-passwords",
            db_get_p(|c, artist_id: i64| -> ApiResult<Value> {
                let rows = archive_ops::list_artist_archive_passwords(c, artist_id)?;
                Ok(json!({"artist_id": artist_id, "passwords": rows}))
            })
            .merge(db_post_pj(
                |c, artist_id: i64, b: ArtistArchivePasswordBody| -> ApiResult<Value> {
                    let clean = b.password.trim();
                    if clean.is_empty() || clean.len() > 128 {
                        return Err(ApiError::bad_request("密码不能为空且长度不超过 128 字符"));
                    }
                    let saved =
                        archive_ops::upsert_artist_archive_password_manual(c, artist_id, clean)?;
                    let rows = archive_ops::list_artist_archive_passwords(c, artist_id)?;
                    Ok(json!({"ok": true, "artist_id": artist_id, "saved": saved, "passwords": rows}))
                },
            ))
            .delete(api_artist_archive_passwords_delete),
        )
}

fn resolve_archive_item_target(
    conn: &rusqlite::Connection,
    roots: &MediaRoots,
    item_id: Option<i64>,
    file_path: Option<String>,
    check_sfw: bool,
) -> ApiResult<(PathBuf, Option<i64>)> {
    let (path_str, artist_id) = if let Some(id) = item_id {
        let row: Option<(String, Option<i64>)> = conn
            .query_row(
                "SELECT file_path, artist_id FROM items WHERE id = ?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some(row) = row else {
            return Err(ApiError::not_found("item not found"));
        };
        if check_sfw && !gallery_accel::sfw_filter::check_item_allowed_in_sfw(conn, id)? {
            return Err(ApiError::sfw_hidden());
        }
        row
    } else {
        let p = file_path.unwrap_or_default();
        let aid = conn
            .query_row(
                "SELECT artist_id FROM items WHERE file_path = ?",
                [&p],
                |r| r.get::<_, Option<i64>>(0),
            )
            .ok()
            .flatten();
        (p, aid)
    };
    if check_sfw {
        gallery_accel::media_serve::check_media_path_sfw(conn, &path_str, roots)?;
    }
    let full_path = resolve_allowed_path(&path_str, roots).map_err(map_media_path_error)?;
    let resolved_artist_id =
        artist_id.or_else(|| archive_ops::lookup_artist_id_for_archive(conn, &full_path));
    Ok((full_path, resolved_artist_id))
}

#[derive(Debug, Deserialize)]
pub(super) struct ArchiveInspectRequest {
    item_id: Option<i64>,
    file_path: Option<String>,
    password: Option<String>,
}

pub(super) async fn api_archive_inspect(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<ArchiveInspectRequest>,
) -> ApiResult<Json<ArchiveInspectResponse>> {
    if payload.item_id.is_none() && payload.file_path.is_none() {
        return Err(ApiError::bad_request("item_id or file_path is required"));
    }
    let resolved_password = extract_archive_password(&headers, payload.password.as_deref());
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let can_write = state.allows_writes();
    let inspection = state
        .spawn_blocking_raw(move || {
            let (full_path, resolved_artist_id, candidates) = {
                let conn = pool.get()?;
                let (full_path, aid) = resolve_archive_item_target(
                    &conn,
                    &roots,
                    payload.item_id,
                    payload.file_path,
                    true,
                )?;
                let candidates =
                    archive_ops::collect_candidate_passwords(Some(&conn), aid, &full_path);
                (full_path, aid, candidates)
            };
            let res = archive_ops::inspect_archive_with_candidates(
                &full_path,
                resolved_password.as_deref(),
                &candidates,
            )
            .map_err(to_archive_http_error)?;
            if can_write {
                if let (Some(aid), Some(ref pwd)) = (resolved_artist_id, &res.matched_password) {
                    if let Ok(c) = pool.get() {
                        archive_ops::record_artist_archive_password(&c, aid, pwd);
                    }
                }
            }
            Ok(res)
        })
        .await?;
    Ok(Json(inspection))
}

#[derive(Debug, Deserialize)]
struct ArchiveEntryRequest {
    item_id: Option<i64>,
    file_path: Option<String>,
    entry: String,
    password: Option<String>,
    max: Option<u32>,
}

async fn serve_archive_entry_inner(
    state: AppState,
    headers: HeaderMap,
    req: ArchiveEntryRequest,
) -> ApiResponse {
    if req.item_id.is_none() && req.file_path.is_none() {
        return Err(ApiError::bad_request("item_id or file_path is required"));
    }
    let pwd = extract_archive_password(&headers, req.password.as_deref());
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let entry_name = req.entry;
    let entry_for_worker = entry_name.clone();
    let payload = state
        .spawn_blocking_raw(move || {
            let full_path = {
                let conn = pool.get()?;
                let (full_path, _) =
                    resolve_archive_item_target(&conn, &roots, req.item_id, req.file_path, true)?;
                let sfw = gallery_accel::sfw_filter::load_sfw_settings(&conn)?;
                if sfw.enabled
                    && gallery_accel::sfw_filter::text_matches_blocked_keywords(
                        &entry_for_worker,
                        &sfw,
                    )
                {
                    return Err(ApiError::sfw_hidden());
                }
                full_path
            };
            Ok(archive_ops::stream_archive_entry_with_max(
                &full_path,
                &entry_for_worker,
                pwd.as_deref(),
                req.max,
            )
            .map_err(to_archive_http_error)?)
        })
        .await?;

    let (content_type, attachment) = if payload.scaled_to_jpeg {
        ("image/jpeg".to_string(), None)
    } else {
        gallery_accel::media_serve::inline_media_headers(std::path::Path::new(&entry_name))
    };
    Ok(bytes_response(
        StatusCode::OK,
        &content_type,
        "private, max-age=3600",
        None,
        attachment.as_deref(),
        payload.bytes,
    ))
}

async fn api_archive_entry(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(req): Query<ArchiveEntryRequest>,
) -> ApiResponse {
    serve_archive_entry_inner(state, headers, req).await
}

async fn api_archive_entry_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ArchiveEntryRequest>,
) -> ApiResponse {
    serve_archive_entry_inner(state, headers, req).await
}

#[derive(Debug, Deserialize)]
pub(super) struct ArchiveExtractRequest {
    item_id: Option<i64>,
    file_path: Option<String>,
    password: Option<String>,
    target_mode: Option<String>,
    custom_folder_name: Option<String>,
    recycle_source: Option<bool>,
    #[serde(default)]
    skip_scan: Option<bool>,
}

pub(super) async fn api_archive_extract(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<ArchiveExtractRequest>,
) -> ApiResult<Json<ExtractResponse>> {
    state.require_writes()?;
    if payload.item_id.is_none() && payload.file_path.is_none() {
        return Err(ApiError::bad_request("item_id or file_path is required"));
    }
    let target_mode = payload
        .target_mode
        .unwrap_or_else(|| "current_folder".to_string());
    if !matches!(target_mode.as_str(), "current_folder" | "new_folder") {
        return Err(ApiError::bad_request(
            "invalid target_mode; expected 'current_folder' or 'new_folder'",
        ));
    }
    let pool_peek = Arc::clone(&state.pool);
    let roots_peek = state.roots.clone();
    let (peek_item_id, peek_file_path) = (payload.item_id, payload.file_path.clone());
    let scoped_artist_id = state
        .spawn_blocking_raw(move || {
            let conn = pool_peek.get()?;
            let aid = if let Some(id) = peek_item_id {
                conn.query_row("SELECT artist_id FROM items WHERE id = ?1", [id], |r| {
                    r.get::<_, Option<i64>>(0)
                })
                .optional()?
                .flatten()
            } else if let Some(fp) = peek_file_path {
                conn.query_row(
                    "SELECT artist_id FROM items WHERE file_path = ?1 LIMIT 1",
                    [&fp],
                    |r| r.get::<_, Option<i64>>(0),
                )
                .optional()?
                .flatten()
                .or_else(|| {
                    resolve_allowed_path(&fp, &roots_peek)
                        .ok()
                        .and_then(|p| archive_ops::lookup_artist_id_for_archive(&conn, &p))
                })
            } else {
                None
            };
            Ok(aid.filter(|&id| id > 0))
        })
        .await?;
    let guard = match scoped_artist_id {
        Some(aid) => state.require_artist_slot(aid, BUSY_SCAN_OP)?,
        None => state.require_scan_slot(BUSY_SCAN_OP)?,
    };
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let scan_control = Arc::clone(&state.scan);
    let pwd = extract_archive_password(&headers, payload.password.as_deref());
    let custom_name = payload.custom_folder_name;
    let recycle_source = payload.recycle_source.unwrap_or(false);
    let skip_scan = payload.skip_scan.unwrap_or(false);
    let (item_id, file_path) = (payload.item_id, payload.file_path);

    let res = state
        .spawn_blocking_raw(move || {
            let _guard = guard;
            let (full_path, resolved_artist_id, candidates) = {
                let conn = pool.get()?;
                let (full_path, aid) =
                    resolve_archive_item_target(&conn, &roots, item_id, file_path, false)?;
                let candidates = if pwd.as_deref().map(str::trim).is_none_or(str::is_empty) {
                    archive_ops::collect_candidate_passwords(Some(&conn), aid, &full_path)
                } else {
                    Vec::new()
                };
                (full_path, aid, candidates)
            };
            let mut prepared = archive_ops::extract_archive_prepared(
                &roots,
                &full_path,
                pwd.as_deref(),
                &candidates,
                &target_mode,
                custom_name.as_deref(),
            )
            .map_err(to_archive_http_error)?;

            let conn = pool.get()?;
            if let (Some(aid), Some(ref matched)) =
                (resolved_artist_id, &prepared.response.matched_password)
            {
                archive_ops::record_artist_archive_password(&conn, aid, matched);
            }
            if recycle_source {
                prepared.response.recycled_source =
                    archive_ops::recycle_archive_volumes(&conn, &roots, &prepared.all_volumes);
            }
            let res = prepared.response;
            let target_str = res.target_dir.replace('\\', "/");
            let scan_artist_id = resolved_artist_id.or_else(|| {
                conn.query_row(
                    "SELECT id FROM artists
                     WHERE COALESCE(missing, 0) = 0
                       AND (replace(path, '\\', '/') = ?1
                         OR substr(?1, 1, length(replace(path, '\\', '/')) + 1)
                            = replace(path, '\\', '/') || '/')
                     ORDER BY length(path) DESC LIMIT 1",
                    [&target_str],
                    |r| r.get(0),
                )
                .ok()
            });
            if let Some(aid) = scan_artist_id {
                if let Ok(artist_path) =
                    conn.query_row("SELECT path FROM artists WHERE id = ?", [aid], |r| {
                        r.get::<_, String>(0)
                    })
                {
                    if let Some(folder) = gallery_accel::folder_archive::source_folder_for_dir(
                        &artist_path,
                        &target_str,
                    ) {
                        let _ =
                            gallery_accel::folder_archive::invalidate_plans_after_item_date_change(
                                &conn,
                                aid,
                                &[folder],
                            );
                    }
                }
                if !skip_scan {
                    let _ = run_scan_claimed(&conn, &roots, &scan_control, Some(aid), None);
                }
            }
            Ok(res)
        })
        .await?;
    Ok(Json(res))
}

pub(super) fn to_archive_http_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    let msg = error.to_string();
    let reply = |status: StatusCode, text: &str| (status, Json(json!({"error": text})));
    // Detailed causes (volume paths, sizes) stay in the server log only.
    let logged = |status: StatusCode, text: &str| {
        log_error!("archive request failed: {error:#}");
        reply(status, text)
    };
    if msg.contains("密码错误") || msg.contains("Wrong password") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "解压密码错误", "wrong_password": true})),
        );
    }
    if matches!(
        msg.as_str(),
        "target directory is outside authorized media roots"
            | "source path is outside authorized media roots"
    ) {
        return reply(StatusCode::FORBIDDEN, &msg);
    }
    if matches!(
        msg.as_str(),
        "invalid entry path" | "invalid archive filename" | "archive has no parent directory"
    ) || msg.starts_with("请从第 1 卷开始解压:")
    {
        return reply(StatusCode::BAD_REQUEST, &msg);
    }
    if msg == "entry exceeds 50MB in-memory preview limit"
        || msg.starts_with("压缩包解压总大小超限")
        || msg.starts_with("压缩包包含不安全条目，已拒绝解压")
        || msg.starts_with("分卷压缩包缺失")
        || msg.starts_with("ZIP 分卷")
        || msg.starts_with("RAR 分卷")
        || msg.starts_with("7z 分卷包不完整")
    {
        return reply(StatusCode::UNPROCESSABLE_ENTITY, &msg);
    }
    for prefix in ["分卷压缩包不完整或缺失分卷", "分卷文件为空 (0 字节)"] {
        if msg.starts_with(prefix) {
            return logged(StatusCode::UNPROCESSABLE_ENTITY, prefix);
        }
    }
    if msg.starts_with("中间分卷 #")
        || msg.starts_with("末尾分卷大小异常")
        || msg.starts_with("首分卷大小异常")
    {
        let safe = msg.split_once(": ").map_or(msg.as_str(), |(head, _)| head);
        return logged(StatusCode::UNPROCESSABLE_ENTITY, safe);
    }
    if msg.contains("concurrency slot busy") {
        return logged(
            StatusCode::SERVICE_UNAVAILABLE,
            "archive processor is busy, please retry",
        );
    }
    if msg.contains("image is too large") {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            "image is too large for preview",
        );
    }
    if msg.contains("timed out after") {
        return logged(StatusCode::GATEWAY_TIMEOUT, "archive operation timed out");
    }
    if matches!(
        msg.as_str(),
        "item not found"
            | "archive not found"
            | "entry not found"
            | "file not found or not allowed"
    ) {
        return reply(StatusCode::NOT_FOUND, &msg);
    }
    ApiError::internal(error).into_tuple()
}

fn sanitize_cold_storage_item_error(error: &anyhow::Error) -> &'static str {
    let msg = error.to_string();
    if msg == "source path is outside authorized media roots" {
        "路径不在受信任扫描目录内"
    } else if msg.starts_with("源文件不存在") {
        "源文件不存在"
    } else if msg == "仅支持压缩未归档的 .psd / .psb / .clip 源文件" {
        "仅支持压缩未归档的 .psd / .psb / .clip 源文件"
    } else if msg.starts_with("7-Zip concurrency slot busy") {
        "压缩任务繁忙，请稍后重试"
    } else if msg.contains("timed out after") {
        "压缩超时"
    } else {
        "压缩失败"
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct ArtistArchivePasswordBody {
    password: String,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ArtistArchivePasswordDeleteQuery {
    #[serde(default)]
    password: Option<String>,
}

pub(super) async fn api_artist_archive_passwords_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(artist_id): Path<i64>,
    Query(query): Query<ArtistArchivePasswordDeleteQuery>,
    body: Option<Json<ArtistArchivePasswordBody>>,
) -> ApiResult {
    state.require_writes()?;
    let body_or_query = body
        .map(|b| b.0.password)
        .filter(|p| !p.trim().is_empty())
        .or(query.password);
    let clean = extract_archive_password(&headers, body_or_query.as_deref())
        .unwrap_or_default()
        .trim()
        .to_string();
    if clean.is_empty() {
        return Err(ApiError::bad_request("password is required"));
    }
    state
        .spawn_blocking_json(move |conn| {
            let deleted = archive_ops::delete_artist_archive_password(conn, artist_id, &clean)?;
            let rows = archive_ops::list_artist_archive_passwords(conn, artist_id)?;
            Ok(json!({"ok": true, "artist_id": artist_id, "deleted": deleted, "passwords": rows}))
        })
        .await
}

#[derive(Debug, Deserialize)]
pub(super) struct SourcesCompressColdStorageRequest {
    #[serde(default)]
    item_ids: Vec<i64>,
    #[serde(default)]
    artist_id: Option<i64>,
}

pub(super) async fn api_sources_compress_cold_storage(
    State(state): State<AppState>,
    Json(payload): Json<SourcesCompressColdStorageRequest>,
) -> ApiResult<Json<ColdStorageCompressResponse>> {
    state.require_writes()?;
    if payload.item_ids.is_empty() && payload.artist_id.is_none() {
        return Err(ApiError::bad_request("item_ids or artist_id is required"));
    }
    if payload.item_ids.len() > 200 {
        return Err(ApiError::bad_request("单次最多压缩 200 个源文件"));
    }
    let scoped_artist_id = if payload.item_ids.is_empty() {
        payload.artist_id.filter(|&id| id > 0)
    } else {
        let ids_peek = payload.item_ids.clone();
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
                Ok(single)
            })
            .await?
    };
    let guard = match scoped_artist_id {
        Some(aid) => state.require_artist_slot(aid, BUSY_SCAN_OP)?,
        None => state.require_scan_slot(BUSY_SCAN_OP)?,
    };
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let scan_control = Arc::clone(&state.scan);

    let res = state
        .spawn_blocking_raw(move || {
            let _guard = guard;
            let targets: Vec<(i64, String, Option<i64>)> = {
                let conn = pool.get()?;
                let mut targets = Vec::new();
                if !payload.item_ids.is_empty() {
                    let mut seen = HashSet::new();
                    for id in payload.item_ids {
                        if seen.insert(id) {
                            if let Some(row) = conn
                                .query_row(
                                    "SELECT id, file_path, artist_id FROM items
                                     WHERE id = ?1 AND COALESCE(missing, 0) = 0",
                                    [id],
                                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                                )
                                .optional()?
                            {
                                targets.push(row);
                            }
                        }
                    }
                } else if let Some(aid) = payload.artist_id {
                    let mut stmt = conn.prepare(
                        "SELECT id, file_path, artist_id FROM items
                         WHERE artist_id = ?1 AND media_type = 'source'
                           AND COALESCE(missing, 0) = 0
                         ORDER BY id ASC LIMIT 200",
                    )?;
                    for row in stmt.query_map([aid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))? {
                        targets.push(row?);
                    }
                }
                targets
            };

            let (mut results, mut errors, mut saved_bytes) = (Vec::new(), Vec::new(), 0i64);
            let mut touched_artists = BTreeSet::new();
            for (item_id, raw_path, artist_id) in targets {
                let Ok(full_path) = resolve_allowed_path(&raw_path, &roots) else {
                    errors.push(format!("item #{item_id}: 路径不在受信任扫描目录内"));
                    continue;
                };
                if !archive_ops::is_compressible_raw_source_file(&full_path) {
                    continue;
                }
                match archive_ops::compress_source_file_to_7z(&roots, &full_path) {
                    Ok(packed) => {
                        let recycled_source = pool.get().is_ok_and(|c| {
                            archive_ops::recycle_compressed_source_file(&c, &roots, &full_path)
                        });
                        saved_bytes = saved_bytes.saturating_add(packed.saved_bytes);
                        if let Some(aid) = artist_id {
                            touched_artists.insert(aid);
                        }
                        results.push(ColdStorageCompressItemResult {
                            item_id: Some(item_id),
                            source_name: packed.source_name,
                            archive_name: packed.archive_name,
                            original_size: packed.original_size,
                            compressed_size: packed.compressed_size,
                            saved_bytes: packed.saved_bytes,
                            recycled_source,
                        });
                    }
                    Err(err) => {
                        log_error!("cold storage compression failed for item #{item_id}: {err:#}");
                        errors.push(format!(
                            "item #{item_id}: {}",
                            sanitize_cold_storage_item_error(&err)
                        ));
                    }
                }
            }
            if !touched_artists.is_empty() {
                let conn = pool.get()?;
                for aid in touched_artists {
                    let _ = run_scan_claimed(&conn, &roots, &scan_control, Some(aid), None);
                }
            }
            Ok(ColdStorageCompressResponse {
                ok: errors.is_empty() || !results.is_empty(),
                compressed_count: results.len(),
                failed_count: errors.len(),
                saved_bytes,
                results,
                errors,
            })
        })
        .await?;
    Ok(Json(res))
}

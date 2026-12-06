//! HTTP handlers for archive inspection, entry extraction, cold storage, and archive passwords.

use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct ArchiveInspectRequest {
    item_id: Option<i64>,
    file_path: Option<String>,
    password: Option<String>,
}
pub(super) async fn api_archive_inspect(
    State(state): State<AppState>,
    Json(payload): Json<ArchiveInspectRequest>,
) -> Result<Json<gallery_accel::archive_ops::ArchiveInspectResponse>, (StatusCode, Json<Value>)> {
    if payload.item_id.is_none() && payload.file_path.is_none() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "item_id or file_path is required"})),
        ));
    }

    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let can_write = state.capabilities.allows_writes();
    let inspection = tokio::task::spawn_blocking(
        move || -> Result<gallery_accel::archive_ops::ArchiveInspectResponse, (StatusCode, Json<Value>)> {
            let conn = pool.get().map_err(to_http_error)?;
            let (path_str, artist_id) = if let Some(id) = payload.item_id {
                match conn.query_row(
                    "SELECT file_path, artist_id FROM items WHERE id = ?",
                    [id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?)),
                ) {
                    Ok(row) => row,
                    Err(rusqlite::Error::QueryReturnedNoRows) => {
                        return Err((
                            StatusCode::NOT_FOUND,
                            Json(json!({"error": "item not found"})),
                        ));
                    }
                    Err(err) => return Err(to_http_error(err.into())),
                }
            } else {
                let p = payload.file_path.unwrap_or_default();
                let aid = conn
                    .query_row(
                        "SELECT artist_id FROM items WHERE file_path = ?",
                        [&p],
                        |row| row.get::<_, Option<i64>>(0),
                    )
                    .ok()
                    .flatten();
                (p, aid)
            };

            let full_path = gallery_accel::media_serve::resolve_allowed_path(&path_str, &roots)
                .map_err(to_media_path_http_error)?;
            let resolved_artist_id = artist_id.or_else(|| {
                gallery_accel::archive_ops::lookup_artist_id_for_archive(&conn, &full_path)
            });
            let candidates = gallery_accel::archive_ops::collect_candidate_passwords(
                Some(&conn),
                resolved_artist_id,
                &full_path,
            );
            drop(conn);

            let res = gallery_accel::archive_ops::inspect_archive_with_candidates(
                &full_path,
                payload.password.as_deref(),
                &candidates,
            )
            .map_err(to_archive_http_error)?;
            if can_write {
                if let (Some(aid), Some(ref pwd)) = (resolved_artist_id, &res.matched_password) {
                    if let Ok(c) = pool.get() {
                        gallery_accel::archive_ops::record_artist_archive_password(&c, aid, pwd);
                    }
                }
            }
            Ok(res)
        },
    )
    .await
    .map_err(blocking_http_error)??;

    Ok(Json(inspection))
}
#[derive(Debug, Deserialize)]
pub(super) struct ArchiveEntryQuery {
    item_id: Option<i64>,
    file_path: Option<String>,
    entry: String,
    password: Option<String>,
}
pub(super) async fn api_archive_entry(
    State(state): State<AppState>,
    Query(query): Query<ArchiveEntryQuery>,
) -> Result<Response, (StatusCode, Json<Value>)> {
    if query.item_id.is_none() && query.file_path.is_none() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "item_id or file_path is required"})),
        ));
    }

    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let item_id = query.item_id;
    let file_path = query.file_path;
    let entry_name = query.entry.clone();
    let pwd = query.password.clone();
    let bytes =
        tokio::task::spawn_blocking(move || -> Result<Vec<u8>, (StatusCode, Json<Value>)> {
            let conn = pool.get().map_err(to_http_error)?;
            let path_str = if let Some(id) = item_id {
                match conn.query_row("SELECT file_path FROM items WHERE id = ?", [id], |row| {
                    row.get::<_, String>(0)
                }) {
                    Ok(path) => path,
                    Err(rusqlite::Error::QueryReturnedNoRows) => {
                        return Err((
                            StatusCode::NOT_FOUND,
                            Json(json!({"error": "item not found"})),
                        ));
                    }
                    Err(err) => return Err(to_http_error(err.into())),
                }
            } else {
                file_path.unwrap_or_default()
            };
            drop(conn);

            let full_path = gallery_accel::media_serve::resolve_allowed_path(&path_str, &roots)
                .map_err(to_media_path_http_error)?;
            gallery_accel::archive_ops::stream_archive_entry(
                &full_path,
                &entry_name,
                pwd.as_deref(),
            )
            .map_err(to_archive_http_error)
        })
        .await
        .map_err(blocking_http_error)??;

    // Same inline policy as /api/file: an archive downloaded from the net is
    // untrusted input, so an .html/.svg member must not render on this origin.
    // Only media types that the browser cannot execute as script stay inline;
    // everything else is an attachment.
    let entry_path = std::path::Path::new(&query.entry);
    let (content_type, attachment) = gallery_accel::media_serve::inline_media_headers(entry_path);
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "private, max-age=3600");
    if let Some(name) = attachment {
        builder = builder.header(
            header::CONTENT_DISPOSITION,
            gallery_accel::media_serve::attachment_disposition(&name),
        );
    }
    Ok(builder
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
}
#[derive(Debug, Deserialize)]
pub(super) struct ArchiveExtractRequest {
    item_id: Option<i64>,
    file_path: Option<String>,
    password: Option<String>,
    target_mode: Option<String>, // "current_folder" or "new_folder"
    custom_folder_name: Option<String>,
    recycle_source: Option<bool>,
    #[serde(default)]
    skip_scan: Option<bool>,
}
pub(super) async fn api_archive_extract(
    State(state): State<AppState>,
    Json(payload): Json<ArchiveExtractRequest>,
) -> Result<Json<gallery_accel::archive_ops::ExtractResponse>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    // Extract writes into the media tree (staging, unpack, moves, optional
    // source recycle), so it takes the same exclusive file-operation slot as
    // every other filesystem-mutating route: without it an extract could run
    // while a folder rename or artist move relocates the very directory it is
    // unpacking into.
    let Some(guard) = state.scan.try_claim() else {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "a scan or file operation is already running"})),
        ));
    };
    if payload.item_id.is_none() && payload.file_path.is_none() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "item_id or file_path is required"})),
        ));
    }

    let pool = Arc::clone(&state.pool);
    let roots_clone = state.roots.clone();
    let scan_control = Arc::clone(&state.scan);
    let target_mode = payload
        .target_mode
        .unwrap_or_else(|| "current_folder".to_string());
    if !matches!(target_mode.as_str(), "current_folder" | "new_folder") {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(
                json!({"error": "invalid target_mode; expected 'current_folder' or 'new_folder'"}),
            ),
        ));
    }
    let custom_name = payload.custom_folder_name;
    let recycle_source = payload.recycle_source.unwrap_or(false);
    let skip_scan = payload.skip_scan.unwrap_or(false);
    let pwd = payload.password;
    let item_id = payload.item_id;
    let file_path = payload.file_path;

    let res = tokio::task::spawn_blocking(
        move || -> Result<gallery_accel::archive_ops::ExtractResponse, (StatusCode, Json<Value>)> {
            let _guard = guard;
            let (full_path, resolved_artist_id, candidates) = {
                let conn = pool.get().map_err(to_http_error)?;
                let (path_str, artist_id) = if let Some(id) = item_id {
                    match conn.query_row(
                        "SELECT file_path, artist_id FROM items WHERE id = ?",
                        [id],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?)),
                    ) {
                        Ok(row) => row,
                        Err(rusqlite::Error::QueryReturnedNoRows) => {
                            return Err((
                                StatusCode::NOT_FOUND,
                                Json(json!({"error": "item not found"})),
                            ));
                        }
                        Err(err) => return Err(to_http_error(err.into())),
                    }
                } else {
                    let p = file_path.unwrap_or_default();
                    let aid = conn
                        .query_row(
                            "SELECT artist_id FROM items WHERE file_path = ?",
                            [&p],
                            |row| row.get::<_, Option<i64>>(0),
                        )
                        .ok()
                        .flatten();
                    (p, aid)
                };

                let full_path =
                    gallery_accel::media_serve::resolve_allowed_path(&path_str, &roots_clone)
                        .map_err(to_media_path_http_error)?;
                let resolved_artist_id = artist_id.or_else(|| {
                    gallery_accel::archive_ops::lookup_artist_id_for_archive(&conn, &full_path)
                });
                let candidates = if pwd.as_deref().map(str::trim).is_none_or(str::is_empty) {
                    gallery_accel::archive_ops::collect_candidate_passwords(
                        Some(&conn),
                        resolved_artist_id,
                        &full_path,
                    )
                } else {
                    Vec::new()
                };
                (full_path, resolved_artist_id, candidates)
            };

            let mut prepared = gallery_accel::archive_ops::extract_archive_prepared(
                &roots_clone,
                &full_path,
                pwd.as_deref(),
                &candidates,
                &target_mode,
                custom_name.as_deref(),
            )
            .map_err(to_archive_http_error)?;

            let conn = pool.get().map_err(to_http_error)?;
            if let (Some(aid), Some(ref matched)) =
                (resolved_artist_id, &prepared.response.matched_password)
            {
                gallery_accel::archive_ops::record_artist_archive_password(&conn, aid, matched);
            }
            if recycle_source {
                prepared.response.recycled_source =
                    gallery_accel::archive_ops::recycle_archive_volumes(
                        &conn,
                        &roots_clone,
                        &prepared.all_volumes,
                    );
            }
            let res = prepared.response;
            // Run the scoped artist scan synchronously under the already-claimed
            // operation slot (`_guard`) unless the caller is in the middle of a
            // multi-archive batch (`skip_scan = true`): that way extracted files
            // are indexed before the response returns AND a detached scan never
            // re-claims `state.scan` behind the caller's back (which caused 409
            // conflicts on subsequent archives in a batch).
            let target_str = res.target_dir.replace('\\', "/");
            let scan_artist_id = resolved_artist_id.or_else(|| {
                // Byte-exact prefix match, never LIKE: SQLite's LIKE is ASCII
                // case-insensitive and treats `_`/`%` in a legal artist path as
                // wildcards, and `path || '%'` has no '/' boundary, so an artist
                // `Art` also matched a target under `Artist2`. Both sides are
                // slash-normalized because `artists.path` keeps the platform
                // separator while the extract target is always normalized.
                conn.query_row(
                    "SELECT id FROM artists
                 WHERE COALESCE(missing, 0) = 0
                   AND (
                     replace(path, '\\', '/') = ?1
                     OR substr(?1, 1, length(replace(path, '\\', '/')) + 1)
                        = replace(path, '\\', '/') || '/'
                   )
                 ORDER BY length(path) DESC
                 LIMIT 1",
                    [&target_str],
                    |r| r.get(0),
                )
                .ok()
            });
            if let Some(aid) = scan_artist_id {
                // Demote stale folder rename plans whose source folder is the
                // extract target directory. `source_folder_for_item` derives the
                // *parent* of an item file, so handing it the target directory
                // demoted nothing for a top-level folder (relative depth 1 returns
                // "") and demoted the parent for a nested one;
                // `source_folder_for_dir` keys the directory on itself instead.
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
                    let _ = gallery_accel::scan::run_scan_claimed(
                        &conn,
                        &roots_clone,
                        &scan_control,
                        Some(aid),
                        None,
                    );
                }
            }
            Ok(res)
        },
    )
    .await
    .map_err(blocking_http_error)??;

    Ok(Json(res))
}
pub(super) fn to_archive_http_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    let msg = error.to_string();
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
        return (StatusCode::FORBIDDEN, Json(json!({"error": msg})));
    }
    if matches!(
        msg.as_str(),
        "invalid entry path" | "invalid archive filename" | "archive has no parent directory"
    ) || msg.starts_with("请从第 1 卷开始解压:")
    {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": msg})));
    }
    if msg == "entry exceeds 50MB in-memory preview limit"
        || msg.starts_with("压缩包解压总大小超限")
        || msg.starts_with("压缩包包含不安全条目，已拒绝解压")
        || msg.starts_with("分卷压缩包缺失")
        || msg.starts_with("ZIP 分卷")
        || msg.starts_with("RAR 分卷")
        || msg.starts_with("7z 分卷包不完整")
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": msg})),
        );
    }
    if msg.starts_with("分卷压缩包不完整或缺失分卷") {
        log_error!("archive request failed: {error:#}");
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "分卷压缩包不完整或缺失分卷"})),
        );
    }
    if msg.starts_with("分卷文件为空 (0 字节)") {
        log_error!("archive request failed: {error:#}");
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "分卷文件为空 (0 字节)"})),
        );
    }
    if msg.starts_with("中间分卷 #")
        || msg.starts_with("末尾分卷大小异常")
        || msg.starts_with("首分卷大小异常")
    {
        log_error!("archive request failed: {error:#}");
        let safe = msg.split_once(": ").map_or(msg.as_str(), |(head, _)| head);
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": safe})),
        );
    }
    if msg.starts_with("7-Zip concurrency slot busy") {
        log_error!("archive request failed: {error:#}");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "archive processor is busy, please retry"})),
        );
    }
    if msg.contains("timed out after") {
        log_error!("archive request failed: {error:#}");
        return (
            StatusCode::GATEWAY_TIMEOUT,
            Json(json!({"error": "archive operation timed out"})),
        );
    }
    if matches!(
        msg.as_str(),
        "item not found"
            | "archive not found"
            | "entry not found"
            | "file not found or not allowed"
    ) {
        return (StatusCode::NOT_FOUND, Json(json!({"error": msg})));
    }
    to_http_error(error)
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
pub(super) async fn api_artist_archive_passwords_list(
    State(state): State<AppState>,
    Path(artist_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = state.pool.clone();
    let rows = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let conn = pool.get()?;
        gallery_accel::archive_ops::list_artist_archive_passwords(&conn, artist_id)
    })
    .await
    .map_err(blocking_http_error)?
    .map_err(to_http_error)?;
    Ok(Json(json!({
        "artist_id": artist_id,
        "passwords": rows,
    })))
}
pub(super) async fn api_artist_archive_passwords_upsert(
    State(state): State<AppState>,
    Path(artist_id): Path<i64>,
    Json(body): Json<ArtistArchivePasswordBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let clean = body.password.trim().to_string();
    if clean.is_empty() || clean.len() > 128 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "密码不能为空且长度不超过 128 字符"})),
        ));
    }
    let pool = state.pool.clone();
    let (saved, rows) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let conn = pool.get()?;
        let saved = gallery_accel::archive_ops::upsert_artist_archive_password_manual(
            &conn, artist_id, &clean,
        )?;
        let rows = gallery_accel::archive_ops::list_artist_archive_passwords(&conn, artist_id)?;
        Ok((saved, rows))
    })
    .await
    .map_err(blocking_http_error)?
    .map_err(to_http_error)?;
    Ok(Json(json!({
        "ok": true,
        "artist_id": artist_id,
        "saved": saved,
        "passwords": rows,
    })))
}
pub(super) async fn api_artist_archive_passwords_delete(
    State(state): State<AppState>,
    Path(artist_id): Path<i64>,
    Query(query): Query<ArtistArchivePasswordDeleteQuery>,
    body: Option<Json<ArtistArchivePasswordBody>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let target = query
        .password
        .or_else(|| body.map(|b| b.0.password))
        .unwrap_or_default();
    let clean = target.trim().to_string();
    if clean.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "password is required"})),
        ));
    }
    let pool = state.pool.clone();
    let (deleted, rows) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let conn = pool.get()?;
        let deleted =
            gallery_accel::archive_ops::delete_artist_archive_password(&conn, artist_id, &clean)?;
        let rows = gallery_accel::archive_ops::list_artist_archive_passwords(&conn, artist_id)?;
        Ok((deleted, rows))
    })
    .await
    .map_err(blocking_http_error)?
    .map_err(to_http_error)?;
    Ok(Json(json!({
        "ok": true,
        "artist_id": artist_id,
        "deleted": deleted,
        "passwords": rows,
    })))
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
) -> Result<Json<gallery_accel::archive_ops::ColdStorageCompressResponse>, (StatusCode, Json<Value>)>
{
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    if payload.item_ids.is_empty() && payload.artist_id.is_none() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "item_ids or artist_id is required"})),
        ));
    }
    if payload.item_ids.len() > 200 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "单次最多压缩 200 个源文件"})),
        ));
    }
    let Some(guard) = state.scan.try_claim() else {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "a scan or file operation is already running"})),
        ));
    };

    let pool = state.pool.clone();
    let roots = state.roots.clone();
    let scan_control = state.scan.clone();
    let res = tokio::task::spawn_blocking(
        move || -> anyhow::Result<gallery_accel::archive_ops::ColdStorageCompressResponse> {
            let _guard = guard;
            let targets: Vec<(i64, String, Option<i64>)> = {
                let conn = pool.get()?;
                let mut targets = Vec::new();
                if !payload.item_ids.is_empty() {
                    let mut seen = std::collections::HashSet::new();
                    for id in payload.item_ids {
                        if !seen.insert(id) {
                            continue;
                        }
                        if let Some(row) = conn
                            .query_row(
                                "SELECT id, file_path, artist_id
                                 FROM items
                                 WHERE id = ?1 AND COALESCE(missing, 0) = 0",
                                [id],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                            )
                            .optional()?
                        {
                            targets.push(row);
                        }
                    }
                } else if let Some(aid) = payload.artist_id {
                    let mut stmt = conn.prepare(
                        "SELECT id, file_path, artist_id
                         FROM items
                         WHERE artist_id = ?1
                           AND media_type = 'source'
                           AND COALESCE(missing, 0) = 0
                         ORDER BY id ASC
                         LIMIT 200",
                    )?;
                    let rows = stmt.query_map([aid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
                    for row in rows {
                        targets.push(row?);
                    }
                }
                targets
            };

            let mut results = Vec::new();
            let mut errors = Vec::new();
            let mut saved_bytes: i64 = 0;
            let mut touched_artists = std::collections::BTreeSet::new();

            for (item_id, raw_path, artist_id) in targets {
                let Ok(full_path) =
                    gallery_accel::media_serve::resolve_allowed_path(&raw_path, &roots)
                else {
                    errors.push(format!("item #{item_id}: 路径不在受信任扫描目录内"));
                    continue;
                };
                if !gallery_accel::archive_ops::is_compressible_raw_source_file(&full_path) {
                    continue;
                }
                match gallery_accel::archive_ops::compress_source_file_to_7z(&roots, &full_path) {
                    Ok(packed) => {
                        let recycled_source = match pool.get() {
                            Ok(conn) => gallery_accel::archive_ops::recycle_compressed_source_file(
                                &conn, &roots, &full_path,
                            ),
                            Err(_) => false,
                        };
                        saved_bytes = saved_bytes.saturating_add(packed.saved_bytes);
                        if let Some(aid) = artist_id {
                            touched_artists.insert(aid);
                        }
                        results.push(gallery_accel::archive_ops::ColdStorageCompressItemResult {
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
                    let _ = gallery_accel::scan::run_scan_claimed(
                        &conn,
                        &roots,
                        &scan_control,
                        Some(aid),
                        None,
                    );
                }
            }

            Ok(gallery_accel::archive_ops::ColdStorageCompressResponse {
                ok: errors.is_empty() || !results.is_empty(),
                compressed_count: results.len(),
                failed_count: errors.len(),
                saved_bytes,
                results,
                errors,
            })
        },
    )
    .await
    .map_err(blocking_http_error)?
    .map_err(to_http_error)?;

    Ok(Json(res))
}

//! Read-only Axum HTTP router for OPDS 1.2/2.0 catalogs, unified comic/folder
//! Reader manifests and page streaming (including OPDS-PSE 1.1), and Pixiv
//! Ugoira detection & single-frame playback.

use std::path::Path;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, MethodRouter};
use axum::Router;
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::json;

use crate::route_kit::{
    bytes_response, extract_archive_password, if_none_match_str_matches, load_active_item_sfw,
    map_media_path_error, not_modified_response, ok_json, to_json, ApiError, ApiResponse,
    ApiResult,
};
use crate::routes::AppState;
use gallery_accel::archive_ops::stream_archive_entry_with_max;
use gallery_accel::media_roots::MediaRoots;
use gallery_accel::media_serve::{
    attachment_disposition, check_media_path_sfw, inline_media_headers, preview_jpeg_allowed,
    resolve_allowed_path, serve_file_response,
};
use gallery_accel::opds::{
    build_archive_reader_manifest, build_artist_feed, build_artists_feed, build_favorites_feed,
    build_folder_reader_manifest, build_recent_feed, build_root_feed, build_search_feed,
    is_reader_archive_filename, list_folder_reader_images, opds_media_mime, render_opensearch_xml,
    resolve_archive_pages, OpdsError, OpdsFeed, OpdsFormat, OpdsPagination,
    OPENSEARCH_XML_CONTENT_TYPE,
};
use gallery_accel::route_params::{
    deserialize_opt_bool_permissive, deserialize_opt_u32_lenient, deserialize_opt_usize_lenient,
};
use gallery_accel::sfw_filter::{load_sfw_settings, text_matches_blocked_keywords};
use gallery_accel::ugoira::{inspect_ugoira, read_ugoira_frame, ugoira_frame_etag};

/// Exported strictly read-only sub-router for OPDS 1.2/2.0, comic/folder Reader,
/// and Ugoira endpoints. Safe to run in `read_only` mode (zero writes).
pub fn opds_reader_routes() -> Router<AppState> {
    Router::new()
        .route("/api/reader/manifest", get(api_reader_manifest))
        .route(
            "/api/reader/page/{item_id}/{page_index}",
            get(api_reader_page),
        )
        .route(
            "/api/reader/folder-page/{artist_id}/{page_index}",
            get(api_reader_folder_page),
        )
        .route("/api/items/{item_id}/ugoira", get(api_item_ugoira))
        .route(
            "/api/items/{item_id}/ugoira/frame/{index}",
            get(api_item_ugoira_frame),
        )
        .route(
            "/opds",
            get(|h: HeaderMap, Query(q): Query<OpdsQuery>| async move {
                build_feed_response(
                    build_root_feed(),
                    resolve_opds_format(q.format.as_deref(), &h),
                )
            }),
        )
        .route(
            "/opds/v2",
            get(|| async { build_feed_response(build_root_feed(), OpdsFormat::V2Json) }),
        )
        .route(
            "/opds/v2/search",
            opds_feed(Some(OpdsFormat::V2Json), |c, r, q, pag| {
                build_search_feed(c, r, q.q.as_deref().unwrap_or(""), pag)
            }),
        )
        .route(
            "/opds/opensearch.xml",
            get(|| async {
                bytes_response(
                    StatusCode::OK,
                    OPENSEARCH_XML_CONTENT_TYPE,
                    "public, max-age=3600",
                    None,
                    None,
                    render_opensearch_xml().into_bytes(),
                )
            }),
        )
        .route(
            "/opds/artists",
            opds_feed(None, |c, _, _, pag| build_artists_feed(c, pag)),
        )
        .route(
            "/opds/artist/{artist_id}",
            opds_feed_p(|c, r, id: i64, q, pag| {
                build_artist_feed(c, r, id, q.folder.as_deref(), pag)
            }),
        )
        .route(
            "/opds/recent",
            opds_feed(None, |c, r, q, pag| {
                let archives_only = q
                    .media_filter
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("archive"));
                build_recent_feed(c, r, pag, archives_only)
            }),
        )
        .route(
            "/opds/archives",
            opds_feed(None, |c, r, _, pag| build_recent_feed(c, r, pag, true)),
        )
        .route(
            "/opds/favorites",
            opds_feed(None, |c, r, _, pag| build_favorites_feed(c, r, pag)),
        )
        .route(
            "/opds/search",
            opds_feed(None, |c, r, q, pag| {
                build_search_feed(c, r, q.q.as_deref().unwrap_or(""), pag)
            }),
        )
        .route("/opds/download/{item_id}", get(opds_download))
}

fn opds_feed<F>(fixed: Option<OpdsFormat>, f: F) -> MethodRouter<AppState>
where
    F: Fn(&Connection, &MediaRoots, OpdsQuery, OpdsPagination) -> Result<OpdsFeed, OpdsError>
        + Clone
        + Send
        + Sync
        + 'static,
{
    get(
        move |State(state): State<AppState>, h: HeaderMap, Query(q): Query<OpdsQuery>| {
            let f = f.clone();
            async move {
                let fmt = fixed.unwrap_or_else(|| resolve_opds_format(q.format.as_deref(), &h));
                let pag = OpdsPagination::new(q.page, q.size);
                serve_opds_feed(state, fmt, move |c, r| f(c, r, q, pag)).await
            }
        },
    )
}

fn opds_feed_p<P, F>(f: F) -> MethodRouter<AppState>
where
    P: serde::de::DeserializeOwned + Send + 'static,
    F: Fn(&Connection, &MediaRoots, P, OpdsQuery, OpdsPagination) -> Result<OpdsFeed, OpdsError>
        + Clone
        + Send
        + Sync
        + 'static,
{
    get(
        move |State(state): State<AppState>,
              AxumPath(p): AxumPath<P>,
              h: HeaderMap,
              Query(q): Query<OpdsQuery>| {
            let f = f.clone();
            async move {
                let fmt = resolve_opds_format(q.format.as_deref(), &h);
                let pag = OpdsPagination::new(q.page, q.size);
                serve_opds_feed(state, fmt, move |c, r| f(c, r, p, q, pag)).await
            }
        },
    )
}

fn to_archive_stream_err(error: anyhow::Error) -> ApiError {
    let msg = error.to_string();
    if msg.contains("密码错误") || msg.contains("Wrong password") {
        return ApiError::json(
            StatusCode::BAD_REQUEST,
            json!({"error": "解压密码错误", "wrong_password": true}),
        );
    }
    match msg.as_str() {
        "entry not found" => ApiError::not_found("page entry not found"),
        "entry exceeds 50MB in-memory preview limit" => ApiError::unprocessable(msg),
        "invalid entry path" => ApiError::bad_request(msg),
        _ => ApiError::from(error),
    }
}

fn resolve_opds_format(query_format: Option<&str>, headers: &HeaderMap) -> OpdsFormat {
    if let Some(fmt) = query_format.map(str::trim) {
        if fmt.eq_ignore_ascii_case("v2") || fmt.eq_ignore_ascii_case("json") {
            return OpdsFormat::V2Json;
        }
        if fmt.eq_ignore_ascii_case("xml") || fmt.eq_ignore_ascii_case("v1") {
            return OpdsFormat::Xml;
        }
    }
    if let Some(accept) = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()) {
        let lower = accept.to_ascii_lowercase();
        if lower.contains("application/opds+json") && !lower.contains("application/atom+xml") {
            return OpdsFormat::V2Json;
        }
    }
    OpdsFormat::Xml
}

fn build_feed_response(feed: OpdsFeed, format: OpdsFormat) -> Response {
    let (content_type, body) = feed.render(format);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "private, no-cache")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn serve_opds_feed<F>(state: AppState, format: OpdsFormat, build: F) -> ApiResponse
where
    F: FnOnce(&Connection, &MediaRoots) -> Result<OpdsFeed, OpdsError> + Send + 'static,
{
    let feed = state
        .spawn_blocking_read_roots(move |conn, roots| Ok(build(conn, roots)?))
        .await?;
    Ok(build_feed_response(feed, format))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ReaderManifestQuery {
    item_id: Option<i64>,
    artist_id: Option<i64>,
    folder: Option<String>,
    password: Option<String>,
}

fn is_archive_item(item: &crate::route_kit::ActiveMediaItem) -> bool {
    item.is_archive || item.media_type == "archive" || is_reader_archive_filename(&item.file_name)
}

fn stream_image_page(
    file_path: String,
    roots: &MediaRoots,
    effective_max: Option<u32>,
) -> ApiResult<PageStreamOutcome> {
    if let Some(max_edge) = effective_max {
        Ok(PageStreamOutcome::Bytes {
            bytes: preview_jpeg_allowed(&file_path, roots, Some(max_edge))?,
            content_type: "image/jpeg".to_string(),
            attachment: None,
            etag: None,
        })
    } else {
        Ok(PageStreamOutcome::ServeImageFile(file_path))
    }
}

async fn api_reader_manifest(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ReaderManifestQuery>,
) -> ApiResult {
    match (query.item_id, query.artist_id) {
        (Some(_), Some(_)) => Err(ApiError::bad_request(
            "item_id and artist_id are mutually exclusive",
        )),
        (None, None) => Err(ApiError::bad_request("item_id or artist_id is required")),
        (Some(item_id), None) => {
            state.require_media()?;
            let pwd = extract_archive_password(&headers, query.password.as_deref());
            let manifest = state
                .spawn_blocking_read_roots(move |conn, roots| {
                    let item = load_active_item_sfw(conn, roots, item_id)?;
                    if !is_archive_item(&item) {
                        return Err(ApiError::bad_request("item is not an archive"));
                    }
                    let full_path = resolve_allowed_path(&item.file_path, roots)
                        .map_err(map_media_path_error)?;
                    let sfw = load_sfw_settings(conn)?;
                    let resolved = resolve_archive_pages(
                        conn,
                        &full_path,
                        item.artist_id,
                        pwd.as_deref(),
                        &sfw,
                    )?;
                    Ok(build_archive_reader_manifest(
                        item_id,
                        item.file_name,
                        &resolved,
                    ))
                })
                .await?;
            to_json(manifest)
        }
        (None, Some(artist_id)) => {
            let folder = query.folder.unwrap_or_default();
            let manifest = state
                .spawn_blocking_read(move |conn| {
                    let sfw = load_sfw_settings(conn)?;
                    Ok(build_folder_reader_manifest(
                        conn, artist_id, &folder, &sfw,
                    )?)
                })
                .await?;
            to_json(manifest)
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ReaderPageQuery {
    #[serde(deserialize_with = "deserialize_opt_u32_lenient")]
    max: Option<u32>,
    #[serde(deserialize_with = "deserialize_opt_u32_lenient")]
    width: Option<u32>,
    #[serde(alias = "maxWidth", deserialize_with = "deserialize_opt_u32_lenient")]
    max_width: Option<u32>,
    #[serde(deserialize_with = "deserialize_opt_bool_permissive")]
    zero_based: Option<bool>,
    folder: Option<String>,
    password: Option<String>,
}

fn resolve_page_index(raw_index: usize, zero_based: Option<bool>) -> ApiResult<usize> {
    if zero_based == Some(false) {
        raw_index
            .checked_sub(1)
            .ok_or_else(|| ApiError::not_found("page index out of range"))
    } else {
        Ok(raw_index)
    }
}

enum PageStreamOutcome {
    NotModified(String),
    Bytes {
        bytes: Vec<u8>,
        content_type: String,
        attachment: Option<String>,
        etag: Option<String>,
    },
    ServeImageFile(String),
}

async fn render_page_outcome(
    outcome: PageStreamOutcome,
    cache_control: &str,
    roots: &MediaRoots,
    headers: &HeaderMap,
) -> ApiResponse {
    match outcome {
        PageStreamOutcome::NotModified(etag) => Ok(not_modified_response(&etag, cache_control)),
        PageStreamOutcome::Bytes {
            bytes,
            content_type,
            attachment,
            etag,
        } => Ok(bytes_response(
            StatusCode::OK,
            &content_type,
            cache_control,
            etag.as_deref(),
            attachment.as_deref(),
            bytes,
        )),
        PageStreamOutcome::ServeImageFile(path) => {
            Ok(serve_file_response(&path, roots, headers).await?)
        }
    }
}

async fn api_reader_page(
    State(state): State<AppState>,
    AxumPath((item_id, page_index)): AxumPath<(i64, usize)>,
    headers: HeaderMap,
    Query(query): Query<ReaderPageQuery>,
) -> ApiResponse {
    state.require_media()?;
    let effective_index = resolve_page_index(page_index, query.zero_based)?;
    let effective_max = query.max.or(query.width).or(query.max_width);
    let pwd = extract_archive_password(&headers, query.password.as_deref());
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let outcome = state
        .spawn_blocking_read_roots(move |conn, roots| {
            let item = load_active_item_sfw(conn, roots, item_id)?;
            if is_archive_item(&item) {
                let full_path =
                    resolve_allowed_path(&item.file_path, roots).map_err(map_media_path_error)?;
                let sfw = load_sfw_settings(conn)?;
                let resolved =
                    resolve_archive_pages(conn, &full_path, item.artist_id, pwd.as_deref(), &sfw)?;
                let entry_path = resolved
                    .entries
                    .get(effective_index)
                    .cloned()
                    .ok_or_else(|| ApiError::not_found("page index out of range"))?;
                if sfw.enabled && text_matches_blocked_keywords(&entry_path, &sfw) {
                    return Err(ApiError::sfw_hidden());
                }
                let etag = format!(
                    "\"reader-{:x}-{:x}-{}-{}-{}\"",
                    resolved.archive_size,
                    resolved.archive_mtime_nanos,
                    effective_index,
                    effective_max.unwrap_or(0),
                    u8::from(sfw.enabled)
                );
                if if_none_match
                    .as_deref()
                    .is_some_and(|inm| if_none_match_str_matches(inm, &etag))
                {
                    return Ok(PageStreamOutcome::NotModified(etag));
                }
                let payload = stream_archive_entry_with_max(
                    &full_path,
                    &entry_path,
                    resolved.effective_password.as_deref(),
                    effective_max,
                )
                .map_err(to_archive_stream_err)?;
                let (content_type, attachment) = if payload.scaled_to_jpeg {
                    ("image/jpeg".to_string(), None)
                } else {
                    inline_media_headers(Path::new(&entry_path))
                };
                return Ok(PageStreamOutcome::Bytes {
                    bytes: payload.bytes,
                    content_type,
                    attachment,
                    etag: Some(etag),
                });
            }
            if item.media_type == "image" {
                if effective_index != 0 {
                    return Err(ApiError::not_found("page index out of range"));
                }
                return stream_image_page(item.file_path, roots, effective_max);
            }
            Err(ApiError::bad_request("item is not readable as pages"))
        })
        .await?;
    render_page_outcome(outcome, "private, max-age=3600", &state.roots, &headers).await
}

/// OPDS-PSE 1.1 compatible page stream for artist subfolder albums.
async fn api_reader_folder_page(
    State(state): State<AppState>,
    AxumPath((artist_id, page_index)): AxumPath<(i64, usize)>,
    headers: HeaderMap,
    Query(query): Query<ReaderPageQuery>,
) -> ApiResponse {
    state.require_media()?;
    let effective_index = resolve_page_index(page_index, query.zero_based)?;
    let effective_max = query.max.or(query.width).or(query.max_width);
    let folder = query.folder.unwrap_or_default();

    let outcome = state
        .spawn_blocking_read_roots(move |conn, roots| {
            let sfw = load_sfw_settings(conn)?;
            let (_, _, rows) = list_folder_reader_images(conn, artist_id, &folder, &sfw)?;
            let row = rows
                .get(effective_index)
                .ok_or_else(|| ApiError::not_found("page index out of range"))?;
            check_media_path_sfw(conn, &row.file_path, roots)?;
            stream_image_page(row.file_path.clone(), roots, effective_max)
        })
        .await?;
    render_page_outcome(outcome, "private, max-age=3600", &state.roots, &headers).await
}

async fn api_item_ugoira(
    State(state): State<AppState>,
    AxumPath(item_id): AxumPath<i64>,
) -> ApiResult {
    state.require_media()?;
    let manifest = state
        .spawn_blocking_read_roots(move |conn, roots| {
            let item = load_active_item_sfw(conn, roots, item_id)?;
            let sfw = load_sfw_settings(conn)?;
            let full_path =
                resolve_allowed_path(&item.file_path, roots).map_err(map_media_path_error)?;
            Ok(inspect_ugoira(item_id, &full_path, roots, &sfw)?)
        })
        .await?;
    ok_json(manifest)
}

async fn api_item_ugoira_frame(
    State(state): State<AppState>,
    AxumPath((item_id, index)): AxumPath<(i64, usize)>,
    headers: HeaderMap,
) -> ApiResponse {
    state.require_media()?;
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let outcome = state
        .spawn_blocking_read_roots(move |conn, roots| {
            let item = load_active_item_sfw(conn, roots, item_id)?;
            let sfw = load_sfw_settings(conn)?;
            let full_path =
                resolve_allowed_path(&item.file_path, roots).map_err(map_media_path_error)?;
            if let Some(ref inm) = if_none_match {
                if let Some(etag) = ugoira_frame_etag(&full_path, index, roots, &sfw)? {
                    if if_none_match_str_matches(inm, &etag) {
                        return Ok(PageStreamOutcome::NotModified(etag));
                    }
                }
            }
            let frame = read_ugoira_frame(&full_path, index, roots, &sfw).map_err(|err| {
                let msg = err.to_string();
                if msg == "item is not an ugoira" || msg == "ugoira frame index out of range" {
                    ApiError::not_found(msg)
                } else if msg == "item is hidden by SFW safety mode" {
                    ApiError::forbidden(msg)
                } else {
                    ApiError::from(err)
                }
            })?;
            Ok(PageStreamOutcome::Bytes {
                bytes: frame.bytes,
                content_type: frame.content_type,
                attachment: None,
                etag: Some(frame.etag),
            })
        })
        .await?;
    render_page_outcome(outcome, "public, max-age=86400", &state.roots, &headers).await
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct OpdsQuery {
    #[serde(deserialize_with = "deserialize_opt_usize_lenient")]
    page: Option<usize>,
    #[serde(
        alias = "page_size",
        alias = "count",
        deserialize_with = "deserialize_opt_usize_lenient"
    )]
    size: Option<usize>,
    format: Option<String>,
    folder: Option<String>,
    q: Option<String>,
    #[serde(rename = "type")]
    media_filter: Option<String>,
}

async fn opds_download(
    State(state): State<AppState>,
    AxumPath(item_id): AxumPath<i64>,
    headers: HeaderMap,
) -> ApiResponse {
    state.require_media()?;
    let (file_path, file_name) = state
        .spawn_blocking_read_roots(move |conn, roots| {
            let item = load_active_item_sfw(conn, roots, item_id)?;
            let _ = resolve_allowed_path(&item.file_path, roots).map_err(map_media_path_error)?;
            Ok((item.file_path, item.file_name))
        })
        .await?;
    let mut resp = serve_file_response(&file_path, &state.roots, &headers).await?;
    if matches!(resp.status(), StatusCode::OK | StatusCode::PARTIAL_CONTENT)
        && is_reader_archive_filename(&file_name)
    {
        if let Ok(hv) = HeaderValue::from_str(opds_media_mime(&file_name)) {
            resp.headers_mut().insert(header::CONTENT_TYPE, hv);
        }
        if !resp.headers().contains_key(header::CONTENT_DISPOSITION) {
            if let Ok(hv) = HeaderValue::from_str(&attachment_disposition(&file_name)) {
                resp.headers_mut().insert(header::CONTENT_DISPOSITION, hv);
            }
        }
    }
    Ok(resp)
}

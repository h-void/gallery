//! Axum HTTP sub-router for Wave 4 `P1-5` bridges: Web Clipper ingest,
//! multi-source external subscriptions, aria2 JSON-RPC bridge, and reverse lookup.

use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, options, post};
use axum::{Json, Router};
use bytes::Bytes;
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::route_kit::{
    db_get, header_trimmed, mgmt_del_p, mgmt_post, mgmt_put_j, mgmt_put_pj, parse_optional_json,
    request_origin_is_same_site, same_site_post_pj, ApiError, ApiResponse, ApiResult,
};
use crate::routes::AppState;
use gallery_accel::ingest_clipper::{
    check_url_in_library, decode_base64_payload, ensure_bridge_tables, ingest_clipper_upload,
    load_clipper_settings, merge_clipper_settings_update, redacted_clipper_settings_value,
    resolve_clipper_cors_origin, rotate_clipper_token, save_clipper_settings, verify_clipper_token,
    CheckUrlRequest, ClipperSettings, ClipperUploadInput,
};
use gallery_accel::multi_source_bridge::{
    allow_private_bridges_from_env, create_subscription_source, delete_subscription_source,
    dispatch_aria2_task, fetch_aria2_status, list_subscription_sources, load_aria2_settings,
    merge_aria2_settings_update, poll_subscription_source_with_policy,
    redacted_aria2_settings_value, save_aria2_settings, update_subscription_source,
    Aria2DispatchRequest, CreateSubscriptionSourceInput, UpdateSubscriptionSourceInput,
};
use gallery_accel::reverse_lookup::{
    apply_item_source, load_reverse_lookup_settings, merge_reverse_lookup_settings_update,
    redacted_reverse_lookup_settings_value, run_reverse_lookup, save_reverse_lookup_settings,
    ApplySourceRequest,
};
use gallery_accel::route_params::deserialize_bool_lenient;

const MAX_CLIPPER_HTTP_BODY_BYTES: usize = 64 * 1024 * 1024;
const CLIPPER_ALLOW_HEADERS: &str = "Content-Type, Authorization, X-Gallery-Clipper-Token, X-Gallery-Filename, X-Gallery-Source-Url, X-Gallery-Author-Url, X-Gallery-Artist-Id, X-Gallery-Artist-Name, X-Gallery-Tags, X-Gallery-Date, X-Gallery-Post-Id, X-Gallery-Site, X-Gallery-Author-Handle";

fn update_bridge_settings<T>(
    conn: &Connection,
    patch: &Value,
    load: impl FnOnce(&Connection) -> anyhow::Result<T>,
    merge: impl FnOnce(&T, &Value) -> Result<T, String>,
    save: impl FnOnce(&Connection, &T) -> anyhow::Result<T>,
    redact: impl FnOnce(&T) -> Value,
) -> ApiResult<Value> {
    ensure_bridge_tables(conn)?;
    let next = merge(&load(conn)?, patch).map_err(ApiError::bad_request)?;
    Ok(redact(&save(conn, &next)?))
}

/// Exported sub-router for all `P1-5` clipper, multi-source, aria2, and
/// reverse-lookup routes.
pub fn bridges_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/ingest/settings",
            db_get(|c| {
                Ok::<_, anyhow::Error>(redacted_clipper_settings_value(&load_clipper_settings(c)?))
            })
            .merge(mgmt_put_j(|c, b: Value| {
                update_bridge_settings(
                    c,
                    &b,
                    load_clipper_settings,
                    merge_clipper_settings_update,
                    save_clipper_settings,
                    redacted_clipper_settings_value,
                )
            })),
        )
        .route(
            "/api/ingest/token/rotate",
            mgmt_post(|c| -> ApiResult<_> {
                let (plaintext_token, saved) = rotate_clipper_token(c)?;
                let mut resp = redacted_clipper_settings_value(&saved);
                if let Some(obj) = resp.as_object_mut() {
                    obj.insert("token".to_string(), Value::String(plaintext_token));
                    obj.insert("one_time_plaintext".to_string(), Value::Bool(true));
                }
                Ok(resp)
            }),
        )
        .route(
            "/api/ingest/check-url",
            options(api_ingest_cors_preflight).post(api_ingest_check_url),
        )
        .route(
            "/api/ingest/upload",
            options(api_ingest_cors_preflight)
                .post(api_ingest_upload)
                .layer(DefaultBodyLimit::max(MAX_CLIPPER_HTTP_BODY_BYTES)),
        )
        .route(
            "/api/bridges/sources",
            db_get(|c| -> ApiResult<_> {
                let sources = list_subscription_sources(c)?;
                Ok(json!({"ok": true, "total": sources.len(), "sources": sources}))
            })
            .merge(post(api_bridges_sources_create)),
        )
        .route(
            "/api/bridges/sources/{id}",
            mgmt_put_pj(
                |c, id: i64, b: UpdateSubscriptionSourceInput| -> ApiResult<_> {
                    Ok(json!({"ok": true, "source": update_subscription_source(c, id, &b)?}))
                },
            )
            .merge(mgmt_del_p(|c, id: i64| -> ApiResult<_> {
                if !delete_subscription_source(c, id)? {
                    return Err(ApiError::not_found("subscription source not found"));
                }
                Ok(json!({"ok": true, "deleted": true, "id": id}))
            })),
        )
        .route(
            "/api/bridges/sources/{id}/poll",
            post(api_bridges_sources_poll),
        )
        .route(
            "/api/bridges/aria2/settings",
            db_get(|c| {
                Ok::<_, anyhow::Error>(redacted_aria2_settings_value(&load_aria2_settings(c)?))
            })
            .merge(mgmt_put_j(|c, b: Value| {
                update_bridge_settings(
                    c,
                    &b,
                    load_aria2_settings,
                    merge_aria2_settings_update,
                    save_aria2_settings,
                    redacted_aria2_settings_value,
                )
            })),
        )
        .route("/api/bridges/aria2/status", get(api_bridges_aria2_status))
        .route(
            "/api/bridges/aria2/dispatch",
            post(api_bridges_aria2_dispatch),
        )
        .route(
            "/api/reverse-lookup/settings",
            db_get(|c| {
                Ok::<_, anyhow::Error>(redacted_reverse_lookup_settings_value(
                    &load_reverse_lookup_settings(c)?,
                ))
            })
            .merge(mgmt_put_j(|c, b: Value| {
                update_bridge_settings(
                    c,
                    &b,
                    load_reverse_lookup_settings,
                    merge_reverse_lookup_settings_update,
                    save_reverse_lookup_settings,
                    redacted_reverse_lookup_settings_value,
                )
            })),
        )
        .route(
            "/api/items/{item_id}/reverse-lookup",
            post(api_item_reverse_lookup),
        )
        .route(
            "/api/items/{item_id}/apply-source",
            same_site_post_pj(|c, id: i64, b: ApplySourceRequest| apply_item_source(c, id, &b)),
        )
}

fn extract_clipper_token(headers: &HeaderMap) -> Option<String> {
    if let Some(tok) = header_trimmed(headers, "x-gallery-clipper-token") {
        return Some(tok.to_string());
    }
    let auth = header_trimmed(headers, header::AUTHORIZATION)?;
    auth.strip_prefix("Bearer ")
        .or_else(|| auth.strip_prefix("bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn evaluate_clipper_cors(
    headers: &HeaderMap,
    allowed_origins: &[String],
) -> ApiResult<Option<String>> {
    let Some(origin) = header_trimmed(headers, header::ORIGIN) else {
        return Ok(None);
    };
    if let Some(allowed) = resolve_clipper_cors_origin(origin, allowed_origins) {
        return Ok(Some(allowed));
    }
    if request_origin_is_same_site(headers) {
        return Ok(Some(origin.to_string()));
    }
    Err(ApiError::forbidden(
        "origin is not allowed for clipper ingest",
    ))
}

fn attach_clipper_cors(mut response: Response, allowed_origin: Option<&str>) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    if let Some(val) = allowed_origin.and_then(|o| HeaderValue::from_str(o).ok()) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("POST, OPTIONS"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static(CLIPPER_ALLOW_HEADERS),
        );
        headers.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
    }
    response
}

fn header_string(headers: &HeaderMap, name: &str) -> Option<String> {
    let header_name = HeaderName::from_bytes(name.as_bytes()).ok()?;
    header_trimmed(headers, header_name).map(str::to_string)
}

async fn clipper_preflight(
    state: &AppState,
    headers: &HeaderMap,
    need_writes: bool,
) -> Result<(ClipperSettings, Option<String>), Box<Response>> {
    let settings = state
        .spawn_blocking_read(|conn| Ok(load_clipper_settings(conn)?))
        .await
        .map_err(|e| Box::new(attach_clipper_cors(e.into_response(), None)))?;
    let allowed_origin = evaluate_clipper_cors(headers, &settings.allowed_origins)
        .map_err(|e| Box::new(attach_clipper_cors(e.into_response(), None)))?;
    if need_writes {
        if let Err(err) = state.require_writes() {
            return Err(Box::new(attach_clipper_cors(
                err.into_response(),
                allowed_origin.as_deref(),
            )));
        }
    }
    let presented = extract_clipper_token(headers);
    if let Err(auth_err) = verify_clipper_token(&settings, presented.as_deref()) {
        let resp = ApiError::new(auth_err.status, auth_err.message).into_response();
        return Err(Box::new(attach_clipper_cors(
            resp,
            allowed_origin.as_deref(),
        )));
    }
    Ok((settings, allowed_origin))
}

async fn api_ingest_cors_preflight(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let settings = state
        .spawn_blocking_read(|conn| Ok(load_clipper_settings(conn)?))
        .await
        .unwrap_or_default();
    match evaluate_clipper_cors(&headers, &settings.allowed_origins) {
        Ok(allowed) => {
            attach_clipper_cors(StatusCode::NO_CONTENT.into_response(), allowed.as_deref())
        }
        Err(err) => attach_clipper_cors(err.into_response(), None),
    }
}

async fn api_ingest_check_url(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (_, allowed_origin) = match clipper_preflight(&state, &headers, false).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let res: ApiResponse = async {
        let req: CheckUrlRequest = serde_json::from_slice(&body)
            .map_err(|err| ApiError::bad_request(format!("invalid JSON body: {err}")))?;
        let payload = state
            .spawn_blocking_read(move |conn| Ok(check_url_in_library(conn, &req)?))
            .await?;
        Ok((StatusCode::OK, Json(json!(payload))).into_response())
    }
    .await;
    attach_clipper_cors(
        res.unwrap_or_else(IntoResponse::into_response),
        allowed_origin.as_deref(),
    )
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct ClipperUploadMeta {
    filename: Option<String>,
    source_url: Option<String>,
    post_id: Option<String>,
    site: Option<String>,
    author_handle: Option<String>,
    author_url: Option<String>,
    artist_id: Option<i64>,
    artist_name: Option<String>,
    date: Option<String>,
}

impl ClipperUploadMeta {
    fn into_input(self, fallback: Self, bytes: Vec<u8>, tags: Vec<String>) -> ClipperUploadInput {
        ClipperUploadInput {
            filename: self.filename.or(fallback.filename),
            bytes,
            source_url: self.source_url.or(fallback.source_url),
            post_id: self.post_id.or(fallback.post_id),
            site: self.site.or(fallback.site),
            author_handle: self.author_handle.or(fallback.author_handle),
            author_url: self.author_url.or(fallback.author_url),
            artist_id: self.artist_id.or(fallback.artist_id),
            artist_name: self.artist_name.or(fallback.artist_name),
            tags,
            date: self.date.or(fallback.date),
        }
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct ClipperUploadJsonBody {
    #[serde(flatten)]
    meta: ClipperUploadMeta,
    #[serde(alias = "content_base64", alias = "image_base64", alias = "base64")]
    data_base64: Option<String>,
    tags: Vec<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct ClipperUploadQuery {
    #[serde(flatten)]
    meta: ClipperUploadMeta,
    tags: Option<String>,
}

async fn api_ingest_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ClipperUploadQuery>,
    body: Bytes,
) -> Response {
    let (settings, allowed_origin) = match clipper_preflight(&state, &headers, true).await {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let res: ApiResponse = async {
        let is_json = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("application/json"));
        let upload_input = if is_json {
            let parsed: ClipperUploadJsonBody = serde_json::from_slice(&body)
                .map_err(|err| ApiError::bad_request(format!("invalid JSON body: {err}")))?;
            let b64 = parsed.data_base64.as_deref().ok_or_else(|| {
                ApiError::bad_request("data_base64 is required for JSON clipper upload")
            })?;
            let bytes = decode_base64_payload(b64).map_err(ApiError::bad_request)?;
            parsed.meta.into_input(query.meta, bytes, parsed.tags)
        } else {
            let tags = header_string(&headers, "x-gallery-tags")
                .or(query.tags)
                .map(|raw| {
                    raw.split([',', ';'])
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let from_headers = ClipperUploadMeta {
                filename: header_string(&headers, "x-gallery-filename"),
                source_url: header_string(&headers, "x-gallery-source-url"),
                post_id: header_string(&headers, "x-gallery-post-id"),
                site: header_string(&headers, "x-gallery-site"),
                author_handle: header_string(&headers, "x-gallery-author-handle"),
                author_url: header_string(&headers, "x-gallery-author-url"),
                artist_id: header_string(&headers, "x-gallery-artist-id")
                    .and_then(|s| s.parse::<i64>().ok()),
                artist_name: header_string(&headers, "x-gallery-artist-name"),
                date: header_string(&headers, "x-gallery-date"),
            };
            from_headers.into_input(query.meta, body.to_vec(), tags)
        };
        let result = state
            .spawn_blocking_read_roots(move |conn, roots| {
                Ok(ingest_clipper_upload(conn, roots, &settings, upload_input)?)
            })
            .await?;
        let status = if result.created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        };
        Ok((status, Json(json!(result))).into_response())
    }
    .await;
    attach_clipper_cors(
        res.unwrap_or_else(IntoResponse::into_response),
        allowed_origin.as_deref(),
    )
}

async fn api_bridges_sources_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateSubscriptionSourceInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    state.require_management(&headers, true)?;
    let created = state
        .spawn_blocking_read(move |conn| Ok(create_subscription_source(conn, &body)?))
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({"ok": true, "source": created})),
    ))
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct PollSourceParams {
    #[serde(deserialize_with = "deserialize_bool_lenient")]
    dry_run: Option<bool>,
    #[serde(deserialize_with = "deserialize_bool_lenient")]
    dispatch_aria2: Option<bool>,
}

async fn api_bridges_sources_poll(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Query(query): Query<PollSourceParams>,
    body: Bytes,
) -> ApiResult {
    let parsed_body: PollSourceParams = parse_optional_json(&body)?;
    let dry_run = parsed_body.dry_run.or(query.dry_run).unwrap_or(false);
    let dispatch_aria2 = parsed_body.dispatch_aria2.or(query.dispatch_aria2);
    state.require_management(&headers, !dry_run)?;
    let report = poll_subscription_source_with_policy(
        &state.pool,
        id,
        dry_run,
        dispatch_aria2,
        allow_private_bridges_from_env(),
    )
    .await?;
    Ok(Json(json!(report)))
}

async fn api_bridges_aria2_status(State(state): State<AppState>) -> ApiResult {
    let settings = state
        .spawn_blocking_read(|conn| Ok(load_aria2_settings(conn)?))
        .await?;
    Ok(Json(
        fetch_aria2_status(&state.pool, &settings, state.allows_writes()).await?,
    ))
}

async fn api_bridges_aria2_dispatch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Aria2DispatchRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    state.require_management(&headers, true)?;
    let settings = state
        .spawn_blocking_read(|conn| Ok(load_aria2_settings(conn)?))
        .await?;
    let task = dispatch_aria2_task(&state.pool, &settings, &body).await?;
    Ok((StatusCode::CREATED, Json(json!({"ok": true, "task": task}))))
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct ReverseLookupBody {
    provider: String,
    min_similarity: Option<f64>,
}

async fn api_item_reverse_lookup(
    State(state): State<AppState>,
    Path(item_id): Path<i64>,
    body: Bytes,
) -> ApiResult {
    let parsed: ReverseLookupBody = parse_optional_json(&body)?;
    let provider = if parsed.provider.trim().is_empty() {
        "saucenao"
    } else {
        parsed.provider.as_str()
    };
    let result = run_reverse_lookup(
        &state.pool,
        &state.roots,
        item_id,
        provider,
        parsed.min_similarity,
    )
    .await?;
    Ok(Json(json!(result)))
}

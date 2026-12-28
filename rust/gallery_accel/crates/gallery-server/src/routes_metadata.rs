//! HTTP API routes for zero-invasion item metadata extraction, FTS5 search, status, and backfill.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;

use crate::route_kit::{
    db_get, db_get_q, ensure_item_sfw_allowed, ok_json, ok_value, to_json, ApiError, ApiResult,
};
use crate::routes::AppState;
use gallery_accel::metadata_extract::resolve_metadata_cache_dir;
use gallery_accel::metadata_store::{
    backfill_metadata_batch, extract_and_store_item_metadata_with_options, metadata_status,
    read_item_metadata_readonly, search_metadata_fts_with_sfw_params, ExtractItemOptions,
    DEFAULT_METADATA_BACKFILL_LIMIT, DEFAULT_METADATA_SEARCH_LIMIT,
};
use gallery_accel::route_params::{deserialize_bool_lenient, deserialize_opt_i64_lenient};

/// Exported metadata router ready to merge into `routes::router_inner`.
pub fn metadata_routes() -> Router<AppState> {
    Router::new()
        .route("/api/items/{item_id}/metadata", get(api_item_metadata))
        .route(
            "/api/metadata/search",
            db_get_q(|c, q: MetadataSearchQuery| -> ApiResult<_> {
                if q.artist_id.is_some_and(|aid| aid <= 0) {
                    return Err(ApiError::bad_request("artist_id must be positive"));
                }
                let raw_q = q.q.unwrap_or_default();
                let source_kind = q
                    .source_kind
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let sfw = gallery_accel::sfw_filter::load_sfw_settings(c)?;
                let sfw_pair = sfw
                    .enabled
                    .then(|| gallery_accel::sfw_filter::sfw_item_allowed_sql_for_conn(c, "i", &sfw))
                    .filter(|(clause, _)| clause != "1 = 1");
                ok_value(search_metadata_fts_with_sfw_params(
                    c,
                    &raw_q,
                    q.artist_id,
                    source_kind.as_deref(),
                    q.limit.unwrap_or(DEFAULT_METADATA_SEARCH_LIMIT),
                    q.offset.unwrap_or(0),
                    sfw_pair.as_ref().map(|(cl, p)| (cl.as_str(), p.as_slice())),
                )?)
            }),
        )
        .route(
            "/api/metadata/status",
            db_get(|c| ok_value(metadata_status(c)?)),
        )
        .route("/api/metadata/backfill", post(api_metadata_backfill))
}

#[derive(Debug, Default, Deserialize)]
struct ItemMetadataQuery {
    #[serde(default, deserialize_with = "deserialize_bool_lenient")]
    refresh: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_bool_lenient")]
    include_workflow: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_bool_lenient")]
    apply_date: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct MetadataSearchQuery {
    #[serde(default, alias = "query")]
    q: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_i64_lenient")]
    artist_id: Option<i64>,
    #[serde(default)]
    source_kind: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_i64_lenient")]
    limit: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_opt_i64_lenient")]
    offset: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
struct MetadataBackfillQuery {
    #[serde(default, deserialize_with = "deserialize_opt_i64_lenient")]
    limit: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
struct MetadataBackfillBody {
    limit: Option<usize>,
}

async fn api_item_metadata(
    State(state): State<AppState>,
    Path(item_id): Path<i64>,
    Query(query): Query<ItemMetadataQuery>,
) -> ApiResult {
    if item_id <= 0 {
        return Err(ApiError::bad_request("item_id must be positive"));
    }
    let cache_dir = resolve_metadata_cache_dir(Some(&state.data_dir));
    let can_write = state.allows_writes();
    let can_media = state.capabilities.media;
    let options = ExtractItemOptions {
        force_refresh: query.refresh.unwrap_or(false),
        include_workflow: query.include_workflow.unwrap_or(false),
        backfill_empty_detected_date: can_write && query.apply_date.unwrap_or(false),
    };
    let view = state
        .spawn_blocking_read_roots(move |conn, roots| {
            ensure_item_sfw_allowed(conn, item_id, false)?;
            Ok(if can_write && can_media {
                extract_and_store_item_metadata_with_options(
                    conn,
                    roots,
                    cache_dir.as_deref(),
                    item_id,
                    options,
                )?
            } else {
                read_item_metadata_readonly(
                    conn,
                    roots,
                    cache_dir.as_deref(),
                    item_id,
                    can_media,
                    options,
                )?
            })
        })
        .await?
        .ok_or_else(|| ApiError::not_found("item not found"))?;
    ok_json(view)
}

async fn api_metadata_backfill(
    State(state): State<AppState>,
    Query(query): Query<MetadataBackfillQuery>,
    body: Option<Json<MetadataBackfillBody>>,
) -> ApiResult {
    state.require_writes()?;
    state.require_media()?;
    let limit = body
        .and_then(|Json(b)| b.limit)
        .or_else(|| query.limit.and_then(|v| usize::try_from(v).ok()))
        .unwrap_or(DEFAULT_METADATA_BACKFILL_LIMIT);
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let cache_dir = resolve_metadata_cache_dir(Some(&state.data_dir));
    let res = state
        .spawn_blocking_raw(move || {
            Ok(backfill_metadata_batch(
                &pool,
                &roots,
                cache_dir.as_deref(),
                limit,
            )?)
        })
        .await?;
    to_json(res)
}

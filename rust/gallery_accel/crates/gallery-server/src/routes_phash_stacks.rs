//! Axum HTTP router for perceptual hashing, visual similarity lookup, logical
//! stacks management, and safe quality-best duplicate resolution.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::post;
use axum::Router;
use bytes::Bytes;
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::json;

use crate::route_kit::{
    db_get, db_get_p, db_get_pq, db_get_q, mut_del_p, mut_post_j, mut_put_pj, ok_json, ok_value,
    parse_optional_json, to_json, ApiError, ApiResult, BUSY_FILE_OP,
};
use crate::routes::AppState;
use gallery_accel::item_stacks::{
    auto_build_all_artists_stacks, auto_build_artist_stacks, create_stack, delete_stack, get_stack,
    list_stacks, resolve_quality_dup_stack, update_stack, CreateStackRequest, StackListFilter,
    UpdateStackRequest,
};
use gallery_accel::perceptual_hash::{
    backfill_perceptual_hashes_batch_for_artist, find_similar_items_filtered,
    item_has_perceptual_hash, phash_status, DEFAULT_BACKFILL_LIMIT,
};

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PhashBackfillParams {
    limit: Option<usize>,
    artist_id: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SimilarItemsQuery {
    max_distance: Option<u32>,
    limit: Option<usize>,
    same_artist: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct StacksListQuery {
    artist_id: Option<i64>,
    kind: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AutoGroupParams {
    artist_id: Option<i64>,
    max_quality_dist: Option<u32>,
    max_variant_dist: Option<u32>,
    replace_existing: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct ResolveQualityBody {
    #[serde(default)]
    keep_item_id: Option<i64>,
}

/// Exported sub-router for integrator mounting into `routes.rs::router_inner`.
pub fn phash_stacks_routes() -> Router<AppState> {
    Router::new()
        .route("/api/phash/status", db_get(|c| ok_value(phash_status(c)?)))
        .route("/api/phash/backfill", post(api_phash_backfill))
        .route(
            "/api/items/{item_id}/similar",
            db_get_pq(|c, item_id: i64, q: SimilarItemsQuery| -> ApiResult<_> {
                let max_distance = q.max_distance.unwrap_or(10).min(32);
                let limit = q.limit.unwrap_or(30).clamp(1, 200);
                let same_artist = q.same_artist.unwrap_or(false);
                let active: Option<i64> = c
                    .query_row(
                        "SELECT id FROM items WHERE id = ?1 AND missing = 0",
                        params![item_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                if active.is_none() {
                    return Err(ApiError::not_found("item not found"));
                }
                let hashed = item_has_perceptual_hash(c, item_id)?;
                let items = if hashed {
                    find_similar_items_filtered(c, item_id, max_distance, limit, same_artist)?
                } else {
                    Vec::new()
                };
                Ok(json!({
                    "ok": true,
                    "item_id": item_id,
                    "hashed": hashed,
                    "max_distance": max_distance,
                    "count": items.len(),
                    "items": items,
                }))
            }),
        )
        .route(
            "/api/stacks",
            db_get_q(|c, q: StacksListQuery| -> ApiResult<_> {
                let filter = StackListFilter {
                    artist_id: q.artist_id,
                    kind: q.kind,
                    limit: q.limit,
                    offset: q.offset,
                };
                ok_value(list_stacks(c, &filter)?)
            })
            .merge(mut_post_j(|c, b: CreateStackRequest| -> ApiResult<_> {
                Ok(json!({"ok": true, "stack": create_stack(c, &b)?}))
            })),
        )
        .route("/api/stacks/auto-group", post(api_auto_group_stacks))
        .route(
            "/api/stacks/{id}",
            db_get_p(|c, stack_id: i64| -> ApiResult<_> {
                let stack = get_stack(c, stack_id)?
                    .ok_or_else(|| ApiError::not_found("stack not found"))?;
                Ok(json!({"ok": true, "stack": stack}))
            })
            .merge(mut_put_pj(
                |c, stack_id: i64, b: UpdateStackRequest| -> ApiResult<_> {
                    let stack = update_stack(c, stack_id, &b)?
                        .ok_or_else(|| ApiError::not_found("stack not found"))?;
                    Ok(json!({"ok": true, "stack": stack}))
                },
            ))
            .merge(mut_del_p(|c, stack_id: i64| -> ApiResult<_> {
                if !delete_stack(c, stack_id)? {
                    return Err(ApiError::not_found("stack not found"));
                }
                Ok(json!({
                    "ok": true,
                    "deleted": true,
                    "stack_id": stack_id,
                    "files_deleted": 0,
                }))
            })),
        )
        .route(
            "/api/stacks/{id}/resolve-quality",
            post(api_resolve_quality_stack),
        )
}

fn require_mutating_access(state: &AppState, headers: &HeaderMap) -> ApiResult<()> {
    state.require_management_with_policy(
        headers,
        true,
        false,
        "cross-site mutating request is refused",
    )
}

async fn api_phash_backfill(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<PhashBackfillParams>,
    body_bytes: Bytes,
) -> ApiResult {
    require_mutating_access(&state, &headers)?;
    let body: PhashBackfillParams = parse_optional_json(&body_bytes)?;
    let limit = body.limit.or(query.limit).unwrap_or(DEFAULT_BACKFILL_LIMIT);
    let artist_id = body.artist_id.or(query.artist_id);
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let report = state
        .spawn_blocking_raw(move || {
            Ok(backfill_perceptual_hashes_batch_for_artist(
                &pool, &roots, artist_id, limit,
            )?)
        })
        .await?;
    ok_json(report)
}

async fn api_auto_group_stacks(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AutoGroupParams>,
    body_bytes: Bytes,
) -> ApiResult {
    require_mutating_access(&state, &headers)?;
    let body: AutoGroupParams = parse_optional_json(&body_bytes)?;
    let artist_id = body.artist_id.or(query.artist_id);
    let max_q = body.max_quality_dist.or(query.max_quality_dist);
    let max_v = body.max_variant_dist.or(query.max_variant_dist);
    let replace = body
        .replace_existing
        .or(query.replace_existing)
        .unwrap_or(false);
    let val = state
        .spawn_blocking_read(move |conn| {
            let v = match artist_id {
                Some(aid) => serde_json::to_value(auto_build_artist_stacks(
                    conn, aid, max_q, max_v, replace,
                )?)?,
                None => serde_json::to_value(auto_build_all_artists_stacks(
                    conn, max_q, max_v, replace,
                )?)?,
            };
            Ok(v)
        })
        .await?;
    ok_json(val)
}

async fn api_resolve_quality_stack(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(stack_id): Path<i64>,
    body_bytes: Bytes,
) -> ApiResult {
    require_mutating_access(&state, &headers)?;
    let body: ResolveQualityBody = parse_optional_json(&body_bytes)?;
    let result = state
        .spawn_blocking_slot(BUSY_FILE_OP, move |conn, roots| {
            let keep_item_id = match body.keep_item_id {
                Some(id) => id,
                None => get_stack(conn, stack_id)?
                    .ok_or_else(|| ApiError::not_found("stack not found"))?
                    .recommended_keep_id
                    .ok_or_else(|| ApiError::bad_request("stack has no active items to keep"))?,
            };
            Ok(resolve_quality_dup_stack(
                conn,
                roots,
                stack_id,
                keep_item_id,
            )?)
        })
        .await?;
    to_json(result)
}

//! Axum HTTP router for P1-1 tag taxonomy (aliases, DAG implications, IP/series
//! expansion), 0–5 star item ratings, and cross-artist ordered virtual pools.

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::routing::delete;
use axum::Router;
use bytes::Bytes;
use rusqlite::params;
use serde::Deserialize;
use serde_json::json;

use crate::route_kit::{
    db_get, db_get_p, db_get_q, ensure_item_sfw_allowed, ok_value, parse_optional_json,
    same_site_del_p, same_site_post_b, same_site_post_pb, same_site_put_pb, ApiError, ApiResult,
};
use crate::routes::AppState;
use gallery_accel::pools::{
    add_items_to_pool, create_pool, delete_pool, get_pool, get_pools_for_item, list_pools,
    remove_item_from_pool, reorder_pool_items, update_pool, CreatePoolRequest, UpdatePoolRequest,
};
use gallery_accel::sfw_filter::{check_item_allowed_with_settings, load_sfw_settings};
use gallery_accel::tag_taxonomy::{
    add_tag_implication, delete_tag_alias, delete_tag_implication, expand_tag_query_detail,
    list_tag_aliases, list_tag_implications, set_item_stars, set_items_stars_batch,
    upsert_tag_alias,
};

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AliasListQuery {
    namespace: Option<String>,
    #[serde(alias = "q")]
    search: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CreateAliasBody {
    alias: String,
    #[serde(alias = "canonical")]
    canonical_tag: String,
    #[serde(default)]
    namespace: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ImplicationListQuery {
    namespace: Option<String>,
    #[serde(alias = "parent")]
    parent_tag: Option<String>,
    #[serde(alias = "child")]
    child_tag: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CreateImplicationBody {
    #[serde(alias = "child")]
    child_tag: String,
    #[serde(alias = "parent")]
    parent_tag: String,
    #[serde(default)]
    namespace: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DeleteImplicationParams {
    #[serde(alias = "child")]
    child_tag: Option<String>,
    #[serde(alias = "parent")]
    parent_tag: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ExpandTagQuery {
    #[serde(default, alias = "q")]
    tag: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SetStarsBody {
    stars: i64,
}

#[derive(Debug, Deserialize)]
struct BatchStarsBody {
    item_ids: Vec<i64>,
    stars: i64,
}

#[derive(Debug, Deserialize)]
struct PoolItemsBody {
    item_ids: Vec<i64>,
}

#[derive(Debug, Deserialize)]
struct ReorderPoolBody {
    #[serde(alias = "ordered_item_ids")]
    item_ids: Vec<i64>,
}

/// Exported sub-router for integrator mounting into `routes.rs::router_inner`.
pub fn tags_pools_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/tags/aliases",
            db_get_q(|c, q: AliasListQuery| -> ApiResult<_> {
                let aliases = list_tag_aliases(c, q.namespace.as_deref(), q.search.as_deref())?;
                Ok(json!({"ok": true, "count": aliases.len(), "aliases": aliases}))
            })
            .merge(same_site_post_b(|c, b: CreateAliasBody| -> ApiResult<_> {
                let record =
                    upsert_tag_alias(c, &b.alias, &b.canonical_tag, b.namespace.as_deref())?;
                Ok(json!({"ok": true, "alias": record}))
            })),
        )
        .route(
            "/api/tags/aliases/{alias}",
            same_site_del_p(|c, alias: String| -> ApiResult<_> {
                if !delete_tag_alias(c, &alias)? {
                    return Err(ApiError::not_found("tag alias not found"));
                }
                Ok(json!({"ok": true, "deleted": true, "alias": alias}))
            }),
        )
        .route(
            "/api/tags/implications",
            db_get_q(|c, q: ImplicationListQuery| -> ApiResult<_> {
                let imps = list_tag_implications(
                    c,
                    q.namespace.as_deref(),
                    q.parent_tag.as_deref(),
                    q.child_tag.as_deref(),
                )?;
                Ok(json!({"ok": true, "count": imps.len(), "implications": imps}))
            })
            .merge(same_site_post_b(
                |c, b: CreateImplicationBody| -> ApiResult<_> {
                    let record = add_tag_implication(
                        c,
                        &b.child_tag,
                        &b.parent_tag,
                        b.namespace.as_deref(),
                    )?;
                    Ok(json!({"ok": true, "implication": record}))
                },
            ))
            .merge(delete(api_delete_tag_implication)),
        )
        .route(
            "/api/tags/expand",
            db_get_q(|c, q: ExpandTagQuery| -> ApiResult<_> {
                let raw = q
                    .tag
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ApiError::bad_request("tag query parameter must not be empty")
                    })?;
                ok_value(expand_tag_query_detail(c, raw)?)
            }),
        )
        .route(
            "/api/items/{item_id}/stars",
            same_site_put_pb(|c, id: i64, b: SetStarsBody| -> ApiResult<_> {
                ensure_item_sfw_allowed(c, id, false)?;
                ok_value(set_item_stars(c, id, b.stars)?)
            }),
        )
        .route(
            "/api/items/stars-batch",
            same_site_post_b(|c, b: BatchStarsBody| -> ApiResult<_> {
                let sfw = load_sfw_settings(c)?;
                if sfw.enabled {
                    for &item_id in &b.item_ids {
                        if item_id <= 0 {
                            continue;
                        }
                        let exists: bool = c.query_row(
                            "SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1)",
                            params![item_id],
                            |r| r.get(0),
                        )?;
                        if exists && !check_item_allowed_with_settings(c, item_id, &sfw)? {
                            return Err(ApiError::forbidden(
                                "batch includes an item hidden by SFW safety mode",
                            ));
                        }
                    }
                }
                ok_value(set_items_stars_batch(c, &b.item_ids, b.stars)?)
            }),
        )
        .route(
            "/api/items/{item_id}/pools",
            db_get_p(|c, item_id: i64| -> ApiResult<_> {
                if item_id <= 0 {
                    return Err(ApiError::bad_request("item_id must be positive"));
                }
                ensure_item_sfw_allowed(c, item_id, true)?;
                let pools = get_pools_for_item(c, item_id)?;
                Ok(json!({"ok": true, "item_id": item_id, "count": pools.len(), "pools": pools}))
            }),
        )
        .route(
            "/api/pools",
            db_get(|c| -> ApiResult<_> {
                let pools = list_pools(c)?;
                Ok(json!({"ok": true, "count": pools.len(), "pools": pools}))
            })
            .merge(same_site_post_b(
                |c, req: CreatePoolRequest| -> ApiResult<_> {
                    Ok(json!({"ok": true, "pool": create_pool(c, &req)?}))
                },
            )),
        )
        .route(
            "/api/pools/{id}",
            db_get_p(|c, pool_id: i64| -> ApiResult<_> {
                if pool_id <= 0 {
                    return Err(ApiError::bad_request("pool_id must be positive"));
                }
                let detail =
                    get_pool(c, pool_id)?.ok_or_else(|| ApiError::not_found("pool not found"))?;
                Ok(json!({"ok": true, "pool": detail}))
            })
            .merge(same_site_put_pb(
                |c, pool_id: i64, req: UpdatePoolRequest| -> ApiResult<_> {
                    let detail = update_pool(c, pool_id, &req)?
                        .ok_or_else(|| ApiError::not_found("pool not found"))?;
                    Ok(json!({"ok": true, "pool": detail}))
                },
            ))
            .merge(same_site_del_p(|c, pool_id: i64| -> ApiResult<_> {
                let res = delete_pool(c, pool_id)?
                    .ok_or_else(|| ApiError::not_found("pool not found"))?;
                ok_value(res)
            })),
        )
        .route(
            "/api/pools/{id}/items",
            same_site_post_pb(|c, pool_id: i64, b: PoolItemsBody| -> ApiResult<_> {
                ok_value(add_items_to_pool(c, pool_id, &b.item_ids)?)
            }),
        )
        .route(
            "/api/pools/{id}/reorder",
            same_site_put_pb(|c, pool_id: i64, b: ReorderPoolBody| -> ApiResult<_> {
                Ok(json!({"ok": true, "pool": reorder_pool_items(c, pool_id, &b.item_ids)?}))
            }),
        )
        .route(
            "/api/pools/{id}/items/{item_id}",
            same_site_del_p(|c, (pool_id, item_id): (i64, i64)| -> ApiResult<_> {
                ok_value(remove_item_from_pool(c, pool_id, item_id)?)
            }),
        )
}

async fn api_delete_tag_implication(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<DeleteImplicationParams>,
    body_bytes: Bytes,
) -> ApiResult {
    state.require_same_site_write(&headers)?;
    let body: DeleteImplicationParams = parse_optional_json(&body_bytes)?;
    let req_tag = |a: Option<String>, b: Option<String>, name: &str| {
        a.or(b)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::bad_request(format!("{name} is required")))
    };
    let child_tag = req_tag(body.child_tag, query.child_tag, "child_tag")?;
    let parent_tag = req_tag(body.parent_tag, query.parent_tag, "parent_tag")?;
    state
        .spawn_blocking_json(move |conn| {
            if !delete_tag_implication(conn, &child_tag, &parent_tag)? {
                return Err(ApiError::not_found("tag implication not found"));
            }
            Ok(json!({
                "ok": true,
                "deleted": true,
                "child_tag": child_tag,
                "parent_tag": parent_tag,
            }))
        })
        .await
}

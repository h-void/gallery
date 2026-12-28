//! HTTP routes for P0-3 AI clustering closure, CCIP embedding cache,
//! WD14 auto-tagging, and server-side SFW privacy mode.

use axum::Router;
use serde::Deserialize;
use serde_json::Value;

use crate::route_kit::{
    db_del_q, db_get, db_get_p, db_get_q, db_ml_post_opt_j, db_post_j, db_put_j, db_put_pj,
    ensure_item_sfw_allowed, ApiError, ApiResult,
};
use crate::routes::AppState;
use gallery_accel::character_organize::{
    clear_cluster_cooldowns, list_cluster_cooldowns, list_recognition_results,
    resolve_recognition_results,
};
use gallery_accel::ml_embeddings_store::{
    ccip_embeddings_status, run_ccip_preembed_batch, DEFAULT_PREEMBED_BATCH_SIZE,
};
use gallery_accel::sfw_filter::{
    ensure_ai_sfw_tables, load_sfw_settings, merge_sfw_settings_update, save_sfw_settings,
};
use gallery_accel::wd14_tagger::{
    get_item_auto_tags_and_rating, load_wd14_settings, merge_wd14_settings_update,
    run_wd14_tag_batch, save_wd14_settings, set_item_manual_rating, wd14_status,
};

fn to_client_or_http_error(error: anyhow::Error) -> ApiError {
    let msg = error.to_string();
    if msg == "item not found" || msg == "artist not found" {
        return ApiError::not_found(msg);
    }
    if msg.starts_with("invalid ")
        || msg.contains("must not be empty")
        || msg.contains("is required")
        || msg.contains("too many ")
        || msg.contains("must be within")
    {
        return ApiError::bad_request(msg);
    }
    ApiError::from(error)
}

#[derive(Deserialize)]
struct ItemRatingBody {
    rating: String,
    #[serde(default = "default_true")]
    manual_override: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Wd14TagBatchBody {
    artist_id: Option<i64>,
    item_ids: Option<Vec<i64>>,
    limit: Option<usize>,
    force: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PreembedBody {
    batch_size: Option<usize>,
    limit: Option<usize>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CooldownsQuery {
    artist_id: Option<i64>,
    item_id: Option<i64>,
    active_only: Option<bool>,
    expired_only: Option<bool>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RecognitionResultsQuery {
    status: Option<String>,
    artist_id: Option<i64>,
    character_id: Option<i64>,
    min_score: Option<f64>,
    limit: Option<i64>,
    offset: Option<i64>,
}

/// Mountable Axum sub-router exporting all P0-3 AI & SFW endpoints.
pub fn ai_sfw_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/sfw/settings",
            db_get(|c| Ok::<_, anyhow::Error>(load_sfw_settings(c)?.to_response_json())).merge(
                db_put_j(|c, b: Value| -> ApiResult<_> {
                    ensure_ai_sfw_tables(c)?;
                    let next = merge_sfw_settings_update(&load_sfw_settings(c)?, &b)
                        .map_err(ApiError::bad_request)?;
                    Ok(save_sfw_settings(c, &next)?.to_response_json())
                }),
            ),
        )
        .route(
            "/api/items/{item_id}/rating",
            db_put_pj(|c, id: i64, b: ItemRatingBody| {
                set_item_manual_rating(c, id, &b.rating, b.manual_override)
                    .map_err(to_client_or_http_error)
            }),
        )
        .route(
            "/api/items/{item_id}/auto-tags",
            db_get_p(|c, id: i64| -> ApiResult<_> {
                ensure_item_sfw_allowed(c, id, true)?;
                get_item_auto_tags_and_rating(c, id).map_err(to_client_or_http_error)
            }),
        )
        .route("/api/wd14/status", db_get(wd14_status))
        .route(
            "/api/wd14/settings",
            db_put_j(|c, b: Value| -> ApiResult<_> {
                let next = merge_wd14_settings_update(&load_wd14_settings(c)?, &b)
                    .map_err(ApiError::bad_request)?;
                let _saved = save_wd14_settings(c, &next)?;
                Ok(wd14_status(c)?)
            }),
        )
        .route(
            "/api/wd14/tag-batch",
            db_ml_post_opt_j(|c, r, b: Wd14TagBatchBody| {
                run_wd14_tag_batch(
                    c,
                    r,
                    b.artist_id,
                    b.item_ids.as_deref(),
                    b.limit.unwrap_or(16),
                    b.force.unwrap_or(false),
                )
                .map_err(to_client_or_http_error)
            }),
        )
        .route(
            "/api/characters/embeddings/status",
            db_get(ccip_embeddings_status),
        )
        .route(
            "/api/characters/embeddings/preembed",
            db_ml_post_opt_j(|c, r, b: PreembedBody| {
                let batch_size = b
                    .batch_size
                    .or(b.limit)
                    .unwrap_or(DEFAULT_PREEMBED_BATCH_SIZE);
                run_ccip_preembed_batch(c, r, batch_size)
            }),
        )
        .route(
            "/api/characters/clusters/cooldowns",
            db_get_q(|c, q: CooldownsQuery| {
                list_cluster_cooldowns(
                    c,
                    q.artist_id,
                    q.active_only.unwrap_or(true),
                    q.limit.unwrap_or(100),
                    q.offset.unwrap_or(0),
                )
            })
            .merge(db_del_q(|c, q: CooldownsQuery| {
                clear_cluster_cooldowns(c, q.artist_id, q.item_id, q.expired_only.unwrap_or(false))
            })),
        )
        .route(
            "/api/characters/recognition-results",
            db_get_q(|c, q: RecognitionResultsQuery| {
                list_recognition_results(
                    c,
                    q.status.as_deref(),
                    q.artist_id,
                    q.character_id,
                    q.min_score,
                    q.limit,
                    q.offset,
                )
            }),
        )
        .route(
            "/api/characters/recognition-results/resolve",
            db_post_j(|c, b: Value| {
                resolve_recognition_results(c, &b).map_err(to_client_or_http_error)
            }),
        )
}

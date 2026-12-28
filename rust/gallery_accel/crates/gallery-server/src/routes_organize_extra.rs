//! Axum HTTP sub-router for P1-6 organization safety primitives, async
//! cold-storage compression queue, and fnOS gateway diagnostic info.

use std::sync::Arc;

use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::gateway_support::{
    env_gateway_base_path, GatewayBasePath, GatewayTransport, TrustedTrimIdentity,
};
use crate::route_kit::{
    db_get_q, db_post_read_j_roots, db_slot_post_j, db_slot_post_p, ApiResult, BUSY_SCAN_OP,
};
use crate::routes::AppState;
use gallery_accel::organize_primitives::{
    enqueue_cold_storage_job, execute_artist_merge, execute_cross_artist_move,
    list_archive_audit_batches, list_cold_storage_jobs, preview_artist_merge,
    preview_cross_artist_move, spawn_cold_storage_job, undo_archive_audit_batch,
};

#[derive(Debug, Deserialize)]
struct ListLimitQuery {
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct ArtistMergeBody {
    source_artist_id: i64,
    target_artist_id: i64,
}

#[derive(Debug, Deserialize)]
struct CrossArtistMoveBody {
    #[serde(default)]
    item_ids: Vec<i64>,
    target_artist_id: i64,
    #[serde(default)]
    target_subfolder: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AsyncColdStorageBody {
    item_ids: Vec<i64>,
    artist_id: Option<i64>,
    archive_name: Option<String>,
}

/// Exported sub-router for Wave 4 P1-6 archive audit/undo, artist merge,
/// cross-artist item move, async cold-storage queue, and gateway diagnostics.
pub fn organize_extra_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/organize/audit",
            db_get_q(|c, q: ListLimitQuery| list_archive_audit_batches(c, q.limit.unwrap_or(50))),
        )
        .route(
            "/api/organize/audit/{batch_id}/undo",
            db_slot_post_p(BUSY_SCAN_OP, |c, r, id: String| {
                undo_archive_audit_batch(c, r, &id)
            }),
        )
        .route(
            "/api/organize/artists/merge/preview",
            db_post_read_j_roots(|c, r, b: ArtistMergeBody| {
                preview_artist_merge(c, r, b.source_artist_id, b.target_artist_id)
            }),
        )
        .route(
            "/api/organize/artists/merge/execute",
            db_slot_post_j(BUSY_SCAN_OP, |c, r, b: ArtistMergeBody| {
                execute_artist_merge(c, r, b.source_artist_id, b.target_artist_id)
            }),
        )
        .route(
            "/api/organize/items/cross-artist-move/preview",
            db_post_read_j_roots(|c, r, b: CrossArtistMoveBody| {
                preview_cross_artist_move(
                    c,
                    r,
                    &b.item_ids,
                    b.target_artist_id,
                    b.target_subfolder.as_deref(),
                )
            }),
        )
        .route(
            "/api/organize/items/cross-artist-move/execute",
            db_slot_post_j(BUSY_SCAN_OP, |c, r, b: CrossArtistMoveBody| {
                execute_cross_artist_move(
                    c,
                    r,
                    &b.item_ids,
                    b.target_artist_id,
                    b.target_subfolder.as_deref(),
                )
            }),
        )
        .route(
            "/api/sources/compress-cold-storage/async",
            post(api_sources_compress_cold_storage_async),
        )
        .route(
            "/api/sources/compress-cold-storage/jobs",
            db_get_q(|c, q: ListLimitQuery| list_cold_storage_jobs(c, q.limit.unwrap_or(50))),
        )
        .route("/api/gateway/info", get(api_gateway_info))
}

async fn api_sources_compress_cold_storage_async(
    State(state): State<AppState>,
    Json(body): Json<AsyncColdStorageBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let enqueued = state
        .spawn_blocking_write_roots(move |conn, roots| {
            Ok(enqueue_cold_storage_job(
                conn,
                roots,
                &body.item_ids,
                body.artist_id,
                body.archive_name.as_deref(),
            )?)
        })
        .await?;
    let job_snapshot = enqueued.job.clone();
    let _handle = spawn_cold_storage_job(
        Arc::clone(&state.pool),
        state.roots.clone(),
        Arc::clone(&state.scan),
        state.event_bus.clone(),
        enqueued,
    );
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"ok": true, "job": job_snapshot})),
    ))
}

async fn api_gateway_info(
    base_path_ext: Option<Extension<GatewayBasePath>>,
    transport_ext: Option<Extension<GatewayTransport>>,
    identity_ext: Option<Extension<TrustedTrimIdentity>>,
) -> Json<Value> {
    let base_path = base_path_ext
        .map(|Extension(bp)| bp.0)
        .unwrap_or_else(env_gateway_base_path);
    let transport = transport_ext
        .map(|Extension(t)| t)
        .unwrap_or(GatewayTransport::Tcp);
    // Defense in depth: only expose `gateway_user` when transport is verified UnixSocket.
    let gateway_user = match transport {
        GatewayTransport::UnixSocket => identity_ext.map(|Extension(id)| id),
        GatewayTransport::Tcp => None,
    };
    Json(json!({
        "ok": true,
        "base_path": base_path,
        "transport": transport,
        "gateway_user": gateway_user,
    }))
}

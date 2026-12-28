//! HTTP handlers for move candidates, folder renames, artist folder moves, and item bundling.

use std::collections::HashMap;

use super::*;
use crate::route_kit::{
    db_get, db_get_q, db_get_q_roots, db_post_j, db_post_j_roots, db_post_p, db_post_p_roots,
    db_post_q_roots, db_post_read_j_roots, db_put_j, ApiError, ApiResult, BUSY_FILE_OP,
    BUSY_SCAN_OP,
};
use gallery_accel::route_params::{
    ArtistIdRequiredQuery, CandidateQuery, GroupQuery, StatusPageQuery,
};

#[derive(Deserialize)]
struct ArtistIdQuery {
    artist_id: Option<i64>,
}

#[derive(Deserialize)]
struct ArtistFolderMoveBody {
    root_index: usize,
    destination: String,
}

#[derive(Deserialize)]
struct ScanCandidatePayload {
    candidate_id: i64,
}

#[derive(Deserialize)]
struct ScanCandidateApplyMovePayload {
    candidate_id: i64,
    item_id: i64,
    reason: String,
}

#[derive(Deserialize)]
struct MoveCandidatePayload {
    move_candidate_id: i64,
}

#[derive(Deserialize)]
struct FolderErrorArtistsQuery {
    q: Option<String>,
    sort: Option<String>,
    offset: Option<i64>,
    limit: Option<i64>,
}

#[derive(Deserialize)]
struct FolderRenameSettingsBody {
    settings: Value,
    artist_id: Option<i64>,
}

#[derive(Deserialize)]
struct FolderRenameTemplateBody {
    artist_id: i64,
    plan_ids: Option<Vec<i64>>,
    profile_id: Option<String>,
    template: Option<String>,
    index_start: Option<usize>,
}

#[derive(Deserialize)]
pub(super) struct ExecuteBody {
    artist_id: i64,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    plan_ids: Option<Vec<i64>>,
}

#[derive(Deserialize)]
struct AutoBody {
    enabled: bool,
}

#[derive(Deserialize)]
struct FolderTagsByNameBody {
    artist_id: i64,
    #[serde(default)]
    folder: String,
    #[serde(default)]
    tag_names: Vec<String>,
    #[serde(default = "default_mode_add")]
    mode: String,
}

#[derive(Deserialize)]
struct DeleteFolderBody {
    artist_id: i64,
    #[serde(default)]
    folder: String,
}

fn default_mode_add() -> String {
    "add".into()
}

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/move-candidates",
            db_get_q_roots(|c, r, q: CandidateQuery| {
                move_candidates_response(
                    c,
                    r,
                    q.status.as_deref().unwrap_or("pending"),
                    q.hide_grouped.unwrap_or(false),
                    q.limit,
                    q.offset,
                )
            }),
        )
        .route(
            "/api/scan-candidates",
            db_get_q(|c, q: StatusPageQuery| {
                let status = q.status.as_deref().unwrap_or("pending");
                if !matches!(
                    status,
                    "pending" | "candidate" | "new" | "resolved" | "ignored"
                ) {
                    return Err(ApiError::bad_request("invalid scan candidate status"));
                }
                Ok(scan_candidates_response(c, status, q.limit, q.offset)?)
            }),
        )
        .route(
            "/api/move-candidates/groups",
            db_get_q_roots(|c, r, q: GroupQuery| {
                move_candidate_groups_response(
                    c,
                    r,
                    q.status.as_deref().unwrap_or("pending"),
                    q.sample_limit,
                )
            }),
        )
        .route(
            "/api/move-history",
            db_get_q_roots(|c, r, q: StatusPageQuery| {
                move_history_response(c, r, q.status.as_deref(), q.limit, q.offset)
            }),
        )
        .route(
            "/api/folder-renames/auto",
            db_get(folder_rename_auto_response).merge(db_put_j(|c, b: AutoBody| {
                set_folder_rename_auto(c, b.enabled)
            })),
        )
        .route(
            "/api/folder-renames/auto/run",
            db_post_q_roots(|c, r, q: ArtistIdQuery| -> ApiResult<Value> {
                let aid = q
                    .artist_id
                    .ok_or_else(|| ApiError::bad_request("artist_id required"))?;
                Ok(folder_rename_auto_run(c, r, aid)?)
            }),
        )
        .route(
            "/api/artists/{artist_id}/folder-move/preview",
            post(
                |State(s): State<AppState>,
                 Path(aid): Path<i64>,
                 Json(b): Json<ArtistFolderMoveBody>| async move {
                    s.spawn_blocking_json_roots(move |c, r| {
                        Ok(
                            preview_artist_folder_move(c, r, aid, b.root_index, &b.destination)
                                .map_err(to_artist_folder_move_http_error)?,
                        )
                    })
                    .await
                },
            ),
        )
        .route(
            "/api/artists/{artist_id}/folder-move/execute",
            post(
                |State(s): State<AppState>,
                 Path(aid): Path<i64>,
                 Json(b): Json<ArtistFolderMoveBody>| async move {
                    s.spawn_blocking_artist_slot_json(aid, BUSY_SCAN_OP, move |c, r| {
                        let res =
                            execute_artist_folder_move(c, r, aid, b.root_index, &b.destination);
                        if res.is_ok() {
                            invalidate_artists_cache();
                        }
                        Ok(res.map_err(to_artist_folder_move_http_error)?)
                    })
                    .await
                },
            ),
        )
        .route("/api/folders/tags", put(api_update_folder_tags))
        .route(
            "/api/folders/tags-by-name",
            db_put_j(|c, b: FolderTagsByNameBody| {
                update_folder_tags_by_name_response(
                    c,
                    b.artist_id,
                    &b.folder,
                    &b.tag_names,
                    &b.mode,
                )
                .map_err(to_tag_write_http_error)
            }),
        )
        .route(
            "/api/folders/annotate",
            db_post_j_roots(
                |c, r, b: gallery_accel::product_ui::FolderAnnotatePayload| {
                    gallery_accel::product_ui::annotate_folder_response(c, Some(r), b)
                        .map_err(to_tag_write_http_error)
                },
            ),
        )
        .route(
            "/api/folders/delete",
            post(api_delete_folder).delete(api_delete_folder),
        )
        .route(
            "/api/items/bundle",
            post(
                |State(s): State<AppState>,
                 Json(b): Json<gallery_accel::product_ui::BundleItemsPayload>| async move {
                    s.spawn_blocking_artist_slot_json(b.artist_id, BUSY_FILE_OP, move |c, r| {
                        Ok(
                            gallery_accel::product_ui::bundle_items_response(c, Some(r), b)
                                .map_err(to_tag_write_http_error)?,
                        )
                    })
                    .await
                },
            ),
        )
        .route(
            "/api/scan-candidates/resolve-existing",
            db_post_j_roots(|c, r, p: ScanCandidatePayload| {
                resolve_existing_scan_candidate_response_with_roots(c, r, p.candidate_id)
            }),
        )
        .route(
            "/api/scan-candidates/apply-hash-unique",
            db_post_j_roots(|c, r, p: ScanCandidatePayload| {
                apply_hash_unique_scan_candidate_response_with_roots(c, r, p.candidate_id)
            }),
        )
        .route(
            "/api/scan-candidates/apply-move",
            db_post_j_roots(|c, r, p: ScanCandidateApplyMovePayload| {
                apply_scan_candidate_move_response_with_roots(
                    c,
                    r,
                    p.candidate_id,
                    p.item_id,
                    &p.reason,
                )
            }),
        )
        .route(
            "/api/scan-candidates/create-new-item",
            db_post_j_roots(|c, r, p: ScanCandidatePayload| {
                create_new_item_response_with_roots(c, r, p.candidate_id)
            }),
        )
        .route(
            "/api/move-candidates/apply",
            db_post_j_roots(|c, r, p: MoveCandidatePayload| {
                apply_move_candidate_response_with_roots(c, r, p.move_candidate_id)
            }),
        )
        .route(
            "/api/move-candidates/ignore",
            db_post_j(|c, p: MoveCandidatePayload| {
                ignore_move_candidate_response(c, p.move_candidate_id)
            }),
        )
        .route(
            "/api/move-candidates/mark-new",
            db_post_j_roots(|c, r, p: MoveCandidatePayload| {
                gallery_accel::scan_candidates_write::mark_move_candidate_new_response_with_roots(
                    c,
                    r,
                    p.move_candidate_id,
                )
            }),
        )
        .route(
            "/api/move-candidates/{candidate_id}/confirm",
            db_post_p_roots(apply_move_candidate_response_with_roots),
        )
        .route(
            "/api/move-candidates/{candidate_id}/ignore",
            db_post_p(ignore_move_candidate_response),
        )
        .route(
            "/api/move-candidates/{candidate_id}/new",
            db_post_p_roots(
                gallery_accel::scan_candidates_write::mark_move_candidate_new_response_with_roots,
            ),
        )
        .route(
            "/api/move-candidates/auto-resolve",
            db_post_q_roots(|c, r, q: HashMap<String, String>| {
                let limit = q
                    .get("limit")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(DEFAULT_BATCH_ITEM_LIMIT);
                auto_resolve_move_candidates_with_roots(c, r, limit)
            }),
        )
        .route(
            "/api/move-candidates/groups/{old_artist_id}/{new_artist_id}/merge",
            db_post_p_roots(|c, r, (old_id, new_id): (i64, i64)| {
                merge_move_candidate_group_with_roots(c, r, old_id, new_id)
            }),
        )
        .route(
            "/api/folder-renames",
            db_get_q_roots(|c, r, q: ArtistIdQuery| {
                list_folder_renames(c, Some(r), q.artist_id, false)
            }),
        )
        .route(
            "/api/folder-renames/refresh",
            db_post_q_roots(|c, r, q: ArtistIdQuery| {
                list_folder_renames(c, Some(r), q.artist_id, true)
            }),
        )
        .route(
            "/api/folder-renames/error-artists",
            db_get_q(|c, q: FolderErrorArtistsQuery| {
                let sort = if q.sort.as_deref() == Some("count") {
                    "count"
                } else {
                    "recent"
                };
                let offset = q.offset.unwrap_or(0).max(0);
                let limit = q
                    .limit
                    .unwrap_or(DEFAULT_ITEM_PAGE_LIMIT)
                    .clamp(1, MAX_ITEM_PAGE_LIMIT);
                folder_error_artists(c, q.q.as_deref(), Some(sort), offset, limit)
            }),
        )
        .route(
            "/api/folder-renames/settings",
            db_get_q(|c, q: ArtistIdQuery| folder_rename_format_settings(c, q.artist_id)).merge(
                db_put_j(|c, b: FolderRenameSettingsBody| {
                    set_folder_rename_format_settings(c, &b.settings, b.artist_id)
                }),
            ),
        )
        .route(
            "/api/folder-renames/preview",
            db_post_read_j_roots(|c, r, b: FolderRenameTemplateBody| {
                preview_folder_rename_template(
                    c,
                    r,
                    b.artist_id,
                    b.plan_ids.as_deref(),
                    b.profile_id.as_deref(),
                    b.template.as_deref(),
                    b.index_start,
                )
            }),
        )
        .route(
            "/api/folder-renames/apply-template",
            db_post_j_roots(|c, r, b: FolderRenameTemplateBody| {
                apply_folder_rename_template(
                    c,
                    r,
                    b.artist_id,
                    b.plan_ids.as_deref(),
                    b.profile_id.as_deref(),
                    b.template.as_deref(),
                    b.index_start,
                )
            }),
        )
        .route(
            "/api/folder-renames/execute",
            post(api_folder_renames_execute),
        )
        .route(
            "/api/folder-renames/execute-all",
            post(api_folder_renames_execute_all),
        )
        .route(
            "/api/folder-renames/plans/{plan_id}/recheck",
            db_post_p_roots(recheck_plan),
        )
        .route(
            "/api/folder-renames/plans/{plan_id}/reconfirm",
            db_post_p_roots(reconfirm_plan),
        )
        .route(
            "/api/folder-renames/plans/{plan_id}/unconfirm",
            db_post_p(unconfirm_plan),
        )
        .route(
            "/api/folder-renames/confirm-all",
            db_post_j_roots(|c, r, b: ArtistIdRequiredQuery| {
                confirm_all_artist_plans(c, r, b.artist_id)
            }),
        )
        .route(
            "/api/folder-renames/unconfirm-all",
            db_post_j(|c, b: ArtistIdRequiredQuery| unconfirm_all_artist_plans(c, b.artist_id)),
        )
        .route(
            "/api/folder-renames/plans/{plan_id}/undo",
            post(api_folder_rename_plan_undo),
        )
}

async fn api_folder_rename_plan_undo(
    State(state): State<AppState>,
    Path(plan_id): Path<i64>,
) -> ApiResult {
    state.require_writes()?;
    let artist_id = state
        .spawn_blocking_read(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT artist_id FROM folder_rename_plans WHERE id = ?1",
                    [plan_id],
                    |r| r.get::<_, Option<i64>>(0),
                )
                .optional()?
                .flatten()
                .filter(|&id| id > 0))
        })
        .await?;
    let work = move |conn: &rusqlite::Connection, roots: &MediaRoots| {
        Ok(undo_folder_rename_plan(conn, roots, plan_id)
            .map_err(to_folder_rename_undo_http_error)?)
    };
    match artist_id {
        Some(aid) => {
            state
                .spawn_blocking_artist_slot_json(aid, BUSY_SCAN_OP, work)
                .await
        }
        None => state.spawn_blocking_slot_json(BUSY_SCAN_OP, work).await,
    }
}

async fn api_folder_renames_execute(
    State(state): State<AppState>,
    Json(body): Json<ExecuteBody>,
) -> ApiResult {
    state.require_writes()?;
    if body
        .plan_ids
        .as_ref()
        .is_some_and(|ids| ids.iter().any(|&id| id <= 0))
    {
        return Err(ApiError::bad_request("plan_ids must be positive"));
    }
    state
        .spawn_blocking_artist_slot_json(body.artist_id, BUSY_SCAN_OP, move |conn, roots| {
            Ok(
                gallery_accel::folder_archive::execute_folder_renames_selected(
                    conn,
                    roots,
                    body.artist_id,
                    body.plan_ids.as_deref(),
                    body.dry_run,
                )?,
            )
        })
        .await
}

async fn api_folder_renames_execute_all(State(state): State<AppState>) -> ApiResult {
    state
        .spawn_blocking_slot_json(BUSY_SCAN_OP, |conn, roots| {
            Ok(run_folder_rename_all_now(conn, roots)?)
        })
        .await
}

async fn api_update_folder_tags(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    state.require_writes()?;
    let artist_id = q
        .get("artist_id")
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| ApiError::bad_request("artist_id required"))?;
    let folder = q.get("folder").cloned().unwrap_or_default();
    let mode = q.get("mode").cloned().unwrap_or_else(|| "add".into());
    let tag_ids: Vec<i64> = q
        .get("tag_ids")
        .map(|s| s.split(',').filter_map(|p| p.trim().parse().ok()).collect())
        .unwrap_or_default();
    state
        .spawn_blocking_json(move |conn| {
            Ok(
                update_folder_tags_response(conn, artist_id, &folder, &tag_ids, &mode)
                    .map_err(to_tag_write_http_error)?,
            )
        })
        .await
}

async fn api_delete_folder(
    State(state): State<AppState>,
    Json(body): Json<DeleteFolderBody>,
) -> ApiResult {
    state
        .spawn_blocking_artist_slot_json(body.artist_id, BUSY_FILE_OP, move |conn, roots| {
            Ok(delete_folder_to_recycle(
                conn,
                roots,
                body.artist_id,
                &body.folder,
            )?)
        })
        .await
}

pub(super) fn to_folder_rename_undo_http_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
    let known = [
        "plan_not_found",
        "plan_not_executed",
        "artist_missing",
        "target_missing",
        "target_not_directory",
        "source_exists",
        "stale_state",
        "outside_artist",
    ]
    .into_iter()
    .find(|&code| message == code);
    match known {
        Some("plan_not_found") => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "reason": "plan_not_found", "message": "plan_not_found"})),
        ),
        Some(code) => (
            StatusCode::CONFLICT,
            Json(json!({"ok": false, "reason": code, "message": code})),
        ),
        None => {
            log_error!("folder rename undo failed: {error:#}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(
                    json!({"ok": false, "reason": "undo_failed", "message": "internal server error"}),
                ),
            )
        }
    }
}

pub(super) fn to_artist_folder_move_http_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
    let status = match message.as_str() {
        "artist not found" | "media root not found" | "directory not found" => {
            Some(StatusCode::NOT_FOUND)
        }
        "destination folder must be relative"
        | "destination folder contains an invalid segment"
        | "directory path must be relative"
        | "directory path contains an invalid segment"
        | "destination cannot be the source or inside it"
        | "directory entry contains a NUL byte" => Some(StatusCode::BAD_REQUEST),
        "directory escapes the configured media root"
        | "destination escapes the configured media root"
        | "artist source is outside configured media roots"
        | "copy fallback path escaped configured media roots" => Some(StatusCode::FORBIDDEN),
        "media root directory is missing"
        | "artist source directory is missing"
        | "a pending artist move intent already exists; restart the service to reconcile it first"
        | "artist folder move has a target or indexed path conflict"
        | "source entry is not a regular file" => Some(StatusCode::CONFLICT),
        _ => None,
    };
    if let Some(code) = status {
        return ApiError::new(code, message).into_tuple();
    }
    if message.starts_with("destination appeared between preview and execute") {
        log_error!("artist folder move conflict: {error:#}");
        return ApiError::conflict(
            "destination appeared between preview and execute; refusing to proceed",
        )
        .into_tuple();
    }
    if message.starts_with("unsupported filesystem entry ") {
        log_error!("artist folder move unsupported entry: {error:#}");
        return ApiError::unprocessable("unsupported filesystem entry").into_tuple();
    }
    ApiError::internal(error).into_tuple()
}

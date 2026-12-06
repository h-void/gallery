//! HTTP handlers for move candidates, folder renames, artist folder moves, and item bundling.

use super::*;

pub(super) async fn api_move_candidates(
    State(state): State<AppState>,
    Query(query): Query<CandidateQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        move_candidates_response(
            &conn,
            &roots,
            query.status.as_deref().unwrap_or("pending"),
            query.hide_grouped.unwrap_or(false),
            query.limit,
            query.offset,
        )
        .map(Json)
        .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_scan_candidates(
    State(state): State<AppState>,
    Query(query): Query<ScanCandidateQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let status = query.status.as_deref().unwrap_or("pending").to_string();
    if !matches!(
        status.as_str(),
        "pending" | "candidate" | "new" | "resolved" | "ignored"
    ) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid scan candidate status"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        scan_candidates_response(&conn, &status, query.limit, query.offset)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_move_candidate_groups(
    State(state): State<AppState>,
    Query(query): Query<GroupQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        move_candidate_groups_response(
            &conn,
            &roots,
            query.status.as_deref().unwrap_or("pending"),
            query.sample_limit,
        )
        .map(Json)
        .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_move_history(
    State(state): State<AppState>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        move_history_response(
            &conn,
            &roots,
            query.status.as_deref(),
            query.limit,
            query.offset,
        )
        .map(Json)
        .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_folder_rename_auto(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        folder_rename_auto_response(&conn)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_folder_rename_auto_run(
    State(state): State<AppState>,
    Query(q): Query<ArtistIdQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let artist_id = q.artist_id.ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "artist_id required"})),
        )
    })?;
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        folder_rename_auto_run(&conn, &roots, artist_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct ArtistFolderMoveBody {
    root_index: usize,
    destination: String,
}
pub(super) async fn api_artist_folder_move_preview(
    State(state): State<AppState>,
    Path(artist_id): Path<i64>,
    Json(body): Json<ArtistFolderMoveBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        preview_artist_folder_move(&conn, &roots, artist_id, body.root_index, &body.destination)
            .map(Json)
            .map_err(to_artist_folder_move_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_artist_folder_move_execute(
    State(state): State<AppState>,
    Path(artist_id): Path<i64>,
    Json(body): Json<ArtistFolderMoveBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let Some(guard) = state.scan.try_claim() else {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "a scan or file operation is already running"})),
        ));
    };
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let conn = pool.get().map_err(to_http_error)?;
        let res = execute_artist_folder_move(
            &conn,
            &roots,
            artist_id,
            body.root_index,
            &body.destination,
        );
        if res.is_ok() {
            invalidate_artists_cache();
        }
        res.map(Json).map_err(to_artist_folder_move_http_error)
    })
    .await;
    result.map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct ScanCandidatePayload {
    candidate_id: i64,
}
#[derive(serde::Deserialize)]
pub(super) struct ScanCandidateApplyMovePayload {
    candidate_id: i64,
    item_id: i64,
    reason: String,
}
#[derive(serde::Deserialize)]
pub(super) struct MoveCandidatePayload {
    move_candidate_id: i64,
}
pub(super) async fn api_resolve_existing_scan_candidate(
    State(state): State<AppState>,
    Json(payload): Json<ScanCandidatePayload>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write mode not enabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        resolve_existing_scan_candidate_response_with_roots(&conn, &roots, payload.candidate_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_apply_hash_unique_scan_candidate(
    State(state): State<AppState>,
    Json(payload): Json<ScanCandidatePayload>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write mode not enabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        apply_hash_unique_scan_candidate_response_with_roots(&conn, &roots, payload.candidate_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_apply_scan_candidate_move(
    State(state): State<AppState>,
    Json(payload): Json<ScanCandidateApplyMovePayload>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write mode not enabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        apply_scan_candidate_move_response_with_roots(
            &conn,
            &roots,
            payload.candidate_id,
            payload.item_id,
            &payload.reason,
        )
        .map(Json)
        .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_create_new_item_scan_candidate(
    State(state): State<AppState>,
    Json(payload): Json<ScanCandidatePayload>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write mode not enabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        create_new_item_response_with_roots(&conn, &roots, payload.candidate_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_apply_move_candidate(
    State(state): State<AppState>,
    Json(payload): Json<MoveCandidatePayload>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write mode not enabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        apply_move_candidate_response_with_roots(&conn, &roots, payload.move_candidate_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_ignore_move_candidate(
    State(state): State<AppState>,
    Json(payload): Json<MoveCandidatePayload>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write mode not enabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        ignore_move_candidate_response(&conn, payload.move_candidate_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_mark_move_candidate_new(
    State(state): State<AppState>,
    Json(payload): Json<MoveCandidatePayload>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write mode not enabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        crate::scan_candidates_write::mark_move_candidate_new_response_with_roots(
            &conn,
            &roots,
            payload.move_candidate_id,
        )
        .map(Json)
        .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct ArtistIdQuery {
    artist_id: Option<i64>,
}
pub(super) async fn api_folder_renames_list(
    State(state): State<AppState>,
    Query(q): Query<ArtistIdQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        list_folder_renames(&conn, Some(&roots), q.artist_id, false)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
/// Explicit refresh: auto-discover plans and recompute targets for one artist,
/// then return the list. Mutating work lives behind POST and the write gate so
/// the GET list endpoint stays read-only.
pub(super) async fn api_folder_renames_refresh(
    State(state): State<AppState>,
    Query(q): Query<ArtistIdQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        list_folder_renames(&conn, Some(&roots), q.artist_id, true)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct FolderErrorArtistsQuery {
    q: Option<String>,
    sort: Option<String>,
    offset: Option<i64>,
    limit: Option<i64>,
}
pub(super) async fn api_folder_rename_error_artists(
    State(state): State<AppState>,
    Query(q): Query<FolderErrorArtistsQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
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
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        folder_error_artists(&conn, q.q.as_deref(), Some(sort), offset, limit)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct FolderRenameSettingsBody {
    settings: Value,
    artist_id: Option<i64>,
}
pub(super) async fn api_folder_renames_settings(
    State(state): State<AppState>,
    Query(q): Query<ArtistIdQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        folder_rename_format_settings(&conn, q.artist_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_folder_renames_settings_put(
    State(state): State<AppState>,
    Json(body): Json<FolderRenameSettingsBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error":"write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        set_folder_rename_format_settings(&conn, &body.settings, body.artist_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct FolderRenameTemplateBody {
    artist_id: i64,
    plan_ids: Option<Vec<i64>>,
    profile_id: Option<String>,
    template: Option<String>,
    index_start: Option<usize>,
}
pub(super) async fn api_folder_renames_preview(
    State(state): State<AppState>,
    Json(body): Json<FolderRenameTemplateBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        preview_folder_rename_template(
            &conn,
            &roots,
            body.artist_id,
            body.plan_ids.as_deref(),
            body.profile_id.as_deref(),
            body.template.as_deref(),
            body.index_start,
        )
        .map(Json)
        .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_folder_renames_apply_template(
    State(state): State<AppState>,
    Json(body): Json<FolderRenameTemplateBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error":"write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        apply_folder_rename_template(
            &conn,
            &roots,
            body.artist_id,
            body.plan_ids.as_deref(),
            body.profile_id.as_deref(),
            body.template.as_deref(),
            body.index_start,
        )
        .map(Json)
        .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct ExecuteBody {
    artist_id: i64,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    plan_ids: Option<Vec<i64>>,
}
pub(super) async fn api_folder_renames_execute(
    State(state): State<AppState>,
    Json(body): Json<ExecuteBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error":"write capability is disabled"})),
        ));
    }
    if let Some(ref ids) = body.plan_ids {
        if ids.iter().any(|id| *id <= 0) {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "plan_ids must be positive"})),
            ));
        }
    }
    let Some(guard) = state.scan.try_claim() else {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "a scan or file operation is already running"})),
        ));
    };
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let conn = pool.get().map_err(to_http_error)?;
        gallery_accel::folder_archive::execute_folder_renames_selected(
            &conn,
            &roots,
            body.artist_id,
            body.plan_ids.as_deref(),
            body.dry_run,
        )
        .map(Json)
        .map_err(to_http_error)
    })
    .await;
    result.map_err(blocking_http_error)?
}
pub(super) async fn api_folder_renames_execute_all(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error":"write capability is disabled"})),
        ));
    }
    let Some(guard) = state.scan.try_claim() else {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "a scan or file operation is already running"})),
        ));
    };
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let conn = pool.get().map_err(to_http_error)?;
        run_folder_rename_all_now(&conn, &roots)
            .map(Json)
            .map_err(to_http_error)
    })
    .await;
    result.map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct AutoBody {
    enabled: bool,
}
pub(super) async fn api_folder_renames_auto_put(
    State(state): State<AppState>,
    Json(body): Json<AutoBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error":"write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        set_folder_rename_auto(&conn, body.enabled)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_folder_plan_recheck(
    State(state): State<AppState>,
    Path(plan_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error":"write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        recheck_plan(&conn, &roots, plan_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_folder_plan_reconfirm(
    State(state): State<AppState>,
    Path(plan_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error":"write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        reconfirm_plan(&conn, &roots, plan_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_folder_plan_unconfirm(
    State(state): State<AppState>,
    Path(plan_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error":"write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        unconfirm_plan(&conn, plan_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct FolderBatchConfirmBody {
    artist_id: i64,
}
pub(super) async fn api_folder_plans_confirm_all(
    State(state): State<AppState>,
    Json(body): Json<FolderBatchConfirmBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error":"write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        confirm_all_artist_plans(&conn, &roots, body.artist_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_folder_plans_unconfirm_all(
    State(state): State<AppState>,
    Json(body): Json<FolderBatchConfirmBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error":"write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        unconfirm_all_artist_plans(&conn, body.artist_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_folder_plan_undo(
    State(state): State<AppState>,
    Path(plan_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error":"write capability is disabled"})),
        ));
    }
    let Some(guard) = state.scan.try_claim() else {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "a scan or file operation is already running"})),
        ));
    };
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let conn = pool.get().map_err(to_http_error)?;
        undo_folder_rename_plan(&conn, &roots, plan_id)
            .map(Json)
            .map_err(to_folder_rename_undo_http_error)
    })
    .await;
    result.map_err(blocking_http_error)?
}
pub(super) async fn api_move_auto_resolve(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let limit = q
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_BATCH_ITEM_LIMIT);
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        auto_resolve_move_candidates_with_roots(&conn, &roots, limit)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_move_group_merge(
    State(state): State<AppState>,
    Path((old_artist_id, new_artist_id)): Path<(i64, i64)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        merge_move_candidate_group_with_roots(&conn, &roots, old_artist_id, new_artist_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_update_folder_tags(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let artist_id = q
        .get("artist_id")
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "artist_id required"})),
            )
        })?;
    let folder = q.get("folder").cloned().unwrap_or_default();
    let mode = q.get("mode").cloned().unwrap_or_else(|| "add".into());
    let tag_ids: Vec<i64> = q
        .get("tag_ids")
        .map(|s| s.split(',').filter_map(|p| p.trim().parse().ok()).collect())
        .unwrap_or_default();
    let conn_pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = conn_pool.get().map_err(to_http_error)?;
        update_folder_tags_response(&conn, artist_id, &folder, &tag_ids, &mode)
            .map(Json)
            .map_err(to_tag_write_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct FolderTagsByNameBody {
    artist_id: i64,
    #[serde(default)]
    folder: String,
    #[serde(default)]
    tag_names: Vec<String>,
    #[serde(default = "default_mode_add")]
    mode: String,
}
pub(super) fn default_mode_add() -> String {
    "add".into()
}
pub(super) async fn api_update_folder_tags_by_name(
    State(state): State<AppState>,
    Json(body): Json<FolderTagsByNameBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        update_folder_tags_by_name_response(
            &conn,
            body.artist_id,
            &body.folder,
            &body.tag_names,
            &body.mode,
        )
        .map(Json)
        .map_err(to_tag_write_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_annotate_folder(
    State(state): State<AppState>,
    Json(body): Json<gallery_accel::product_ui::FolderAnnotatePayload>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        gallery_accel::product_ui::annotate_folder_response(&conn, Some(&roots), body)
            .map(Json)
            .map_err(to_tag_write_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct DeleteFolderBody {
    artist_id: i64,
    #[serde(default)]
    folder: String,
}
pub(super) async fn api_delete_folder(
    State(state): State<AppState>,
    Json(body): Json<DeleteFolderBody>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let Some(guard) = state.scan.try_claim() else {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "another file operation is running"})),
        ));
    };
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let _slot = guard;
        let conn = pool.get().map_err(to_http_error)?;
        delete_folder_to_recycle(&conn, &roots, body.artist_id, &body.folder)
            .map(Json)
            .map_err(|(c, v)| (c, Json(v)))
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_bundle_items(
    State(state): State<AppState>,
    Json(body): Json<gallery_accel::product_ui::BundleItemsPayload>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    let Some(guard) = state.scan.try_claim() else {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "another file operation is running"})),
        ));
    };
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let _slot = guard;
        let conn = pool.get().map_err(to_http_error)?;
        gallery_accel::product_ui::bundle_items_response(&conn, Some(&roots), body)
            .map(Json)
            .map_err(to_tag_write_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) fn to_folder_rename_undo_http_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
    let reason = [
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
    .find(|reason| message == *reason);
    match reason {
        Some("plan_not_found") => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "ok": false,
                "reason": "plan_not_found",
                "message": "plan_not_found",
            })),
        ),
        Some(code) => (
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "reason": code,
                "message": code,
            })),
        ),
        None => {
            log_error!("folder rename undo failed: {error:#}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "ok": false,
                    "reason": "undo_failed",
                    "message": "internal server error",
                })),
            )
        }
    }
}
pub(super) fn to_artist_folder_move_http_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
    if matches!(
        message.as_str(),
        "artist not found" | "media root not found" | "directory not found"
    ) {
        return (StatusCode::NOT_FOUND, Json(json!({"error": message})));
    }
    if matches!(
        message.as_str(),
        "destination folder must be relative"
            | "destination folder contains an invalid segment"
            | "directory path must be relative"
            | "directory path contains an invalid segment"
            | "destination cannot be the source or inside it"
            | "directory entry contains a NUL byte"
    ) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": message})));
    }
    if matches!(
        message.as_str(),
        "directory escapes the configured media root"
            | "destination escapes the configured media root"
            | "artist source is outside configured media roots"
            | "copy fallback path escaped configured media roots"
    ) {
        return (StatusCode::FORBIDDEN, Json(json!({"error": message})));
    }
    if matches!(
        message.as_str(),
        "media root directory is missing"
            | "artist source directory is missing"
            | "a pending artist move intent already exists; restart the service to reconcile it first"
            | "artist folder move has a target or indexed path conflict"
            | "source entry is not a regular file"
    ) {
        return (StatusCode::CONFLICT, Json(json!({"error": message})));
    }
    if message.starts_with("destination appeared between preview and execute") {
        log_error!("artist folder move conflict: {error:#}");
        return (
            StatusCode::CONFLICT,
            Json(
                json!({"error": "destination appeared between preview and execute; refusing to proceed"}),
            ),
        );
    }
    if message.starts_with("unsupported filesystem entry ") {
        log_error!("artist folder move unsupported entry: {error:#}");
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "unsupported filesystem entry"})),
        );
    }
    to_http_error(error)
}
pub(super) async fn api_confirm_move_candidate_public(
    State(state): State<AppState>,
    Path(candidate_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write mode not enabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        apply_move_candidate_response_with_roots(&conn, &roots, candidate_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_ignore_move_candidate_public(
    State(state): State<AppState>,
    Path(candidate_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write mode not enabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        ignore_move_candidate_response(&conn, candidate_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_mark_move_candidate_new_public(
    State(state): State<AppState>,
    Path(candidate_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write mode not enabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        crate::scan_candidates_write::mark_move_candidate_new_response_with_roots(
            &conn,
            &roots,
            candidate_id,
        )
        .map(Json)
        .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}

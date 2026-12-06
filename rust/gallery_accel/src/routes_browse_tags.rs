//! HTTP handlers for artists, folders, gallery items, tags, favorites, and item metadata.

use super::*;

pub(super) async fn api_artists(
    State(state): State<AppState>,
) -> Result<Response, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    let body = tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        crate::artists::artists_response_bytes(&conn).map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)??;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .map_err(|err| to_http_error(err.into()))
}
pub(super) async fn api_duplicate_artists(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        duplicate_artists_response(&conn, &roots)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_artist_stats(
    State(state): State<AppState>,
    Path(artist_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        artist_stats_response(&conn, artist_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_artist_detail(
    State(state): State<AppState>,
    Path(artist_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        artist_detail_response(&conn, artist_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_media_roots(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "roots": state.roots.roots.iter().enumerate().map(|(index, path)| json!({
            "index": index,
            "path": path,
            "label": state.roots.labels.get(index).unwrap_or(path),
        })).collect::<Vec<_>>()
    }))
}
#[derive(serde::Deserialize)]
pub(super) struct MediaRootDirectoriesQuery {
    root_index: usize,
    path: Option<String>,
}
pub(super) async fn api_media_root_directories(
    State(state): State<AppState>,
    Query(query): Query<MediaRootDirectoriesQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let roots = state.roots.clone();
    let path = query.path.unwrap_or_default();
    tokio::task::spawn_blocking(move || {
        list_media_root_directories(&roots, query.root_index, &path)
    })
    .await
    .map_err(blocking_http_error)?
    .map(Json)
    .map_err(to_artist_folder_move_http_error)
}
#[derive(serde::Deserialize)]
pub(super) struct ArtistProfileLinkBody {
    kind: String,
    platform: Option<String>,
    url: String,
}
pub(super) async fn api_artist_profile_links(
    State(state): State<AppState>,
    Path(artist_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        artist_profile_links_response(&conn, artist_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_create_artist_profile_link(
    State(state): State<AppState>,
    Path(artist_id): Path<i64>,
    Json(body): Json<ArtistProfileLinkBody>,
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
        create_artist_profile_link(
            &conn,
            artist_id,
            &body.kind,
            body.platform.as_deref().unwrap_or_default(),
            &body.url,
        )
        .map(Json)
        .map_err(to_artist_profile_link_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_delete_artist_profile_link(
    State(state): State<AppState>,
    Path((artist_id, link_id)): Path<(i64, i64)>,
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
        delete_artist_profile_link(&conn, artist_id, link_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_artist_links(
    State(state): State<AppState>,
    Path(artist_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        artist_links_response(&conn, artist_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_artist_links_reindex(
    State(state): State<AppState>,
    Path(artist_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        ));
    }
    if !state.capabilities.allows_media() {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({"error": "media capability is disabled"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    let roots = state.roots.clone();
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        reindex_artist_links(&conn, &roots, artist_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_artist_references(
    State(state): State<AppState>,
    Path(artist_id): Path<i64>,
    Query(query): Query<ReferenceQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        artist_references_response(&conn, artist_id, query.limit)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_folder_paths(
    State(state): State<AppState>,
    Path(artist_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        folder_paths_response(&conn, artist_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_folders(
    State(state): State<AppState>,
    Query(query): Query<FoldersQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        folders_response(&conn, query.artist_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_item_detail(
    State(state): State<AppState>,
    Path(item_id): Path<i64>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        item_detail_response(&conn, item_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_items_page(
    State(state): State<AppState>,
    Query(query): Query<ItemsQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let global_search = query.artist_id.is_none()
        && (query
            .search
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_some()
            || query.favorite_only.unwrap_or(false)
            || query
                .tags
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .is_some());
    if query.cursor.is_some() && (!global_search || query.offset.is_some()) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "cursor requires global search without offset"})),
        ));
    }
    let cursor_requested = query.cursor.is_some();
    // Ordering an unscoped page sorts the whole library before it can return
    // the first 50 rows, and `pool.get()` can wait for a free connection.
    // Both would otherwise run on an async worker and stall unrelated routes.
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        let (limit, offset) = gallery_accel::normalize_pagination(query.limit, query.offset);
        let media_type = if query.archive_only.unwrap_or(false) {
            Some("archive".to_string())
        } else {
            query.media_type.clone()
        };
        let use_cursor = global_search && (query.cursor.is_some() || query.offset.is_none());
        let undated = query.undated.or(query.missing_date);
        let result = if use_cursor {
            items_page_cursor_query_response_with_undated(
                &conn,
                query.artist_id,
                Some(limit),
                Some(offset),
                query.sort.as_deref(),
                media_type.as_deref(),
                query.folder.as_deref(),
                query.date_from.as_deref(),
                query.date_to.as_deref(),
                query.image_only,
                query.untagged,
                query.tag_id,
                query.duplicates_only,
                query.tags.as_deref(),
                query.search.as_deref(),
                query.search_tags_only.unwrap_or(false),
                query.favorite_only,
                query.inbox,
                undated,
                query.cursor.as_deref(),
            )
        } else {
            items_page_query_response_with_undated(
                &conn,
                query.artist_id,
                Some(limit),
                Some(offset),
                query.sort.as_deref(),
                media_type.as_deref(),
                query.folder.as_deref(),
                query.date_from.as_deref(),
                query.date_to.as_deref(),
                query.image_only,
                query.untagged,
                query.tag_id,
                query.duplicates_only,
                query.tags.as_deref(),
                query.search.as_deref(),
                query.search_tags_only.unwrap_or(false),
                query.favorite_only,
                query.inbox,
                undated,
            )
        };
        result.map_err(|error| {
            if cursor_requested && error.to_string().starts_with("invalid cursor") {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": error.to_string()})),
                )
            } else {
                to_http_error(error)
            }
        })
    })
    .await
    .map_err(blocking_http_error)?
    .map(Json)
}
pub(super) async fn api_tags(
    State(state): State<AppState>,
    Query(query): Query<TagsQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        tags_response(&conn, query.artist_id)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct TagCreateInput {
    artist_id: Option<i64>,
    name: Option<String>,
}
#[derive(serde::Deserialize)]
pub(super) struct ItemTagsPayload {
    artist_id: i64,
    item_ids: Vec<i64>,
    tag_ids: Vec<i64>,
    mode: String,
}
#[derive(serde::Deserialize)]
pub(super) struct FavoritePayload {
    favorite: bool,
}
pub(super) async fn api_set_item_favorite(
    State(state): State<AppState>,
    Path(item_id): Path<i64>,
    Json(payload): Json<FavoritePayload>,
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
        let result =
            set_item_favorite_response(&conn, item_id, payload.favorite).map_err(to_http_error)?;
        if result.is_null() {
            Err((
                StatusCode::NOT_FOUND,
                Json(json!({"error": "item not found"})),
            ))
        } else {
            Ok(Json(result))
        }
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct HashTagPropagationPayload {
    item_ids: Vec<i64>,
}
#[derive(serde::Deserialize)]
pub(super) struct ItemDateUpdatePayload {
    artist_id: i64,
    item_ids: Vec<i64>,
    #[serde(default)]
    manual_date: Option<String>,
}
pub(super) async fn api_update_item_dates(
    State(state): State<AppState>,
    Json(payload): Json<ItemDateUpdatePayload>,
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
        update_item_dates_response(
            &conn,
            payload.artist_id,
            &payload.item_ids,
            payload.manual_date.as_deref(),
        )
        .map(Json)
        .map_err(to_tag_write_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_create_tag(
    State(state): State<AppState>,
    Query(query): Query<TagCreateInput>,
    payload: Result<Json<TagCreateInput>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.capabilities.allows_writes() {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write mode not enabled"})),
        ));
    }
    let (artist_id, name) = match (query.artist_id, query.name) {
        (Some(artist_id), Some(name)) => (artist_id, name),
        _ => match payload {
            Ok(Json(TagCreateInput {
                artist_id: Some(artist_id),
                name: Some(name),
            })) => (artist_id, name),
            _ => {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "artist_id and name are required"})),
                ));
            }
        },
    };
    if name.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "tag name must not be empty"})),
        ));
    }
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        create_tag(&conn, artist_id, &name)
            .map(Json)
            .map_err(to_tag_write_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_propagate_hash_tags(
    State(state): State<AppState>,
    Json(payload): Json<HashTagPropagationPayload>,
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
        propagate_hash_tags_response(&conn, &payload.item_ids)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_update_item_tags(
    State(state): State<AppState>,
    Json(payload): Json<ItemTagsPayload>,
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
        update_item_tags_response(
            &conn,
            payload.artist_id,
            &payload.item_ids,
            &payload.tag_ids,
            &payload.mode,
        )
        .map(Json)
        .map_err(to_tag_write_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct ItemTagsByNamePayload {
    item_ids: Vec<i64>,
    tag_names: Vec<String>,
    #[serde(default = "default_tag_mode")]
    mode: String,
}
pub(super) fn default_tag_mode() -> String {
    "add".to_string()
}
pub(super) async fn api_update_item_tags_by_name(
    State(state): State<AppState>,
    Json(payload): Json<ItemTagsByNamePayload>,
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
        update_item_tags_by_name_response(
            &conn,
            &payload.item_ids,
            &payload.tag_names,
            &payload.mode,
        )
        .map(Json)
        .map_err(to_tag_write_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct UpdateTagPayload {
    artist_id: i64,
    name: Option<String>,
    sort_order: Option<i64>,
}
pub(super) async fn api_update_tag(
    State(state): State<AppState>,
    Path(tag_id): Path<i64>,
    Json(payload): Json<UpdateTagPayload>,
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
        match update_tag(
            &conn,
            payload.artist_id,
            tag_id,
            payload.name.as_deref(),
            payload.sort_order,
        )
        .map_err(to_tag_write_http_error)?
        {
            Some(result) => Ok(Json(result)),
            None => Err((
                StatusCode::NOT_FOUND,
                Json(json!({"error": "tag not found"})),
            )),
        }
    })
    .await
    .map_err(blocking_http_error)?
}
#[derive(serde::Deserialize)]
pub(super) struct DeleteTagQuery {
    artist_id: i64,
}
pub(super) async fn api_delete_tag(
    State(state): State<AppState>,
    Path(tag_id): Path<i64>,
    Query(query): Query<DeleteTagQuery>,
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
        let tag_result = delete_tag(&conn, query.artist_id, tag_id).map_err(to_http_error)?;
        match tag_result {
            Some(result) => Ok(Json(result)),
            None => Err((
                StatusCode::NOT_FOUND,
                Json(json!({"error": "tag not found"})),
            )),
        }
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) async fn api_tag_search(
    State(state): State<AppState>,
    Query(query): Query<TagSearchQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // The item_count rollup joins item_tags x items for every matched tag. One
    // call against the whole library blocked an async worker for seconds and
    // stalled unrelated requests, so keep it on the blocking pool like the
    // other aggregate endpoints below.
    let pool = Arc::clone(&state.pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get().map_err(to_http_error)?;
        tag_search_response(&conn, query.artist_id, query.search.as_deref(), query.limit)
            .map(Json)
            .map_err(to_http_error)
    })
    .await
    .map_err(blocking_http_error)?
}
pub(super) fn to_tag_write_http_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
    // User-input errors answer 400 with the message intact: a caller that sends
    // an empty folder or an unparseable date must see what was wrong, not a
    // generic 500 that reads like a server fault.
    let status = if message == "artist not found" {
        StatusCode::NOT_FOUND
    } else if matches!(
        message.as_str(),
        "tag name must not be empty"
            | "Bad mode"
            | "artist_id must be positive"
            | "folder must not be empty"
            | "folder has no items or does not exist"
            | "invalid target_folder path"
            | "target folder must be within artist directory"
            | "item_ids must not be empty"
            | "item_ids must be positive"
            | "item_ids must not contain duplicates"
            | "too many item_ids"
    ) || message.starts_with("invalid date: ")
        || message.starts_with("target name exhausted")
        || message.ends_with("item(s) do not exist or belong to this artist")
    {
        StatusCode::BAD_REQUEST
    } else {
        return to_http_error(error);
    };
    (status, Json(json!({"error": message})))
}
pub(super) fn to_artist_profile_link_http_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
    if message == "artist not found" {
        return (StatusCode::NOT_FOUND, Json(json!({"error": message})));
    }
    if message == "link kind must be social or subscription"
        || message.starts_with("URL ")
        || message.starts_with("platform ")
    {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": message})));
    }
    to_http_error(error)
}

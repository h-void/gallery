//! HTTP handlers for artists, folders, gallery items, tags, favorites, and item metadata.

use super::organize::to_artist_folder_move_http_error;
use super::*;
use crate::route_kit::{
    db_del_p, db_del_pq, db_get_p, db_get_pq, db_get_q, db_post_j, db_post_pj, db_put_j, db_put_pj,
    ApiError, ApiResponse, ApiResult,
};
use gallery_accel::route_params::{ArtistIdRequiredQuery, ItemsQuery, LimitQuery, TagSearchQuery};

#[derive(Deserialize)]
struct MediaRootDirectoriesQuery {
    root_index: usize,
    path: Option<String>,
}

#[derive(Deserialize)]
struct ArtistProfileLinkBody {
    kind: String,
    platform: Option<String>,
    url: String,
}

#[derive(Deserialize)]
struct TagCreateInput {
    artist_id: Option<i64>,
    name: Option<String>,
}

#[derive(Deserialize)]
struct ItemTagsPayload {
    artist_id: i64,
    item_ids: Vec<i64>,
    tag_ids: Vec<i64>,
    mode: String,
}

#[derive(Deserialize)]
struct FavoritePayload {
    favorite: bool,
}

#[derive(Deserialize)]
struct HashTagPropagationPayload {
    item_ids: Vec<i64>,
}

#[derive(Deserialize)]
struct ItemDateUpdatePayload {
    artist_id: i64,
    item_ids: Vec<i64>,
    #[serde(default)]
    manual_date: Option<String>,
}

#[derive(Deserialize)]
struct ItemTagsByNamePayload {
    item_ids: Vec<i64>,
    tag_names: Vec<String>,
    #[serde(default = "default_tag_mode")]
    mode: String,
}

#[derive(Deserialize)]
struct UpdateTagPayload {
    artist_id: i64,
    name: Option<String>,
    sort_order: Option<i64>,
}

fn default_tag_mode() -> String {
    "add".to_string()
}

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/artists/duplicates",
            get(|State(s): State<AppState>| async move {
                s.spawn_blocking_json_roots(|c, r| Ok(duplicate_artists_response(c, r)?))
                    .await
            }),
        )
        .route(
            "/api/media-roots",
            get(|State(s): State<AppState>| async move {
                Json(json!({
                    "roots": s.roots.roots.iter().enumerate().map(|(i, p)| json!({
                        "index": i,
                        "path": p,
                        "label": s.roots.labels.get(i).unwrap_or(p),
                    })).collect::<Vec<_>>()
                }))
            }),
        )
        .route(
            "/api/media-roots/directories",
            get(
                |State(s): State<AppState>, Query(q): Query<MediaRootDirectoriesQuery>| async move {
                    let (roots, path) = (s.roots.clone(), q.path.unwrap_or_default());
                    s.spawn_blocking_raw(move || {
                        list_media_root_directories(&roots, q.root_index, &path)
                            .map(Json)
                            .map_err(|e| to_artist_folder_move_http_error(e).into())
                    })
                    .await
                },
            ),
        )
        .route("/api/artists", get(api_artists))
        .route("/api/artists/{artist_id}", db_get_p(artist_detail_response))
        .route(
            "/api/artists/{artist_id}/profile-links",
            db_get_p(artist_profile_links_response).merge(db_post_pj(
                |c, aid, b: ArtistProfileLinkBody| {
                    create_artist_profile_link(
                        c,
                        aid,
                        &b.kind,
                        b.platform.as_deref().unwrap_or_default(),
                        &b.url,
                    )
                    .map_err(to_artist_profile_link_http_error)
                },
            )),
        )
        .route(
            "/api/artists/{artist_id}/profile-links/{link_id}",
            db_del_p(|c, (aid, lid): (i64, i64)| delete_artist_profile_link(c, aid, lid)),
        )
        .route(
            "/api/artists/{artist_id}/links",
            db_get_p(artist_links_response),
        )
        .route(
            "/api/artists/{artist_id}/links/reindex",
            post(
                |State(s): State<AppState>, Path(aid): Path<i64>| async move {
                    s.require_writes()?;
                    s.require_media()?;
                    s.spawn_blocking_json_roots(move |c, r| Ok(reindex_artist_links(c, r, aid)?))
                        .await
                },
            ),
        )
        .route(
            "/api/artists/{artist_id}/references",
            db_get_pq(|c, aid, q: LimitQuery| artist_references_response(c, aid, q.limit)),
        )
        .route(
            "/api/artists/{artist_id}/folder-paths",
            db_get_p(folder_paths_response),
        )
        .route(
            "/api/folders",
            db_get_q(|c, q: ArtistIdRequiredQuery| folders_response(c, q.artist_id)),
        )
        .route(
            "/api/artists/{artist_id}/stats",
            db_get_p(artist_stats_response),
        )
        .route("/api/items", get(api_items_page))
        .route(
            "/api/items/tags",
            db_put_j(|c, p: ItemTagsPayload| {
                update_item_tags_response(c, p.artist_id, &p.item_ids, &p.tag_ids, &p.mode)
                    .map_err(to_tag_write_http_error)
            }),
        )
        .route(
            "/api/items/tags-by-name",
            db_put_j(|c, p: ItemTagsByNamePayload| {
                update_item_tags_by_name_response(c, &p.item_ids, &p.tag_names, &p.mode)
                    .map_err(to_tag_write_http_error)
            }),
        )
        .route(
            "/api/items/date",
            db_put_j(|c, p: ItemDateUpdatePayload| {
                update_item_dates_response(c, p.artist_id, &p.item_ids, p.manual_date.as_deref())
                    .map_err(to_tag_write_http_error)
            }),
        )
        .route(
            "/api/items/{item_id}/favorite",
            db_put_pj(|c, item_id, p: FavoritePayload| -> ApiResult<Value> {
                let res = set_item_favorite_response(c, item_id, p.favorite)?;
                if res.is_null() {
                    Err(ApiError::not_found("item not found"))
                } else {
                    Ok(res)
                }
            }),
        )
        .route(
            "/api/items/{item_id}",
            db_get_p(|c, item_id| -> ApiResult<Value> {
                let item = gallery_accel::item_detail::get_item_detail(c, item_id)?;
                if item.is_some()
                    && !gallery_accel::sfw_filter::check_item_allowed_in_sfw(c, item_id)?
                {
                    return Err(ApiError::sfw_hidden());
                }
                Ok(json!({ "item": item }))
            }),
        )
        .route(
            "/api/tags/search",
            db_get_q(|c, q: TagSearchQuery| {
                tag_search_response(c, q.artist_id, q.search.as_deref(), q.limit)
            }),
        )
        .route(
            "/api/tags",
            db_get_q(|c, q: ArtistIdRequiredQuery| tags_response(c, q.artist_id))
                .post(api_create_tag),
        )
        .route(
            "/api/tags/propagate-hash",
            db_post_j(|c, p: HashTagPropagationPayload| {
                propagate_hash_tags_response(c, &p.item_ids)
            }),
        )
        .route(
            "/api/tags/{tag_id}",
            db_put_pj(|c, tag_id, p: UpdateTagPayload| -> ApiResult<Value> {
                update_tag(c, p.artist_id, tag_id, p.name.as_deref(), p.sort_order)
                    .map_err(to_tag_write_http_error)?
                    .ok_or_else(|| ApiError::not_found("tag not found"))
            })
            .merge(db_del_pq(
                |c, tag_id, q: ArtistIdRequiredQuery| -> ApiResult<Value> {
                    delete_tag(c, q.artist_id, tag_id)?
                        .ok_or_else(|| ApiError::not_found("tag not found"))
                },
            )),
        )
}

async fn api_artists(State(state): State<AppState>) -> ApiResponse {
    let body = state
        .spawn_blocking_read(|conn| Ok(gallery_accel::artists::artists_response_bytes(conn)?))
        .await?;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))?)
}

async fn api_items_page(
    State(state): State<AppState>,
    Query(query): Query<ItemsQuery>,
) -> ApiResult {
    let nz = |v: Option<i64>| v.filter(|&n| n != 0);
    let advanced = gallery_accel::tag_taxonomy::AdvancedItemFilters {
        include_tags: gallery_accel::tag_taxonomy::AdvancedItemFilters::split_tag_csv(
            query.tags.as_deref(),
        ),
        exclude_tags: gallery_accel::tag_taxonomy::AdvancedItemFilters::split_tag_csv(
            query.exclude_tags.as_deref(),
        ),
        tags_mode: gallery_accel::tag_taxonomy::TagsMatchMode::parse(query.tags_mode.as_deref())?,
        min_width: nz(query.min_width),
        max_width: nz(query.max_width),
        min_height: nz(query.min_height),
        max_height: nz(query.max_height),
        aspect: gallery_accel::tag_taxonomy::AspectFilter::parse(query.aspect.as_deref())?,
        min_stars: nz(query.min_stars),
        pool_id: query.pool_id,
    };
    let has_extra_advanced = !advanced.exclude_tags.is_empty()
        || advanced.tags_mode != gallery_accel::tag_taxonomy::TagsMatchMode::And
        || advanced.min_width.is_some()
        || advanced.max_width.is_some()
        || advanced.min_height.is_some()
        || advanced.max_height.is_some()
        || advanced.aspect.is_some()
        || advanced.min_stars.is_some()
        || advanced.pool_id.is_some();
    let sort_is_non_cursor = matches!(query.sort.as_deref(), Some("random" | "pool_order"));
    let random_seed = (query.sort.as_deref() == Some("random"))
        .then(|| gallery_accel::tag_taxonomy::parse_random_seed(query.seed.as_deref()));

    let global_search = query.artist_id.is_none()
        && (query
            .search
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
            || query.favorite_only.unwrap_or(false)
            || !advanced.include_tags.is_empty());
    let cursor_requested = query.cursor.is_some();
    if cursor_requested
        && (!global_search || query.offset.is_some() || has_extra_advanced || sort_is_non_cursor)
    {
        return Err(ApiError::bad_request(
            "cursor requires global search without offset",
        ));
    }
    state
        .spawn_blocking_json(move |conn| {
            let (limit, offset) = gallery_accel::normalize_pagination(query.limit, query.offset);
            let media_type = if query.archive_only.unwrap_or(false) {
                Some("archive")
            } else {
                query.media_type.as_deref()
            };
            let use_cursor = global_search
                && !has_extra_advanced
                && !sort_is_non_cursor
                && (cursor_requested || query.offset.is_none());
            let undated = query.undated.or(query.missing_date);
            let adv_ref = (!advanced.is_empty()).then_some(&advanced);
            let result = query_items_page(
                conn,
                &ItemsPageQuery {
                    artist_id: query.artist_id,
                    limit: Some(limit),
                    offset: Some(offset),
                    sort: query.sort.as_deref(),
                    media_type,
                    folder: query.folder.as_deref(),
                    date_from: query.date_from.as_deref(),
                    date_to: query.date_to.as_deref(),
                    image_only: query.image_only,
                    untagged: query.untagged,
                    tag_id: query.tag_id,
                    duplicates_only: query.duplicates_only,
                    tag_names: None,
                    search: query.search.as_deref(),
                    search_tags_only: query.search_tags_only.unwrap_or(false),
                    favorite_only: query.favorite_only,
                    inbox: query.inbox,
                    undated,
                    cursor: use_cursor.then_some(query.cursor.as_deref()).flatten(),
                    cursor_mode: use_cursor,
                    advanced: adv_ref,
                    random_seed,
                },
            );
            result.map_err(|error| {
                if cursor_requested && error.to_string().starts_with("invalid cursor") {
                    ApiError::bad_request(error.to_string())
                } else {
                    ApiError::from(error)
                }
            })
        })
        .await
}

async fn api_create_tag(
    State(state): State<AppState>,
    Query(query): Query<TagCreateInput>,
    payload: Result<Json<TagCreateInput>, axum::extract::rejection::JsonRejection>,
) -> ApiResult {
    state.require_writes()?;
    let (artist_id, name) = match (query.artist_id, query.name) {
        (Some(aid), Some(n)) => (aid, n),
        _ => match payload {
            Ok(Json(TagCreateInput {
                artist_id: Some(aid),
                name: Some(n),
            })) => (aid, n),
            _ => return Err(ApiError::bad_request("artist_id and name are required")),
        },
    };
    if name.trim().is_empty() {
        return Err(ApiError::bad_request("tag name must not be empty"));
    }
    state
        .spawn_blocking_json(move |conn| {
            Ok(create_tag(conn, artist_id, &name).map_err(to_tag_write_http_error)?)
        })
        .await
}

pub(super) fn to_tag_write_http_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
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
        return ApiError::internal(error).into_tuple();
    };
    ApiError::new(status, message).into_tuple()
}

pub(super) fn to_artist_profile_link_http_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
    if message == "artist not found" {
        return ApiError::not_found(message).into_tuple();
    }
    if message == "link kind must be social or subscription"
        || message.starts_with("URL ")
        || message.starts_with("platform ")
    {
        return ApiError::bad_request(message).into_tuple();
    }
    ApiError::internal(error).into_tuple()
}

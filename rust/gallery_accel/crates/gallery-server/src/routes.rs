use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
#[allow(unused_imports)]
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
#[allow(unused_imports)]
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
#[allow(unused_imports)]
use bytes::Bytes;
#[allow(unused_imports)]
use gallery_accel::{
    apply_folder_rename_template, apply_hash_unique_scan_candidate_response_with_roots,
    apply_move_candidate_response_with_roots, apply_scan_candidate_move_response_with_roots,
    artist_detail_response, artist_links_response, artist_profile_links_response,
    artist_recognition_status, artist_reference_scores_response, artist_references_response,
    artist_stats_response, auto_resolve_move_candidates_with_roots, cancel_character_import_job,
    character_model_signature, character_recognition_status, character_references_response,
    character_response, character_summary_response, characters_response, clear_recycle_entries,
    cluster_scores_response, confirm_all_artist_plans, confirm_artist_suggestion,
    content_hash_allowed, create_artist_profile_link, create_db_backup,
    create_new_item_response_with_roots, create_tag, delete_artist_profile_link,
    delete_character_reference, delete_folder_to_recycle, delete_tag, delete_to_recycle,
    duplicate_artists_response, ensure_netdisk_staging_directory, env_media_roots,
    execute_artist_folder_move, folder_archive_failed_plans_count, folder_error_artists,
    folder_paths_response, folder_rename_auto_response, folder_rename_auto_run,
    folder_rename_format_settings, folders_response, get_character_import_job,
    get_recycle_target_setting, get_scan_state, hash_status_response, health_summary,
    ignore_move_candidate_response, invalidate_artists_cache, list_folder_renames,
    list_media_root_directories, merge_move_candidate_group_with_roots,
    move_candidate_groups_response, move_candidates_response, move_history_response,
    open_writable_db, operation_history_response, operation_log_response,
    preview_artist_folder_move, preview_folder_rename_template, preview_jpeg_allowed,
    propagate_hash_tags_response, purge_recycle_entry, query_items_page, rebuild_character_index,
    recheck_plan, recognize_character_native_topk_with_roots, reconfirm_plan,
    recycle_entries_response, recycle_entry_preview, reindex_artist_links, resolve_allowed_path,
    resolve_existing_scan_candidate_response_with_roots, resolve_scan_scope, restore_recycle_entry,
    run_folder_rename_all_now, run_full_library_scan_claimed, run_scan_claimed,
    scan_candidates_response, serve_file_response, serve_transcoded_hls,
    serve_transcoded_hls_segment, serve_video_compatible, serve_video_hls, set_folder_rename_auto,
    set_folder_rename_format_settings, set_item_favorite_response, set_recycle_target_setting,
    spawn_character_import_job_with_roots, start_video_transcode, suggest_artists_native,
    tag_search_response, tags_response, unconfirm_all_artist_plans, unconfirm_plan,
    undo_folder_rename_plan, update_folder_tags_by_name_response, update_folder_tags_response,
    update_item_dates_response, update_item_tags_by_name_response, update_item_tags_response,
    update_tag, verify_all_character_references, verify_character_reference, video_frame_jpeg,
    video_transcode_status, DbConfig, DbPool, EventBus, ItemsPageQuery, MediaRoots,
    NotificationDispatcher, ScanControl, StatsRefreshGate, WorkerStatus, DEFAULT_BATCH_ITEM_LIMIT,
    DEFAULT_ITEM_PAGE_LIMIT, MAX_CLUSTER_SCORE_VECTORS, MAX_ITEM_PAGE_LIMIT,
};
#[allow(unused_imports)]
use rusqlite::OptionalExtension;
#[allow(unused_imports)]
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower_http::compression::predicate::{And, Predicate, SizeAbove};
use tower_http::compression::CompressionLayer;
use tower_http::services::ServeDir;
use crate::route_kit::{request_origin_is_same_site, ApiError};
#[allow(unused_imports)]
use gallery_accel::route_params::ItemsQuery;

#[path = "routes_archives.rs"]
mod archives;
#[path = "routes_browse_tags.rs"]
mod browse_tags;
#[path = "routes_downloads.rs"]
mod downloads;
#[path = "routes_health_ops.rs"]
mod health_ops;
#[path = "routes_media_recycle.rs"]
mod media_recycle;
#[path = "routes_ml_characters.rs"]
mod ml_characters;
#[path = "routes_organize.rs"]
mod organize;

use browse_tags::to_tag_write_http_error;
use health_ops::{api_favicon, env_positive_u64, UI_LOG_BACKUP_COUNT, UI_LOG_MAX_BYTES};

#[derive(Clone, Copy)]
pub struct Capabilities {
    pub read_only: bool,
    pub writes: bool,
    pub media: bool,
    pub ml: bool,
}

#[derive(Clone)]
pub struct AppState {
    pub(crate) pool: Arc<DbPool>,
    pub(crate) roots: MediaRoots,
    pub(crate) capabilities: Capabilities,
    pub(crate) db_path: PathBuf,
    pub(crate) primary: bool,
    pub(crate) scan: Arc<ScanControl>,
    pub(crate) stats_gate: Arc<StatsRefreshGate>,
    pub(crate) dimension_backfill: Arc<Mutex<DimensionBackfillStatus>>,
    pub(crate) workers: WorkerStatus,
    pub(crate) data_dir: PathBuf,
    pub(crate) ui_log_max_bytes: u64,
    pub(crate) ui_log_backups: usize,
    pub(crate) management_token: Option<String>,
    pub(crate) started_at: std::time::Instant,
    pub(crate) event_bus: EventBus,
    pub(crate) notifications: NotificationDispatcher,
}

#[derive(Clone, Default)]
pub(super) struct DimensionBackfillStatus {
    pub(super) running: bool,
    pub(super) processed: u64,
    pub(super) updated: u64,
    pub(super) failed: u64,
    pub(super) remaining: u64,
    pub(super) next_after_id: i64,
    pub(super) cursor_done: bool,
    pub(super) complete: bool,
    pub(super) error: Option<String>,
}

impl AppState {

    pub fn with_options(
        db_path: PathBuf,
        config: DbConfig,
        capabilities: Capabilities,
        primary: bool,
    ) -> anyhow::Result<Self> {
        Self::build_with_pool_fn(db_path, config, capabilities, primary, DbPool::with_config)
    }

    fn build_with_pool_fn<F>(
        db_path: PathBuf,
        config: DbConfig,
        capabilities: Capabilities,
        primary: bool,
        open_pool: F,
    ) -> anyhow::Result<Self>
    where
        F: FnOnce(PathBuf, DbConfig) -> anyhow::Result<DbPool>,
    {
        let data_dir = PathBuf::from(std::env::var("DATA_DIR").unwrap_or_else(|_| "data".into()));
        let roots = env_media_roots();
        if primary {
            let _ = ensure_netdisk_staging_directory(&roots);
        }
        let pool = Arc::new(open_pool(db_path.clone(), config)?);
        let workers = WorkerStatus::default();
        if let Ok(conn) = pool.get() {
            if let Ok(schedule) = gallery_accel::load_worker_schedule(&conn) {
                if primary {
                    gallery_accel::set_runtime_hash_max_mbps(schedule.hash_max_mbps);
                }
                workers.set_schedule(schedule);
            }
        }
        Ok(Self {
            pool,
            roots,
            capabilities,
            db_path,
            primary,
            scan: Arc::new(ScanControl::new()),
            stats_gate: Arc::new(StatsRefreshGate::from_env()),
            dimension_backfill: Arc::new(Mutex::new(DimensionBackfillStatus::default())),
            workers,
            data_dir,
            ui_log_max_bytes: env_positive_u64("UI_LOG_MAX_BYTES", UI_LOG_MAX_BYTES),
            ui_log_backups: env_positive_u64("UI_LOG_BACKUP_COUNT", UI_LOG_BACKUP_COUNT as u64)
                .min(10) as usize,
            management_token: configured_management_token(),
            started_at: std::time::Instant::now(),
            event_bus: EventBus::new(),
            notifications: NotificationDispatcher::new(),
        })
    }

    pub fn worker_inputs(
        &self,
    ) -> (
        Arc<DbPool>,
        MediaRoots,
        Arc<ScanControl>,
        WorkerStatus,
        Arc<StatsRefreshGate>,
    ) {
        (
            Arc::clone(&self.pool),
            self.roots.clone(),
            Arc::clone(&self.scan),
            self.workers.clone(),
            Arc::clone(&self.stats_gate),
        )
    }

    pub fn event_bus(&self) -> EventBus {
        self.event_bus.clone()
    }

    pub fn notifications(&self) -> NotificationDispatcher {
        self.notifications.clone()
    }
}

fn router_inner(state: AppState) -> Router {
    Router::new()
        .merge(health_ops::routes())
        .merge(media_recycle::routes())
        .merge(archives::routes())
        .merge(browse_tags::routes())
        .merge(organize::routes())
        .merge(ml_characters::routes())
        .merge(downloads::routes())
        .merge(crate::routes_phash_stacks::phash_stacks_routes())
        .merge(crate::routes_metadata::metadata_routes())
        .merge(crate::routes_ai_sfw::ai_sfw_routes())
        .merge(crate::routes_mcp::mcp_routes())
        .merge(crate::routes_tags_pools::tags_pools_routes())
        .merge(crate::routes_opds_reader::opds_reader_routes())
        .merge(crate::routes_ops_analytics::ops_analytics_routes())
        .merge(crate::routes_bridges::bridges_routes())
        .merge(crate::routes_organize_extra::organize_extra_routes())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            capability_gate,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            management_gate,
        ))
        .with_state(state)
}

pub fn router(state: AppState) -> Router {
    router_inner(state)
        .layer(middleware::from_fn(security_headers))
        .layer(http_compression_layer())
}

pub fn router_for_boot_gate(state: AppState, outer_layers_attached: bool) -> Router {
    if outer_layers_attached {
        router_inner(state)
    } else {
        router(state)
    }
}

fn is_compressible_content_type(content_type: &str) -> bool {
    let essence = content_type.split(';').next().unwrap_or("").trim();
    if essence.eq_ignore_ascii_case("text/event-stream") {
        return false;
    }
    let lower = essence.to_ascii_lowercase();
    lower.starts_with("text/")
        || lower.ends_with("+json")
        || lower.ends_with("+xml")
        || matches!(
            lower.as_str(),
            "application/json"
                | "application/javascript"
                | "application/x-javascript"
                | "application/ecmascript"
                | "application/xml"
                | "application/xhtml+xml"
                | "application/vnd.apple.mpegurl"
        )
}

fn response_is_compressible(
    status: StatusCode,
    _version: axum::http::Version,
    headers: &HeaderMap,
    _extensions: &axum::http::Extensions,
) -> bool {
    if status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::PARTIAL_CONTENT
        || status == StatusCode::NOT_MODIFIED
    {
        return false;
    }
    if headers.contains_key(header::CONTENT_RANGE)
        || headers.contains_key(header::CONTENT_DISPOSITION)
    {
        return false;
    }
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(is_compressible_content_type)
}

type CompressPredicateFn =
    fn(StatusCode, axum::http::Version, &HeaderMap, &axum::http::Extensions) -> bool;

fn http_compression_layer() -> CompressionLayer<And<SizeAbove, CompressPredicateFn>> {
    let predicate = SizeAbove::new(32).and(response_is_compressible as CompressPredicateFn);
    CompressionLayer::new().gzip(true).compress_when(predicate)
}

pub async fn security_headers(request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();
    let has_version_query = request.uri().query().is_some_and(|query| {
        query
            .split('&')
            .any(|pair| pair.strip_prefix("v=").is_some_and(|v| !v.is_empty()))
    });
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    let cacheable_document = path == "/" || !path.contains('.');
    if !response.headers().contains_key(header::CACHE_CONTROL) {
        if path.starts_with("/static/") && has_version_query && response.status() == StatusCode::OK
        {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            );
        } else if path.starts_with("/static/") || cacheable_document {
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        }
    }
    response
}

pub(super) fn is_media_path(path: &str) -> bool {
    matches!(
        path,
        "/api/content-hash"
            | "/api/image-preview"
            | "/api/file"
            | "/api/archives/inspect"
            | "/api/archives/entry"
    ) || [
        "/api/file/",
        "/api/reader/page/",
        "/api/reader/folder-page/",
        "/opds/download/",
    ]
    .iter()
    .any(|p| path.starts_with(p))
        || (path.starts_with("/api/recycle/") && path.ends_with("/preview"))
        || (path.starts_with("/api/items/") && path.contains("/ugoira"))
}

pub(super) fn is_ml_path(path: &str) -> bool {
    path == "/api/ml-runtime/status"
        || path == "/api/ml-runtime/settings"
        || matches!(
            path,
            "/api/cluster-scores"
                | "/api/artist-reference-scores"
                | "/api/admin/rebuild-character-index"
                | "/api/ml-runtime/retry"
                | "/api/artist-recognition/status"
        )
        || path.starts_with("/api/characters/import-from-tags")
        || path.starts_with("/api/characters/clusters/")
        || (path.starts_with("/api/characters/")
            && (path.ends_with("/references/upload")
                || path.ends_with("/references/discover-candidates")))
        || path.contains("/artist-suggestions")
        || path.contains("/character-recognition")
}

pub(super) fn is_nonmutating_post(path: &str) -> bool {
    matches!(
        path,
        "/api/cluster-scores"
            | "/api/artist-reference-scores"
            | "/api/characters/clusters/discover"
            | "/api/archives/inspect"
            | "/api/archives/entry"
            | "/api/folder-renames/preview"
            | "/api/pawchive/selections/preview"
            | "/api/netdisk/test"
            | "/mcp"
            | "/api/ops/db/quick-check"
            | "/api/ingest/check-url"
            | "/api/organize/artists/merge/preview"
            | "/api/organize/items/cross-artist-move/preview"
    ) || path.ends_with("/artist-suggestions")
        || path.contains("/character-recognition")
        || (path.starts_with("/api/artists/") && path.ends_with("/folder-move/preview"))
        || (path.starts_with("/api/items/") && path.ends_with("/reverse-lookup"))
}

async fn capability_gate(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let path = request.uri().path();
    if is_media_path(path) && !state.capabilities.media {
        return ApiError::media_disabled().into_response();
    }
    if is_ml_path(path) && !state.capabilities.ml {
        return ApiError::ml_disabled().into_response();
    }
    if !matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) && !is_nonmutating_post(path)
        && !state.allows_writes()
    {
        return ApiError::write_disabled().into_response();
    }
    next.run(request).await
}

pub(super) fn is_origin_exempt_path(path: &str) -> bool {
    const EXEMPT: [&str; 4] = [
        "/api/pawchive/receipts",
        "/api/v1/receipts",
        "/api/ingest/check-url",
        "/api/ingest/upload",
    ];
    EXEMPT.contains(&path) || path.starts_with("/api/netdisk/bridge/")
}

/// `path` equals `prefix` or lies beneath it (`prefix/...`).
fn path_under(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

pub(super) fn is_management_path(path: &str) -> bool {
    const TREES: [&str; 10] = [
        "/api/pawchive",
        "/api/v1",
        "/api/netdisk",
        "/api/notifications",
        "/api/workers",
        "/api/mcp",
        "/api/ops",
        "/api/ingest",
        "/api/bridges",
        "/api/reverse-lookup",
    ];
    if is_origin_exempt_path(path) {
        return false;
    }
    TREES.iter().any(|tree| path_under(path, tree))
        || path.starts_with("/api/admin/")
        || path == "/api/metadata/backfill"
        || path.starts_with("/api/phash/")
        || path.starts_with("/api/stacks")
        || path.starts_with("/api/wd14/")
        || path == "/api/characters/embeddings/preembed"
}

fn configured_management_token() -> Option<String> {
    std::env::var("GALLERY_MANAGEMENT_TOKEN")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn management_token_matches(headers: &HeaderMap, expected: &str) -> bool {
    crate::route_kit::management_token_matches(headers, expected, false)
}

async fn management_gate(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();
    let mutating = !matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    if mutating {
        let is_mgmt = is_management_path(&path);
        if is_mgmt {
            if let Some(expected) = state.management_token.as_deref() {
                if !management_token_matches(request.headers(), expected) {
                    return ApiError::forbidden("management token is required for this route")
                        .into_response();
                }
            }
        }
        if !is_origin_exempt_path(&path) && !request_origin_is_same_site(request.headers()) {
            let message = if is_mgmt {
                "cross-site management request is refused"
            } else {
                "cross-site mutating request is refused"
            };
            return ApiError::forbidden(message).into_response();
        }
    }
    next.run(request).await
}

#[derive(Clone, PartialEq, Eq)]
struct IndexCacheKey {
    index_mtime_nanos: Option<u128>,
    index_len: u64,
    js_stamp: u64,
}

#[derive(Clone)]
struct CachedIndexHtml {
    key: IndexCacheKey,
    body: Bytes,
    etag: HeaderValue,
}

#[derive(Clone)]
struct StaticIndexState {
    static_dir: PathBuf,
    cache: Arc<Mutex<Option<CachedIndexHtml>>>,
}

fn system_time_nanos(time: SystemTime) -> Option<u128> {
    time.duration_since(UNIX_EPOCH).ok().map(|d| d.as_nanos())
}

fn fnv1a_update(hash: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *hash ^= u64::from(b);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

fn compute_js_dir_stamp(js_dir: &std::path::Path) -> u64 {
    if !js_dir.is_dir() {
        return 0;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for entry in walkdir::WalkDir::new(js_dir)
        .sort_by_file_name()
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("js"))
        {
            continue;
        }
        if let Ok(rel) = path.strip_prefix(js_dir) {
            for comp in rel.components() {
                fnv1a_update(&mut hash, comp.as_os_str().to_string_lossy().as_bytes());
                fnv1a_update(&mut hash, b"/");
            }
        }
        if let Ok(meta) = entry.metadata() {
            let mtime = meta
                .modified()
                .ok()
                .and_then(system_time_nanos)
                .unwrap_or(0);
            fnv1a_update(&mut hash, &mtime.to_le_bytes());
            fnv1a_update(&mut hash, &meta.len().to_le_bytes());
        }
        fnv1a_update(&mut hash, b"\0");
    }
    hash
}

fn collect_js_module_paths(js_dir: &std::path::Path) -> Vec<String> {
    if !js_dir.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(js_dir)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("js"))
        {
            continue;
        }
        let Ok(rel) = path.strip_prefix(js_dir) else {
            continue;
        };
        let rel_posix = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        if !rel_posix.is_empty() {
            out.push(format!("/static/js/{rel_posix}"));
        }
    }
    out.sort();
    out
}

fn extract_asset_version(html: &str) -> Option<String> {
    for (needle, quote) in [
        ("src=\"/static/js/main.js?v=", '"'),
        ("src='/static/js/main.js?v=", '\''),
    ] {
        if let Some(pos) = html.find(needle) {
            let rest = &html[pos + needle.len()..];
            let end = rest
                .find(|c: char| c == quote || c == '&' || c == '>' || c.is_whitespace())
                .unwrap_or(rest.len());
            let filtered: String = rest[..end]
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                .collect();
            if !filtered.is_empty() {
                return Some(filtered);
            }
        }
    }
    None
}

fn find_first_modulepreload_offset(lower: &str) -> Option<usize> {
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find("<link") {
        let start = search_from + rel;
        let after_name = start + 5;
        let next_byte = lower.as_bytes().get(after_name).copied();
        if !matches!(
            next_byte,
            Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n')
        ) {
            search_from = after_name;
            continue;
        }
        let end_rel = lower[after_name..].find('>')?;
        let end = after_name + end_rel + 1;
        let tag_lower = &lower[start..end];
        if tag_lower.contains("rel=\"modulepreload\"") || tag_lower.contains("rel='modulepreload'")
        {
            return Some(start);
        }
        search_from = end;
    }
    None
}

fn inject_importmap(html: &str, importmap_tag: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let Some(insert_at) = find_first_modulepreload_offset(&lower).or_else(|| lower.find("</head>"))
    else {
        return html.to_string();
    };
    let mut out = String::with_capacity(html.len() + importmap_tag.len() + 1);
    out.push_str(&html[..insert_at]);
    out.push_str(importmap_tag);
    out.push('\n');
    out.push_str(&html[insert_at..]);
    out
}

fn rewrite_modulepreload_href(tag: &str, ver: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    for quote in ['"', '\''] {
        let needle = format!("href={quote}/static/js/");
        if let Some(pos) = lower.find(&needle) {
            let val_start = pos + 5 + 1;
            let val_end_rel = tag[val_start..].find(quote)?;
            let val_end = val_start + val_end_rel;
            let href = &tag[val_start..val_end];
            if href.contains('?') || !href.ends_with(".js") {
                return None;
            }
            let mut updated = String::with_capacity(tag.len() + ver.len() + 3);
            updated.push_str(&tag[..val_end]);
            updated.push_str("?v=");
            updated.push_str(ver);
            updated.push_str(&tag[val_end..]);
            return Some(updated);
        }
    }
    None
}

fn version_modulepreload_links(html: &str, ver: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len() + 256);
    let mut cursor = 0;
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find("<link") {
        let start = search_from + rel;
        let after_name = start + 5;
        let next_byte = lower.as_bytes().get(after_name).copied();
        if !matches!(
            next_byte,
            Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n')
        ) {
            search_from = after_name;
            continue;
        }
        let Some(end_rel) = lower[after_name..].find('>') else {
            break;
        };
        let end = after_name + end_rel + 1;
        let tag_lower = &lower[start..end];
        if tag_lower.contains("rel=\"modulepreload\"") || tag_lower.contains("rel='modulepreload'")
        {
            if let Some(updated_tag) = rewrite_modulepreload_href(&html[start..end], ver) {
                out.push_str(&html[cursor..start]);
                out.push_str(&updated_tag);
                cursor = end;
            }
        }
        search_from = end;
    }
    out.push_str(&html[cursor..]);
    out
}

pub(crate) fn render_versioned_index_html(static_dir: &std::path::Path) -> std::io::Result<String> {
    let raw = std::fs::read_to_string(static_dir.join("index.html"))?;
    let Some(ver) = extract_asset_version(&raw) else {
        return Ok(raw);
    };
    let js_paths = collect_js_module_paths(&static_dir.join("js"));
    if js_paths.is_empty() {
        return Ok(raw);
    }
    let mut imports = BTreeMap::new();
    for path in js_paths {
        let versioned = format!("{path}?v={ver}");
        imports.insert(path, versioned);
    }
    let json = serde_json::to_string(&json!({ "imports": imports }))
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?
        .replace("</", "<\\/");
    let importmap_tag = format!("<script type=\"importmap\">{json}</script>");
    let injected = inject_importmap(&raw, &importmap_tag);
    Ok(version_modulepreload_links(&injected, &ver))
}

fn compute_etag(bytes: &[u8]) -> HeaderValue {
    compute_etag_with_base(bytes, "")
}

fn compute_etag_with_base(bytes: &[u8], base_path: &str) -> HeaderValue {
    let mut hasher = Sha256::new();
    if !base_path.is_empty() {
        hasher.update(base_path.as_bytes());
        hasher.update(b"\0");
    }
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(34);
    hex.push('"');
    for b in &digest[..16] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex.push('"');
    HeaderValue::from_str(&hex).expect("hex ETag is valid ASCII")
}

fn if_none_match_matches(headers: &HeaderMap, etag: &HeaderValue) -> bool {
    let Ok(expected) = etag.to_str() else {
        return false;
    };
    headers.get_all(header::IF_NONE_MATCH).iter().any(|val| {
        val.to_str().is_ok_and(|raw| {
            raw.split(',')
                .map(str::trim)
                .any(|candidate| candidate == "*" || candidate == expected)
        })
    })
}

fn load_versioned_index(state: &StaticIndexState) -> Option<(Bytes, HeaderValue)> {
    let index_path = state.static_dir.join("index.html");
    let meta = std::fs::metadata(&index_path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let key = IndexCacheKey {
        index_mtime_nanos: meta.modified().ok().and_then(system_time_nanos),
        index_len: meta.len(),
        js_stamp: compute_js_dir_stamp(&state.static_dir.join("js")),
    };
    if let Ok(guard) = state.cache.lock() {
        if let Some(cached) = guard.as_ref() {
            if cached.key == key {
                return Some((cached.body.clone(), cached.etag.clone()));
            }
        }
    }
    let bytes = match render_versioned_index_html(&state.static_dir) {
        Ok(html) => Bytes::from(html),
        Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
            Bytes::from(std::fs::read(&index_path).ok()?)
        }
        Err(_) => return None,
    };
    let etag = compute_etag(&bytes);
    if let Ok(mut guard) = state.cache.lock() {
        *guard = Some(CachedIndexHtml {
            key,
            body: bytes.clone(),
            etag: etag.clone(),
        });
    }
    Some((bytes, etag))
}

async fn serve_versioned_index(
    headers: HeaderMap,
    base_path: Option<axum::Extension<crate::gateway_support::GatewayBasePath>>,
    state: StaticIndexState,
) -> Response {
    let loaded = tokio::task::spawn_blocking(move || load_versioned_index(&state))
        .await
        .ok()
        .flatten();
    let Some((body, base_etag)) = loaded else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let etag = match base_path {
        Some(axum::Extension(crate::gateway_support::GatewayBasePath(ref bp)))
            if !bp.is_empty() =>
        {
            compute_etag_with_base(&body, bp)
        }
        _ => base_etag,
    };
    if if_none_match_matches(&headers, &etag) {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response();
    }
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (header::ETAG, etag),
        ],
        body,
    )
        .into_response()
}

pub fn with_static_ui(router: Router, static_dir: PathBuf) -> Router {
    let index_state = StaticIndexState {
        static_dir: static_dir.clone(),
        cache: Arc::new(Mutex::new(None)),
    };
    let root_state = index_state.clone();
    let artist_state = index_state;
    router
        .route("/favicon.ico", get(api_favicon))
        .route(
            "/",
            get(
                move |headers: HeaderMap,
                      base_path: Option<
                    axum::Extension<crate::gateway_support::GatewayBasePath>,
                >| {
                    let state = root_state.clone();
                    async move { serve_versioned_index(headers, base_path, state).await }
                },
            ),
        )
        .nest_service("/static", ServeDir::new(static_dir))
        .route(
            "/{artist_path}",
            get(
                move |headers: HeaderMap,
                      base_path: Option<
                    axum::Extension<crate::gateway_support::GatewayBasePath>,
                >| {
                    let state = artist_state.clone();
                    async move { serve_versioned_index(headers, base_path, state).await }
                },
            ),
        )
        .layer(middleware::from_fn(security_headers))
        .layer(http_compression_layer())
}

pub type SharedRealRouter = Arc<std::sync::OnceLock<axum::routing::RouterIntoService<Body>>>;

#[derive(Clone)]
pub struct BootGate {
    real: SharedRealRouter,
    started: std::time::Instant,
    phase: Arc<Mutex<String>>,
}

impl Default for BootGate {
    fn default() -> Self {
        Self::new()
    }
}

impl BootGate {
    pub fn new() -> Self {
        Self {
            real: Arc::new(std::sync::OnceLock::new()),
            started: std::time::Instant::now(),
            phase: Arc::new(Mutex::new("opening the database".to_string())),
        }
    }

    pub fn real_slot(&self) -> SharedRealRouter {
        Arc::clone(&self.real)
    }

    pub fn set_phase(&self, phase: &str) {
        if let Ok(mut guard) = self.phase.lock() {
            *guard = phase.to_string();
        }
    }

    pub fn phase(&self) -> String {
        self.phase
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub fn elapsed_seconds(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    pub fn ready(&self) -> bool {
        self.real.get().is_some()
    }
}

pub fn boot_gate_router(gate: BootGate, static_dir: Option<PathBuf>) -> Router {
    let mut app = Router::new()
        .route("/metrics", get(boot_gate_fallback))
        .route("/mcp", axum::routing::any(boot_gate_fallback))
        .route("/opds", get(boot_gate_fallback))
        .route("/opds/{*rest}", get(boot_gate_fallback))
        .fallback(boot_gate_fallback)
        .layer(axum::Extension(gate));
    if let Some(dir) = static_dir {
        app = with_static_ui(app, dir);
    }
    app
}

async fn boot_gate_fallback(
    axum::Extension(gate): axum::Extension<BootGate>,
    request: Request,
) -> Response {
    if let Some(service) = gate.real.get() {
        let service = service.clone();
        return match tower::ServiceExt::oneshot(service, request).await {
            Ok(response) => response,
            Err(error) => match error {},
        };
    }
    if request.uri().path() == "/api/health" {
        return Json(json!({
            "status": "initializing",
            "initializing": true,
            "phase": gate.phase(),
            "elapsed_seconds": gate.elapsed_seconds(),
        }))
        .into_response();
    }
    ApiError::json(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({
            "error": "initializing",
            "phase": gate.phase(),
            "elapsed_seconds": gate.elapsed_seconds(),
        }),
    )
    .into_response()
}

pub(super) fn stored_path_is_under_root(path: &str, root: &str) -> bool {
    let path = path.replace('\\', "/");
    let root = root.replace('\\', "/");
    let root = root.trim_end_matches('/');
    if root.is_empty() {
        return false;
    }
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

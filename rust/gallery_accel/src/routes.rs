use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[allow(unused_imports)]
use crate::route_params::{
    ArtistReferenceScoreRequest, CandidateQuery, CharacterSummaryQuery, CharactersQuery,
    FoldersQuery, GroupQuery, HistoryQuery, ItemsQuery, OperationHistoryQuery, ReferenceQuery,
    ScanCandidateQuery, TagSearchQuery, TagsQuery,
};
use axum::body::Body;
#[allow(unused_imports)]
use axum::extract::ws::WebSocketUpgrade;
#[allow(unused_imports)]
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
#[allow(unused_imports)]
use bytes::Bytes;
#[allow(unused_imports)]
use gallery_accel::product_ui::{read_log_tail as read_bounded_log_tail, recent_log_errors};
#[allow(unused_imports)]
use gallery_accel::{
    apply_folder_rename_template, apply_hash_unique_scan_candidate_response_with_roots,
    apply_move_candidate_response_with_roots, apply_scan_candidate_move_response_with_roots,
    artist_detail_response, artist_links_response, artist_profile_links_response,
    artist_recognition_status, artist_reference_scores_response, artist_references_response,
    artist_stats_response, artists_response, auto_resolve_move_candidates_with_roots,
    backfill_item_dimensions, cancel_character_import_job, character_model_signature,
    character_recognition_status, character_references_response, character_response,
    character_summary_response, characters_response, clear_recycle_entries,
    cluster_scores_response, confirm_all_artist_plans, confirm_artist_suggestion,
    content_hash_allowed, create_artist_profile_link, create_db_backup,
    create_new_item_response_with_roots, create_tag, delete_artist_profile_link,
    delete_character_reference, delete_folder_to_recycle, delete_tag, delete_to_recycle,
    duplicate_artists_response, ensure_netdisk_staging_directory, env_media_roots,
    execute_artist_folder_move, execute_folder_renames, folder_archive_failed_plans_count,
    folder_error_artists, folder_paths_response, folder_rename_auto_response,
    folder_rename_auto_run, folder_rename_format_settings, folders_response,
    get_character_import_job, get_recycle_target_setting, get_scan_state, hash_status_response,
    health_summary, ignore_move_candidate_response, invalidate_artists_cache, item_detail_response,
    items_page_cursor_query_response_with_undated, items_page_query_response_with_undated,
    list_folder_renames, list_media_root_directories, mark_move_candidate_new_response,
    merge_move_candidate_group_with_roots, move_candidate_groups_response,
    move_candidates_response, move_history_response, open_writable_db, operation_history_response,
    operation_log_response, preview_artist_folder_move, preview_folder_rename_template,
    preview_jpeg_allowed, propagate_hash_tags_response, purge_recycle_entry,
    rebuild_character_index, recheck_plan, recognize_character_native_topk_with_roots,
    reconfirm_plan, recycle_entries_response, recycle_entry_preview, reindex_artist_links,
    resolve_existing_scan_candidate_response_with_roots, resolve_scan_scope, restore_recycle_entry,
    run_folder_rename_all_now, run_full_library_scan_claimed, run_hash_batch_with_roots,
    run_scan_claimed, scan_candidates_response, serve_file_response, serve_text,
    serve_transcoded_hls, serve_transcoded_hls_segment, serve_video_compatible, serve_video_hls,
    set_folder_rename_auto, set_folder_rename_format_settings, set_item_favorite_response,
    set_recycle_target_setting, spawn_character_import_job_with_roots, start_video_transcode,
    suggest_artists_native, tag_search_response, tags_response, unconfirm_all_artist_plans,
    unconfirm_plan, undo_folder_rename_plan, update_folder_tags_by_name_response,
    update_folder_tags_response, update_item_dates_response, update_item_tags_by_name_response,
    update_item_tags_response, update_tag, verify_all_character_references,
    verify_character_reference, video_frame_jpeg, video_transcode_status, DbConfig, DbPool,
    MediaRoots, ScanControl, StatsRefreshGate, WorkerStatus, DEFAULT_BATCH_ITEM_LIMIT,
    DEFAULT_ITEM_PAGE_LIMIT, MAX_CLUSTER_SCORE_VECTORS, MAX_ITEM_PAGE_LIMIT,
};
#[allow(unused_imports)]
use rusqlite::OptionalExtension;
#[allow(unused_imports)]
use serde::Deserialize;
use serde_json::{json, Value};
#[allow(unused_imports)]
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tower_http::compression::predicate::{And, Predicate, SizeAbove};
use tower_http::compression::CompressionLayer;
use tower_http::services::{ServeDir, ServeFile};

#[path = "routes_downloads.rs"]
mod downloads;
use downloads::{
    api_add_pawchive_subscription, api_check_pawchive_subscription, api_content_group_detail,
    api_content_groups, api_delete_pawchive_subscription, api_get_pawchive_settings,
    api_list_pawchive_subscriptions, api_mark_group_location, api_netdisk_bridge_exchange,
    api_netdisk_bridge_script, api_netdisk_connect, api_netdisk_connection, api_netdisk_create_job,
    api_netdisk_disconnect, api_netdisk_get_script, api_netdisk_get_settings,
    api_netdisk_job_control, api_netdisk_list_jobs, api_netdisk_path_check,
    api_netdisk_rotate_token, api_netdisk_save_settings, api_netdisk_test,
    api_pawchive_accept_legacy_scope, api_pawchive_audit_evidence, api_pawchive_cancel_attempt,
    api_pawchive_check, api_pawchive_create_attempt, api_pawchive_create_selection,
    api_pawchive_events, api_pawchive_external_receipt, api_pawchive_file_retry,
    api_pawchive_index_groups, api_pawchive_list_post_files, api_pawchive_naming_apply,
    api_pawchive_naming_preview, api_pawchive_pairing_preview, api_pawchive_post_acquisition,
    api_pawchive_post_attempts, api_pawchive_post_candidates, api_pawchive_post_decision,
    api_pawchive_post_import, api_pawchive_post_list, api_pawchive_reconcile,
    api_pawchive_selection_preview, api_pawchive_status, api_pawchive_subscription_posts,
    api_pawchive_subscription_summary, api_pawchive_sync, api_pawchive_verify_post,
    api_reconcile_pawchive_subscription, api_save_pawchive_settings,
    api_set_pawchive_subscription_mode, api_toggle_pawchive_subscription,
};

#[path = "routes_health_ops.rs"]
mod health_ops;
#[allow(unused_imports)]
use health_ops::*;

#[path = "routes_media_recycle.rs"]
mod media_recycle;
#[allow(unused_imports)]
use media_recycle::*;

#[path = "routes_archives.rs"]
mod archives;
#[allow(unused_imports)]
use archives::*;

#[path = "routes_browse_tags.rs"]
mod browse_tags;
#[allow(unused_imports)]
use browse_tags::*;

#[path = "routes_organize.rs"]
mod organize;
#[allow(unused_imports)]
use organize::*;

#[path = "routes_ml_characters.rs"]
mod ml_characters;
#[allow(unused_imports)]
use ml_characters::*;

#[derive(Clone, Copy)]
pub struct Capabilities {
    pub read_only: bool,
    pub writes: bool,
    pub media: bool,
    pub ml: bool,
}

impl Capabilities {
    fn allows_writes(self) -> bool {
        self.writes && !self.read_only
    }
    fn allows_media(self) -> bool {
        self.media
    }
    fn allows_ml(self) -> bool {
        self.ml
    }
}

#[derive(Clone)]
pub struct AppState {
    pub(super) pool: Arc<DbPool>,
    pub(super) roots: MediaRoots,
    pub(super) capabilities: Capabilities,
    pub(super) db_path: PathBuf,
    pub(super) primary: bool,
    pub(super) scan: Arc<ScanControl>,
    /// Shared with the background worker loops, so a manual run and a loop tick
    /// spend the same bounded statistics-refresh budget instead of each keeping
    /// its own interval.
    pub(super) stats_gate: Arc<StatsRefreshGate>,
    pub(super) dimension_backfill: Arc<Mutex<DimensionBackfillStatus>>,
    pub(super) workers: WorkerStatus,
    pub(super) data_dir: PathBuf,
    pub(super) ui_log_max_bytes: u64,
    pub(super) ui_log_backups: usize,
    /// The operator's management token, read once at construction.
    ///
    /// Held on the state rather than read from the environment per request so
    /// the gate is a property of the configured instance. That also keeps tests
    /// from having to mutate a process-wide environment variable, which under
    /// `cargo test`'s parallel threads made every other mutating management
    /// request in the process answer `403` for the duration of that one test.
    pub(super) management_token: Option<String>,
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
        Ok(Self {
            pool: Arc::new(open_pool(db_path.clone(), config)?),
            roots,
            capabilities,
            db_path,
            primary,
            scan: Arc::new(ScanControl::new()),
            stats_gate: Arc::new(StatsRefreshGate::from_env()),
            dimension_backfill: Arc::new(Mutex::new(DimensionBackfillStatus::default())),
            workers: WorkerStatus::default(),
            data_dir,
            ui_log_max_bytes: env_positive_u64("UI_LOG_MAX_BYTES", UI_LOG_MAX_BYTES),
            ui_log_backups: env_positive_u64("UI_LOG_BACKUP_COUNT", UI_LOG_BACKUP_COUNT as u64)
                .min(10) as usize,
            management_token: configured_management_token(),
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
}

fn router_inner(state: AppState) -> Router {
    let app = Router::new()
        .route("/favicon.ico", get(api_favicon))
        .route("/api/health", get(api_health))
        .route("/api/capabilities", get(api_capabilities))
        .route("/api/content-hash", get(api_content_hash))
        .route("/api/image-preview", get(api_image_preview))
        .route("/api/file/preview", get(api_file_preview))
        .route("/api/archives/inspect", post(api_archive_inspect))
        .route("/api/archives/entry", get(api_archive_entry))
        .route("/api/archives/extract", post(api_archive_extract))
        .route(
            "/api/sources/compress-cold-storage",
            post(api_sources_compress_cold_storage),
        )
        .route(
            "/api/artists/{artist_id}/archive-passwords",
            get(api_artist_archive_passwords_list)
                .post(api_artist_archive_passwords_upsert)
                .delete(api_artist_archive_passwords_delete),
        )
        .route("/api/hash/status", get(api_hash_status))
        .route("/api/move-candidates", get(api_move_candidates))
        .route("/api/scan-candidates", get(api_scan_candidates))
        .route(
            "/api/move-candidates/groups",
            get(api_move_candidate_groups),
        )
        .route("/api/move-history", get(api_move_history))
        .route("/api/operation-log", get(api_operation_log))
        .route("/api/operation-log/history", get(api_operation_history))
        .route("/api/folder-renames/auto", get(api_folder_rename_auto))
        .route(
            "/api/folder-renames/auto/run",
            post(api_folder_rename_auto_run),
        )
        .route("/api/artists/duplicates", get(api_duplicate_artists))
        .route("/api/media-roots", get(api_media_roots))
        .route(
            "/api/media-roots/directories",
            get(api_media_root_directories),
        )
        .route("/api/artists", get(api_artists))
        .route("/api/artists/{artist_id}", get(api_artist_detail))
        .route(
            "/api/artists/{artist_id}/folder-move/preview",
            post(api_artist_folder_move_preview),
        )
        .route(
            "/api/artists/{artist_id}/folder-move/execute",
            post(api_artist_folder_move_execute),
        )
        .route(
            "/api/artists/{artist_id}/profile-links",
            get(api_artist_profile_links).post(api_create_artist_profile_link),
        )
        .route(
            "/api/artists/{artist_id}/profile-links/{link_id}",
            delete(api_delete_artist_profile_link),
        )
        .route("/api/artists/{artist_id}/links", get(api_artist_links))
        .route(
            "/api/artists/{artist_id}/links/reindex",
            post(api_artist_links_reindex),
        )
        .route(
            "/api/artists/{artist_id}/references",
            get(api_artist_references),
        )
        .route(
            "/api/artists/{artist_id}/folder-paths",
            get(api_folder_paths),
        )
        .route("/api/folders", get(api_folders))
        .route("/api/folders/tags", put(api_update_folder_tags))
        .route(
            "/api/folders/tags-by-name",
            put(api_update_folder_tags_by_name),
        )
        .route("/api/folders/annotate", post(api_annotate_folder))
        .route(
            "/api/folders/delete",
            post(api_delete_folder).delete(api_delete_folder),
        )
        .route("/api/artists/{artist_id}/stats", get(api_artist_stats))
        .route("/api/items", get(api_items_page))
        .route(
            "/api/items/dimensions/backfill",
            post(api_backfill_item_dimensions),
        )
        .route(
            "/api/items/dimensions/backfill/status",
            get(api_backfill_item_dimensions_status),
        )
        .route("/api/items/tags", put(api_update_item_tags))
        .route("/api/items/tags-by-name", put(api_update_item_tags_by_name))
        .route("/api/items/bundle", post(api_bundle_items))
        .route("/api/items/date", put(api_update_item_dates))
        .route("/api/items/{item_id}/favorite", put(api_set_item_favorite))
        .route("/api/items/{item_id}", get(api_item_detail))
        .route("/api/tags/search", get(api_tag_search))
        .route("/api/tags", get(api_tags))
        .route("/api/tags", post(api_create_tag))
        .route("/api/tags/propagate-hash", post(api_propagate_hash_tags))
        .route(
            "/api/scan-candidates/resolve-existing",
            post(api_resolve_existing_scan_candidate),
        )
        .route(
            "/api/scan-candidates/apply-hash-unique",
            post(api_apply_hash_unique_scan_candidate),
        )
        .route(
            "/api/scan-candidates/apply-move",
            post(api_apply_scan_candidate_move),
        )
        .route(
            "/api/scan-candidates/create-new-item",
            post(api_create_new_item_scan_candidate),
        )
        .route("/api/move-candidates/apply", post(api_apply_move_candidate))
        .route(
            "/api/move-candidates/ignore",
            post(api_ignore_move_candidate),
        )
        .route(
            "/api/move-candidates/mark-new",
            post(api_mark_move_candidate_new),
        )
        // Public UI paths (Python historical names) — same handlers as sidecar write routes.
        .route(
            "/api/move-candidates/{candidate_id}/confirm",
            post(api_confirm_move_candidate_public),
        )
        .route(
            "/api/move-candidates/{candidate_id}/ignore",
            post(api_ignore_move_candidate_public),
        )
        .route(
            "/api/move-candidates/{candidate_id}/new",
            post(api_mark_move_candidate_new_public),
        )
        .route(
            "/api/move-candidates/auto-resolve",
            post(api_move_auto_resolve),
        )
        .route(
            "/api/move-candidates/groups/{old_artist_id}/{new_artist_id}/merge",
            post(api_move_group_merge),
        )
        .route("/ws/scan", get(api_ws_scan))
        .route(
            "/api/tags/{tag_id}",
            put(api_update_tag).delete(api_delete_tag),
        )
        .route("/api/characters", get(api_characters))
        .route("/api/characters/summary", get(api_character_summary))
        .route("/api/characters/{character_id}", get(api_character))
        .route(
            "/api/characters/{character_id}/references",
            get(api_character_references),
        )
        .route(
            "/api/artist-reference-scores",
            post(api_artist_reference_scores),
        )
        .route("/api/cluster-scores", post(api_cluster_scores))
        // Pure-Rust product routes (no residual required)
        .route("/api/scan", post(api_scan_start))
        .route("/api/scan/folder", post(api_scan_folder))
        .route("/api/scan/stop", post(api_scan_stop))
        .route("/api/scan/state", get(api_scan_state))
        .route("/api/hash/run", post(api_hash_run))
        .route("/api/file", get(api_serve_file))
        .route("/api/file/stream", get(api_serve_file))
        .route("/api/file/text", get(api_file_text))
        .route("/api/file/delete", delete(api_file_delete))
        .route("/api/file/delete-batch", post(api_file_delete_batch))
        .route(
            "/api/recycle",
            get(api_recycle_entries).delete(api_recycle_clear),
        )
        .route("/api/recycle/clear", post(api_recycle_clear))
        .route(
            "/api/recycle/restore-batch",
            post(api_recycle_restore_batch),
        )
        .route("/api/recycle/purge-batch", post(api_recycle_purge_batch))
        .route(
            "/api/recycle/settings",
            get(api_recycle_settings_get)
                .put(api_recycle_settings_put)
                .post(api_recycle_settings_put),
        )
        .route("/api/recycle/{entry_id}", delete(api_recycle_purge))
        .route("/api/recycle/{entry_id}/delete", post(api_recycle_purge))
        .route("/api/recycle/{entry_id}/restore", post(api_recycle_restore))
        .route("/api/recycle/{entry_id}/preview", get(api_recycle_preview))
        .route("/api/file/video-frame", get(api_video_frame))
        .route("/api/file/video-compatible", get(api_video_compatible))
        .route("/api/file/video-hls", get(api_video_hls))
        .route("/api/file/video-transcoded", get(api_video_transcoded))
        .route(
            "/api/file/video-transcoded-segment/{key}/{segment}",
            get(api_video_transcoded_segment),
        )
        .route("/api/file/video-transcode", post(api_video_transcode))
        .route(
            "/api/file/video-transcode-status",
            get(api_video_transcode_status),
        )
        .route("/api/folder-renames", get(api_folder_renames_list))
        .route(
            "/api/folder-renames/refresh",
            post(api_folder_renames_refresh),
        )
        .route(
            "/api/folder-renames/error-artists",
            get(api_folder_rename_error_artists),
        )
        .route(
            "/api/folder-renames/settings",
            get(api_folder_renames_settings).put(api_folder_renames_settings_put),
        )
        .route(
            "/api/folder-renames/preview",
            post(api_folder_renames_preview),
        )
        .route(
            "/api/folder-renames/apply-template",
            post(api_folder_renames_apply_template),
        )
        .route(
            "/api/folder-renames/execute",
            post(api_folder_renames_execute),
        )
        .route(
            "/api/folder-renames/execute-all",
            post(api_folder_renames_execute_all),
        )
        .route("/api/folder-renames/auto", put(api_folder_renames_auto_put))
        .route(
            "/api/folder-renames/plans/{plan_id}/recheck",
            post(api_folder_plan_recheck),
        )
        .route(
            "/api/folder-renames/plans/{plan_id}/reconfirm",
            post(api_folder_plan_reconfirm),
        )
        .route(
            "/api/folder-renames/plans/{plan_id}/unconfirm",
            post(api_folder_plan_unconfirm),
        )
        .route(
            "/api/folder-renames/confirm-all",
            post(api_folder_plans_confirm_all),
        )
        .route(
            "/api/folder-renames/unconfirm-all",
            post(api_folder_plans_unconfirm_all),
        )
        .route(
            "/api/folder-renames/plans/{plan_id}/undo",
            post(api_folder_plan_undo),
        )
        .route("/api/backup", post(api_backup))
        .route("/api/ui-log", post(api_ui_log))
        .route("/api/logs/tail", get(api_logs_tail))
        .route(
            "/api/character-recognition/status",
            get(api_character_status),
        )
        .route(
            "/api/character-recognition/model-signature",
            get(api_character_signature),
        )
        .route("/api/artist-recognition/status", get(api_artist_status))
        .route("/api/ml-runtime/status", get(api_ml_runtime_status))
        .route("/api/ml-runtime/settings", get(api_ml_runtime_settings_get))
        .route("/api/ml-runtime/settings", put(api_ml_runtime_settings_put))
        .route("/api/ml-runtime/retry", post(api_ml_runtime_retry))
        .route(
            "/api/items/{item_id}/artist-suggestions",
            post(api_artist_suggestions),
        )
        .route(
            "/api/items/{item_id}/character-recognition",
            post(api_character_recognize),
        )
        .route(
            "/api/items/{item_id}/artist-suggestions/{artist_id}/confirm",
            post(api_confirm_artist_suggestion),
        )
        .route("/api/characters", post(api_create_character))
        .route(
            "/api/characters/clusters/backlog",
            get(api_character_clusters_backlog),
        )
        .route(
            "/api/characters/clusters/discover",
            post(api_character_clusters_discover),
        )
        .route(
            "/api/characters/clusters/commit",
            post(api_character_clusters_commit),
        )
        .route(
            "/api/characters/{character_id}",
            put(api_update_character).delete(api_delete_character),
        )
        .route(
            "/api/characters/{character_id}/references/{reference_id}",
            delete(api_delete_character_reference),
        )
        .route(
            "/api/characters/{character_id}/references/{reference_id}/verify",
            post(api_verify_character_reference),
        )
        .route(
            "/api/characters/{character_id}/references/verify-all",
            post(api_verify_all_character_references),
        )
        .route(
            "/api/characters/{character_id}/references/discover-candidates",
            post(api_discover_character_reference_candidates),
        )
        // Manual reference photo. The body is the raw image and the upload cap
        // is set per-route: axum's default body limit is 2 MB, far below a
        // normal photo.
        .route(
            "/api/characters/{character_id}/references/upload",
            post(api_upload_character_reference).layer(DefaultBodyLimit::max(
                gallery_accel::product_ui::REFERENCE_IMAGE_MAX_BYTES,
            )),
        )
        .route(
            "/api/characters/{character_id}/references/{reference_id}/image",
            get(api_character_reference_image),
        )
        .route(
            "/api/characters/import-from-tags/jobs/current",
            get(api_character_import_job_current),
        )
        .route(
            "/api/characters/import-from-tags/jobs",
            post(api_character_import_job_start),
        )
        .route(
            "/api/characters/import-from-tags/jobs/{job_id}/cancel",
            post(api_character_import_job_cancel),
        )
        .route(
            "/api/admin/rebuild-character-index",
            post(api_rebuild_character_index),
        )
        .route(
            "/api/pawchive/settings",
            get(api_get_pawchive_settings).put(api_save_pawchive_settings),
        )
        .route(
            "/api/pawchive/subscriptions",
            get(api_list_pawchive_subscriptions).post(api_add_pawchive_subscription),
        )
        .route(
            "/api/pawchive/subscriptions/{id}",
            delete(api_delete_pawchive_subscription),
        )
        .route(
            "/api/pawchive/subscriptions/{id}/toggle",
            post(api_toggle_pawchive_subscription),
        )
        .route(
            "/api/pawchive/subscriptions/{id}/mode",
            post(api_set_pawchive_subscription_mode),
        )
        .route("/api/pawchive/status", get(api_pawchive_status))
        .route("/api/pawchive/events", get(api_pawchive_events))
        .route("/api/pawchive/sync", post(api_pawchive_sync))
        .route("/api/pawchive/check", post(api_pawchive_check))
        // Observation only: re-derives every post from the library without
        // claiming or downloading anything, so the panel can show what is
        // actually there before any download is authorised.
        .route("/api/pawchive/reconcile", post(api_pawchive_reconcile))
        // Per-artist halves of the two buttons above, for the subscription row.
        // Same single round slot, so the panel's status line still describes
        // whichever round is actually running.
        .route(
            "/api/pawchive/subscriptions/{id}/check",
            post(api_check_pawchive_subscription),
        )
        .route(
            "/api/pawchive/subscriptions/{id}/reconcile",
            post(api_reconcile_pawchive_subscription),
        )
        .route(
            "/api/pawchive/audit-evidence",
            get(api_pawchive_audit_evidence),
        )
        .route(
            "/api/pawchive/subscriptions/{id}/summary",
            get(api_pawchive_subscription_summary),
        )
        .route(
            "/api/pawchive/subscriptions/{id}/posts",
            get(api_pawchive_subscription_posts),
        )
        .route(
            "/api/pawchive/posts/{id}/decisions",
            post(api_pawchive_post_decision),
        )
        .route(
            "/api/pawchive/posts/{id}/accept-legacy-scope",
            post(api_pawchive_accept_legacy_scope),
        )
        .route(
            "/api/pawchive/posts/{id}/acquisition",
            get(api_pawchive_post_acquisition),
        )
        .route(
            "/api/pawchive/posts/{id}/candidates",
            get(api_pawchive_post_candidates),
        )
        .route(
            "/api/pawchive/posts/{id}/attempts",
            get(api_pawchive_post_attempts),
        )
        .route(
            "/api/pawchive/selections/preview",
            post(api_pawchive_selection_preview),
        )
        .route(
            "/api/pawchive/selections",
            post(api_pawchive_create_selection),
        )
        .route("/api/pawchive/attempts", post(api_pawchive_create_attempt))
        .route(
            "/api/pawchive/attempts/{attempt_id}/cancel",
            post(api_pawchive_cancel_attempt),
        )
        .route(
            "/api/pawchive/posts/{id}/verify",
            post(api_pawchive_verify_post),
        )
        // 单文件重试 and 手动入库. Both are explicit instructions about one
        // resource or one work, so they are not gated on 启用订阅 or the
        // subscription's mode; they are still gated on read-only and on the
        // publish protocol that keeps an existing file from being replaced.
        .route(
            "/api/pawchive/posts/{id}/files",
            get(api_pawchive_list_post_files),
        )
        .route(
            "/api/pawchive/posts/{id}/files/{file_id}/retry",
            post(api_pawchive_file_retry),
        )
        .route(
            "/api/pawchive/posts/{id}/import",
            post(api_pawchive_post_import),
        )
        // Reconciliation reads: the stable work list, the content groups the
        // local index produced, the naming preview, and the same-day candidate
        // graph. None of them decides anything; the only writer here is the
        // manual-location mark, which records that the user moved a group.
        .route("/api/pawchive/posts", get(api_pawchive_post_list))
        .route("/api/pawchive/groups", get(api_content_groups))
        .route(
            "/api/pawchive/groups/{group_id}",
            get(api_content_group_detail),
        )
        .route(
            "/api/pawchive/groups/{group_id}/locations",
            post(api_mark_group_location),
        )
        .route(
            "/api/pawchive/pairing/preview",
            get(api_pawchive_pairing_preview),
        )
        .route(
            "/api/pawchive/naming/preview",
            get(api_pawchive_naming_preview),
        )
        .route(
            "/api/pawchive/naming/apply",
            post(api_pawchive_naming_apply),
        )
        .route(
            "/api/pawchive/groups/index",
            post(api_pawchive_index_groups),
        )
        .route(
            "/api/pawchive/receipts",
            post(api_pawchive_external_receipt),
        )
        // /api/v1 compatibility surface (B6 gate)
        .route(
            "/api/v1/settings",
            get(api_get_pawchive_settings).put(api_save_pawchive_settings),
        )
        .route(
            "/api/v1/subscriptions",
            get(api_list_pawchive_subscriptions).post(api_add_pawchive_subscription),
        )
        .route(
            "/api/v1/subscriptions/{id}",
            delete(api_delete_pawchive_subscription),
        )
        .route(
            "/api/v1/subscriptions/{id}/posts",
            get(api_pawchive_subscription_posts),
        )
        .route("/api/v1/status", get(api_pawchive_status))
        .route("/api/v1/posts", get(api_pawchive_post_list))
        .route(
            "/api/v1/posts/{id}/acquisition",
            get(api_pawchive_post_acquisition),
        )
        .route("/api/v1/attempts", post(api_pawchive_create_attempt))
        .route(
            "/api/v1/attempts/{attempt_id}/cancel",
            post(api_pawchive_cancel_attempt),
        )
        .route("/api/v1/receipts", post(api_pawchive_external_receipt))
        // Netdisk & JDownloader Local Bridge routes
        .route(
            "/api/netdisk/settings",
            get(api_netdisk_get_settings).put(api_netdisk_save_settings),
        )
        .route("/api/netdisk/token/rotate", post(api_netdisk_rotate_token))
        .route("/api/netdisk/script", post(api_netdisk_get_script))
        .route("/api/netdisk/test", post(api_netdisk_test))
        .route("/api/netdisk/connection", get(api_netdisk_connection))
        .route("/api/netdisk/connect", post(api_netdisk_connect))
        .route("/api/netdisk/disconnect", post(api_netdisk_disconnect))
        .route("/api/netdisk/path-check", post(api_netdisk_path_check))
        .route(
            "/api/netdisk/jobs",
            get(api_netdisk_list_jobs).post(api_netdisk_create_job),
        )
        .route(
            "/api/netdisk/jobs/{task_id}/{action}",
            post(api_netdisk_job_control),
        )
        .route(
            "/api/netdisk/bridge/exchange",
            post(api_netdisk_bridge_exchange),
        )
        .route(
            "/api/netdisk/bridge/script",
            post(api_netdisk_bridge_script),
        );

    app.layer(middleware::from_fn_with_state(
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

/// Build the application router published into `BootGate`.
///
/// When `outer_layers_attached` is true (`boot_gate_router` already ran
/// `with_static_ui`), skip attaching a duplicate `security_headers` +
/// `http_compression_layer` stack on the inner service.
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
        || lower == "application/json"
        || lower.ends_with("+json")
        || lower == "application/javascript"
        || lower == "application/x-javascript"
        || lower == "application/ecmascript"
        || lower == "application/xml"
        || lower == "application/xhtml+xml"
        || lower.ends_with("+xml")
        || lower == "application/vnd.apple.mpegurl"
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

/// Global hardening header: browsers must not sniff content types. Media
/// responses already carry a strict inline whitelist; this covers every other
/// response (including errors and static assets).
pub async fn security_headers(request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();
    let has_version_query = request.uri().query().is_some_and(|query| {
        query.split('&').any(|pair| {
            pair.strip_prefix("v=")
                .is_some_and(|value| !value.is_empty())
        })
    });
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // Versioned `/static/*?v=<release>` assets are cache-busted on every UI
    // release bump, so 200 OK responses can be cached immutably. Unversioned
    // static ESM imports and HTML document routes (`/` and `/{artist_path}`)
    // keep `no-cache` so upgrades revalidate and never serve stale bundles.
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
    path == "/api/content-hash"
        || path == "/api/image-preview"
        || path == "/api/file"
        || path.starts_with("/api/file/")
        // The recycle preview renders library images too, so a process started
        // without --enable-media must refuse it like /api/file does instead of
        // serving the same bytes through another path.
        || (path.starts_with("/api/recycle/") && path.ends_with("/preview"))
        // Archive inspection and member streaming access library archive files.
        // Without this, a process started without --enable-media answered 403
        // on /api/file and then inspected or handed out members through these routes.
        || path == "/api/archives/inspect"
        || path == "/api/archives/entry"
}

pub(super) fn is_ml_path(path: &str) -> bool {
    path == "/api/cluster-scores"
        || path == "/api/artist-reference-scores"
        || path == "/api/admin/rebuild-character-index"
        || path == "/api/ml-runtime/status"
        || path == "/api/ml-runtime/settings"
        || path == "/api/ml-runtime/retry"
        || path == "/api/artist-recognition/status"
        || path.starts_with("/api/characters/import-from-tags")
        || path.starts_with("/api/characters/clusters/")
        // Uploading a reference photo embeds it, so it needs the ML stack too.
        || (path.starts_with("/api/characters/") && path.ends_with("/references/upload"))
        || (path.starts_with("/api/characters/") && path.ends_with("/references/discover-candidates"))
        || path.contains("/artist-suggestions")
        || path.contains("/character-recognition")
}

pub(super) fn is_nonmutating_post(path: &str) -> bool {
    path == "/api/cluster-scores"
        || path == "/api/artist-reference-scores"
        || path == "/api/characters/clusters/discover"
        || path.ends_with("/artist-suggestions")
        || path.contains("/character-recognition")
        || path == "/api/archives/inspect"
        || (path.starts_with("/api/artists/") && path.ends_with("/folder-move/preview"))
        || path == "/api/folder-renames/preview"
        || path == "/api/pawchive/selections/preview"
        || path == "/api/netdisk/test"
}

async fn capability_gate(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let path = request.uri().path();
    if is_media_path(path) && !state.capabilities.allows_media() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "media capability is disabled"})),
        )
            .into_response();
    }
    if is_ml_path(path) && !state.capabilities.allows_ml() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "ml capability is disabled"})),
        )
            .into_response();
    }
    if !matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) && !is_nonmutating_post(path)
        && !state.capabilities.allows_writes()
    {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"error": "write capability is disabled"})),
        )
            .into_response();
    }
    next.run(request).await
}

/// The state-changing routes the plan calls the download-management surface.
///
/// This install has no accounts: it is a trusted-LAN application that serves
/// its own UI. Anything that starts work, changes where work writes, or records
/// a decision therefore has to be a request the operator made from that UI —
/// not one a page somewhere else in the browser talked the operator into. A GET
/// never mutates, so the method check in `management_gate` is what separates
/// reads from writes.
///
/// The answer is default-deny per namespace rather than a hand-written list of
/// handlers. Enumerating them failed twice: `/api/pawchive/selections` and
/// `/api/pawchive/attempts` were added with a download behind them and no entry
/// here, so a cross-site page could start a fetch with a simple POST. Under the
/// prefix rule a new mutating route is gated by construction, and the only way
/// to lose the gate is to add it to `EXEMPT` on purpose.
/// Routes that are not browser panel calls: the external-downloader receipt
/// endpoints (plus `/api/v1/receipts`) and the local JDownloader bridge
/// endpoints (`/api/netdisk/bridge/*`), each of which carries its own loopback
/// + token/contract gate instead of browser same-site `Origin` enforcement.
pub(super) fn is_origin_exempt_path(path: &str) -> bool {
    const EXEMPT: [&str; 2] = ["/api/pawchive/receipts", "/api/v1/receipts"];
    EXEMPT.contains(&path) || path.starts_with("/api/netdisk/bridge/")
}

pub(super) fn is_management_path(path: &str) -> bool {
    if is_origin_exempt_path(path) {
        return false;
    }
    path.starts_with("/api/pawchive/")
        || path == "/api/pawchive"
        || path.starts_with("/api/v1/")
        || path == "/api/v1"
        || path.starts_with("/api/netdisk/")
        || path == "/api/netdisk"
        || path.starts_with("/api/admin/")
}

/// Whether the request's `Origin` matches the authority it was sent to.
///
/// A browser attaches `Origin` to every cross-site request and never lets the
/// page forge it, so a mismatch is a page that is not this UI. Requests with no
/// `Origin` at all are not browser cross-site requests — curl, the FNpack
/// tooling and the local test suites all come through this way — and are left
/// to the capability check.
fn request_origin_is_same_site(headers: &HeaderMap) -> bool {
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return true;
    };
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    // "null" is what a sandboxed or file:// page sends; it names no authority,
    // so it can never match the one this request reached.
    origin.eq_ignore_ascii_case(&format!("http://{host}"))
        || origin.eq_ignore_ascii_case(&format!("https://{host}"))
}

/// The management token, when the operator set one.
///
/// Unset is the default: the plan's boundary is the local UI, and demanding a
/// token from it would break installs that never had one. Setting
/// `GALLERY_MANAGEMENT_TOKEN` adds the authorization half for deployments that
/// expose the app beyond the machine that runs it.
fn configured_management_token() -> Option<String> {
    std::env::var("GALLERY_MANAGEMENT_TOKEN")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let lhs = a.get(i).copied().unwrap_or(0);
        let rhs = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(lhs ^ rhs);
    }
    diff == 0
}

fn management_token_matches(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get("x-gallery-management-token")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .is_some_and(|presented| constant_time_eq(presented.as_bytes(), expected.as_bytes()))
}

/// Gate mutating routes against cross-site browser requests (same-site `Origin`
/// when `Origin` is present, exempting loopback-authenticated bridge/receipt
/// endpoints), and enforce `GALLERY_MANAGEMENT_TOKEN` on management routes when
/// configured.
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
                    return (
                        StatusCode::FORBIDDEN,
                        Json(json!({"error": "management token is required for this route"})),
                    )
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
            return (StatusCode::FORBIDDEN, Json(json!({"error": message}))).into_response();
        }
    }
    next.run(request).await
}

/// Attach classic static UI (`index.html` + assets) for primary mode.
///
/// UI loads `/static/style.css` and `/static/js/*.js` from the same directory
/// that holds `index.html` (mirrors FastAPI StaticFiles mount).
pub fn with_static_ui(router: Router, static_dir: PathBuf) -> Router {
    let index = static_dir.join("index.html");
    router
        .route("/favicon.ico", get(api_favicon))
        .route_service("/", ServeFile::new(index.clone()))
        .nest_service("/static", ServeDir::new(static_dir))
        .route_service("/{artist_path}", ServeFile::new(index))
        .layer(middleware::from_fn(security_headers))
        .layer(http_compression_layer())
}

/// The fully-built application router, published to the boot gate the moment
/// startup finishes.
pub type SharedRealRouter = Arc<std::sync::OnceLock<axum::routing::RouterIntoService<Body>>>;

/// Everything the boot gate answers with while the heavyweight startup (pool,
/// crash reconciliation, workers) runs after the listener is already bound.
///
/// The listener used to bind only after that work, so an update's first boot
/// read as "connection refused" for as long as the initialization took — and
/// forever when it hung. With the gate, the port answers immediately: health
/// reports the startup phase, the UI shell loads, and every other route says
/// `initializing` until the real router takes over.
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

    /// Where the shared router is published when startup completes.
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

/// The bind-ready application: static shell plus a fallback that either
/// delegates to the real router (startup done) or answers "initializing".
pub fn boot_gate_router(gate: BootGate, static_dir: Option<PathBuf>) -> Router {
    let mut app = Router::new()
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
        // Startup is done: the request belongs to the real application.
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
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "error": "initializing",
            "phase": gate.phase(),
            "elapsed_seconds": gate.elapsed_seconds(),
        })),
    )
        .into_response()
}

/// Whether a stored path names `root` itself or something inside it, judged on
/// path segments rather than on the raw string prefix.
///
/// A bare `str::starts_with` made `/pictures` claim `/pictures2/Alice` and
/// `/pictures_old/Alice`, inflating the health panel's per-root artist counts
/// for any install whose roots share a prefix. Separators are normalized first:
/// `artists.path` keeps the platform separator, while the configured roots may
/// spell it either way.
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

pub(super) fn blocking_http_error(error: tokio::task::JoinError) -> (StatusCode, Json<Value>) {
    to_http_error(anyhow::anyhow!(error.to_string()))
}

pub(super) fn to_http_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    // Details (including server paths from the anyhow chain) stay in the
    // process log; the response body is generic so paths never leak to clients.
    log_error!("request failed: {error:#}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "internal server error"})),
    )
}

pub(super) fn to_media_path_http_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    let message = error.to_string();
    if message == "path not allowed"
        || message == "file not found or not allowed"
        || message.starts_with("No such file or directory")
    {
        return (StatusCode::NOT_FOUND, Json(json!({"error": message})));
    }
    to_http_error(error)
}

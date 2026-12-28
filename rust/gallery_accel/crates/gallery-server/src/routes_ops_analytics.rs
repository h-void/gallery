//! Axum HTTP router for P1-3 database operational diagnostics, backup snapshot
//! downloads & staged restore, library overview insights, artist cover wall,
//! encrypted off-site backups (WebDAV/S3), and streaming JSONL / external
//! library metadata migration.

use std::io::{self, Cursor, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::io::ReaderStream;

use crate::route_kit::{
    db_get, db_get_q, mgmt_put_j, ok_json, ok_value, parse_optional_json, same_site_put_pj,
    to_json, ApiError, ApiResponse, ApiResult,
};
use crate::routes::AppState;
use gallery_accel::db_ops_analytics::{
    ensure_ops_analytics_tables, library_overview_stats, list_artist_covers, list_db_backups,
    read_pending_restore_manifest, resolve_safe_backup_path, run_db_quick_check_with_path,
    set_artist_cover, stage_db_restore_with_conn, OpsClientError,
};
use gallery_accel::metadata_extract::resolve_metadata_cache_dir;
use gallery_accel::metadata_migrate::{
    export_metadata_jsonl_to_file, export_metadata_jsonl_to_writer, import_external_library,
    import_metadata_jsonl, import_report_to_json, ExternalImportFormat, ExternalImportOptions,
    JsonlImportOptions,
};
use gallery_accel::remote_backup::{
    load_remote_backup_settings, load_remote_backup_status, merge_remote_backup_settings_update,
    redacted_remote_backup_settings_value, run_encrypted_remote_backup,
    save_remote_backup_settings,
};
use gallery_accel::route_params::deserialize_bool_lenient;

const MAX_JSONL_IMPORT_BODY_BYTES: usize = 64 * 1024 * 1024;
const STREAM_CHUNK_FLUSH_BYTES: usize = 64 * 1024;

fn stream_attachment_response(
    body: Body,
    content_type: &'static str,
    filename: &str,
    content_length: Option<u64>,
) -> Response {
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    let safe_disposition = format!("attachment; filename=\"{}\"", filename.replace('"', "_"));
    if let Ok(val) = HeaderValue::from_str(&safe_disposition) {
        headers.insert(header::CONTENT_DISPOSITION, val);
    }
    if let Some(len) = content_length {
        if let Ok(val) = HeaderValue::from_str(&len.to_string()) {
            headers.insert(header::CONTENT_LENGTH, val);
        }
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Exported sub-router for Wave 3 P1-3 database ops, insights, artist covers,
/// encrypted off-site backups, and metadata migration endpoints.
pub fn ops_analytics_routes() -> Router<AppState> {
    Router::new()
        .route("/api/ops/db/quick-check", post(api_ops_db_quick_check))
        .route("/api/ops/db/backups", get(api_ops_db_backups))
        .route(
            "/api/ops/db/backups/{filename}/download",
            get(api_ops_db_backup_download),
        )
        .route("/api/ops/db/restore-stage", post(api_ops_db_restore_stage))
        .route(
            "/api/stats/library-overview",
            get(api_stats_library_overview),
        )
        .route(
            "/api/artists/covers",
            db_get_q(|c, q: ArtistCoversQuery| -> ApiResult<_> {
                let mut covers = list_artist_covers(c)?;
                if let Some(raw_q) = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    let needle = raw_q.to_ascii_lowercase();
                    covers.retain(|c| {
                        c.name.to_ascii_lowercase().contains(&needle)
                            || c.search_text.to_ascii_lowercase().contains(&needle)
                    });
                }
                use std::cmp::Reverse;
                match q.sort.as_deref().map(str::trim) {
                    Some("items" | "count") => {
                        covers.sort_by_key(|c| Reverse((c.item_count, c.total_bytes)));
                    }
                    Some("size" | "bytes") => {
                        covers.sort_by_key(|c| Reverse((c.total_bytes, c.item_count)));
                    }
                    Some("latest" | "date") => {
                        covers.sort_by(|a, b| {
                            b.latest_date
                                .cmp(&a.latest_date)
                                .then_with(|| b.item_count.cmp(&a.item_count))
                        });
                    }
                    Some("untagged") => {
                        covers.sort_by_key(|c| Reverse((c.untagged_count, c.item_count)));
                    }
                    _ => {}
                }
                Ok(json!({"ok": true, "total": covers.len(), "artists": covers}))
            }),
        )
        .route(
            "/api/artists/{artist_id}/cover",
            same_site_put_pj(|c, artist_id: i64, b: SetArtistCoverBody| -> ApiResult<_> {
                ensure_ops_analytics_tables(c)?;
                ok_value(set_artist_cover(c, artist_id, b.item_id)?)
            }),
        )
        .route(
            "/api/ops/remote-backup/settings",
            db_get(|c| {
                Ok::<_, anyhow::Error>(redacted_remote_backup_settings_value(
                    &load_remote_backup_settings(c)?,
                ))
            })
            .merge(mgmt_put_j(|c, patch: Value| -> ApiResult<_> {
                let next =
                    merge_remote_backup_settings_update(&load_remote_backup_settings(c)?, &patch)
                        .map_err(ApiError::bad_request)?;
                save_remote_backup_settings(c, &next)?;
                Ok(redacted_remote_backup_settings_value(&next))
            })),
        )
        .route(
            "/api/ops/remote-backup/status",
            db_get(|c| ok_value(load_remote_backup_status(c)?)),
        )
        .route("/api/ops/remote-backup/run", post(api_remote_backup_run))
        .route("/api/ops/export/jsonl", get(api_ops_export_jsonl))
        .route(
            "/api/ops/import/jsonl",
            post(api_ops_import_jsonl).layer(DefaultBodyLimit::max(MAX_JSONL_IMPORT_BODY_BYTES)),
        )
        .route("/api/ops/import/external", post(api_ops_import_external))
}

async fn api_ops_db_quick_check(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    state.require_management(&headers, false)?;
    let db_path = state.db_path.clone();
    to_json(
        state
            .spawn_blocking_read(move |conn| {
                Ok(run_db_quick_check_with_path(conn, Some(&db_path))?)
            })
            .await?,
    )
}

async fn api_ops_db_backups(State(state): State<AppState>) -> ApiResult {
    let data_dir = state.data_dir.clone();
    state
        .spawn_blocking_raw(move || {
            let backups = list_db_backups(&data_dir)?;
            let total_size_bytes: u64 = backups.iter().map(|b| b.size_bytes).sum();
            let pending_restore = read_pending_restore_manifest(&data_dir);
            Ok(Json(json!({
                "ok": true,
                "count": backups.len(),
                "total_size_bytes": total_size_bytes,
                "backups": backups,
                "pending_restore": pending_restore,
            })))
        })
        .await
}

async fn api_ops_db_backup_download(
    State(state): State<AppState>,
    Path(filename): Path<String>,
) -> ApiResponse {
    let data_dir = state.data_dir.clone();
    let resolved = state
        .spawn_blocking_raw(move || Ok(resolve_safe_backup_path(&data_dir, &filename)?))
        .await?;
    let file = tokio::fs::File::open(&resolved.canonical_path).await?;
    Ok(stream_attachment_response(
        Body::from_stream(ReaderStream::new(file)),
        "application/vnd.sqlite3",
        &resolved.download_filename,
        Some(resolved.size_bytes),
    ))
}

#[derive(Debug, Default, Deserialize)]
struct RestoreStageBody {
    #[serde(default, alias = "snapshot", alias = "snapshot_path")]
    filename: String,
}

async fn api_ops_db_restore_stage(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<RestoreStageBody>,
) -> ApiResult {
    state.require_management(&headers, true)?;
    let data_dir = state.data_dir.clone();
    let report = state
        .spawn_blocking_read(move |conn| {
            Ok(stage_db_restore_with_conn(
                Some(conn),
                &data_dir,
                &body.filename,
            )?)
        })
        .await?;
    ok_json(report)
}

const LIBRARY_OVERVIEW_CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, Default, Deserialize)]
struct LibraryOverviewQuery {
    #[serde(default, deserialize_with = "deserialize_bool_lenient")]
    refresh: Option<bool>,
}

#[derive(Clone)]
struct CachedLibraryOverview {
    db_path: String,
    data_dir: PathBuf,
    cache_dir: Option<PathBuf>,
    write_generation: u64,
    data_version: i64,
    cached_at: Instant,
    payload: Value,
}

fn library_overview_cache() -> &'static Mutex<Option<CachedLibraryOverview>> {
    static CACHE: OnceLock<Mutex<Option<CachedLibraryOverview>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

async fn api_stats_library_overview(
    State(state): State<AppState>,
    Query(query): Query<LibraryOverviewQuery>,
) -> ApiResult {
    let data_dir = state.data_dir.clone();
    let cache_dir = resolve_metadata_cache_dir(Some(&data_dir));
    let force_refresh = query.refresh.unwrap_or(false);
    let write_generation = gallery_accel::db::db_write_generation();

    state
        .spawn_blocking_json(move |conn| {
            let db_path = conn.path().unwrap_or_default().to_string();
            let data_version: i64 = conn
                .pragma_query_value(None, "data_version", |row| row.get(0))
                .unwrap_or(0);
            if !force_refresh {
                if let Ok(guard) = library_overview_cache().lock() {
                    if let Some(entry) = guard.as_ref().filter(|e| {
                        e.db_path == db_path
                            && e.data_dir == data_dir
                            && e.cache_dir == cache_dir
                            && e.write_generation == write_generation
                            && e.data_version == data_version
                            && e.cached_at.elapsed() < LIBRARY_OVERVIEW_CACHE_TTL
                    }) {
                        let mut val = entry.payload.clone();
                        if let Some(obj) = val.as_object_mut() {
                            obj.insert("cached".to_string(), json!(true));
                        }
                        return Ok(val);
                    }
                }
            }
            let stats = library_overview_stats(conn, &data_dir, cache_dir.as_deref())?;
            let mut val = serde_json::to_value(stats)?;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("ok".to_string(), json!(true));
                obj.insert("cached".to_string(), json!(false));
            }
            if let Ok(mut guard) = library_overview_cache().lock() {
                *guard = Some(CachedLibraryOverview {
                    db_path,
                    data_dir,
                    cache_dir,
                    write_generation,
                    data_version,
                    cached_at: Instant::now(),
                    payload: val.clone(),
                });
            }
            Ok(val)
        })
        .await
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ArtistCoversQuery {
    q: Option<String>,
    sort: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct SetArtistCoverBody {
    #[serde(default)]
    item_id: Option<i64>,
}

async fn api_remote_backup_run(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    state.require_management(&headers, true)?;
    let settings = state
        .spawn_blocking_read(|conn| Ok(load_remote_backup_settings(conn)?))
        .await?;
    let result = run_encrypted_remote_backup(Arc::clone(&state.pool), settings)
        .await
        .map_err(|err| {
            if let Some(client_err) = err.downcast_ref::<OpsClientError>() {
                return ApiError::new(client_err.status, client_err.message.clone());
            }
            // Error text from `run_encrypted_remote_backup` is already secret-scrubbed.
            log_error!("remote backup run failed: {err}");
            ApiError::new(StatusCode::BAD_GATEWAY, err.to_string())
        })?;
    to_json(result)
}

#[derive(Debug, Default, Deserialize)]
struct ExportJsonlQuery {
    #[serde(
        default,
        alias = "save_to_exports",
        alias = "to_file",
        deserialize_with = "deserialize_bool_lenient"
    )]
    save: Option<bool>,
}

struct ChunkedChannelWriter {
    tx: mpsc::Sender<Result<Bytes, io::Error>>,
    buf: Vec<u8>,
}

impl ChunkedChannelWriter {
    fn new(tx: mpsc::Sender<Result<Bytes, io::Error>>) -> Self {
        Self {
            tx,
            buf: Vec::with_capacity(STREAM_CHUNK_FLUSH_BYTES),
        }
    }

    fn flush_chunk(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = Bytes::from(std::mem::take(&mut self.buf));
        self.tx
            .blocking_send(Ok(chunk))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "client closed export stream"))
    }
}

impl Write for ChunkedChannelWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= STREAM_CHUNK_FLUSH_BYTES {
            self.flush_chunk()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_chunk()
    }
}

async fn api_ops_export_jsonl(
    State(state): State<AppState>,
    Query(query): Query<ExportJsonlQuery>,
) -> ApiResponse {
    if query.save.unwrap_or(false) {
        let data_dir = state.data_dir.clone();
        let file_res = state
            .spawn_blocking_read(move |conn| Ok(export_metadata_jsonl_to_file(conn, &data_dir)?))
            .await?;
        return Ok(to_json(file_res)?.into_response());
    }

    let pool = Arc::clone(&state.pool);
    let (tx, mut rx) = mpsc::channel::<Result<Bytes, io::Error>>(16);
    tokio::task::spawn_blocking(move || {
        let conn = match pool.get() {
            Ok(c) => c,
            Err(err) => {
                log_error!("jsonl export db connection failed: {err}");
                let _ = tx.blocking_send(Err(io::Error::other("database unavailable")));
                return;
            }
        };
        let mut writer = ChunkedChannelWriter::new(tx.clone());
        if let Err(err) = export_metadata_jsonl_to_writer(&conn, &mut writer) {
            log_error!("jsonl stream export failed: {err}");
            let _ = tx.blocking_send(Err(io::Error::other("export stream error")));
            return;
        }
        let _ = writer.flush();
    });

    let body = Body::from_stream(futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx)));
    let filename = format!(
        "gallery-metadata-{}.jsonl",
        Utc::now().format("%Y%m%d-%H%M%S")
    );
    Ok(stream_attachment_response(
        body,
        "application/x-ndjson; charset=utf-8",
        &filename,
        None,
    ))
}

#[derive(Debug, Default, Deserialize)]
struct ImportJsonlQuery {
    #[serde(default, deserialize_with = "deserialize_bool_lenient")]
    dry_run: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_bool_lenient")]
    import_profile_links: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_bool_lenient")]
    import_characters: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ImportJsonlJsonBody {
    #[serde(alias = "content", alias = "data")]
    jsonl: String,
    dry_run: Option<bool>,
    import_profile_links: Option<bool>,
    import_characters: Option<bool>,
}

async fn api_ops_import_jsonl(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ImportJsonlQuery>,
    body_bytes: Bytes,
) -> ApiResult {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"));

    let (raw_jsonl, parsed_dry, parsed_links, parsed_chars) = if is_json {
        let p: ImportJsonlJsonBody = parse_optional_json(&body_bytes)?;
        (
            p.jsonl.into_bytes(),
            p.dry_run,
            p.import_profile_links,
            p.import_characters,
        )
    } else {
        (body_bytes.to_vec(), None, None, None)
    };
    let options = JsonlImportOptions {
        dry_run: parsed_dry.or(query.dry_run).unwrap_or(false),
        import_profile_links: parsed_links.or(query.import_profile_links).unwrap_or(true),
        import_characters: parsed_chars.or(query.import_characters).unwrap_or(true),
    };

    state.require_management(&headers, !options.dry_run)?;
    if raw_jsonl.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(ApiError::bad_request(
            "JSONL import payload must not be empty",
        ));
    }
    let data_dir = state.data_dir.clone();
    state
        .spawn_blocking_json(move |conn| {
            let report = import_metadata_jsonl(conn, &data_dir, Cursor::new(raw_jsonl), &options)?;
            Ok(import_report_to_json(&report)?)
        })
        .await
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ImportExternalBody {
    #[serde(alias = "kind")]
    format: String,
    #[serde(alias = "path")]
    source_path: String,
    dry_run: bool,
    artist_id: Option<i64>,
    allowed_namespaces: Option<Vec<String>>,
}

async fn api_ops_import_external(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ImportExternalBody>,
) -> ApiResult {
    state.require_management(&headers, !body.dry_run)?;
    let format = ExternalImportFormat::parse(&body.format)?;
    let source_path_trimmed = body.source_path.trim();
    if source_path_trimmed.is_empty() {
        return Err(ApiError::bad_request("source_path is required"));
    }
    let options = ExternalImportOptions {
        format,
        source_path: PathBuf::from(source_path_trimmed),
        dry_run: body.dry_run,
        artist_id: body.artist_id,
        allowed_namespaces: body.allowed_namespaces,
    };
    let data_dir = state.data_dir.clone();
    state
        .spawn_blocking_json(move |conn| {
            let report = import_external_library(conn, &data_dir, &options)?;
            Ok(import_report_to_json(&report)?)
        })
        .await
}

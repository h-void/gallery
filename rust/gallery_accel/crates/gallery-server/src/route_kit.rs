//! Shared HTTP route toolkit: unified `ApiError`, auth/origin gates, blocking
//! SQLite/ML dispatch helpers on `AppState`, SFW guards, response builders, and
//! declarative Axum `MethodRouter` combinators shared across all `routes*.rs`.

use std::convert::Infallible;
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{self, AsHeaderName};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put, MethodRouter};
use axum::Json;
use futures_util::Stream;
use rusqlite::{params, Connection, OptionalExtension};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::agent_approvals::ApprovalError;
use crate::routes::AppState;
use gallery_accel::db::{open_writable_db, DbPool, PooledConn};
use gallery_accel::db_ops_analytics::OpsClientError;
use gallery_accel::event_bus::{EventBus, GalleryEvent};
use gallery_accel::ingest_clipper::BridgeClientError;
use gallery_accel::item_stacks::StackError;
use gallery_accel::media_roots::MediaRoots;
use gallery_accel::media_serve::{attachment_disposition, check_media_path_sfw};
use gallery_accel::netdisk::{BridgeConflict, BridgeInvalid};
use gallery_accel::opds::OpdsError;
use gallery_accel::organize_primitives::OrganizeClientError;
use gallery_accel::pawchive::{AttemptError, SelectionError};
use gallery_accel::pools::PoolError;
use gallery_accel::scan::ScanSlotGuard;
use gallery_accel::sfw_filter::check_item_allowed_in_sfw;
use gallery_accel::tag_taxonomy::TaxonomyError;
use gallery_accel::work_naming::NamingApplyError;

pub const ARCHIVE_PASSWORD_HEADER: &str = "x-archive-password";
pub const BUSY_FILE_OP: &str = "another file operation is running";
pub const BUSY_SCAN_OP: &str = "a scan or file operation is already running";

pub type ApiResult<T = Json<Value>> = Result<T, ApiError>;
pub type ApiResponse = Result<Response, ApiError>;

#[derive(Debug)]
pub struct ApiError(pub StatusCode, pub Value);

macro_rules! err_ctor {
    ($($name:ident => $status:ident),+ $(,)?) => {
        $(pub fn $name(msg: impl Into<String>) -> Self {
            Self::new(StatusCode::$status, msg)
        })+
    };
    (fixed $($name:ident => ($status:ident, $msg:literal)),+ $(,)?) => {
        $(pub fn $name() -> Self {
            Self::new(StatusCode::$status, $msg)
        })+
    };
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self(status, json!({"error": message.into()}))
    }
    pub fn json(status: StatusCode, body: Value) -> Self {
        Self(status, body)
    }
    err_ctor!(
        bad_request => BAD_REQUEST,
        unauthorized => UNAUTHORIZED,
        forbidden => FORBIDDEN,
        not_found => NOT_FOUND,
        conflict => CONFLICT,
        payload_too_large => PAYLOAD_TOO_LARGE,
        unprocessable => UNPROCESSABLE_ENTITY,
        service_unavailable => SERVICE_UNAVAILABLE,
    );
    err_ctor!(fixed
        write_disabled => (NOT_IMPLEMENTED, "write capability is disabled"),
        media_disabled => (FORBIDDEN, "media capability is disabled"),
        ml_disabled => (FORBIDDEN, "ml capability is disabled"),
        sfw_hidden => (FORBIDDEN, "item is hidden by SFW safety mode"),
    );
    /// Log full detail server-side and return a generic 500 body so host paths never leak.
    pub fn internal(err: impl std::fmt::Display) -> Self {
        log_error!("request failed: {err:#}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
    }
    pub fn into_tuple(self) -> (StatusCode, Json<Value>) {
        (self.0, Json(self.1))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}

impl From<(StatusCode, Value)> for ApiError {
    fn from((status, body): (StatusCode, Value)) -> Self {
        Self(status, body)
    }
}

impl From<(StatusCode, Json<Value>)> for ApiError {
    fn from((status, Json(body)): (StatusCode, Json<Value>)) -> Self {
        Self(status, body)
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        macro_rules! downcast_status {
            ($($ty:ty),+ $(,)?) => {
                $(if let Some(e) = err.downcast_ref::<$ty>() {
                    return Self::new(e.status, e.message.clone());
                })+
            };
        }
        downcast_status!(
            OpsClientError,
            BridgeClientError,
            OrganizeClientError,
            StackError,
            PoolError,
            TaxonomyError,
        );
        if let Some(e) = err.downcast_ref::<BridgeConflict>() {
            return Self::conflict(e.0.clone());
        }
        if let Some(e) = err.downcast_ref::<BridgeInvalid>() {
            return Self::bad_request(e.0.clone());
        }
        Self::internal(err)
    }
}

impl From<OpdsError> for ApiError {
    fn from(err: OpdsError) -> Self {
        Self(err.status, err.to_json_body())
    }
}

impl From<ApprovalError> for ApiError {
    fn from(err: ApprovalError) -> Self {
        match err {
            ApprovalError::NotFound(m) => Self::not_found(m),
            ApprovalError::Conflict(m) | ApprovalError::Busy(m) => Self::conflict(m),
            ApprovalError::PreconditionConflict { message, drift } => Self::json(
                StatusCode::CONFLICT,
                json!({
                    "error": message,
                    "conflict_type": "precondition_drift",
                    "drift": drift,
                }),
            ),
            ApprovalError::BadRequest(m) => Self::bad_request(m),
            ApprovalError::WritesDisabled(m) => Self::new(StatusCode::NOT_IMPLEMENTED, m),
            ApprovalError::Internal(e) => Self::internal(e),
        }
    }
}

impl From<SelectionError> for ApiError {
    fn from(err: SelectionError) -> Self {
        match err {
            SelectionError::RequestConflict => {
                Self::conflict("request id already used for another request")
            }
            SelectionError::UnknownPosts(ids) => Self::json(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"error": "unknown posts", "unknown_posts": ids}),
            ),
            SelectionError::Internal(msg) => Self::internal(msg),
            other => Self::bad_request(other.to_string()),
        }
    }
}

impl From<AttemptError> for ApiError {
    fn from(err: AttemptError) -> Self {
        match err {
            AttemptError::RequestConflict(id) => Self::json(
                StatusCode::CONFLICT,
                json!({"error": "request id already used for another selection", "request_id": id}),
            ),
            AttemptError::SelectionExpired(id) => Self::json(
                StatusCode::CONFLICT,
                json!({"error": "selection expired", "selection_id": id}),
            ),
            AttemptError::SelectionEmpty(id) => Self::json(
                StatusCode::BAD_REQUEST,
                json!({"error": "selection holds no direct resource to fetch", "selection_id": id}),
            ),
            other @ AttemptError::NotFound(_) => Self::not_found(other.to_string()),
            AttemptError::Internal(msg) => Self::internal(msg),
        }
    }
}

impl From<NamingApplyError> for ApiError {
    fn from(err: NamingApplyError) -> Self {
        match err {
            NamingApplyError::RevisionConflict { expected, current } => Self::json(
                StatusCode::CONFLICT,
                json!({
                    "error": "naming revision conflict",
                    "expected_revision": expected,
                    "current_revision": current,
                }),
            ),
            NamingApplyError::ArchiveOperationInProgress(detail) => Self::json(
                StatusCode::CONFLICT,
                json!({"error": "archive operation in progress", "detail": detail}),
            ),
            NamingApplyError::Database(e) => Self::internal(e),
            NamingApplyError::Other(msg) => Self::bad_request(msg),
        }
    }
}

macro_rules! impl_internal_from {
    ($($ty:ty),+ $(,)?) => {
        $(impl From<$ty> for ApiError {
            fn from(err: $ty) -> Self {
                Self::internal(err)
            }
        })+
    };
}
impl_internal_from!(
    rusqlite::Error,
    serde_json::Error,
    std::io::Error,
    tokio::task::JoinError,
    axum::http::Error,
);

pub fn map_media_path_error(error: anyhow::Error) -> ApiError {
    let msg = error.to_string();
    if msg == "path not allowed"
        || msg == "file not found or not allowed"
        || msg.starts_with("No such file or directory")
    {
        return ApiError::not_found(msg);
    }
    ApiError::from(error)
}

pub fn to_json<T: Serialize>(value: T) -> ApiResult {
    Ok(Json(serde_json::to_value(value)?))
}

pub fn ok_value<T: Serialize>(value: T) -> ApiResult<Value> {
    let mut val = serde_json::to_value(value)?;
    if let Some(obj) = val.as_object_mut() {
        obj.insert("ok".to_string(), Value::Bool(true));
    }
    Ok(val)
}

pub fn ok_json<T: Serialize>(value: T) -> ApiResult {
    Ok(Json(ok_value(value)?))
}

pub fn parse_optional_json<T: Default + DeserializeOwned>(bytes: &Bytes) -> ApiResult<T> {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(T::default());
    }
    serde_json::from_slice(bytes)
        .map_err(|err| ApiError::bad_request(format!("invalid JSON body: {err}")))
}

pub fn parse_required_json<T: DeserializeOwned>(bytes: &Bytes) -> ApiResult<T> {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(ApiError::bad_request("json request body is required"));
    }
    serde_json::from_slice(bytes)
        .map_err(|err| ApiError::bad_request(format!("invalid json body: {err}")))
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= usize::from(a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0));
    }
    diff == 0
}

pub fn header_trimmed<K: AsHeaderName>(headers: &HeaderMap, name: K) -> Option<&str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

pub fn request_origin_is_same_site(headers: &HeaderMap) -> bool {
    let Some(origin) = header_trimmed(headers, header::ORIGIN) else {
        return true;
    };
    let Some(host) = header_trimmed(headers, header::HOST) else {
        return false;
    };
    origin.eq_ignore_ascii_case(&format!("http://{host}"))
        || origin.eq_ignore_ascii_case(&format!("https://{host}"))
}

pub fn management_token_matches(headers: &HeaderMap, expected: &str, allow_bearer: bool) -> bool {
    if header_trimmed(headers, "x-gallery-management-token")
        .is_some_and(|p| constant_time_eq(p.as_bytes(), expected.as_bytes()))
    {
        return true;
    }
    if allow_bearer {
        if let Some(auth) = header_trimmed(headers, header::AUTHORIZATION) {
            if auth
                .get(0..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
            {
                let token = auth[7..].trim();
                if !token.is_empty() && constant_time_eq(token.as_bytes(), expected.as_bytes()) {
                    return true;
                }
            }
        }
    }
    false
}

pub fn extract_archive_password(headers: &HeaderMap, fallback: Option<&str>) -> Option<String> {
    headers
        .get(ARCHIVE_PASSWORD_HEADER)
        .and_then(|v| std::str::from_utf8(v.as_bytes()).ok())
        .filter(|s| !s.is_empty())
        .or_else(|| fallback.filter(|p| !p.is_empty()))
        .map(str::to_string)
}

pub fn if_none_match_str_matches(raw: &str, etag: &str) -> bool {
    let trimmed = raw.trim();
    trimmed == "*"
        || trimmed.split(',').any(|c| {
            let c = c.trim();
            c.strip_prefix("W/").unwrap_or(c) == etag
        })
}

pub fn bytes_response(
    status: StatusCode,
    content_type: &str,
    cache_control: &str,
    etag: Option<&str>,
    attachment: Option<&str>,
    bytes: Vec<u8>,
) -> Response {
    let mut b = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::CONTENT_LENGTH, bytes.len());
    if let Some(tag) = etag {
        b = b.header(header::ETAG, tag);
    }
    if let Some(name) = attachment {
        b = b.header(header::CONTENT_DISPOSITION, attachment_disposition(name));
    }
    b.body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub fn not_modified_response(etag: &str, cache_control: &str) -> Response {
    Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .header(header::ETAG, etag)
        .header(header::CACHE_CONTROL, cache_control)
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub fn sse_response<S: Stream<Item = Result<SseEvent, Infallible>> + Send + 'static>(
    event_stream: S,
) -> Response {
    let mut resp = Sse::new(event_stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(30))
                .text("keepalive"),
        )
        .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp.headers_mut().insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    resp
}

/// SSE stream that emits `first`, then every event-bus message `frame` maps to a frame.
/// Callers subscribe before building `first` so concurrent events are buffered.
pub fn bus_sse_response<F>(
    bus: EventBus,
    rx: broadcast::Receiver<GalleryEvent>,
    first: SseEvent,
    frame: F,
) -> Response
where
    F: Fn(&GalleryEvent) -> Option<SseEvent> + Send + 'static,
{
    let init = (Some(first), rx, bus, frame);
    sse_response(futures_util::stream::unfold(
        init,
        |(first, mut rx, bus, frame)| async move {
            if let Some(ev) = first {
                return Some((Ok(ev), (None, rx, bus, frame)));
            }
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        if let Some(out) = frame(&ev) {
                            return Some((Ok(out), (None, rx, bus, frame)));
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => bus.record_lagged(skipped),
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        },
    ))
}

pub enum DedicatedOrPooledConn {
    Dedicated(Connection),
    Pooled(PooledConn),
}

impl Deref for DedicatedOrPooledConn {
    type Target = Connection;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Dedicated(c) => c,
            Self::Pooled(c) => c,
        }
    }
}

/// Long-running ML inference / backup handlers open a dedicated writable
/// connection so multi-second passes never pin a slot in the HTTP `DbPool`.
pub fn open_ml_conn(pool: &Arc<DbPool>, db_path: &Path) -> anyhow::Result<DedicatedOrPooledConn> {
    if !pool.config().read_only
        && db_path != Path::new(":memory:")
        && !db_path.to_string_lossy().starts_with("file::memory:")
    {
        open_writable_db(db_path).map(DedicatedOrPooledConn::Dedicated)
    } else {
        pool.get().map(DedicatedOrPooledConn::Pooled)
    }
}

pub fn ensure_item_sfw_allowed(
    conn: &Connection,
    item_id: i64,
    require_exists: bool,
) -> ApiResult<()> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1)",
        params![item_id],
        |r| r.get(0),
    )?;
    if !exists {
        return if require_exists {
            Err(ApiError::not_found("item not found"))
        } else {
            Ok(())
        };
    }
    if !check_item_allowed_in_sfw(conn, item_id)? {
        return Err(ApiError::sfw_hidden());
    }
    Ok(())
}

pub struct ActiveMediaItem {
    pub artist_id: Option<i64>,
    pub file_path: String,
    pub file_name: String,
    pub media_type: String,
    pub is_archive: bool,
}

pub fn load_active_item_sfw(
    conn: &Connection,
    roots: &MediaRoots,
    item_id: i64,
) -> ApiResult<ActiveMediaItem> {
    let row: Option<(Option<i64>, String, String, String, i64, i64)> = conn
        .query_row(
            "SELECT artist_id, file_path, file_name, media_type, is_archive, COALESCE(missing, 0)
             FROM items WHERE id = ?1",
            params![item_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((artist_id, file_path, file_name, media_type, is_archive, 0)) = row else {
        return Err(ApiError::not_found("item not found"));
    };
    if !check_item_allowed_in_sfw(conn, item_id)? {
        return Err(ApiError::sfw_hidden());
    }
    check_media_path_sfw(conn, &file_path, roots)?;
    Ok(ActiveMediaItem {
        artist_id,
        file_path,
        file_name,
        media_type,
        is_archive: is_archive != 0,
    })
}

macro_rules! def_blocking_json {
    ($name:ident => $inner:ident ($($arg:ty),*)) => {
        pub async fn $name(
            &self,
            work: impl FnOnce($($arg),*) -> ApiResult<Value> + Send + 'static,
        ) -> ApiResult {
            self.$inner(work).await.map(Json)
        }
    };
}

impl AppState {
    pub fn allows_writes(&self) -> bool {
        self.capabilities.writes && !self.capabilities.read_only
    }
    pub fn require_writes(&self) -> ApiResult<()> {
        self.allows_writes()
            .then_some(())
            .ok_or_else(ApiError::write_disabled)
    }
    pub fn require_media(&self) -> ApiResult<()> {
        self.capabilities
            .media
            .then_some(())
            .ok_or_else(ApiError::media_disabled)
    }
    pub fn require_same_site_write(&self, headers: &HeaderMap) -> ApiResult<()> {
        self.require_writes()?;
        request_origin_is_same_site(headers)
            .then_some(())
            .ok_or_else(|| ApiError::forbidden("cross-site mutating request is refused"))
    }
    pub fn require_management_with_policy(
        &self,
        headers: &HeaderMap,
        need_writes: bool,
        allow_bearer: bool,
        cross_site_msg: &str,
    ) -> ApiResult<()> {
        if need_writes {
            self.require_writes()?;
        }
        if let Some(expected) = self.management_token.as_deref() {
            if !management_token_matches(headers, expected, allow_bearer) {
                return Err(ApiError::forbidden(
                    "management token is required for this route",
                ));
            }
        }
        request_origin_is_same_site(headers)
            .then_some(())
            .ok_or_else(|| ApiError::forbidden(cross_site_msg))
    }
    pub fn require_management(&self, headers: &HeaderMap, need_writes: bool) -> ApiResult<()> {
        self.require_management_with_policy(
            headers,
            need_writes,
            false,
            "cross-site management request is refused",
        )
    }
    pub fn require_mgmt_write(&self, headers: &HeaderMap) -> ApiResult<()> {
        self.require_management(headers, true)
    }
    pub fn require_mutating_mgmt(&self, headers: &HeaderMap) -> ApiResult<()> {
        self.require_management_with_policy(
            headers,
            true,
            false,
            "cross-site mutating request is refused",
        )
    }
    pub fn require_scan_slot(&self, busy_msg: &str) -> ApiResult<ScanSlotGuard> {
        self.scan
            .try_claim()
            .ok_or_else(|| ApiError::conflict(busy_msg))
    }
    pub fn require_artist_slot(&self, artist_id: i64, busy_msg: &str) -> ApiResult<ScanSlotGuard> {
        self.scan
            .try_claim_artist(artist_id)
            .ok_or_else(|| ApiError::conflict(busy_msg))
    }

    pub async fn spawn_blocking_raw<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> ApiResult<T> + Send + 'static,
    ) -> ApiResult<T> {
        tokio::task::spawn_blocking(work).await?
    }
    pub async fn spawn_blocking_read<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Connection) -> ApiResult<T> + Send + 'static,
    ) -> ApiResult<T> {
        let pool = Arc::clone(&self.pool);
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            work(&conn)
        })
        .await?
    }
    pub async fn spawn_blocking_read_roots<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Connection, &MediaRoots) -> ApiResult<T> + Send + 'static,
    ) -> ApiResult<T> {
        let (pool, roots) = (Arc::clone(&self.pool), self.roots.clone());
        tokio::task::spawn_blocking(move || {
            let conn = pool.get()?;
            work(&conn, &roots)
        })
        .await?
    }
    pub async fn spawn_blocking_write<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Connection) -> ApiResult<T> + Send + 'static,
    ) -> ApiResult<T> {
        self.require_writes()?;
        self.spawn_blocking_read(work).await
    }
    pub async fn spawn_blocking_write_roots<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Connection, &MediaRoots) -> ApiResult<T> + Send + 'static,
    ) -> ApiResult<T> {
        self.require_writes()?;
        self.spawn_blocking_read_roots(work).await
    }
    pub async fn spawn_blocking_slot<T: Send + 'static>(
        &self,
        busy_msg: &str,
        work: impl FnOnce(&Connection, &MediaRoots) -> ApiResult<T> + Send + 'static,
    ) -> ApiResult<T> {
        self.require_writes()?;
        let guard = self.require_scan_slot(busy_msg)?;
        let (pool, roots) = (Arc::clone(&self.pool), self.roots.clone());
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let conn = pool.get()?;
            work(&conn, &roots)
        })
        .await?
    }
    pub async fn spawn_blocking_slot_json(
        &self,
        busy_msg: &str,
        work: impl FnOnce(&Connection, &MediaRoots) -> ApiResult<Value> + Send + 'static,
    ) -> ApiResult {
        self.spawn_blocking_slot(busy_msg, work).await.map(Json)
    }
    pub async fn spawn_blocking_artist_slot<T: Send + 'static>(
        &self,
        artist_id: i64,
        busy_msg: &str,
        work: impl FnOnce(&Connection, &MediaRoots) -> ApiResult<T> + Send + 'static,
    ) -> ApiResult<T> {
        self.require_writes()?;
        let guard = self.require_artist_slot(artist_id, busy_msg)?;
        let (pool, roots) = (Arc::clone(&self.pool), self.roots.clone());
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let conn = pool.get()?;
            work(&conn, &roots)
        })
        .await?
    }
    pub async fn spawn_blocking_artist_slot_json(
        &self,
        artist_id: i64,
        busy_msg: &str,
        work: impl FnOnce(&Connection, &MediaRoots) -> ApiResult<Value> + Send + 'static,
    ) -> ApiResult {
        self.spawn_blocking_artist_slot(artist_id, busy_msg, work)
            .await
            .map(Json)
    }
    def_blocking_json!(spawn_blocking_json => spawn_blocking_read(&Connection));
    def_blocking_json!(spawn_blocking_json_roots => spawn_blocking_read_roots(&Connection, &MediaRoots));
    def_blocking_json!(spawn_blocking_write_json => spawn_blocking_write(&Connection));
    def_blocking_json!(spawn_blocking_write_json_roots => spawn_blocking_write_roots(&Connection, &MediaRoots));
    pub async fn spawn_blocking_ml_json(
        &self,
        work: impl FnOnce(&Connection, &MediaRoots) -> ApiResult<Value> + Send + 'static,
    ) -> ApiResult {
        let (pool, db_path, roots) = (
            Arc::clone(&self.pool),
            self.db_path.clone(),
            self.roots.clone(),
        );
        tokio::task::spawn_blocking(move || {
            let conn = open_ml_conn(&pool, &db_path)?;
            work(&conn, &roots)
        })
        .await?
        .map(Json)
    }
    pub async fn spawn_blocking_ml_write_json(
        &self,
        work: impl FnOnce(&Connection, &MediaRoots) -> ApiResult<Value> + Send + 'static,
    ) -> ApiResult {
        self.require_writes()?;
        self.spawn_blocking_ml_json(work).await
    }
    pub async fn ensure_sfw_path_allowed(&self, path: &str) -> ApiResult<()> {
        let path = path.to_string();
        self.spawn_blocking_read_roots(move |conn, roots| {
            check_media_path_sfw(conn, &path, roots)?;
            Ok(())
        })
        .await
    }
}

// --- Declarative Axum MethodRouter combinators ---

macro_rules! def_route {
    // 0..2 Axum extractors with optional HeaderMap guard.
    ($name:ident, $method:ident, $dispatch:ident $(, guard $h:ident => $guard:expr)? $(, ext: $($ext:ident => $a:ident : $A:ident),+)?) => {
        pub fn $name<$($($A: DeserializeOwned + Send + 'static,)+)? T, E, F>(f: F) -> MethodRouter<AppState>
        where
            T: Serialize + Send + 'static,
            E: Into<ApiError>,
            F: Fn(&Connection $(, $($A),+)?) -> Result<T, E> + Clone + Send + Sync + 'static,
        {
            $method(move |State(s): State<AppState> $(, $h: HeaderMap)? $(, $($ext($a): $ext<$A>),+)?| {
                let f = f.clone();
                async move {
                    $(($guard)(&s, &$h)?;)?
                    s.$dispatch(move |c| to_json(f(c $(, $($a),+)?).map_err(Into::into)?))
                        .await
                }
            })
        }
    };
    // 1 Axum extractor + MediaRoots.
    ($name:ident, $method:ident, $dispatch:ident, roots, $ext:ident) => {
        pub fn $name<A, T, E, F>(f: F) -> MethodRouter<AppState>
        where
            A: DeserializeOwned + Send + 'static,
            T: Serialize + Send + 'static,
            E: Into<ApiError>,
            F: Fn(&Connection, &MediaRoots, A) -> Result<T, E> + Clone + Send + Sync + 'static,
        {
            $method(move |State(s): State<AppState>, $ext(a): $ext<A>| {
                let f = f.clone();
                async move {
                    s.$dispatch(move |c, r| to_json(f(c, r, a).map_err(Into::into)?))
                        .await
                }
            })
        }
    };
    // Guarded raw-Bytes body parsed via `parse_required_json` (returns 400 on empty/bad JSON).
    ($name:ident, $method:ident, guard $h:ident => $guard:expr, req_json $(, $p:ident : $P:ident)?) => {
        pub fn $name<$($P: DeserializeOwned + Send + 'static,)? B, T, E, F>(f: F) -> MethodRouter<AppState>
        where
            B: DeserializeOwned + Send + 'static,
            T: Serialize + Send + 'static,
            E: Into<ApiError>,
            F: Fn(&Connection, $($P,)? B) -> Result<T, E> + Clone + Send + Sync + 'static,
        {
            $method(move |State(s): State<AppState>, $h: HeaderMap, $(AxumPath($p): AxumPath<$P>,)? body: Bytes| {
                let f = f.clone();
                async move {
                    ($guard)(&s, &$h)?;
                    let b: B = parse_required_json(&body)?;
                    s.spawn_blocking_read(move |c| to_json(f(c, $($p,)? b).map_err(Into::into)?))
                        .await
                }
            })
        }
    };
    // Slot-claimed POST with 1 Axum extractor + MediaRoots.
    ($name:ident, slot: $ext:ident) => {
        pub fn $name<A, T, E, F>(busy_msg: &'static str, f: F) -> MethodRouter<AppState>
        where
            A: DeserializeOwned + Send + 'static,
            T: Serialize + Send + 'static,
            E: Into<ApiError>,
            F: Fn(&Connection, &MediaRoots, A) -> Result<T, E> + Clone + Send + Sync + 'static,
        {
            post(move |State(s): State<AppState>, $ext(a): $ext<A>| {
                let f = f.clone();
                async move {
                    s.spawn_blocking_slot(busy_msg, move |c, r| {
                        to_json(f(c, r, a).map_err(Into::into)?)
                    })
                    .await
                }
            })
        }
    };
}

def_route!(db_get, get, spawn_blocking_read);
def_route!(db_get_p, get, spawn_blocking_read, ext: AxumPath => a: A);
def_route!(db_get_q, get, spawn_blocking_read, ext: Query => a: A);
def_route!(db_get_pq, get, spawn_blocking_read, ext: AxumPath => a: A, Query => b: B);
def_route!(db_get_q_roots, get, spawn_blocking_read_roots, roots, Query);
def_route!(db_post_read_p, post, spawn_blocking_read, ext: AxumPath => a: A);
def_route!(db_post_read_j, post, spawn_blocking_read, ext: Json => a: A);
def_route!(
    db_post_read_j_roots,
    post,
    spawn_blocking_read_roots,
    roots,
    Json
);
def_route!(db_post, post, spawn_blocking_write);
def_route!(db_post_p, post, spawn_blocking_write, ext: AxumPath => a: A);
def_route!(db_post_j, post, spawn_blocking_write, ext: Json => a: A);
def_route!(db_post_pj, post, spawn_blocking_write, ext: AxumPath => a: A, Json => b: B);
def_route!(
    db_post_p_roots,
    post,
    spawn_blocking_write_roots,
    roots,
    AxumPath
);
def_route!(
    db_post_q_roots,
    post,
    spawn_blocking_write_roots,
    roots,
    Query
);
def_route!(
    db_post_j_roots,
    post,
    spawn_blocking_write_roots,
    roots,
    Json
);
def_route!(db_put_j, put, spawn_blocking_write, ext: Json => a: A);
def_route!(db_put_pj, put, spawn_blocking_write, ext: AxumPath => a: A, Json => b: B);
def_route!(db_del_p, delete, spawn_blocking_write, ext: AxumPath => a: A);
def_route!(db_del_q, delete, spawn_blocking_write, ext: Query => a: A);
def_route!(db_del_pq, delete, spawn_blocking_write, ext: AxumPath => a: A, Query => b: B);
def_route!(db_slot_post_p, slot: AxumPath);
def_route!(db_slot_post_j, slot: Json);

pub fn db_ml_post_opt_j<B, T, E, F>(f: F) -> MethodRouter<AppState>
where
    B: Default + DeserializeOwned + Send + 'static,
    T: Serialize + Send + 'static,
    E: Into<ApiError>,
    F: Fn(&Connection, &MediaRoots, B) -> Result<T, E> + Clone + Send + Sync + 'static,
{
    post(move |State(s): State<AppState>, body: Option<Json<B>>| {
        let f = f.clone();
        async move {
            let b = body.map(|Json(v)| v).unwrap_or_default();
            s.spawn_blocking_ml_write_json(move |c, r| {
                Ok(serde_json::to_value(f(c, r, b).map_err(Into::into)?)?)
            })
            .await
        }
    })
}

def_route!(mgmt_post, post, spawn_blocking_read, guard h => AppState::require_mgmt_write);
def_route!(mgmt_put_j, put, spawn_blocking_read, guard h => AppState::require_mgmt_write, ext: Json => a: A);
def_route!(mgmt_put_pj, put, spawn_blocking_read, guard h => AppState::require_mgmt_write, ext: AxumPath => a: A, Json => b: B);
def_route!(mgmt_del_p, delete, spawn_blocking_read, guard h => AppState::require_mgmt_write, ext: AxumPath => a: A);

def_route!(same_site_post_pj, post, spawn_blocking_read, guard h => AppState::require_same_site_write, ext: AxumPath => a: A, Json => b: B);
def_route!(same_site_put_pj, put, spawn_blocking_read, guard h => AppState::require_same_site_write, ext: AxumPath => a: A, Json => b: B);
def_route!(same_site_del_p, delete, spawn_blocking_read, guard h => AppState::require_same_site_write, ext: AxumPath => a: A);
def_route!(same_site_post_b, post, guard h => AppState::require_same_site_write, req_json);
def_route!(same_site_post_pb, post, guard h => AppState::require_same_site_write, req_json, p: P);
def_route!(same_site_put_pb, put, guard h => AppState::require_same_site_write, req_json, p: P);

def_route!(mut_post_j, post, spawn_blocking_read, guard h => AppState::require_mutating_mgmt, ext: Json => a: A);
def_route!(mut_put_pj, put, spawn_blocking_read, guard h => AppState::require_mutating_mgmt, ext: AxumPath => a: A, Json => b: B);
def_route!(mut_del_p, delete, spawn_blocking_read, guard h => AppState::require_mutating_mgmt, ext: AxumPath => a: A);

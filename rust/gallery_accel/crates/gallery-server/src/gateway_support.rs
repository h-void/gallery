//! fnOS Unified Gateway backend support (P1-6):
//! - `GALLERY_BASE_PATH` normalization, transparent inbound URI prefix stripping
//!   before routing, and SPA `text/html` `<meta name="gallery-base-path">` +
//!   `/static/` URL rewriting (zero-overhead passthrough when base path is empty).
//! - Fail-closed `X-Trim-Userid` / `X-Trim-Username` / `X-Trim-Isadmin` header
//!   security isolation: TCP connections ALWAYS strip client-supplied `X-Trim-*`
//!   headers and never receive `TrustedTrimIdentity`; ONLY Unix Domain Socket
//!   connections parse and inject `TrustedTrimIdentity` for read-only diagnostics.
//! - Cross-platform Unix Domain Socket startup helper (`serve_unix_socket`) using
//!   `tokio::net::UnixListener` on `#[cfg(unix)]` with a zero-warning compile-safe
//!   stub on Windows.
//!
//! Integrator hook (`main.rs`):
//! - TCP listener:
//!   `let base_path = gallery_accel::gateway_support::env_gateway_base_path();`
//!   `let tcp_svc = gallery_accel::gateway_support::wrap_tcp_gateway_service(app.clone(), &base_path);`
//!   `let serve = axum::serve(listener, tcp_svc.into_make_service_with_connect_info::<SocketAddr>());`
//! - Optional Unix Domain Socket listener (when `env_unix_socket_path()` is `Some(path)`):
//!   `gallery_accel::gateway_support::serve_unix_socket(app, path, base_path, shutdown_fut)`

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};

use anyhow::{bail, Result};
use axum::body::Body;
use axum::extract::Request;
use axum::http::uri::PathAndQuery;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::Response;
use axum::Router;
use http_body_util::BodyExt;
use serde::{Deserialize, Serialize};
use tower::{Layer, Service};

pub const GALLERY_BASE_PATH_ENV: &str = "GALLERY_BASE_PATH";
pub const GALLERY_UNIX_SOCKET_ENV: &str = "GALLERY_UNIX_SOCKET";
pub const TRIM_UNIX_SOCKET_ENV: &str = "TRIM_UNIX_SOCKET";

pub const TRIM_USERID_HEADER: &str = "x-trim-userid";
pub const TRIM_USERNAME_HEADER: &str = "x-trim-username";
pub const TRIM_ISADMIN_HEADER: &str = "x-trim-isadmin";

const MAX_HTML_REWRITE_BYTES: usize = 4 * 1024 * 1024;
const MAX_TRIM_USERID_LEN: usize = 128;
const MAX_TRIM_USERNAME_LEN: usize = 256;

/// Normalized gateway base path stored in request extensions so diagnostic
/// handlers (`GET /api/gateway/info`) report the exact active prefix.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GatewayBasePath(pub String);

/// Connection transport tag attached to every inbound request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayTransport {
    Tcp,
    UnixSocket,
}

/// Trusted gateway user metadata parsed strictly from `X-Trim-*` headers on
/// Unix Domain Socket connections. Read-only diagnostic metadata only; never
/// implements user authentication or login sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedTrimIdentity {
    pub user_id: String,
    pub username: Option<String>,
    pub is_admin: bool,
}

// ---------------------------------------------------------------------------
// GALLERY_BASE_PATH Normalization & Environment Helpers
// ---------------------------------------------------------------------------

/// Validate and normalize a base path prefix, returning an error on invalid
/// path segments (traversal, query/fragment delimiters, HTML-unsafe chars).
pub fn try_normalize_base_path(raw: Option<&str>) -> Result<String> {
    let Some(raw) = raw else {
        return Ok(String::new());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.contains('\\')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.contains('\0')
        || trimmed.chars().any(|c| c.is_control())
    {
        bail!("GALLERY_BASE_PATH contains illegal characters");
    }

    let mut segments = Vec::new();
    for segment in trimmed.split('/') {
        if segment.is_empty() {
            continue;
        }
        if segment == "." || segment == ".." {
            bail!("GALLERY_BASE_PATH must not contain '.' or '..' segments");
        }
        if !segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'@'))
        {
            bail!("GALLERY_BASE_PATH contains unsupported segment character");
        }
        segments.push(segment);
    }

    if segments.is_empty() {
        Ok(String::new())
    } else {
        Ok(format!("/{}", segments.join("/")))
    }
}

/// Normalize a gateway base path (`"/app/gallery/"` -> `"/app/gallery"`,
/// `""` / `"/"` -> `""`). Invalid/unsafe prefixes fail closed to `""`.
pub fn normalize_base_path(raw: Option<&str>) -> String {
    match try_normalize_base_path(raw) {
        Ok(normalized) => normalized,
        Err(err) => {
            log_error!("ignoring invalid GALLERY_BASE_PATH: {err}");
            String::new()
        }
    }
}

/// Read and normalize `GALLERY_BASE_PATH` from the process environment.
pub fn env_gateway_base_path() -> String {
    let raw = std::env::var(GALLERY_BASE_PATH_ENV).ok();
    normalize_base_path(raw.as_deref())
}

/// Read the optional Unix Domain Socket path from `GALLERY_UNIX_SOCKET`
/// (falling back to `TRIM_UNIX_SOCKET`).
pub fn env_unix_socket_path() -> Option<PathBuf> {
    for key in [GALLERY_UNIX_SOCKET_ENV, TRIM_UNIX_SOCKET_ENV] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Base-Path URI Rewriting & HTML Injection
// ---------------------------------------------------------------------------

/// Strip a normalized `base_path` (e.g. `"/app/gallery"`) from an inbound URI
/// on a strict path-segment boundary, preserving any query string.
///
/// Returns `Some(rewritten_uri)` when the URI matched `base_path`, or `None`
/// when `base_path` is empty or the URI did not match on a segment boundary.
pub fn strip_base_path_from_uri(uri: &Uri, base_path: &str) -> Option<Uri> {
    if base_path.is_empty() {
        return None;
    }
    let path = uri.path();
    let stripped_path = if path == base_path {
        "/"
    } else {
        path.strip_prefix(base_path)
            .filter(|rest| rest.starts_with('/'))?
    };

    let new_pq = match uri.query() {
        Some(q) => format!("{stripped_path}?{q}"),
        None => stripped_path.to_string(),
    };
    let pq: PathAndQuery = new_pq.parse().ok()?;
    let mut parts = uri.clone().into_parts();
    parts.path_and_query = Some(pq);
    Uri::from_parts(parts).ok()
}

pub fn rewrite_html_for_base_path(html: &str, base_path: &str) -> String {
    if base_path.is_empty() {
        return html.to_string();
    }
    let prefix = base_path.trim_end_matches('/');
    let mut out = html.to_string();
    for attr in ["href", "src", "action", "content"] {
        for q in ['"', '\''] {
            let needle = format!("{attr}={q}/static/");
            let prefixed = format!("{attr}={q}{prefix}/static/");
            let mut rebuilt = String::with_capacity(out.len());
            let mut rest = out.as_str();
            while let Some(pos) = rest.find(&needle) {
                rebuilt.push_str(&rest[..pos]);
                let after = &rest[pos..];
                rebuilt.push_str(&prefixed);
                if after.starts_with(&prefixed) {
                    rest = &after[prefixed.len()..];
                } else {
                    rest = &after[needle.len()..];
                }
            }
            rebuilt.push_str(rest);
            out = rebuilt;
        }
    }
    if !prefix.is_empty() {
        out = rewrite_importmap_blocks(&out, prefix);
    }
    let meta_tag = format!("<meta name=\"gallery-base-path\" content=\"{prefix}\">");
    if let Some(replaced) = replace_existing_base_path_meta(&out, &meta_tag) {
        out = replaced;
    } else if let Some(insert_pos) = find_head_open_tag_end(&out) {
        out.insert_str(insert_pos, &format!("\n{meta_tag}"));
    } else {
        out = format!("{meta_tag}\n{out}");
    }
    out
}

fn is_importmap_script_open_tag(open_tag: &str) -> bool {
    let inner = open_tag
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or("");
    let rest = match inner.as_bytes().get(6) {
        Some(b) if b.is_ascii_whitespace() => &inner[6..],
        _ => return false,
    };
    let mut bytes = rest.as_bytes();
    while !bytes.is_empty() {
        while let Some(&b) = bytes.first() {
            if b.is_ascii_whitespace() || b == b'/' {
                bytes = &bytes[1..];
            } else {
                break;
            }
        }
        if bytes.is_empty() {
            break;
        }
        let name_start = bytes;
        let mut name_len = 0;
        while name_len < bytes.len()
            && !bytes[name_len].is_ascii_whitespace()
            && bytes[name_len] != b'='
        {
            name_len += 1;
        }
        let name = &name_start[..name_len];
        bytes = &bytes[name_len..];
        while let Some(&b) = bytes.first() {
            if b.is_ascii_whitespace() {
                bytes = &bytes[1..];
            } else {
                break;
            }
        }
        let mut val: &[u8] = b"";
        if bytes.first() == Some(&b'=') {
            bytes = &bytes[1..];
            while let Some(&b) = bytes.first() {
                if b.is_ascii_whitespace() {
                    bytes = &bytes[1..];
                } else {
                    break;
                }
            }
            if let Some(&q @ (b'"' | b'\'')) = bytes.first() {
                bytes = &bytes[1..];
                let end = bytes.iter().position(|&b| b == q).unwrap_or(bytes.len());
                val = &bytes[..end];
                bytes = if end < bytes.len() {
                    &bytes[end + 1..]
                } else {
                    &[]
                };
            } else {
                let end = bytes
                    .iter()
                    .position(|b| b.is_ascii_whitespace())
                    .unwrap_or(bytes.len());
                val = &bytes[..end];
                bytes = &bytes[end..];
            }
        }
        if name.eq_ignore_ascii_case(b"type") && val.eq_ignore_ascii_case(b"importmap") {
            return true;
        }
    }
    false
}

fn rewrite_importmap_blocks(html: &str, prefix: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let needle = "\"/static/js/";
    let replacement = format!("\"{prefix}/static/js/");
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0;
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find("<script") {
        let start = search_from + rel;
        let after_name = start + 7;
        let Some(close_angle_rel) = lower[after_name..].find('>') else {
            break;
        };
        let open_end = after_name + close_angle_rel + 1;
        if !is_importmap_script_open_tag(&html[start..open_end]) {
            search_from = open_end;
            continue;
        }
        let Some(close_rel) = lower[open_end..].find("</script") else {
            break;
        };
        let body_end = open_end + close_rel;
        out.push_str(&html[cursor..open_end]);
        out.push_str(&html[open_end..body_end].replace(needle, &replacement));
        cursor = body_end;
        search_from = body_end;
    }
    out.push_str(&html[cursor..]);
    out
}

fn replace_existing_base_path_meta(html: &str, replacement: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find("<meta") {
        let start = search_from + rel;
        let after = start + 5;
        let next_byte = lower.as_bytes().get(after).copied();
        if !matches!(
            next_byte,
            Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n')
        ) {
            search_from = after;
            continue;
        }
        let close_rel = lower[after..].find('>')?;
        let end = after + close_rel + 1;
        let tag_lower = &lower[start..end];
        if tag_lower.contains("name=\"gallery-base-path\"")
            || tag_lower.contains("name='gallery-base-path'")
        {
            let mut updated = String::with_capacity(html.len() + replacement.len());
            updated.push_str(&html[..start]);
            updated.push_str(replacement);
            updated.push_str(&html[end..]);
            return Some(updated);
        }
        search_from = end;
    }
    None
}

fn find_head_open_tag_end(html: &str) -> Option<usize> {
    let lower = html.to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find("<head") {
        let start = search_from + rel;
        let after = start + 5;
        let next_byte = lower.as_bytes().get(after).copied();
        if matches!(
            next_byte,
            Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n')
        ) {
            if let Some(close_rel) = lower[after..].find('>') {
                return Some(after + close_rel + 1);
            }
            return None;
        }
        search_from = after;
    }
    None
}

fn response_is_plain_html(headers: &HeaderMap) -> bool {
    let is_html = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            ct.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("text/html")
        });
    if !is_html {
        return false;
    }
    match headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
    {
        None => true,
        Some(enc) => enc.trim().is_empty() || enc.trim().eq_ignore_ascii_case("identity"),
    }
}

fn path_may_serve_spa_html(stripped_path: &str) -> bool {
    if stripped_path == "/api"
        || stripped_path.starts_with("/api/")
        || stripped_path.starts_with("/static/")
        || stripped_path == "/metrics"
        || stripped_path == "/mcp"
        || stripped_path == "/opds"
        || stripped_path.starts_with("/opds/")
        || stripped_path == "/favicon.ico"
    {
        return false;
    }
    stripped_path == "/"
        || stripped_path.ends_with(".html")
        || stripped_path.ends_with(".htm")
        || !stripped_path.contains('.')
}

fn maybe_rewrite_location_header(headers: &mut HeaderMap, status: StatusCode, base_path: &str) {
    if base_path.is_empty() || !status.is_redirection() {
        return;
    }
    let Some(loc) = headers
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
    else {
        return;
    };
    if !loc.starts_with('/') || loc.starts_with("//") {
        return;
    }
    if loc == base_path || loc.starts_with(&format!("{base_path}/")) {
        return;
    }
    let rewritten = format!("{base_path}{loc}");
    if let Ok(val) = HeaderValue::from_str(&rewritten) {
        headers.insert(header::LOCATION, val);
    }
}

async fn rewrite_response_if_html(mut response: Response, base_path: &str) -> Response {
    if base_path.is_empty() {
        return response;
    }
    let status = response.status();
    maybe_rewrite_location_header(response.headers_mut(), status, base_path);
    if !response_is_plain_html(response.headers()) {
        return response;
    }
    if let Some(len) = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
    {
        if len > MAX_HTML_REWRITE_BYTES {
            return response;
        }
    }
    let (mut parts, body) = response.into_parts();
    let Ok(collected) = body.collect().await else {
        return Response::from_parts(parts, Body::empty());
    };
    let bytes = collected.to_bytes();
    if bytes.len() > MAX_HTML_REWRITE_BYTES {
        return Response::from_parts(parts, Body::from(bytes));
    }
    let Ok(html) = std::str::from_utf8(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let rewritten = rewrite_html_for_base_path(html, base_path);
    let new_len = rewritten.len();
    parts.headers.remove(header::CONTENT_LENGTH);
    if let Ok(val) = HeaderValue::from_str(&new_len.to_string()) {
        parts.headers.insert(header::CONTENT_LENGTH, val);
    }
    Response::from_parts(parts, Body::from(rewritten))
}

/// Axum middleware function form of the base-path rewriter.
///
/// Note: in Axum, `Router::layer` runs *after* route matching. To strip the
/// base-path prefix *before* Axum routes a request, wrap the outer `Router`
/// with [`gateway_base_path_layer`].
pub async fn base_path_rewrite_middleware(
    base_path: String,
    mut request: Request,
    next: Next,
) -> Response {
    let base_path = normalize_base_path(Some(&base_path));
    request
        .extensions_mut()
        .insert(GatewayBasePath(base_path.clone()));
    if base_path.is_empty() {
        return next.run(request).await;
    }
    if let Some(rewritten) = strip_base_path_from_uri(request.uri(), &base_path) {
        *request.uri_mut() = rewritten;
    }
    if path_may_serve_spa_html(request.uri().path()) {
        request.headers_mut().remove(header::ACCEPT_ENCODING);
    }
    let response = next.run(request).await;
    rewrite_response_if_html(response, &base_path).await
}

/// Tower layer wrapping an entire Axum `Router` so inbound URIs under
/// `GALLERY_BASE_PATH` are transparently stripped *before* routing and SPA
/// `text/html` responses get `<meta name="gallery-base-path">` + prefixed
/// `/static/` links.
#[derive(Clone, Debug)]
pub struct GatewayBasePathLayer {
    base_path: String,
}

impl GatewayBasePathLayer {
    pub fn new(base_path: impl Into<String>) -> Self {
        let raw = base_path.into();
        Self {
            base_path: normalize_base_path(Some(&raw)),
        }
    }

    pub fn base_path(&self) -> &str {
        &self.base_path
    }
}

/// Construct a [`GatewayBasePathLayer`] for wrapping an Axum `Router`.
pub fn gateway_base_path_layer(base_path: impl Into<String>) -> GatewayBasePathLayer {
    GatewayBasePathLayer::new(base_path)
}

impl<S> Layer<S> for GatewayBasePathLayer {
    type Service = GatewayBasePathService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        GatewayBasePathService {
            inner,
            base_path: self.base_path.clone(),
        }
    }
}

/// Service produced by [`GatewayBasePathLayer`].
#[derive(Clone, Debug)]
pub struct GatewayBasePathService<S> {
    inner: S,
    base_path: String,
}

impl<S> GatewayBasePathService<S>
where
    Self: Service<Request> + Sized,
{
    /// Convert into an Axum `IntoMakeService` directly usable with `axum::serve`.
    pub fn into_make_service(self) -> axum::routing::IntoMakeService<Self> {
        axum::ServiceExt::<Request>::into_make_service(self)
    }

    /// Convert into an Axum `IntoMakeServiceWithConnectInfo` directly usable with `axum::serve`.
    pub fn into_make_service_with_connect_info<C>(
        self,
    ) -> axum::extract::connect_info::IntoMakeServiceWithConnectInfo<Self, C> {
        axum::ServiceExt::<Request>::into_make_service_with_connect_info(self)
    }
}

impl<S> Service<Request> for GatewayBasePathService<S>
where
    S: Service<Request, Response = Response> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request) -> Self::Future {
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let base_path = self.base_path.clone();

        req.extensions_mut()
            .insert(GatewayBasePath(base_path.clone()));

        // Zero-overhead passthrough when GALLERY_BASE_PATH is unset / "/".
        if base_path.is_empty() {
            let fut = inner.call(req);
            return Box::pin(fut);
        }

        if let Some(rewritten) = strip_base_path_from_uri(req.uri(), &base_path) {
            *req.uri_mut() = rewritten;
        }
        if path_may_serve_spa_html(req.uri().path()) {
            // Ensure inner CompressionLayer returns plain HTML so we can inject
            // `<meta name="gallery-base-path">` and rewrite `/static/` URLs.
            req.headers_mut().remove(header::ACCEPT_ENCODING);
        }

        let fut = inner.call(req);
        Box::pin(async move {
            let response = fut.await?;
            Ok(rewrite_response_if_html(response, &base_path).await)
        })
    }
}

// ---------------------------------------------------------------------------
// X-Trim-* Gateway Header Security Isolation
// ---------------------------------------------------------------------------

/// Unconditionally strip all `X-Trim-Userid`, `X-Trim-Username`, and
/// `X-Trim-Isadmin` headers from an inbound request header map.
pub fn strip_trim_headers(headers: &mut HeaderMap) {
    headers.remove(HeaderName::from_static(TRIM_USERID_HEADER));
    headers.remove(HeaderName::from_static(TRIM_USERNAME_HEADER));
    headers.remove(HeaderName::from_static(TRIM_ISADMIN_HEADER));
}

fn clean_header_value(headers: &HeaderMap, name: &'static str, max_len: usize) -> Option<String> {
    let raw = headers.get(name)?.to_str().ok()?.trim();
    if raw.is_empty() || raw.len() > max_len || raw.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(raw.to_string())
}

fn parse_bool_header(headers: &HeaderMap, name: &'static str) -> bool {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .is_some_and(|v| {
            v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
        })
}

/// Parse trusted `X-Trim-*` identity headers. Callers MUST only invoke this for
/// verified `GatewayTransport::UnixSocket` connections!
pub fn parse_trusted_trim_identity(headers: &HeaderMap) -> Option<TrustedTrimIdentity> {
    let user_id = clean_header_value(headers, TRIM_USERID_HEADER, MAX_TRIM_USERID_LEN);
    let username = clean_header_value(headers, TRIM_USERNAME_HEADER, MAX_TRIM_USERNAME_LEN);
    if user_id.is_none() && username.is_none() {
        return None;
    }
    let is_admin = parse_bool_header(headers, TRIM_ISADMIN_HEADER);
    Some(TrustedTrimIdentity {
        user_id: user_id.unwrap_or_default(),
        username,
        is_admin,
    })
}

fn apply_trim_header_guard<B>(req: &mut axum::http::Request<B>, transport: GatewayTransport) {
    // Fail-closed: always clear any pre-existing identity extension first.
    req.extensions_mut().remove::<TrustedTrimIdentity>();
    req.extensions_mut().insert(transport);
    match transport {
        GatewayTransport::Tcp => {
            strip_trim_headers(req.headers_mut());
        }
        GatewayTransport::UnixSocket => {
            if let Some(identity) = parse_trusted_trim_identity(req.headers()) {
                req.extensions_mut().insert(identity);
            }
        }
    }
}

/// Axum middleware function enforcing `X-Trim-*` transport isolation.
///
/// - `GatewayTransport::Tcp`: forcefully removes `X-Trim-Userid`,
///   `X-Trim-Username`, `X-Trim-Isadmin` and never attaches
///   [`TrustedTrimIdentity`].
/// - `GatewayTransport::UnixSocket`: parses valid `X-Trim-*` headers and
///   injects [`TrustedTrimIdentity`] into request extensions.
pub async fn trim_header_guard_middleware(
    transport: GatewayTransport,
    mut request: Request,
    next: Next,
) -> Response {
    apply_trim_header_guard(&mut request, transport);
    next.run(request).await
}

/// Tower layer enforcing `X-Trim-*` header isolation for a specific
/// [`GatewayTransport`].
#[derive(Clone, Copy, Debug)]
pub struct TrimHeaderGuardLayer {
    transport: GatewayTransport,
}

impl TrimHeaderGuardLayer {
    pub const fn new(transport: GatewayTransport) -> Self {
        Self { transport }
    }

    pub const fn tcp() -> Self {
        Self {
            transport: GatewayTransport::Tcp,
        }
    }

    pub const fn unix_socket() -> Self {
        Self {
            transport: GatewayTransport::UnixSocket,
        }
    }

    pub const fn transport(&self) -> GatewayTransport {
        self.transport
    }
}

/// Construct the TCP security-guard layer that strips all untrusted `X-Trim-*`
/// headers on every inbound TCP connection.
pub const fn strip_untrusted_trim_headers_layer() -> TrimHeaderGuardLayer {
    TrimHeaderGuardLayer::tcp()
}

/// Construct the Unix Domain Socket gateway layer that accepts `X-Trim-*`
/// headers and populates [`TrustedTrimIdentity`].
pub const fn trusted_unix_socket_trim_headers_layer() -> TrimHeaderGuardLayer {
    TrimHeaderGuardLayer::unix_socket()
}

impl<S> Layer<S> for TrimHeaderGuardLayer {
    type Service = TrimHeaderGuardService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        TrimHeaderGuardService {
            inner,
            transport: self.transport,
        }
    }
}

/// Service produced by [`TrimHeaderGuardLayer`].
#[derive(Clone, Debug)]
pub struct TrimHeaderGuardService<S> {
    inner: S,
    transport: GatewayTransport,
}

impl<S> Service<Request> for TrimHeaderGuardService<S>
where
    S: Service<Request>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request) -> Self::Future {
        apply_trim_header_guard(&mut req, self.transport);
        self.inner.call(req)
    }
}

// ---------------------------------------------------------------------------
// Composable Startup & Unix Domain Socket Helpers
// ---------------------------------------------------------------------------

/// Wrap an Axum `Router` for TCP serving with mandatory `X-Trim-*` header
/// stripping and optional `GALLERY_BASE_PATH` URI/HTML rewriting.
pub fn wrap_tcp_gateway_service(
    app: Router,
    base_path: impl Into<String>,
) -> GatewayBasePathService<TrimHeaderGuardService<Router>> {
    gateway_base_path_layer(base_path).layer(strip_untrusted_trim_headers_layer().layer(app))
}

/// Wrap an Axum `Router` for Unix Domain Socket gateway serving with trusted
/// `X-Trim-*` identity extraction and optional `GALLERY_BASE_PATH` rewriting.
pub fn wrap_unix_socket_gateway_service(
    app: Router,
    base_path: impl Into<String>,
) -> GatewayBasePathService<TrimHeaderGuardService<Router>> {
    gateway_base_path_layer(base_path).layer(trusted_unix_socket_trim_headers_layer().layer(app))
}

/// Bind and serve an Axum `Router` on a Unix Domain Socket (fnOS gateway
/// transport), setting socket permissions to `0o660`, extracting trusted
/// `X-Trim-*` identity headers, applying `GALLERY_BASE_PATH`, and cleaning up
/// the socket file on graceful shutdown.
#[cfg(unix)]
pub async fn serve_unix_socket<F>(
    app: Router,
    socket_path: impl AsRef<Path>,
    base_path: impl Into<String>,
    shutdown: F,
) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    let socket_path = socket_path.as_ref().to_path_buf();
    if let Some(parent) = socket_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(&socket_path) {
        if meta.file_type().is_socket() {
            std::fs::remove_file(&socket_path)?;
        } else {
            bail!(
                "refusing to overwrite existing non-socket path at {}",
                socket_path.display()
            );
        }
    }

    let listener = tokio::net::UnixListener::bind(&socket_path)?;
    let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o660));
    let normalized = normalize_base_path(Some(&base_path.into()));
    log_info!(
        "gallery_accel Unix socket listener bound at {} base_path={:?}",
        socket_path.display(),
        normalized
    );

    let service = wrap_unix_socket_gateway_service(app, normalized);
    let result = axum::serve(listener, service.into_make_service())
        .with_graceful_shutdown(shutdown)
        .await;

    if let Ok(meta) = std::fs::symlink_metadata(&socket_path) {
        if meta.file_type().is_socket() {
            let _ = std::fs::remove_file(&socket_path);
        }
    }
    result?;
    Ok(())
}

/// Compile-safe cross-platform stub on non-Unix targets (such as Windows dev
/// hosts) so `cargo test` builds cleanly with zero warnings.
#[cfg(not(unix))]
pub async fn serve_unix_socket<F>(
    _app: Router,
    socket_path: impl AsRef<Path>,
    _base_path: impl Into<String>,
    _shutdown: F,
) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    bail!(
        "Unix domain socket listener is not supported on this platform ({})",
        socket_path.as_ref().display()
    )
}

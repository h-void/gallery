//! Web Clipper ingest backend (`P1-5`), shared bridge schema initializer,
//! independent rotatable `clipper_token` authentication, minimal-scope CORS,
//! URL/BLAKE3 duplicate checks, artist profile-link routing, and atomic `.part`
//! file publication into authorized media roots.
//!
//! Security invariants:
//! - Never relaxes Gallery's main CSRF `management_gate`. Only `/api/ingest/check-url`
//!   and `/api/ingest/upload` accept browser extension origins, and both require
//!   a valid rotatable `clipper_token` (stored only as a SHA-256 hash).
//! - Plaintext `clipper_token` is NEVER stored in SQLite, NEVER returned by GET
//!   endpoints, and NEVER logged — it is emitted once on `rotate_clipper_token`.
//! - Writes fail-closed if no authorized media root is configured or if any
//!   resolved path escapes `MediaRoots`.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::db::{
    load_json_setting, now_unix_secs, query_vec, save_json_setting, table_exists_bool, utc_now_iso,
    ClientError,
};
use crate::fs_util::safe_canonicalize;
use crate::item_dates::canonical_of_raw;
use crate::media_roots::{path_under_authorized_roots, MediaRoots};
use crate::media_type::{media_type_for_file, parse_manual_date_input};

pub const KEY_CLIPPER_SETTINGS: &str = "clipper_settings_v1";
pub const DEFAULT_INBOX_ARTIST: &str = "_Inbox";
pub const MAX_CLIPPER_UPLOAD_BYTES: usize = 50 * 1024 * 1024;
const MAX_ALLOWED_ORIGINS: usize = 64;
const MAX_URL_CHARS: usize = 2048;
const MAX_ARTIST_NAME_CHARS: usize = 120;
const MAX_FILENAME_CHARS: usize = 160;
const MAX_TAGS_PER_UPLOAD: usize = 64;
const MAX_TAG_CHARS: usize = 100;

/// Typed client-facing error so HTTP routes can map 4xx/501 status codes cleanly
/// without leaking internal errors or secrets.
pub type BridgeClientError = ClientError;

/// Idempotently initialize all P1-5 bridge tables:
/// - `app_settings` (when called on minimal/isolated DBs)
/// - `item_sources` (+ `idx_item_sources_url`)
/// - `external_subscription_sources`
/// - `aria2_bridge_tasks`
///
/// Integrator hook point (`db.rs::DbPool::with_config`):
/// `crate::ingest_clipper::ensure_bridge_tables(&conns[0].conn)?;`
pub fn ensure_bridge_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS app_settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at REAL NOT NULL DEFAULT (strftime('%s','now'))
        );

        CREATE TABLE IF NOT EXISTS item_sources (
            item_id INTEGER PRIMARY KEY,
            source_url TEXT NOT NULL,
            post_id TEXT NOT NULL DEFAULT '',
            site TEXT NOT NULL DEFAULT '',
            author_handle TEXT NOT NULL DEFAULT '',
            captured_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_item_sources_url
            ON item_sources(source_url);

        CREATE TABLE IF NOT EXISTS external_subscription_sources (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL CHECK(kind IN ('kemono_mirror','rss','atom')),
            name TEXT NOT NULL,
            base_url TEXT NOT NULL DEFAULT '',
            feed_url TEXT NOT NULL,
            artist_id INTEGER,
            enabled INTEGER NOT NULL DEFAULT 1,
            auto_dispatch_aria2 INTEGER NOT NULL DEFAULT 0,
            last_checked_at TEXT,
            last_item_guid TEXT,
            last_error TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_external_subscription_sources_artist
            ON external_subscription_sources(artist_id);

        CREATE TABLE IF NOT EXISTS aria2_bridge_tasks (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            gid TEXT NOT NULL,
            artist_id INTEGER,
            source_id INTEGER,
            url TEXT NOT NULL,
            filename TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT 'queued',
            error_message TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_aria2_bridge_tasks_gid
            ON aria2_bridge_tasks(gid);
        CREATE INDEX IF NOT EXISTS idx_aria2_bridge_tasks_status
            ON aria2_bridge_tasks(status, created_at DESC);
        "#,
    )
    .context("initialize P1-5 bridge tables")?;
    Ok(())
}

pub(crate) fn table_exists(conn: &Connection, table: &str) -> bool {
    table_exists_bool(conn, table)
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let lhs = a.get(i).copied().unwrap_or(0);
        let rhs = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(lhs ^ rhs);
    }
    diff == 0
}

pub(crate) fn sha256_hex(input: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn default_inbox_artist() -> String {
    DEFAULT_INBOX_ARTIST.to_string()
}

/// Persisted Web Clipper configuration stored in `app_settings` (`clipper_settings_v1`).
/// Only `token_hash` (SHA-256) and a 4-character suffix hint are persisted; the
/// raw token is never saved in plaintext.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipperSettings {
    pub enabled: bool,
    pub token_hash: String,
    pub token_last4: String,
    pub token_rotated_at: Option<String>,
    #[serde(default = "default_inbox_artist")]
    pub default_inbox_artist: String,
    pub allowed_origins: Vec<String>,
}

impl Default for ClipperSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            token_hash: String::new(),
            token_last4: String::new(),
            token_rotated_at: None,
            default_inbox_artist: default_inbox_artist(),
            allowed_origins: Vec::new(),
        }
    }
}

impl ClipperSettings {
    pub fn token_configured(&self) -> bool {
        !self.token_hash.trim().is_empty()
    }

    pub fn masked_token(&self) -> String {
        if !self.token_configured() {
            return String::new();
        }
        let last4 = self.token_last4.trim();
        if last4.len() == 4 {
            format!("****{last4}")
        } else {
            "********".to_string()
        }
    }
}

pub fn redacted_clipper_settings_value(settings: &ClipperSettings) -> Value {
    json!({
        "ok": true,
        "enabled": settings.enabled,
        "token": settings.masked_token(),
        "token_configured": settings.token_configured(),
        "token_rotated_at": settings.token_rotated_at,
        "default_inbox_artist": settings.default_inbox_artist,
        "allowed_origins": settings.allowed_origins,
    })
}

pub fn load_clipper_settings(conn: &Connection) -> Result<ClipperSettings> {
    let mut parsed: ClipperSettings = load_json_setting(conn, KEY_CLIPPER_SETTINGS)?;
    if parsed.default_inbox_artist.trim().is_empty() {
        parsed.default_inbox_artist = default_inbox_artist();
    }
    Ok(parsed)
}

pub fn save_clipper_settings(
    conn: &Connection,
    settings: &ClipperSettings,
) -> Result<ClipperSettings> {
    ensure_bridge_tables(conn)?;
    save_json_setting(conn, KEY_CLIPPER_SETTINGS, settings)?;
    Ok(settings.clone())
}

pub fn validate_artist_folder_name(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("default_inbox_artist must not be empty".to_string());
    }
    if trimmed.chars().count() > MAX_ARTIST_NAME_CHARS {
        return Err(format!(
            "artist name exceeds maximum length of {MAX_ARTIST_NAME_CHARS} characters"
        ));
    }
    if trimmed == "." || trimmed == ".." {
        return Err("artist name must not be '.' or '..'".to_string());
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.chars().any(char::is_control)
        || trimmed
            .chars()
            .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return Err("artist name contains forbidden path characters".to_string());
    }
    if is_windows_reserved_name(trimmed) {
        return Err("artist name uses a reserved filesystem device name".to_string());
    }
    Ok(trimmed.to_string())
}

pub fn normalize_allowed_origin(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("allowed_origins entries must not be empty".to_string());
    }
    if trimmed == "*" || trimmed.contains('*') || trimmed.eq_ignore_ascii_case("null") {
        return Err(format!(
            "wildcard or null origin '{trimmed}' is not permitted"
        ));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("origin must not contain whitespace or control characters".to_string());
    }
    let parsed = Url::parse(trimmed).map_err(|_| format!("invalid origin '{trimmed}'"))?;
    let scheme = parsed.scheme();
    if !matches!(
        scheme,
        "http" | "https" | "chrome-extension" | "moz-extension" | "safari-web-extension"
    ) {
        return Err(format!(
            "unsupported origin scheme '{scheme}'; allowed: http, https, chrome-extension, moz-extension, safari-web-extension"
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("origin must not contain credentials".to_string());
    }
    if (parsed.path() != "/" && !parsed.path().is_empty())
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(format!(
            "origin '{trimmed}' must not include a path, query, or fragment"
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("origin '{trimmed}' is missing host"))?
        .to_ascii_lowercase();
    if host.is_empty() {
        return Err(format!("origin '{trimmed}' is missing host"));
    }
    let normalized = match parsed.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    };
    Ok(normalized)
}

pub fn merge_clipper_settings_update(
    existing: &ClipperSettings,
    patch: &Value,
) -> std::result::Result<ClipperSettings, String> {
    let Some(obj) = patch.as_object() else {
        return Err("clipper settings payload must be a JSON object".to_string());
    };
    let mut next = existing.clone();
    if let Some(enabled_val) = obj.get("enabled") {
        let Some(enabled) = enabled_val.as_bool() else {
            return Err("enabled must be a boolean".to_string());
        };
        next.enabled = enabled;
    }
    if let Some(inbox_val) = obj.get("default_inbox_artist") {
        let Some(inbox) = inbox_val.as_str() else {
            return Err("default_inbox_artist must be a string".to_string());
        };
        next.default_inbox_artist = validate_artist_folder_name(inbox)?;
    }
    if let Some(origins_val) = obj.get("allowed_origins") {
        let Some(arr) = origins_val.as_array() else {
            return Err("allowed_origins must be an array of origin strings".to_string());
        };
        if arr.len() > MAX_ALLOWED_ORIGINS {
            return Err(format!(
                "allowed_origins supports at most {MAX_ALLOWED_ORIGINS} entries"
            ));
        }
        let mut seen = HashSet::new();
        let mut normalized = Vec::with_capacity(arr.len());
        for entry in arr {
            let Some(raw) = entry.as_str() else {
                return Err("allowed_origins entries must be strings".to_string());
            };
            let clean = normalize_allowed_origin(raw)?;
            if seen.insert(clean.clone()) {
                normalized.push(clean);
            }
        }
        next.allowed_origins = normalized;
    }
    if obj
        .get("clear_token")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        next.token_hash.clear();
        next.token_last4.clear();
        next.token_rotated_at = None;
    }
    Ok(next)
}

/// Generate a fresh high-entropy `clipper_token`, persist its SHA-256 hash into
/// `app_settings` (`clipper_settings_v1`), and return the plaintext token ONCE.
pub fn rotate_clipper_token(conn: &Connection) -> Result<(String, ClipperSettings)> {
    ensure_bridge_tables(conn)?;
    let mut settings = load_clipper_settings(conn)?;
    let mut raw_bytes = [0u8; 32];
    for slot in &mut raw_bytes {
        *slot = (uuid::Uuid::new_v4().as_u128() & 0xFF) as u8;
    }
    let mut token = String::with_capacity(70);
    token.push_str("gclip_");
    for byte in raw_bytes {
        let _ = write!(&mut token, "{byte:02x}");
    }
    settings.token_hash = sha256_hex(token.as_bytes());
    settings.token_last4 = token[token.len() - 4..].to_string();
    settings.token_rotated_at = Some(utc_now_iso());
    let saved = save_clipper_settings(conn, &settings)?;
    Ok((token, saved))
}

/// Verify an incoming clipper token against stored `ClipperSettings`.
pub fn verify_clipper_token(
    settings: &ClipperSettings,
    presented: Option<&str>,
) -> std::result::Result<(), BridgeClientError> {
    if !settings.enabled {
        return Err(BridgeClientError::forbidden(
            "web clipper ingest is disabled",
        ));
    }
    let expected_hash = settings.token_hash.trim();
    if expected_hash.is_empty() {
        return Err(BridgeClientError::unauthorized(
            "clipper token is not configured; rotate a token first",
        ));
    }
    let Some(raw) = presented.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(BridgeClientError::unauthorized("clipper token is required"));
    };
    let presented_hash = sha256_hex(raw.as_bytes());
    if !constant_time_eq(presented_hash.as_bytes(), expected_hash.as_bytes()) {
        return Err(BridgeClientError::unauthorized("invalid clipper token"));
    }
    Ok(())
}

fn is_valid_extension_origin(origin: &str) -> bool {
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    if !matches!(
        scheme.to_ascii_lowercase().as_str(),
        "chrome-extension" | "moz-extension" | "safari-web-extension"
    ) {
        return false;
    }
    if rest.is_empty() || rest.len() > 128 {
        return false;
    }
    rest.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Minimal-scope CORS origin allowlist for `/api/ingest/check-url` and
/// `/api/ingest/upload`. Permits only `chrome-extension://`, `moz-extension://`,
/// `safari-web-extension://`, and exact configured `allowed_origins`.
pub fn resolve_clipper_cors_origin(origin: &str, allowed_origins: &[String]) -> Option<String> {
    let trimmed = origin.trim();
    if trimmed.is_empty()
        || trimmed == "*"
        || trimmed.eq_ignore_ascii_case("null")
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    if is_valid_extension_origin(trimmed) {
        return Some(trimmed.to_string());
    }
    let normalized = normalize_allowed_origin(trimmed).ok()?;
    if allowed_origins
        .iter()
        .any(|entry| entry.eq_ignore_ascii_case(&normalized))
    {
        return Some(trimmed.to_string());
    }
    None
}

// ---------------------------------------------------------------------------
// URL / Source Normalization & Artist Profile Routing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedSourceHints {
    pub normalized_url: String,
    pub site: String,
    pub post_id: String,
    pub author_handle: String,
    pub author_key: Option<String>,
}

pub fn validate_http_source_url(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("source_url must not be empty".to_string());
    }
    if trimmed.chars().count() > MAX_URL_CHARS {
        return Err(format!(
            "source_url exceeds maximum length of {MAX_URL_CHARS} characters"
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|_| "invalid source_url".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("source_url must use http or https".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("source_url must not contain embedded credentials".to_string());
    }
    if parsed.host_str().is_none() {
        return Err("source_url must include a host".to_string());
    }
    Ok(parsed.as_str().to_string())
}

pub fn normalize_match_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    parsed.set_fragment(None);
    let host = parsed.host_str()?.to_ascii_lowercase();
    let canonical_host = match host.as_str() {
        "mobile.twitter.com" | "twitter.com" | "www.twitter.com" | "mobile.x.com" | "www.x.com" => {
            "x.com".to_string()
        }
        "pixiv.net" => "www.pixiv.net".to_string(),
        _ => host,
    };
    let _ = parsed.set_host(Some(&canonical_host));
    if (parsed.scheme() == "http" && parsed.port() == Some(80))
        || (parsed.scheme() == "https" && parsed.port() == Some(443))
    {
        let _ = parsed.set_port(None);
    }
    // Drop pure tracking query parameters while keeping identity params.
    let kept_pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| {
            let kl = k.to_ascii_lowercase();
            !kl.starts_with("utm_")
                && !matches!(
                    (canonical_host.as_str(), kl.as_str()),
                    ("x.com", "s" | "t") | ("www.pixiv.net", "ref")
                )
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept_pairs.is_empty() {
        parsed.set_query(None);
    } else {
        let mut ser = parsed.query_pairs_mut();
        ser.clear();
        for (k, v) in kept_pairs {
            ser.append_pair(&k, &v);
        }
    }
    let mut out = parsed.as_str().to_string();
    while out.ends_with('/') && parsed.path() != "/" {
        out.pop();
    }
    if out.ends_with('/') && parsed.query().is_none() {
        out.pop();
    }
    Some(out)
}

fn segment_after<'a>(segments: &[&'a str], marker: &str) -> Option<&'a str> {
    segments
        .iter()
        .position(|s| *s == marker)
        .and_then(|pos| segments.get(pos + 1).copied())
}

fn digits_only(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

pub fn parse_source_hints(raw_url: &str) -> ParsedSourceHints {
    let trimmed = raw_url.trim();
    let Ok(parsed) = Url::parse(trimmed) else {
        return ParsedSourceHints::default();
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return ParsedSourceHints::default();
    }
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|seg| !seg.is_empty()).collect())
        .unwrap_or_default();
    let mut hints = ParsedSourceHints {
        normalized_url: normalize_match_url(trimmed).unwrap_or_else(|| trimmed.to_string()),
        ..Default::default()
    };

    if matches!(host.as_str(), "www.pixiv.net" | "pixiv.net" | "i.pximg.net") {
        hints.site = "pixiv".to_string();
        if let Some(id) = segment_after(&segments, "artworks").filter(|s| digits_only(s)) {
            hints.post_id = id.to_string();
        }
        if let Some(uid) = segment_after(&segments, "users").filter(|s| digits_only(s)) {
            hints.author_handle = uid.to_string();
            hints.author_key = Some(format!("pixiv:user:{uid}"));
        }
        if hints.post_id.is_empty() {
            if let Some(id) = parsed
                .query_pairs()
                .find(|(k, _)| k == "illust_id")
                .map(|(_, v)| v.into_owned())
                .filter(|s| digits_only(s))
            {
                hints.post_id = id;
            }
        }
        if hints.author_key.is_none() && parsed.path().contains("member") {
            if let Some(uid) = parsed
                .query_pairs()
                .find(|(k, _)| k == "id")
                .map(|(_, v)| v.into_owned())
                .filter(|s| digits_only(s))
            {
                hints.author_handle = uid.clone();
                hints.author_key = Some(format!("pixiv:user:{uid}"));
            }
        }
        if hints.post_id.is_empty() && host == "i.pximg.net" {
            static PXIMG_RE: OnceLock<Regex> = OnceLock::new();
            let re = PXIMG_RE.get_or_init(|| Regex::new(r"/(\d+)_p\d+").unwrap());
            if let Some(m) = re.captures(parsed.path()).and_then(|c| c.get(1)) {
                hints.post_id = m.as_str().to_string();
            }
        }
    } else if matches!(
        host.as_str(),
        "x.com"
            | "www.x.com"
            | "mobile.x.com"
            | "twitter.com"
            | "www.twitter.com"
            | "mobile.twitter.com"
    ) {
        hints.site = "twitter".to_string();
        if let Some(handle) = segments.first().map(|s| s.trim_start_matches('@')) {
            if !handle.is_empty()
                && !matches!(
                    handle.to_ascii_lowercase().as_str(),
                    "i" | "home" | "explore" | "search" | "intent" | "share"
                )
            {
                hints.author_handle = handle.to_string();
                hints.author_key = Some(format!("twitter:{}", handle.to_ascii_lowercase()));
            }
        }
        if let Some(id) = segment_after(&segments, "status").filter(|s| digits_only(s)) {
            hints.post_id = id.to_string();
        }
    } else if host.ends_with(".fanbox.cc") || matches!(host.as_str(), "www.fanbox.cc" | "fanbox.cc")
    {
        hints.site = "fanbox".to_string();
        let creator = host
            .strip_suffix(".fanbox.cc")
            .filter(|sub| !sub.is_empty() && *sub != "www" && *sub != "downloads")
            .or_else(|| {
                segments
                    .first()
                    .and_then(|s| s.strip_prefix('@'))
                    .filter(|s| !s.is_empty())
            });
        if let Some(c) = creator {
            hints.author_handle = c.to_string();
            hints.author_key = Some(format!("fanbox:{}", c.to_ascii_lowercase()));
        }
        if let Some(id) = segment_after(&segments, "posts").filter(|s| digits_only(s)) {
            hints.post_id = id.to_string();
        }
    } else if host.ends_with("danbooru.donmai.us") {
        hints.site = "danbooru".to_string();
        if let Some(id) = segment_after(&segments, "posts").filter(|s| digits_only(s)) {
            hints.post_id = id.to_string();
        }
    } else if matches!(host.as_str(), "www.artstation.com" | "artstation.com") {
        hints.site = "artstation".to_string();
        if let Some(id) = segment_after(&segments, "artwork") {
            hints.post_id = id.to_string();
        } else if let Some(first) = segments.first() {
            if !matches!(
                first.to_ascii_lowercase().as_str(),
                "artwork" | "channels" | "search" | "marketplace" | "jobs"
            ) {
                hints.author_handle = (*first).to_string();
                hints.author_key = Some(format!("artstation:{}", first.to_ascii_lowercase()));
            }
        }
    } else if host.contains("kemono") || host.contains("coomer") || host.contains("pawchive") {
        hints.site = "kemono".to_string();
        if let Some(pos) = segments.iter().position(|s| *s == "user") {
            if let Some(uid) = segments.get(pos + 1) {
                hints.author_handle = (*uid).to_string();
                let service = pos
                    .checked_sub(1)
                    .and_then(|idx| segments.get(idx))
                    .copied()
                    .unwrap_or("kemono");
                hints.author_key = Some(format!(
                    "kemono:{}:{}",
                    service.to_ascii_lowercase(),
                    uid.to_ascii_lowercase()
                ));
            }
        }
        if let Some(pid) = segment_after(&segments, "post") {
            hints.post_id = pid.to_string();
        }
    } else {
        hints.site = host;
    }

    hints
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MatchedArtist {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckUrlMatch {
    pub item_id: i64,
    pub artist_id: i64,
    pub artist_name: String,
    pub file_name: String,
    pub file_path: String,
    pub matched_by: String,
    pub source_url: String,
    pub content_hash: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct CheckUrlRequest {
    pub url: String,
    pub author_url: Option<String>,
    pub blake3: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckUrlResponse {
    pub ok: bool,
    pub already_in_db: bool,
    pub matches: Vec<CheckUrlMatch>,
    pub matched_artist: Option<MatchedArtist>,
}

fn urls_match_loosely(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (normalize_match_url(a), normalize_match_url(b)) {
        (Some(na), Some(nb)) => na == nb,
        _ => false,
    }
}

fn url_is_prefix_of(prefix: &str, candidate: &str) -> bool {
    let Some(np) = normalize_match_url(prefix) else {
        return false;
    };
    let Some(nc) = normalize_match_url(candidate) else {
        return false;
    };
    if np == nc {
        return true;
    }
    nc.strip_prefix(&np)
        .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('?'))
}

/// Match an author/page URL against `artist_profile_links` joined with live `artists`.
pub fn match_artist_by_profile_links(
    conn: &Connection,
    urls: &[&str],
) -> Result<Option<MatchedArtist>> {
    if !table_exists(conn, "artist_profile_links") || !table_exists(conn, "artists") {
        return Ok(None);
    }
    let clean_urls: Vec<String> = urls
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if clean_urls.is_empty() {
        return Ok(None);
    }
    let query_hints: Vec<ParsedSourceHints> =
        clean_urls.iter().map(|u| parse_source_hints(u)).collect();

    let rows = query_vec(
        conn,
        "SELECT apl.artist_id, a.name, apl.url
         FROM artist_profile_links apl
         JOIN artists a ON a.id = apl.artist_id
         WHERE a.missing = 0
         ORDER BY apl.artist_id ASC, apl.id ASC",
        [],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        },
    )?;

    let mut prefix_match: Option<MatchedArtist> = None;
    for (artist_id, artist_name, link_url) in rows {
        let link_hints = parse_source_hints(&link_url);
        for (idx, candidate) in clean_urls.iter().enumerate() {
            if urls_match_loosely(&link_url, candidate)
                || link_hints
                    .author_key
                    .as_ref()
                    .zip(query_hints[idx].author_key.as_ref())
                    .is_some_and(|(lk, qk)| lk == qk)
            {
                return Ok(Some(MatchedArtist {
                    id: artist_id,
                    name: artist_name,
                }));
            }
            if prefix_match.is_none() && url_is_prefix_of(&link_url, candidate) {
                prefix_match = Some(MatchedArtist {
                    id: artist_id,
                    name: artist_name.clone(),
                });
            }
        }
    }
    Ok(prefix_match)
}

/// Check whether a URL / author URL / BLAKE3 hash is already present in the library,
/// searching `item_sources`, `item_metadata.source_url`, `items.content_hash`, and
/// `artist_profile_links`.
pub fn check_url_in_library(conn: &Connection, req: &CheckUrlRequest) -> Result<CheckUrlResponse> {
    let raw_url = req.url.trim();
    let author_url = req.author_url.as_deref().map(str::trim).unwrap_or("");
    let blake3_hex = req
        .blake3
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase();

    if raw_url.is_empty() && blake3_hex.is_empty() && author_url.is_empty() {
        return Err(anyhow!(BridgeClientError::bad_request(
            "url, author_url, or blake3 is required"
        )));
    }
    if !raw_url.is_empty() {
        validate_http_source_url(raw_url).map_err(BridgeClientError::bad_request)?;
    }
    if !author_url.is_empty() {
        validate_http_source_url(author_url).map_err(BridgeClientError::bad_request)?;
    }
    if !blake3_hex.is_empty()
        && (blake3_hex.len() != 64 || !blake3_hex.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(anyhow!(BridgeClientError::bad_request(
            "blake3 must be a 64-character hex digest"
        )));
    }

    let mut matches: Vec<CheckUrlMatch> = Vec::new();
    let mut seen_item_ids: HashSet<i64> = HashSet::new();
    let mut push_matches = |rows: Vec<CheckUrlMatch>| {
        for entry in rows {
            if seen_item_ids.insert(entry.item_id) {
                matches.push(entry);
            }
        }
    };
    let map_match =
        |row: &rusqlite::Row<'_>, matched_by: &str| -> rusqlite::Result<CheckUrlMatch> {
            Ok(CheckUrlMatch {
                item_id: row.get(0)?,
                artist_id: row.get(1)?,
                artist_name: row.get(2)?,
                file_name: row.get(3)?,
                file_path: row.get(4)?,
                matched_by: matched_by.to_string(),
                source_url: row.get(5)?,
                content_hash: row.get(6)?,
            })
        };

    if !raw_url.is_empty() {
        let hints = parse_source_hints(raw_url);
        if table_exists(conn, "item_sources") {
            push_matches(query_vec(
                conn,
                "SELECT i.id, i.artist_id, a.name, i.file_name, i.file_path, s.source_url, i.content_hash
                 FROM item_sources s
                 JOIN items i ON i.id = s.item_id
                 JOIN artists a ON a.id = i.artist_id
                 WHERE i.missing = 0
                   AND (s.source_url = ?1 OR s.source_url = ?2 OR (?3 != '' AND ?4 != '' AND s.site = ?3 AND s.post_id = ?4))
                 ORDER BY i.id ASC LIMIT 25",
                params![raw_url, &hints.normalized_url, &hints.site, &hints.post_id],
                |r| map_match(r, "item_sources"),
            )?);
        }
        if table_exists(conn, "item_metadata") {
            push_matches(query_vec(
                conn,
                "SELECT i.id, i.artist_id, a.name, i.file_name, i.file_path, m.source_url, i.content_hash
                 FROM item_metadata m
                 JOIN items i ON i.id = m.item_id
                 JOIN artists a ON a.id = i.artist_id
                 WHERE i.missing = 0 AND m.source_url != ''
                   AND (m.source_url = ?1 OR m.source_url = ?2 OR (?3 != '' AND m.post_id = ?3))
                 ORDER BY i.id ASC LIMIT 25",
                params![raw_url, &hints.normalized_url, &hints.post_id],
                |r| map_match(r, "item_metadata"),
            )?);
        }
    }
    if !blake3_hex.is_empty() && table_exists(conn, "items") {
        push_matches(query_vec(
            conn,
            "SELECT i.id, i.artist_id, a.name, i.file_name, i.file_path, '', i.content_hash
             FROM items i
             JOIN artists a ON a.id = i.artist_id
             WHERE i.missing = 0 AND lower(i.content_hash) = ?1
             ORDER BY i.id ASC LIMIT 25",
            params![blake3_hex],
            |r| map_match(r, "content_hash"),
        )?);
    }

    // 4. Match artist via `artist_profile_links`
    let mut probe_urls: Vec<&str> = Vec::new();
    if !author_url.is_empty() {
        probe_urls.push(author_url);
    }
    if !raw_url.is_empty() {
        probe_urls.push(raw_url);
    }
    let matched_artist = match_artist_by_profile_links(conn, &probe_urls)?;

    Ok(CheckUrlResponse {
        ok: true,
        already_in_db: !matches.is_empty(),
        matches,
        matched_artist,
    })
}

// ---------------------------------------------------------------------------
// Base64 Decoding, Filename Sanitization & Atomic Clipper Upload
// ---------------------------------------------------------------------------

/// Pure-Rust Base64 decoder accepting standard and URL-safe alphabets, optional
/// `data:<mime>;base64,` data-URI prefixes, and embedded ASCII whitespace.
pub fn decode_base64_payload(input: &str) -> std::result::Result<Vec<u8>, String> {
    let trimmed = input.trim();
    let payload = if let Some(rest) = trimmed.strip_prefix("data:") {
        let Some((_, b64)) = rest.split_once(";base64,") else {
            return Err("data URI payload must be base64 encoded".to_string());
        };
        b64
    } else {
        trimmed
    };

    let mut clean: Vec<u8> = Vec::with_capacity(payload.len());
    for b in payload.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        clean.push(b);
    }
    if clean.is_empty() {
        return Err("base64 payload must not be empty".to_string());
    }
    if clean.len() % 4 == 1 {
        return Err("invalid base64 length".to_string());
    }
    while !clean.len().is_multiple_of(4) {
        clean.push(b'=');
    }

    let decode_char = |c: u8| -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    };

    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    let (chunks, _) = clean.as_chunks::<4>();
    for (chunk_idx, chunk) in chunks.iter().enumerate() {
        let is_last = (chunk_idx + 1) * 4 == clean.len();
        let a = decode_char(chunk[0]).ok_or_else(|| "invalid base64 character".to_string())?;
        let b = decode_char(chunk[1]).ok_or_else(|| "invalid base64 character".to_string())?;
        let c_pad = chunk[2] == b'=';
        let d_pad = chunk[3] == b'=';
        if (c_pad || d_pad) && !is_last {
            return Err("unexpected base64 padding before end of input".to_string());
        }
        if c_pad && !d_pad {
            return Err("malformed base64 padding".to_string());
        }
        let c = if c_pad {
            0
        } else {
            decode_char(chunk[2]).ok_or_else(|| "invalid base64 character".to_string())?
        };
        let d = if d_pad {
            0
        } else {
            decode_char(chunk[3]).ok_or_else(|| "invalid base64 character".to_string())?
        };
        out.push((a << 2) | (b >> 4));
        if !c_pad {
            out.push((b << 4) | (c >> 2));
        }
        if !d_pad {
            out.push((c << 6) | d);
        }
    }
    Ok(out)
}

fn infer_extension_from_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("jpg");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    if bytes.len() >= 2 && &bytes[..2] == b"BM" {
        return Some("bmp");
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let brand = &bytes[8..12];
        if brand == b"avif" || brand == b"avis" {
            return Some("avif");
        }
        if brand == b"heic" || brand == b"heix" || brand == b"mif1" {
            return Some("heic");
        }
        return Some("mp4");
    }
    if bytes.len() >= 4 && bytes[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return Some("webm");
    }
    if bytes.len() >= 6 && bytes[..6] == [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C] {
        return Some("7z");
    }
    if bytes.len() >= 4 && &bytes[..4] == b"PK\x03\x04" {
        return Some("zip");
    }
    None
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn is_allowed_clipper_media_type(media_type: &str) -> bool {
    matches!(media_type, "image" | "video" | "source" | "archive")
}

pub fn sanitize_clipper_filename(
    raw: Option<&str>,
    bytes: &[u8],
) -> std::result::Result<(String, &'static str), String> {
    let base = raw
        .unwrap_or("")
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    let mut cleaned = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }
    let cleaned = cleaned.trim_matches(|c| c == '.' || c == ' ').to_string();

    let (stem_raw, ext_raw) = match cleaned.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s.to_string(), e.to_ascii_lowercase()),
        _ => (cleaned.clone(), String::new()),
    };

    let candidate_with_ext = if !ext_raw.is_empty() {
        format!("probe.{ext_raw}")
    } else {
        String::new()
    };
    let final_ext = if !candidate_with_ext.is_empty()
        && media_type_for_file(&candidate_with_ext).is_some_and(is_allowed_clipper_media_type)
    {
        ext_raw
    } else if let Some(inferred) = infer_extension_from_magic(bytes) {
        inferred.to_string()
    } else {
        return Err(
            "unsupported file type; only image, video, source, and archive media are allowed"
                .to_string(),
        );
    };

    let mut stem = if stem_raw.is_empty() {
        format!("clip_{}", Utc::now().format("%Y%m%d_%H%M%S"))
    } else {
        stem_raw
    };
    if is_windows_reserved_name(&stem) {
        stem = format!("clip_{stem}");
    }
    let max_stem_chars = MAX_FILENAME_CHARS.saturating_sub(final_ext.len() + 1);
    if stem.chars().count() > max_stem_chars {
        stem = stem.chars().take(max_stem_chars).collect();
    }
    let filename = format!("{stem}.{final_ext}");
    let media_type = media_type_for_file(&filename)
        .filter(|mt| is_allowed_clipper_media_type(mt))
        .ok_or_else(|| "unsupported media file extension".to_string())?;
    Ok((filename, media_type))
}

#[derive(Debug, Clone, Default)]
pub struct ClipperUploadInput {
    pub filename: Option<String>,
    pub bytes: Vec<u8>,
    pub source_url: Option<String>,
    pub post_id: Option<String>,
    pub site: Option<String>,
    pub author_handle: Option<String>,
    pub author_url: Option<String>,
    pub artist_id: Option<i64>,
    pub artist_name: Option<String>,
    pub tags: Vec<String>,
    pub date: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipperUploadResult {
    pub ok: bool,
    pub created: bool,
    pub duplicate: bool,
    pub item_id: i64,
    pub artist_id: i64,
    pub artist_name: String,
    pub file_name: String,
    pub file_path: String,
    pub content_hash: String,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
    pub source_url: String,
    pub tags: Vec<String>,
}

fn primary_real_media_root(roots: &MediaRoots) -> std::result::Result<PathBuf, BridgeClientError> {
    if roots.roots.is_empty() {
        return Err(BridgeClientError::bad_request(
            "no authorized media root is configured",
        ));
    }
    let raw_root = roots
        .real_root_at(0)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BridgeClientError::bad_request("no authorized media root is configured"))?;
    let root_path = PathBuf::from(raw_root);
    if !root_path.is_dir() {
        return Err(BridgeClientError::bad_request(
            "configured primary media root directory does not exist",
        ));
    }
    Ok(root_path)
}

fn normalize_db_path_str(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    raw.strip_prefix("//?/").unwrap_or(&raw).to_string()
}

fn resolve_target_artist_in_tx(
    tx: &Transaction<'_>,
    roots: &MediaRoots,
    settings: &ClipperSettings,
    input: &ClipperUploadInput,
) -> Result<(i64, String, PathBuf)> {
    // 1. Explicit artist_id
    if let Some(artist_id) = input.artist_id {
        if artist_id <= 0 {
            return Err(anyhow!(BridgeClientError::bad_request(
                "artist_id must be positive"
            )));
        }
        let row: Option<(String, String)> = tx
            .query_row(
                "SELECT name, path FROM artists WHERE id = ?1 AND missing = 0",
                params![artist_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((name, stored_path)) = row else {
            return Err(anyhow!(BridgeClientError::not_found("artist not found")));
        };
        let mapped = roots
            .map_to_real(&stored_path)
            .map_err(|e| BridgeClientError::forbidden(e.to_string()))?;
        if !path_under_authorized_roots(&mapped, roots) {
            return Err(anyhow!(BridgeClientError::forbidden(
                "artist directory is outside authorized media roots"
            )));
        }
        return Ok((artist_id, name, mapped));
    }

    // 2. Explicit artist_name -> lookup existing or create under primary root
    if let Some(raw_name) = input
        .artist_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let clean_name =
            validate_artist_folder_name(raw_name).map_err(BridgeClientError::bad_request)?;
        return find_or_create_artist_by_name(tx, roots, &clean_name);
    }

    // 3. Route by artist_profile_links using author_url / source_url
    let mut probe: Vec<&str> = Vec::new();
    if let Some(au) = input
        .author_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        probe.push(au);
    }
    if let Some(su) = input
        .source_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        probe.push(su);
    }
    if let Some(matched) = match_artist_by_profile_links(tx, &probe)? {
        let stored_path: String = tx.query_row(
            "SELECT path FROM artists WHERE id = ?1",
            params![matched.id],
            |r| r.get(0),
        )?;
        let mapped = roots
            .map_to_real(&stored_path)
            .map_err(|e| BridgeClientError::forbidden(e.to_string()))?;
        if path_under_authorized_roots(&mapped, roots) {
            return Ok((matched.id, matched.name, mapped));
        }
    }

    // 4. Fallback to configured default_inbox_artist (default "_Inbox")
    let inbox_name = validate_artist_folder_name(&settings.default_inbox_artist)
        .unwrap_or_else(|_| DEFAULT_INBOX_ARTIST.to_string());
    find_or_create_artist_by_name(tx, roots, &inbox_name)
}

fn find_or_create_artist_by_name(
    tx: &Transaction<'_>,
    roots: &MediaRoots,
    name: &str,
) -> Result<(i64, String, PathBuf)> {
    let existing: Option<(i64, String, String)> = tx
        .query_row(
            "SELECT id, name, path FROM artists WHERE lower(name) = lower(?1) AND missing = 0 ORDER BY id ASC LIMIT 1",
            params![name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((id, existing_name, stored_path)) = existing {
        let mapped = roots
            .map_to_real(&stored_path)
            .map_err(|e| BridgeClientError::forbidden(e.to_string()))?;
        if !path_under_authorized_roots(&mapped, roots) {
            return Err(anyhow!(BridgeClientError::forbidden(
                "artist directory is outside authorized media roots"
            )));
        }
        return Ok((id, existing_name, mapped));
    }

    let primary_root = primary_real_media_root(roots)?;
    let target_dir = primary_root.join(name);
    if !path_under_authorized_roots(&target_dir, roots) {
        return Err(anyhow!(BridgeClientError::forbidden(
            "target artist directory escapes authorized media roots"
        )));
    }
    let stored_path = normalize_db_path_str(&target_dir);
    tx.execute(
        "INSERT INTO artists (name, path, missing) VALUES (?1, ?2, 0)
         ON CONFLICT(path) DO UPDATE SET name = excluded.name, missing = 0, missing_at = NULL",
        params![name, stored_path],
    )?;
    let (id, saved_name): (i64, String) = tx.query_row(
        "SELECT id, name FROM artists WHERE path = ?1",
        params![stored_path],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok((id, saved_name, target_dir))
}

fn choose_unique_target_path(
    conn: &Connection,
    artist_dir: &Path,
    filename: &str,
) -> Result<(PathBuf, String)> {
    let (stem, ext) = match filename.rsplit_once('.') {
        Some((s, e)) => (s, e),
        None => (filename, ""),
    };
    for attempt in 0..10_000u32 {
        let candidate_name = if attempt == 0 {
            filename.to_string()
        } else if ext.is_empty() {
            format!("{stem}_{attempt}")
        } else {
            format!("{stem}_{attempt}.{ext}")
        };
        let candidate_path = artist_dir.join(&candidate_name);
        if candidate_path.exists() {
            continue;
        }
        let db_path = normalize_db_path_str(&candidate_path);
        let exists_in_db: i64 = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM items WHERE file_path = ?1)",
            params![db_path],
            |r| r.get(0),
        )?;
        if exists_in_db == 0 {
            return Ok((candidate_path, candidate_name));
        }
    }
    Err(anyhow!(BridgeClientError::conflict(
        "could not allocate unique filename in target directory"
    )))
}

fn atomic_write_part_file(
    target_dir: &Path,
    final_path: &Path,
    roots: &MediaRoots,
    bytes: &[u8],
) -> Result<()> {
    if !path_under_authorized_roots(target_dir, roots)
        || !path_under_authorized_roots(final_path, roots)
    {
        return Err(anyhow!(BridgeClientError::forbidden(
            "upload destination is outside authorized media roots"
        )));
    }
    fs::create_dir_all(target_dir).context("create target artist directory")?;
    let canon_dir = safe_canonicalize(target_dir).context("canonicalize target directory")?;
    if !path_under_authorized_roots(&canon_dir, roots) {
        return Err(anyhow!(BridgeClientError::forbidden(
            "canonicalized destination escapes authorized media roots"
        )));
    }
    let dir_meta = fs::symlink_metadata(target_dir).context("stat target artist directory")?;
    if dir_meta.file_type().is_symlink() {
        return Err(anyhow!(BridgeClientError::forbidden(
            "refusing to write through symlinked artist directory"
        )));
    }

    let part_name = format!(".clipper_{}.part", uuid::Uuid::new_v4().simple());
    let part_path = target_dir.join(part_name);
    if !path_under_authorized_roots(&part_path, roots) {
        return Err(anyhow!(BridgeClientError::forbidden(
            "staging .part path is outside authorized media roots"
        )));
    }

    let write_res = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part_path)
            .context("create clipper .part staging file")?;
        file.write_all(bytes).context("write clipper payload")?;
        file.sync_all().context("fsync clipper .part file")?;
        drop(file);
        if final_path.exists() {
            return Err(anyhow!(BridgeClientError::conflict(
                "target file already exists"
            )));
        }
        fs::rename(&part_path, final_path).context("atomically publish clipper .part file")?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&part_path);
    }
    write_res
}

fn probe_image_dimensions(bytes: &[u8]) -> (u32, u32) {
    image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_dimensions().ok())
        .unwrap_or((0, 0))
}

fn normalize_upload_tags(tags: &[String]) -> std::result::Result<Vec<String>, String> {
    if tags.len() > MAX_TAGS_PER_UPLOAD {
        return Err(format!(
            "at most {MAX_TAGS_PER_UPLOAD} tags are allowed per upload"
        ));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in tags {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().count() > MAX_TAG_CHARS {
            return Err(format!(
                "tag exceeds maximum length of {MAX_TAG_CHARS} characters"
            ));
        }
        if seen.insert(trimmed.to_lowercase()) {
            out.push(trimmed.to_string());
        }
    }
    Ok(out)
}

fn upsert_item_source_in_tx(
    tx: &Transaction<'_>,
    item_id: i64,
    source_url: &str,
    post_id: &str,
    site: &str,
    author_handle: &str,
    only_if_absent: bool,
) -> Result<()> {
    let now = utc_now_iso();
    if only_if_absent {
        tx.execute(
            "INSERT OR IGNORE INTO item_sources (item_id, source_url, post_id, site, author_handle, captured_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![item_id, source_url, post_id, site, author_handle, now],
        )?;
    } else {
        tx.execute(
            "INSERT INTO item_sources (item_id, source_url, post_id, site, author_handle, captured_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(item_id) DO UPDATE SET
               source_url = excluded.source_url,
               post_id = excluded.post_id,
               site = excluded.site,
               author_handle = excluded.author_handle,
               captured_at = excluded.captured_at",
            params![item_id, source_url, post_id, site, author_handle, now],
        )?;
    }
    Ok(())
}

fn attach_tags_in_tx(
    tx: &Transaction<'_>,
    artist_id: i64,
    item_id: i64,
    tags: &[String],
) -> Result<Vec<String>> {
    let mut applied = Vec::new();
    for tag_name in tags {
        let max_order: i64 = tx.query_row(
            "SELECT COALESCE(MAX(sort_order), 0) FROM tags WHERE artist_id = ?1",
            params![artist_id],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO tags (artist_id, name, sort_order) VALUES (?1, ?2, ?3)",
            params![artist_id, tag_name, max_order + 1],
        )?;
        let tag_id: i64 = tx.query_row(
            "SELECT id FROM tags WHERE artist_id = ?1 AND name = ?2",
            params![artist_id, tag_name],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO item_tags (item_id, tag_id) VALUES (?1, ?2)",
            params![item_id, tag_id],
        )?;
        applied.push(tag_name.clone());
    }
    Ok(applied)
}

/// Ingest a clipped media file into an authorized media root:
/// 1. Validates payload size, media type, optional source_url/date/tags
/// 2. Deduplicates by BLAKE3 hash against `items.content_hash`
/// 3. Routes to explicit artist, `artist_profile_links` match, or `default_inbox_artist`
/// 4. Writes atomically via `.part` staging + fsync + rename
/// 5. Persists `items`, `item_sources`, and `item_tags` in one transaction
pub fn ingest_clipper_upload(
    conn: &Connection,
    roots: &MediaRoots,
    settings: &ClipperSettings,
    input: ClipperUploadInput,
) -> Result<ClipperUploadResult> {
    ensure_bridge_tables(conn)?;
    if input.bytes.is_empty() {
        return Err(anyhow!(BridgeClientError::bad_request(
            "upload payload must not be empty"
        )));
    }
    if input.bytes.len() > MAX_CLIPPER_UPLOAD_BYTES {
        return Err(anyhow!(BridgeClientError::payload_too_large(format!(
            "upload payload exceeds maximum size of {MAX_CLIPPER_UPLOAD_BYTES} bytes"
        ))));
    }

    let source_url = match input
        .source_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => validate_http_source_url(raw).map_err(BridgeClientError::bad_request)?,
        None => String::new(),
    };
    if let Some(author_url) = input
        .author_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        validate_http_source_url(author_url).map_err(BridgeClientError::bad_request)?;
    }

    let parsed_date = match input
        .date
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => {
            let normalized = parse_manual_date_input(raw)
                .ok_or_else(|| BridgeClientError::bad_request(format!("invalid date: {raw}")))?;
            let canonical = canonical_of_raw(&normalized);
            Some((normalized, canonical))
        }
        None => None,
    };

    let clean_tags = normalize_upload_tags(&input.tags).map_err(BridgeClientError::bad_request)?;
    let (sanitized_filename, media_type) =
        sanitize_clipper_filename(input.filename.as_deref(), &input.bytes)
            .map_err(BridgeClientError::bad_request)?;

    let content_hash = blake3::hash(&input.bytes).to_hex().to_string();
    let hints = if !source_url.is_empty() {
        parse_source_hints(&source_url)
    } else if let Some(au) = input.author_url.as_deref() {
        parse_source_hints(au)
    } else {
        ParsedSourceHints::default()
    };
    let final_site = input
        .site
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(hints.site);
    let final_post_id = input
        .post_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(hints.post_id);
    let final_author = input
        .author_handle
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(hints.author_handle);

    let (width, height) = if media_type == "image" {
        probe_image_dimensions(&input.bytes)
    } else {
        (0, 0)
    };

    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("begin clipper ingest transaction")?;

    // Check BLAKE3 deduplication first so duplicate uploads never create redundant files.
    type ExistingClipRow = (i64, i64, String, String, String, String, u32, u32);
    let existing: Option<ExistingClipRow> = tx
        .query_row(
            "SELECT i.id, i.artist_id, a.name, i.file_name, i.file_path, i.media_type, i.width, i.height
             FROM items i
             JOIN artists a ON a.id = i.artist_id
             WHERE lower(i.content_hash) = ?1 AND i.missing = 0
             ORDER BY i.id ASC
             LIMIT 1",
            params![content_hash],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get::<_, i64>(6)?.max(0) as u32,
                    r.get::<_, i64>(7)?.max(0) as u32,
                ))
            },
        )
        .optional()?;

    if let Some((item_id, artist_id, artist_name, file_name, file_path, mt, w, h)) = existing {
        if !source_url.is_empty() {
            upsert_item_source_in_tx(
                &tx,
                item_id,
                &source_url,
                &final_post_id,
                &final_site,
                &final_author,
                true,
            )?;
        }
        let applied_tags = attach_tags_in_tx(&tx, artist_id, item_id, &clean_tags)?;
        tx.commit().context("commit clipper duplicate update")?;
        if !applied_tags.is_empty() {
            crate::db::bump_db_write_generation();
        }
        return Ok(ClipperUploadResult {
            ok: true,
            created: false,
            duplicate: true,
            item_id,
            artist_id,
            artist_name,
            file_name,
            file_path,
            content_hash,
            media_type: mt,
            width: w,
            height: h,
            source_url,
            tags: applied_tags,
        });
    }

    let (artist_id, artist_name, artist_dir) =
        resolve_target_artist_in_tx(&tx, roots, settings, &input)?;
    let (final_path, final_filename) =
        choose_unique_target_path(&tx, &artist_dir, &sanitized_filename)?;

    // Write file atomically via `.part` staging before recording DB row.
    atomic_write_part_file(&artist_dir, &final_path, roots, &input.bytes)?;

    let db_insert_res = (|| -> Result<ClipperUploadResult> {
        let now_secs = now_unix_secs();
        let file_mtime = fs::metadata(&final_path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(now_secs);
        let stored_file_path = normalize_db_path_str(&final_path);
        let is_archive = i64::from(media_type == "archive");
        let (manual_date, canonical_date) = match &parsed_date {
            Some((raw, canon)) => (Some(raw.as_str()), canon.as_str()),
            None => (None, ""),
        };

        tx.execute(
            "INSERT INTO items (
                artist_id, file_path, file_name, file_size, file_mtime, folder_name,
                date, detected_date, manual_date, is_archive, media_type,
                content_hash, hash_status, hash_updated_at, missing, width, height
             ) VALUES (?1, ?2, ?3, ?4, ?5, '', ?6, '', ?7, ?8, ?9, ?10, 'done', ?11, 0, ?12, ?13)",
            params![
                artist_id,
                stored_file_path,
                final_filename,
                input.bytes.len() as i64,
                file_mtime,
                canonical_date,
                manual_date,
                is_archive,
                media_type,
                content_hash,
                now_secs,
                i64::from(width),
                i64::from(height),
            ],
        )
        .context("insert clipped item")?;
        let item_id = tx.last_insert_rowid();

        if !source_url.is_empty() {
            upsert_item_source_in_tx(
                &tx,
                item_id,
                &source_url,
                &final_post_id,
                &final_site,
                &final_author,
                false,
            )?;
        }
        let applied_tags = attach_tags_in_tx(&tx, artist_id, item_id, &clean_tags)?;
        tx.commit().context("commit clipper upload")?;

        crate::db::bump_db_write_generation();
        crate::artists::invalidate_artists_cache();

        Ok(ClipperUploadResult {
            ok: true,
            created: true,
            duplicate: false,
            item_id,
            artist_id,
            artist_name,
            file_name: final_filename,
            file_path: stored_file_path,
            content_hash,
            media_type: media_type.to_string(),
            width,
            height,
            source_url,
            tags: applied_tags,
        })
    })();

    if db_insert_res.is_err() {
        let _ = fs::remove_file(&final_path);
    }
    db_insert_res
}

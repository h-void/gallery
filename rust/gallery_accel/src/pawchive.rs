//! Pawchive subscription, post discovery, and download management.

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Duration, FixedOffset, NaiveDateTime, Utc};
#[allow(unused_imports)]
use futures_util::StreamExt;
#[allow(unused_imports)]
use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
#[allow(unused_imports)]
use std::collections::HashSet;
#[allow(unused_imports)]
use std::fs::{self, File, OpenOptions};
#[allow(unused_imports)]
use std::io::{Read, Write};
#[allow(unused_imports)]
use std::path::{Path, PathBuf};
#[allow(unused_imports)]
use std::sync::{Arc, Mutex, OnceLock};

use crate::db::DbPool;
#[allow(unused_imports)]
use crate::media_roots::{path_under_authorized_roots, MediaRoots};

pub const PAWCHIVE_API_BASE: &str = "https://pawchive.pw/api/v1";
pub const PAWCHIVE_FILE_BASE: &str = "https://file.pawchive.pw/data";
/// Non-browser UA: file.pawchive.pw returns 403 when impersonating a browser.
pub const PAWCHIVE_USER_AGENT: &str = "gallery-downloader/1.1 (https://github.com/h-void/gallery)";

pub const PAWCHIVE_POSTS_PAGE_SIZE: u64 = 50;
pub const PAWCHIVE_DISCOVERY_MAX_PAGES: usize = 20;
pub const PAWCHIVE_DISCOVERY_SWEEP_MAX_PAGES: usize = 5;
pub const PAWCHIVE_DETAIL_MAX_POSTS: usize = 120;

/// Shared timeouts for automatic rounds and manual tasks (short connect,
/// generous per-chunk stall guard, 24h overall cap so large transfers finish).
pub const PAWCHIVE_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
pub const PAWCHIVE_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
pub const PAWCHIVE_MAX_REQUEST_DURATION: std::time::Duration =
    std::time::Duration::from_secs(24 * 60 * 60);

pub fn pawchive_http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(PAWCHIVE_USER_AGENT)
        .connect_timeout(PAWCHIVE_CONNECT_TIMEOUT)
        .read_timeout(PAWCHIVE_STALL_TIMEOUT)
        .timeout(PAWCHIVE_MAX_REQUEST_DURATION)
        .redirect(pawchive_redirect_policy())
        .build()?)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PawchiveProfile {
    pub id: String,
    pub name: Option<String>,
    pub service: String,
    pub indexed: Option<String>,
    pub updated: Option<String>,
}

pub(super) fn deserialize_optional_string_or_number<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StrOrNum {
        Str(String),
        Int(i64),
        Uint(u64),
    }
    Ok(
        Option::<StrOrNum>::deserialize(deserializer)?.and_then(|v| match v {
            StrOrNum::Str(s) => {
                let trimmed = s.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
            StrOrNum::Int(n) => Some(n.to_string()),
            StrOrNum::Uint(n) => Some(n.to_string()),
        }),
    )
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PawchiveFileRef {
    #[serde(
        default,
        deserialize_with = "deserialize_optional_string_or_number",
        alias = "attachment_id",
        alias = "file_id",
        alias = "attachmentId",
        alias = "fileId"
    )]
    pub id: Option<String>,
    pub name: Option<String>,
    pub path: Option<String>,
    #[serde(default)]
    pub preview_only: Option<bool>,
}

impl PawchiveFileRef {
    pub fn resource_identity(&self) -> (String, &'static str) {
        if let Some(id) = self
            .id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            return (id.to_string(), IDENTITY_BASIS_SOURCE_ID);
        }
        let path = self
            .path
            .as_deref()
            .map(normalize_remote_path)
            .unwrap_or_default();
        (path, IDENTITY_BASIS_PATH)
    }
}

/// Post summary/detail with key-presence flags distinguishing "source omitted
/// attachments" from "source explicitly stated empty attachments".
#[derive(Debug, Clone, Default, Serialize)]
pub struct PawchivePost {
    pub id: String,
    pub user: String,
    pub service: String,
    pub title: Option<String>,
    pub content: Option<String>,
    pub published: Option<String>,
    pub added: Option<String>,
    pub edited: Option<String>,
    pub file: Option<PawchiveFileRef>,
    pub attachments: Vec<PawchiveFileRef>,
    pub attachments_present: bool,
    pub file_present: bool,
    pub content_present: bool,
    pub has_full: Option<bool>,
}

impl PawchivePost {
    pub fn manifest_completeness(&self) -> ManifestCompleteness {
        if self.has_full == Some(false) {
            return ManifestCompleteness::Partial;
        }
        // Both resource keys must be present so retirement never drops unlisted attachments.
        if self.attachments_present && self.file_present {
            ManifestCompleteness::Complete
        } else {
            ManifestCompleteness::Unknown
        }
    }

    pub fn resource_refs(&self) -> Vec<&PawchiveFileRef> {
        self.file.iter().chain(self.attachments.iter()).collect()
    }
}

#[derive(Deserialize)]
struct PawchivePostWire {
    id: String,
    #[serde(default)]
    user: String,
    #[serde(default)]
    service: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    published: Option<String>,
    #[serde(default)]
    added: Option<String>,
    #[serde(default)]
    edited: Option<String>,
    #[serde(default)]
    file: Option<PawchiveFileRef>,
    #[serde(default)]
    attachments: Option<Vec<PawchiveFileRef>>,
    #[serde(default)]
    has_full: Option<bool>,
}

impl<'de> Deserialize<'de> for PawchivePost {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        let present = |k: &str| value.as_object().is_some_and(|o| o.contains_key(k));
        let (attachments_present, file_present, content_present) =
            (present("attachments"), present("file"), present("content"));
        let wire: PawchivePostWire =
            serde_json::from_value(value).map_err(serde::de::Error::custom)?;
        Ok(PawchivePost {
            id: wire.id,
            user: wire.user,
            service: wire.service,
            title: wire.title,
            content: wire.content,
            published: wire.published,
            added: wire.added,
            edited: wire.edited,
            file: wire.file,
            attachments: wire.attachments.unwrap_or_default(),
            attachments_present,
            file_present,
            content_present,
            has_full: wire.has_full,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileCategory {
    Image,
    Video,
    Audio,
    Archive,
    Other,
}

impl FileCategory {
    pub fn from_filename(name: &str) -> Self {
        let lower = name.to_lowercase();
        let ext = lower.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
        match ext {
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "avif" | "jxl" | "heic" | "heif"
            | "tif" | "tiff" => Self::Image,
            "mp4" | "mkv" | "webm" | "avi" | "mov" | "wmv" | "flv" | "m4v" | "mpg" | "mpeg"
            | "ts" | "m2ts" => Self::Video,
            "mp3" | "wav" | "flac" | "m4a" | "aac" | "ogg" | "opus" | "wma" | "aif" | "aiff" => {
                Self::Audio
            }
            "zip" | "rar" | "7z" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "lz4" | "zst" => {
                Self::Archive
            }
            _ if crate::media_type::is_archive_volume_filename(&lower) => Self::Archive,
            _ => Self::Other,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Archive => "archive",
            Self::Other => "other",
        }
    }
}

// ── Shared internal helpers for acquisition modules ────────────────────────

pub(crate) fn query_vec<T, P, F>(conn: &Connection, sql: &str, params: P, f: F) -> Result<Vec<T>>
where
    P: rusqlite::Params,
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
{
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(params, f)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(crate) fn query_vec_cached<T, P, F>(
    conn: &Connection,
    sql: &str,
    params: P,
    f: F,
) -> Result<Vec<T>>
where
    P: rusqlite::Params,
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
{
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt
        .query_map(params, f)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(crate) fn query_opt<T, P, F>(
    conn: &Connection,
    sql: &str,
    params: P,
    f: F,
) -> rusqlite::Result<Option<T>>
where
    P: rusqlite::Params,
    F: FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
{
    conn.query_row(sql, params, f).optional()
}

pub(crate) fn sql_placeholders(count: usize, start: usize) -> String {
    (0..count)
        .map(|i| format!("?{}", start + i))
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
    Ok(query_opt(
        conn,
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![table],
        |_| Ok(()),
    )?
    .is_some())
}

pub(crate) fn column_present(conn: &Connection, table: &str, column: &str) -> bool {
    query_vec(conn, &format!("PRAGMA table_info({table})"), [], |r| {
        r.get::<_, String>(1)
    })
    .is_ok_and(|cols| cols.iter().any(|name| name == column))
}

pub(crate) fn ensure_columns(
    conn: &Connection,
    table: &str,
    columns: &[(&str, &str)],
) -> Result<()> {
    let existing = query_vec(conn, &format!("PRAGMA table_info({table})"), [], |r| {
        r.get::<_, String>(1)
    })?;
    for (name, definition) in columns {
        if !existing.iter().any(|column| column == name) {
            conn.execute(
                &format!("ALTER TABLE {table} ADD COLUMN {name} {definition}"),
                [],
            )?;
        }
    }
    Ok(())
}

pub(crate) fn ensure_table_with_columns(
    conn: &Connection,
    table: &str,
    prefix_cols: &str,
    columns: &[(&str, &str)],
    suffix: &str,
) -> Result<()> {
    let mut parts = vec![prefix_cols.to_string()];
    parts.extend(columns.iter().map(|(n, d)| format!("{n} {d}")));
    if !suffix.is_empty() {
        parts.push(suffix.to_string());
    }
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {table} ({});",
        parts.join(", ")
    ))?;
    ensure_columns(conn, table, columns)
}

pub(crate) fn ensure_app_settings_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS app_settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );",
    )?;
    Ok(())
}

pub(crate) fn get_app_setting(conn: &Connection, key: &str) -> Result<Option<String>> {
    match conn.query_row(
        "SELECT value FROM app_settings WHERE key = ?1",
        params![key],
        |row| row.get(0),
    ) {
        Ok(value) => Ok(Some(value)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(rusqlite::Error::SqliteFailure(_, Some(ref msg))) if msg.contains("no such table") => {
            Ok(None)
        }
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn set_app_setting(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, strftime('%s','now'))
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![key, value],
    )?;
    Ok(())
}

pub(crate) fn load_json_setting<T: DeserializeOwned + Default>(
    conn: &Connection,
    key: &str,
) -> Result<T> {
    Ok(get_app_setting(conn, key)?
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default())
}

pub(crate) fn save_json_setting<T: Serialize>(
    conn: &Connection,
    key: &str,
    value: &T,
) -> Result<()> {
    set_app_setting(conn, key, &serde_json::to_string(value)?)
}

pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub(crate) async fn with_pool_blocking<T, F>(pool: &Arc<DbPool>, f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> Result<T> + Send + 'static,
{
    let pool = Arc::clone(pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get()?;
        f(&conn)
    })
    .await
    .map_err(|err| anyhow!("blocking database task failed: {err}"))?
}

/// RAII SQLite savepoint guard. Rolls back on drop unless committed/finished.
pub(super) struct SavepointGuard<'a> {
    conn: &'a Connection,
    name: &'static str,
    active: bool,
}

impl<'a> SavepointGuard<'a> {
    pub(super) fn begin(conn: &'a Connection, name: &'static str) -> Result<Self> {
        conn.execute_batch(&format!("SAVEPOINT {name};"))?;
        Ok(Self {
            conn,
            name,
            active: true,
        })
    }

    pub(super) fn release(mut self) -> Result<()> {
        self.conn
            .execute_batch(&format!("RELEASE SAVEPOINT {};", self.name))?;
        self.active = false;
        Ok(())
    }
}

impl Drop for SavepointGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.conn.execute_batch(&format!(
                "ROLLBACK TO SAVEPOINT {n}; RELEASE SAVEPOINT {n};",
                n = self.name
            ));
        }
    }
}

fn run_versioned_migration(
    conn: &Connection,
    key: &str,
    version: &str,
    body: impl FnOnce(&Connection) -> Result<()>,
) -> Result<()> {
    let has_settings = table_exists(conn, "app_settings")?;
    if has_settings && get_app_setting(conn, key)?.as_deref() == Some(version) {
        return Ok(());
    }
    body(conn)?;
    if has_settings {
        set_app_setting(conn, key, version)?;
    }
    Ok(())
}

#[path = "pawchive_url_naming.rs"]
mod url_naming;
use url_naming::clamp_name_bytes;
pub(crate) use url_naming::system_dns_resolver;
pub use url_naming::{
    build_announcements_url, build_file_url, build_posts_url, build_profile_url,
    extract_archive_passwords, extract_external_links, format_post_datetime_display,
    normalize_post_date, normalize_post_datetime_format, normalize_remote_path, parse_creator_url,
    pawchive_redirect_policy, pawchive_redirect_policy_with_resolver, redirected_host_is_allowed,
    sanitize_path_component, validate_redirect_url, ArcDnsResolver, DnsResolverFn,
    PostNamingContext, MAX_RENDERED_NAME_BYTES,
};

#[path = "pawchive_manual.rs"]
mod manual;
pub use manual::{
    accept_legacy_scope, build_post_url, create_attempt, list_post_attempts, plan_manual_post,
    record_post_decision, record_selection, record_selection_for_filter, run_manual_attempt,
    AttemptError, AttemptOutcome, DecisionOutcome, FilterSelectionOutcome, LegacyScopeOutcome,
    ManualPostPlan, ManualResourcePlan, PostAttemptSummary, PostDecisionAction, SelectionError,
    SelectionOutcome, PAWCHIVE_FILTER_SELECTION_MAX_POSTS, PAWCHIVE_SELECTION_TTL_MINUTES,
};
pub(crate) use manual::{download_post_files_scoped, DownloadPostPolicy};

#[path = "pawchive_daily.rs"]
mod daily;
pub use daily::{
    pawchive_daily_summary, pawchive_daily_summary_at, PawchiveDailySummaryQuery,
    DEFAULT_DAILY_SUMMARY_MAX_POSTS, MAX_DAILY_SUMMARY_POSTS,
};

#[path = "pawchive_sync.rs"]
mod sync;
pub use sync::{
    fetch_creator_posts_api, fetch_creator_posts_paged, fetch_creator_posts_resumed,
    fetch_post_detail, finish_pawchive_sync, list_artist_posts_page, list_filtered_post_ids,
    list_subscription_posts, pawchive_round_due, pawchive_sync_status, run_pawchive_reconcile,
    run_pawchive_sync, subscription_summary, try_begin_pawchive_sync, DiscoveryOutcome,
    DiscoveryPage, PawchivePostPage, PawchivePostRow, PawchiveSyncStatus, PostAwaitingDetail,
    PostListFilter, StablePostPage, StablePostRow, SubscriptionSummary,
};

#[path = "pawchive_ledger.rs"]
mod ledger;
#[allow(unused_imports)]
use ledger::*;
pub use ledger::{
    add_subscription_from_url, add_subscription_from_url_with_parent, coverage_gap_summary,
    delete_subscription, get_pawchive_settings, get_subscription, link_evidence_to_items,
    list_pawchive_events, list_subscriptions, materialize_work_ledger, migrate_pawchive_ledger,
    migrate_resource_versions_for_path_normalization, move_resource_identity,
    pending_coverage_day_count, pending_coverage_days, record_discovered_posts,
    record_pawchive_event, record_work_observation, resource_version_id_for,
    save_pawchive_settings, set_subscription_mode, toggle_subscription, upsert_subscription,
    work_id_for, DayCoverage, EvidenceSource, IdentityMove, LedgerMigrationProgress,
    ManifestCompleteness, PawchiveEvent, PawchiveSettings, SubscriptionMode, SubscriptionRecord,
    PAWCHIVE_EVENT_PAGE, PAWCHIVE_SETTINGS_KEY,
};

#[path = "pawchive_assessment.rs"]
mod assessment;
#[allow(unused_imports)]
use assessment::*;
pub use assessment::{
    assess_post, assess_work_from_ledger, demand_set, demand_set_for_work, has_external_links_sql,
    list_post_candidates, reassess_all_posts, reassess_post, reassess_subscription,
    reassess_subscription_posts, record_external_receipt, required_resources, verify_file_hash,
    verify_post_files, AssessmentDigest, DemandSet, ExternalBridge, ExternalReceipt,
    LedgerAssessment, PawchiveCandidate, PostAssessment, PostState, ReceiptOutcome, VerifyReport,
    LEDGER_REASON_DECISION_SCOPE_UNKNOWN, LEDGER_REASON_MANIFEST_INCOMPLETE,
    LEDGER_REASON_NOTHING_OUTSTANDING, LEDGER_REASON_NO_MANIFEST, LEDGER_REASON_REQUIRES_FETCH,
    LEDGER_REASON_UNKNOWN_WORK, LEDGER_REASON_UNPROVEN_PRESENCE,
};

#[path = "pawchive_delivery.rs"]
mod delivery;
pub(crate) use delivery::with_stable_suffix;
#[allow(unused_imports)]
use delivery::*;
pub use delivery::{
    cancel_attempt, classify_download_error, download_post_files,
    download_post_files_with_settings, download_resumable_stream, publish_post_text_files,
    schedule_round_order, CancelOutcome, DeliveryErrorClass, DownloadResult, ResumeValidator,
    RoundQueue, ScheduledPost,
};

/// Ensure Pawchive working + long-term ledger tables and run idempotent migrations.
pub fn ensure_pawchive_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS kemono_subscriptions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            site_id TEXT NOT NULL DEFAULT 'pawchive',
            service TEXT NOT NULL,
            user_id TEXT NOT NULL,
            artist_id INTEGER REFERENCES artists(id),
            target_dir TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 0,
            since_date TEXT,
            check_interval_hours INTEGER NOT NULL DEFAULT 6,
            last_discovery_at TEXT,
            last_error TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            UNIQUE(site_id, service, user_id)
        );
        CREATE TABLE IF NOT EXISTS kemono_posts (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            subscription_id INTEGER NOT NULL REFERENCES kemono_subscriptions(id) ON DELETE CASCADE,
            post_id TEXT NOT NULL,
            title TEXT,
            published_at TEXT,
            edited_at TEXT,
            content TEXT,
            external_links TEXT,
            status TEXT NOT NULL DEFAULT 'pending',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            UNIQUE(subscription_id, post_id)
        );
        CREATE TABLE IF NOT EXISTS kemono_files (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            post_id INTEGER NOT NULL REFERENCES kemono_posts(id) ON DELETE CASCADE,
            source_identity TEXT NOT NULL,
            remote_path TEXT NOT NULL,
            file_name TEXT NOT NULL,
            file_type TEXT NOT NULL,
            expected_length INTEGER,
            expected_blake3 TEXT,
            status TEXT NOT NULL DEFAULT 'pending',
            publish_job_id INTEGER REFERENCES download_publish_jobs(id),
            error_message TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            UNIQUE(post_id, source_identity)
        );
        CREATE INDEX IF NOT EXISTS idx_kemono_files_status ON kemono_files(status);
        CREATE INDEX IF NOT EXISTS idx_kemono_posts_sub ON kemono_posts(subscription_id);
        CREATE INDEX IF NOT EXISTS idx_kemono_subscriptions_artist ON kemono_subscriptions(artist_id);",
    )?;
    for legacy in ["include_images", "include_videos", "include_archives"] {
        if column_present(conn, "kemono_subscriptions", legacy) {
            conn.execute(
                &format!("ALTER TABLE kemono_subscriptions DROP COLUMN {legacy}"),
                [],
            )?;
        }
    }
    ensure_columns(
        conn,
        "kemono_subscriptions",
        &[
            ("discovery_offset", "INTEGER NOT NULL DEFAULT 0"),
            ("discovery_complete", "INTEGER NOT NULL DEFAULT 0"),
            ("mode", "TEXT NOT NULL DEFAULT 'manual'"),
        ],
    )?;
    migrate_subscription_modes(conn)?;
    ensure_columns(
        conn,
        "kemono_posts",
        &[
            ("legacy_status", "TEXT"),
            ("manifest_version", "INTEGER NOT NULL DEFAULT 0"),
            ("manifest_fingerprint", "TEXT NOT NULL DEFAULT ''"),
            ("assessment_state", "TEXT NOT NULL DEFAULT 'unassessed'"),
            ("assessment_reason", "TEXT NOT NULL DEFAULT ''"),
            ("assessment_at", "TEXT"),
            ("external_task_id", "TEXT NOT NULL DEFAULT ''"),
            ("external_delivered_at", "TEXT"),
            ("external_manifest_version", "INTEGER NOT NULL DEFAULT 0"),
            ("observed_state", "TEXT NOT NULL DEFAULT ''"),
            ("observed_files", "INTEGER NOT NULL DEFAULT 0"),
            ("observed_at", "TEXT"),
            ("observed_source", "TEXT NOT NULL DEFAULT ''"),
            ("published_local_date", "TEXT NOT NULL DEFAULT ''"),
        ],
    )?;
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_kemono_posts_state ON kemono_posts(assessment_state, id);",
    )?;
    ensure_columns(
        conn,
        "kemono_files",
        &[
            ("identity_basis", "TEXT NOT NULL DEFAULT 'path'"),
            ("delivery_source", "TEXT NOT NULL DEFAULT ''"),
            ("target_path", "TEXT NOT NULL DEFAULT ''"),
            ("attempt_count", "INTEGER NOT NULL DEFAULT 0"),
            ("error_class", "TEXT NOT NULL DEFAULT ''"),
            ("next_attempt_at", "TEXT"),
            ("local_hash", "TEXT NOT NULL DEFAULT ''"),
            ("integrity", "TEXT NOT NULL DEFAULT ''"),
            ("hash_source", "TEXT NOT NULL DEFAULT ''"),
            ("claimed_at", "TEXT"),
            ("claimed_by", "TEXT NOT NULL DEFAULT ''"),
            ("claim_token", "INTEGER NOT NULL DEFAULT 0"),
            ("verified_at", "TEXT"),
            ("resume_validator", "TEXT NOT NULL DEFAULT ''"),
            ("present_in_manifest", "INTEGER NOT NULL DEFAULT 1"),
            ("retired_at", "TEXT"),
            ("evidence_item_id", "INTEGER"),
        ],
    )?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS kemono_download_coverage (
            subscription_id INTEGER NOT NULL REFERENCES kemono_subscriptions(id) ON DELETE CASCADE,
            day TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending',
            checked_at TEXT NOT NULL,
            PRIMARY KEY (subscription_id, day)
        );
        CREATE TABLE IF NOT EXISTS pawchive_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            created_at TEXT NOT NULL,
            level TEXT NOT NULL DEFAULT 'info',
            kind TEXT NOT NULL,
            subscription_id INTEGER,
            artist_name TEXT NOT NULL DEFAULT '',
            message TEXT NOT NULL,
            detail TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS idx_pawchive_events_id ON pawchive_events(id DESC);
        CREATE TABLE IF NOT EXISTS pawchive_post_decisions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            post_id INTEGER NOT NULL REFERENCES kemono_posts(id) ON DELETE CASCADE,
            manifest_version INTEGER NOT NULL,
            action TEXT NOT NULL,
            reason TEXT NOT NULL DEFAULT '',
            bound_path TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_pawchive_post_decisions_post
            ON pawchive_post_decisions(post_id, id DESC);
        CREATE TABLE IF NOT EXISTS pawchive_selections (
            selection_id TEXT PRIMARY KEY,
            request_id TEXT NOT NULL UNIQUE,
            request_fingerprint TEXT NOT NULL,
            posts INTEGER NOT NULL DEFAULT 0,
            resources INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            expires_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS pawchive_selection_members (
            selection_id TEXT NOT NULL,
            post_id INTEGER NOT NULL,
            work_id TEXT NOT NULL DEFAULT '',
            manifest_version INTEGER NOT NULL DEFAULT 0,
            resource_key TEXT NOT NULL DEFAULT '',
            resource_version_id TEXT NOT NULL DEFAULT '',
            target_path TEXT NOT NULL DEFAULT '',
            planned_state TEXT NOT NULL DEFAULT 'fetch',
            PRIMARY KEY (selection_id, post_id, resource_key)
        );
        CREATE INDEX IF NOT EXISTS idx_pawchive_selection_members_post
            ON pawchive_selection_members(post_id);
        CREATE TABLE IF NOT EXISTS pawchive_attempts (
            attempt_id TEXT PRIMARY KEY,
            selection_id TEXT NOT NULL,
            request_id TEXT NOT NULL UNIQUE,
            intent TEXT NOT NULL DEFAULT 'manual',
            state TEXT NOT NULL DEFAULT 'queued',
            posts INTEGER NOT NULL DEFAULT 0,
            resources INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_pawchive_attempts_selection ON pawchive_attempts(selection_id);
        CREATE INDEX IF NOT EXISTS idx_pawchive_attempts_state ON pawchive_attempts(state, updated_at);
        CREATE TABLE IF NOT EXISTS pawchive_attempt_posts (
            attempt_id TEXT NOT NULL,
            post_id INTEGER NOT NULL,
            work_id TEXT NOT NULL DEFAULT '',
            state TEXT NOT NULL DEFAULT 'queued',
            fetched INTEGER NOT NULL DEFAULT 0,
            error TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL,
            PRIMARY KEY (attempt_id, post_id)
        );
        CREATE INDEX IF NOT EXISTS idx_pawchive_attempt_posts_post
            ON pawchive_attempt_posts(post_id, attempt_id);
        CREATE TABLE IF NOT EXISTS pawchive_reconcile_runs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            trigger TEXT NOT NULL,
            started_at TEXT NOT NULL,
            finished_at TEXT,
            status TEXT NOT NULL DEFAULT 'running',
            summary TEXT NOT NULL DEFAULT ''
        );",
    )?;
    const RECEIPTS_BODY: &str = "(
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        work_id TEXT NOT NULL DEFAULT '',
        post_id INTEGER,
        manifest_version INTEGER NOT NULL,
        task_id TEXT NOT NULL,
        result TEXT NOT NULL,
        output_paths TEXT NOT NULL DEFAULT '',
        note TEXT NOT NULL DEFAULT '',
        recorded_at TEXT NOT NULL,
        bridge_id TEXT NOT NULL DEFAULT '',
        content_fingerprint TEXT NOT NULL DEFAULT '',
        settled INTEGER NOT NULL DEFAULT 0,
        rejected_reason TEXT NOT NULL DEFAULT '',
        UNIQUE(post_id, manifest_version, task_id)
    )";
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS pawchive_external_receipts {RECEIPTS_BODY};"
    ))?;
    ensure_columns(
        conn,
        "pawchive_external_receipts",
        &[
            ("work_id", "TEXT NOT NULL DEFAULT ''"),
            ("bridge_id", "TEXT NOT NULL DEFAULT ''"),
            ("content_fingerprint", "TEXT NOT NULL DEFAULT ''"),
            ("settled", "INTEGER NOT NULL DEFAULT 0"),
            ("rejected_reason", "TEXT NOT NULL DEFAULT ''"),
        ],
    )?;
    let old_receipt_ddl: Option<String> = query_opt(
        conn,
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'pawchive_external_receipts'",
        [],
        |r| r.get(0),
    )?;
    if old_receipt_ddl
        .is_some_and(|sql| sql.contains("REFERENCES kemono_posts") && sql.contains("CASCADE"))
    {
        conn.execute_batch(&format!(
            "CREATE TABLE pawchive_external_receipts_migrated {RECEIPTS_BODY};
             INSERT INTO pawchive_external_receipts_migrated
                 (id, work_id, post_id, manifest_version, task_id, result, output_paths, note,
                  recorded_at, bridge_id, content_fingerprint, settled, rejected_reason)
             SELECT id, COALESCE(work_id, ''), post_id, manifest_version, task_id, result,
                    output_paths, note, recorded_at, bridge_id, content_fingerprint, settled, rejected_reason
             FROM pawchive_external_receipts;
             DROP TABLE pawchive_external_receipts;
             ALTER TABLE pawchive_external_receipts_migrated RENAME TO pawchive_external_receipts;
             CREATE UNIQUE INDEX IF NOT EXISTS idx_pawchive_external_receipts_work
                 ON pawchive_external_receipts(work_id, manifest_version, task_id) WHERE work_id != '';
             CREATE INDEX IF NOT EXISTS idx_pawchive_external_receipts_post
                 ON pawchive_external_receipts(post_id);"
        ))?;
    }
    // Long-term acquisition ledger (no FK cascade into ephemeral working tables).
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pawchive_remote_works (
            work_id TEXT PRIMARY KEY,
            site_id TEXT NOT NULL,
            service TEXT NOT NULL,
            creator_id TEXT NOT NULL,
            post_id TEXT NOT NULL,
            raw_metadata TEXT NOT NULL DEFAULT '',
            metadata_revision INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            UNIQUE(site_id, service, creator_id, post_id)
        );
        CREATE TABLE IF NOT EXISTS pawchive_subscription_works (
            subscription_id INTEGER NOT NULL,
            work_id TEXT NOT NULL,
            discovery_state TEXT NOT NULL DEFAULT 'discovered',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (subscription_id, work_id)
        );
        CREATE INDEX IF NOT EXISTS idx_pawchive_subscription_works_work
            ON pawchive_subscription_works(work_id);
        CREATE TABLE IF NOT EXISTS pawchive_resource_versions (
            resource_version_id TEXT PRIMARY KEY,
            work_id TEXT NOT NULL,
            resource_key TEXT NOT NULL,
            version_key TEXT NOT NULL,
            identity_basis TEXT NOT NULL DEFAULT 'path',
            version_basis TEXT NOT NULL DEFAULT 'unknown',
            raw_ref TEXT NOT NULL DEFAULT '',
            file_type TEXT NOT NULL DEFAULT '',
            digest TEXT NOT NULL DEFAULT '',
            digest_source TEXT NOT NULL DEFAULT '',
            length INTEGER,
            validator TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL,
            UNIQUE(work_id, resource_key, version_key)
        );
        CREATE INDEX IF NOT EXISTS idx_pawchive_resource_versions_work
            ON pawchive_resource_versions(work_id);
        CREATE TABLE IF NOT EXISTS pawchive_work_manifests (
            manifest_id TEXT PRIMARY KEY,
            work_id TEXT NOT NULL,
            member_fingerprint TEXT NOT NULL,
            completeness TEXT NOT NULL DEFAULT 'unknown',
            source_revision TEXT NOT NULL DEFAULT '',
            observed_at TEXT NOT NULL,
            is_current INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_pawchive_work_manifests_work
            ON pawchive_work_manifests(work_id, is_current DESC);
        CREATE TABLE IF NOT EXISTS pawchive_manifest_members (
            manifest_id TEXT NOT NULL,
            resource_version_id TEXT NOT NULL,
            required_role TEXT NOT NULL DEFAULT 'direct',
            PRIMARY KEY (manifest_id, resource_version_id)
        );
        CREATE INDEX IF NOT EXISTS idx_pawchive_manifest_members_resource
            ON pawchive_manifest_members(resource_version_id);
        CREATE TABLE IF NOT EXISTS pawchive_acquisition_events (
            event_id TEXT PRIMARY KEY,
            idempotency_key TEXT NOT NULL UNIQUE,
            work_id TEXT NOT NULL,
            resource_version_id TEXT NOT NULL,
            attempt_id TEXT NOT NULL DEFAULT '',
            evidence_source TEXT NOT NULL,
            evidence_strength TEXT NOT NULL DEFAULT 'unproven',
            publish_job_id INTEGER,
            acquired_at TEXT NOT NULL,
            historical_path TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_pawchive_acquisition_resource
            ON pawchive_acquisition_events(resource_version_id);
        CREATE INDEX IF NOT EXISTS idx_pawchive_acquisition_work_evidence
            ON pawchive_acquisition_events(work_id, resource_version_id, evidence_strength);
        DROP INDEX IF EXISTS idx_pawchive_acquisition_work;
        CREATE TABLE IF NOT EXISTS pawchive_user_decisions (
            decision_id TEXT PRIMARY KEY,
            work_id TEXT NOT NULL,
            action TEXT NOT NULL,
            scope_kind TEXT NOT NULL DEFAULT 'legacy_unknown',
            manifest_id TEXT NOT NULL DEFAULT '',
            manifest_version INTEGER NOT NULL DEFAULT 0,
            reason TEXT NOT NULL DEFAULT '',
            bound_path TEXT NOT NULL DEFAULT '',
            legacy_post_id INTEGER,
            legacy_decision_id INTEGER UNIQUE,
            created_at TEXT NOT NULL,
            revoked_by TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS idx_pawchive_user_decisions_work
            ON pawchive_user_decisions(work_id, decision_id);
        CREATE TABLE IF NOT EXISTS pawchive_decision_members (
            decision_id TEXT NOT NULL,
            resource_version_id TEXT NOT NULL,
            PRIMARY KEY (decision_id, resource_version_id)
        );
        CREATE TABLE IF NOT EXISTS pawchive_ledger_migration (
            name TEXT PRIMARY KEY,
            version TEXT NOT NULL,
            high_water_mark INTEGER NOT NULL DEFAULT 0,
            status TEXT NOT NULL DEFAULT 'running',
            note TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL
        );",
    )?;
    migrate_pawchive_evidence(conn)?;
    migrate_pawchive_ledger(conn)?;
    migrate_resource_versions_for_path_normalization(conn)?;
    backfill_subscription_profile_links(conn)?;
    backfill_published_local_date(conn)?;
    backfill_external_links(conn)?;
    Ok(())
}

pub(super) const PAWCHIVE_EXTERNAL_LINKS_MIGRATION_KEY: &str = "pawchive_external_links_migration";
pub(super) const PAWCHIVE_EXTERNAL_LINKS_MIGRATION_VERSION: &str = "1";
pub(super) const PAWCHIVE_LOCAL_DATE_MIGRATION_KEY: &str = "pawchive_local_date_migration";
pub(super) const PAWCHIVE_LOCAL_DATE_MIGRATION_VERSION: &str = "1";
pub(super) const PAWCHIVE_EVIDENCE_MIGRATION_KEY: &str = "pawchive_evidence_migration";
pub(super) const PAWCHIVE_EVIDENCE_MIGRATION_VERSION: &str = "1";
pub(super) const PAWCHIVE_MODE_MIGRATION_KEY: &str = "pawchive_mode_migration";
pub(super) const PAWCHIVE_MODE_MIGRATION_VERSION: &str = "1";

fn run_id_batched_migration<T, Fetch, Apply>(
    conn: &Connection,
    key: &str,
    version: &str,
    mut fetch: Fetch,
    mut apply: Apply,
) -> Result<()>
where
    Fetch: FnMut(&Connection, i64, i64) -> Result<Vec<(i64, T)>>,
    Apply: FnMut(&Connection, i64, T) -> Result<()>,
{
    const BATCH: i64 = 2000;
    run_versioned_migration(conn, key, version, |conn| {
        let mut after_id = 0_i64;
        loop {
            let rows = fetch(conn, after_id, BATCH)?;
            let count = rows.len();
            if count == 0 {
                break;
            }
            for (id, payload) in rows {
                after_id = id;
                apply(conn, id, payload)?;
            }
            if count < BATCH as usize {
                break;
            }
        }
        Ok(())
    })
}

pub(super) fn backfill_external_links(conn: &Connection) -> Result<()> {
    if !column_present(conn, "kemono_posts", "content")
        || !column_present(conn, "kemono_posts", "external_links")
    {
        return Ok(());
    }
    run_id_batched_migration(
        conn,
        PAWCHIVE_EXTERNAL_LINKS_MIGRATION_KEY,
        PAWCHIVE_EXTERNAL_LINKS_MIGRATION_VERSION,
        |conn, after_id, limit| {
            query_vec(
                conn,
                "SELECT id, COALESCE(content, ''), COALESCE(external_links, '')
                 FROM kemono_posts
                 WHERE COALESCE(content, '') <> '' AND id > ?1
                 ORDER BY id ASC LIMIT ?2",
                params![after_id, limit],
                |r| Ok((r.get(0)?, (r.get::<_, String>(1)?, r.get::<_, String>(2)?))),
            )
        },
        |conn, id, (content, stored)| {
            let links = extract_external_links(&content);
            if (links.is_empty() && stored.trim().is_empty())
                || serde_json::from_str::<Vec<String>>(&stored).is_ok_and(|v| v == links)
            {
                return Ok(());
            }
            conn.execute(
                "UPDATE kemono_posts SET external_links = ?1 WHERE id = ?2",
                params![serde_json::to_string(&links)?, id],
            )?;
            Ok(())
        },
    )
}

pub(super) fn backfill_published_local_date(conn: &Connection) -> Result<()> {
    let source_date = post_source_date_column(conn);
    let rows_sql = format!(
        "SELECT p.id, {source_date}, s.service
         FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         WHERE p.published_local_date = '' AND p.id > ?1
         ORDER BY p.id ASC LIMIT ?2"
    );
    let write_sql = format!(
        "UPDATE kemono_posts SET published_local_date = ?1 WHERE id = ?2 AND {source_date} <> ''"
    );
    run_id_batched_migration(
        conn,
        PAWCHIVE_LOCAL_DATE_MIGRATION_KEY,
        PAWCHIVE_LOCAL_DATE_MIGRATION_VERSION,
        |conn, after_id, limit| {
            query_vec(conn, &rows_sql, params![after_id, limit], |r| {
                Ok((
                    r.get(0)?,
                    (r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?),
                ))
            })
        },
        |conn, id, (published_at, service)| {
            let date = normalize_post_date(published_at.as_deref(), Some(service.as_str()));
            conn.execute(&write_sql, params![date, id])?;
            Ok(())
        },
    )
}

pub(super) fn migrate_subscription_modes(conn: &Connection) -> Result<()> {
    run_versioned_migration(
        conn,
        PAWCHIVE_MODE_MIGRATION_KEY,
        PAWCHIVE_MODE_MIGRATION_VERSION,
        |conn| {
            conn.execute(
                "UPDATE kemono_subscriptions SET mode = 'auto'
                 WHERE enabled = 1 AND (mode IS NULL OR mode = '' OR mode = 'manual')",
                [],
            )?;
            Ok(())
        },
    )
}

pub(super) fn migrate_pawchive_evidence(conn: &Connection) -> Result<()> {
    run_versioned_migration(
        conn,
        PAWCHIVE_EVIDENCE_MIGRATION_KEY,
        PAWCHIVE_EVIDENCE_MIGRATION_VERSION,
        |conn| {
            conn.execute_batch(
                "UPDATE kemono_posts SET legacy_status = status WHERE legacy_status IS NULL;
                 DELETE FROM kemono_files
                  WHERE id NOT IN (SELECT MIN(id) FROM kemono_files GROUP BY post_id, remote_path);
                 UPDATE kemono_files SET source_identity = remote_path
                  WHERE source_identity != remote_path;
                 UPDATE kemono_files SET delivery_source = 'legacy'
                  WHERE status = 'done' AND delivery_source = '';",
            )?;
            Ok(())
        },
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncTrigger {
    Manual,
    Scheduled,
    Check,
}

impl SyncTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Scheduled => "scheduled",
            Self::Check => "check",
        }
    }

    pub(super) fn downloads(self) -> bool {
        self != Self::Check
    }
}

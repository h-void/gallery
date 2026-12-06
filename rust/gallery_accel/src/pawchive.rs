//! Pawchive subscription, post discovery, and download management.
//!
//! Implements Section 3, 4, 5, 6 of `PLAN_KEMONO_SUBSCRIPTION_2026-09-14.md`.
//! Clean-room Rust implementation tailored for Gallery's architecture:
//! - Direct communication via Pawchive OpenAPI v1 REST endpoints (no DOM scraping)
//! - SQLite durable ledger for subscriptions, posts, and file versions
//! - Detection and extraction of external netdisk links (Google Drive, Mega, Baidu, etc.)
//! - Integration with `ingest_publish` for safe atomic media publishing.

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Duration, FixedOffset, NaiveDateTime, Utc};
#[allow(unused_imports)]
use futures_util::StreamExt;
#[allow(unused_imports)]
use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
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

/// Fixed official hosts for Pawchive.
pub const PAWCHIVE_API_BASE: &str = "https://pawchive.pw/api/v1";
pub const PAWCHIVE_FILE_BASE: &str = "https://file.pawchive.pw/data";

/// Identifiable tool user-agent for outbound Pawchive requests.
/// Note: file.pawchive.pw returns 403 when impersonating a browser ("pretending to be a browser").
pub const PAWCHIVE_USER_AGENT: &str = "gallery-downloader/1.1 (https://github.com/h-void/gallery)";

/// The list endpoint paginates with `o` advancing by 50 (see plan section 2.2).
pub const PAWCHIVE_POSTS_PAGE_SIZE: u64 = 50;
/// Per-sync discovery page budget: 20 pages is the plan's work-batch bound and
/// caps one round at 1000 posts so a huge creator cannot stall the sync slot.
pub const PAWCHIVE_DISCOVERY_MAX_PAGES: usize = 20;
/// How many extra pages the head sweep and the overlap sweep may each read
/// when the creator's list shifted by more than one page between rounds. The
/// sweeps stop at the first page an earlier round already saw, so this bound
/// only spends itself on a bulk re-import or removal drift, and the remainder
/// continues on the next round.
pub const PAWCHIVE_DISCOVERY_SWEEP_MAX_PAGES: usize = 5;
/// Per-sync detail budget: how many posts one round may ask the source about
/// individually. A summary page lists up to fifty posts and the fields it is
/// allowed to omit are exactly the ones a manifest needs, so the walk has to
/// follow up. The bound is a scheduling slice, not a completeness promise: an
/// unfinished backlog continues on the next round, and a post whose detail was
/// never read stays unproven instead of being read as an empty work.
pub const PAWCHIVE_DETAIL_MAX_POSTS: usize = 120;

/// Timeouts for every Pawchive HTTP client, mirroring the runtime download
/// client (`runtime_prepare::download_verified`).
///
/// The distinction matters for media, not for API calls: reqwest's `timeout`
/// is a deadline for the *whole* request, response body included, so a 30s
/// value does not mean "30s of silence is a failure" but "no resource larger
/// than 30s of transfer can ever be received". A resource that cannot finish
/// inside it restarts from zero on every round and never reaches the publish
/// step, which is a permanent failure the panel cannot explain. So: a short
/// connect budget, a stall guard that is generous enough for a slow NAS write
/// between chunks, and an upper bound that only exists to stop a hung response
/// from holding the sync slot forever.
///
/// They are one set of numbers because a manual task and an automatic round
/// fetch the same bytes from the same hosts. A second client carrying its own
/// deadline is how the automatic path once lost large resources while the
/// manual one — the user's own explicit request — lost them faster.
pub const PAWCHIVE_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
pub const PAWCHIVE_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
pub const PAWCHIVE_MAX_REQUEST_DURATION: std::time::Duration =
    std::time::Duration::from_secs(24 * 60 * 60);

/// The client every Pawchive request goes through: the automatic round and the
/// manual task both, because both fetch the same bytes from the same hosts.
///
/// Building it in one place is the point. The manual attempt used to build its
/// own client with a bare 30s `timeout`, which is not "30s of silence is a
/// failure" but "no file larger than 30s of transfer can ever be received" — a
/// task the user asked for by hand could fail on a large attachment while the
/// same file downloaded fine from a scheduled round.
pub fn pawchive_http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(PAWCHIVE_USER_AGENT)
        .connect_timeout(PAWCHIVE_CONNECT_TIMEOUT)
        .read_timeout(PAWCHIVE_STALL_TIMEOUT)
        .timeout(PAWCHIVE_MAX_REQUEST_DURATION)
        .redirect(pawchive_redirect_policy())
        .build()?)
}

/// Pawchive creator profile from `/{service}/user/{id}/profile`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PawchiveProfile {
    pub id: String,
    pub name: Option<String>,
    pub service: String,
    pub indexed: Option<String>,
    pub updated: Option<String>,
}

/// Attachment or primary file reference in a post.
///
/// `id` is the source's own stable identifier for the attachment, when it
/// publishes one. The plan makes it the preferred resource identity: a path is
/// a location, and the same location can hold different bytes after a
/// replacement, while the attachment id names the resource itself. Older
/// responses do not carry it, which is why `source_identity` falls back to the
/// path and records which basis it used.
pub(super) fn deserialize_optional_string_or_number<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptStringOrNumberVisitor;
    impl<'de> serde::de::Visitor<'de> for OptStringOrNumberVisitor {
        type Value = Option<String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a string, integer, or null")
        }

        fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E> {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }

        fn visit_string<E>(self, v: String) -> std::result::Result<Self::Value, E> {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }

        fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_u64<E>(self, v: u64) -> std::result::Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            deserializer.deserialize_any(self)
        }

        fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
    }

    deserializer.deserialize_option(OptStringOrNumberVisitor)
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
    /// The resource identity to key this reference by, and what it rests on.
    ///
    /// An empty or whitespace-only id is not an identity: falling back to the
    /// path is the honest answer, and the basis returned here is what the
    /// ledger stores alongside the resource.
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

/// Post summary returned by `/{service}/user/{id}?o={offset}`.
///
/// The resource fields are exactly the ones a summary is allowed to leave out.
/// `#[serde(default)]` alone would turn a missing `attachments` key into an
/// empty list, which reads the same as the source stating the post has none —
/// and treating those two as one answer retires every attachment the post was
/// known to have. The presence flags keep "the source said empty" apart from
/// "the source did not say".
#[derive(Debug, Clone, Serialize)]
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
    /// The response carried an `attachments` key.
    pub attachments_present: bool,
    /// The response carried a `file` key.
    pub file_present: bool,
    /// The response carried a `content` key.
    pub content_present: bool,
    /// The source's own completeness flag, when it publishes one.
    pub has_full: Option<bool>,
}

impl PawchivePost {
    /// What this observation actually saw of the work's resource set.
    ///
    /// A response that never mentions the resource fields has not said the post
    /// is empty; it has not answered the question. Only a response that carries
    /// them — including one that carries them as explicitly empty — can be read
    /// as the whole set.
    pub fn manifest_completeness(&self) -> ManifestCompleteness {
        if self.has_full == Some(false) {
            return ManifestCompleteness::Partial;
        }
        // Both resource keys have to have been stated before the observation
        // can speak for the whole set: the manifest write's retirement set is
        // the union of `file` and `attachments`, so an observation that
        // stated only one of them cannot retire what it never listed —
        // reading a stated `file` as "attachments withdrawn" (the old `||`)
        // retired every attachment the post was known to have.
        if self.attachments_present && self.file_present {
            ManifestCompleteness::Complete
        } else {
            ManifestCompleteness::Unknown
        }
    }

    /// The resource references this observation listed, primary file first.
    pub fn resource_refs(&self) -> Vec<&PawchiveFileRef> {
        let mut refs: Vec<&PawchiveFileRef> = Vec::new();
        if let Some(primary) = &self.file {
            refs.push(primary);
        }
        refs.extend(self.attachments.iter());
        refs
    }
}

/// Wire shape of a post.
///
/// Every resource key is an `Option` here so presence can be told from absence
/// before the typed post is built; the typed post is the only thing the rest of
/// the module sees.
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
        let present = |key: &str| {
            value
                .as_object()
                .map(|object| object.contains_key(key))
                .unwrap_or(false)
        };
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

/// Media category for filtering and routing.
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
        // An extensionless name ("mp3", "zip") must not classify by its whole
        // name — only a real `.ext` suffix counts.
        let ext = lower.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
        match ext {
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "avif" | "jxl" | "heic" | "heif"
            | "tif" | "tiff" => FileCategory::Image,
            "mp4" | "mkv" | "webm" | "avi" | "mov" | "wmv" | "flv" | "m4v" | "mpg" | "mpeg"
            | "ts" | "m2ts" => FileCategory::Video,
            "mp3" | "wav" | "flac" | "m4a" | "aac" | "ogg" | "opus" | "wma" | "aif" | "aiff" => {
                FileCategory::Audio
            }
            // Packaged media only. Source/resource formats (psd, clip, sai, ...)
            // are not archives and belong to `Other`.
            "zip" | "rar" | "7z" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "lz4" | "zst" => {
                FileCategory::Archive
            }
            _ if crate::media_type::is_archive_volume_filename(&lower) => FileCategory::Archive,
            _ => FileCategory::Other,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            FileCategory::Image => "image",
            FileCategory::Video => "video",
            FileCategory::Audio => "audio",
            FileCategory::Archive => "archive",
            FileCategory::Other => "other",
        }
    }
}

#[path = "pawchive_url_naming.rs"]
mod url_naming;
use url_naming::clamp_name_bytes;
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

/// Ensure database schema for subscriptions and discovered files.
///
/// Migrates legacy databases rather than only creating fresh tables:
/// - drops the dead per-subscription `include_*` filter columns (their stale
///   defaults made 压缩包 a no-op; the global `PawchiveSettings` is the only
///   type filter now);
/// - adds the per-subscription download `coverage` ledger and the
///   `discovery_offset` resume cursor, so a resumed round skips the daily
///   pages it already finished instead of re-walking the whole creator list;
/// - adds the delivery-evidence columns that replace the old "the folder holds
///   a file, so the post is downloaded" rule (see `migrate_pawchive_evidence`).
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
    let columns = conn
        .prepare("PRAGMA table_info(kemono_subscriptions)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for legacy in ["include_images", "include_videos", "include_archives"] {
        if columns.iter().any(|column| column == legacy) {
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
            // Discovery resume cursor into the creator's offset-paged post list.
            // A resumed round skips the daily pages it already finished instead
            // of re-walking the whole creator history from offset 0.
            ("discovery_offset", "INTEGER NOT NULL DEFAULT 0"),
            // Whether the last walk actually reached the end of the creator's
            // list. Until it has, "no gap" only means "nothing found yet".
            ("discovery_complete", "INTEGER NOT NULL DEFAULT 0"),
            // Automatic or manual claiming. The default is manual, so a
            // subscription created before this column existed is migrated below
            // rather than reading as manual overnight.
            ("mode", "TEXT NOT NULL DEFAULT 'manual'"),
        ],
    )?;
    migrate_subscription_modes(conn)?;
    ensure_columns(
        conn,
        "kemono_posts",
        &[
            // The status this row carried before completion was derived from
            // evidence. Kept for audit: the old directory rule cannot be
            // reproduced, so it is the only record of how a row was settled.
            ("legacy_status", "TEXT"),
            // Bumped whenever the discovered resource set changes. A manual
            // confirmation is bound to the version it was made at, so new
            // attachments are re-assessed instead of staying confirmed.
            ("manifest_version", "INTEGER NOT NULL DEFAULT 0"),
            ("manifest_fingerprint", "TEXT NOT NULL DEFAULT ''"),
            // Derived, never authoritative: recomputed by the evaluator from
            // the manifest, the settings and the delivery evidence.
            ("assessment_state", "TEXT NOT NULL DEFAULT 'unassessed'"),
            ("assessment_reason", "TEXT NOT NULL DEFAULT ''"),
            ("assessment_at", "TEXT"),
            // The last external-downloader receipt that covered this post. Bound
            // to a manifest version like a user decision, so a later attachment
            // is not covered by a receipt that never saw it.
            ("external_task_id", "TEXT NOT NULL DEFAULT ''"),
            ("external_delivered_at", "TEXT"),
            ("external_manifest_version", "INTEGER NOT NULL DEFAULT 0"),
            // What the last read of this post's folder found. `missing`,
            // `empty` and `unreadable` are not the same finding: only the
            // first two mean the content could legitimately be absent.
            ("observed_state", "TEXT NOT NULL DEFAULT ''"),
            ("observed_files", "INTEGER NOT NULL DEFAULT 0"),
            ("observed_at", "TEXT"),
            // How the folder that was read was chosen. Not derivable from the
            // path once it is stored, and it is precisely the choice a later
            // rule change has to be able to revisit: a verdict that says "the
            // day's folder is present, so the post is had" rests on a folder
            // search, and a search rule that improves must be able to reach the
            // rows it already decided. `''` means the row was observed before
            // this column existed, so how its folder was found is not recorded.
            ("observed_source", "TEXT NOT NULL DEFAULT ''"),
            // The post's publication date in the local target timezone (UTC+8),
            // which is the date its folder is named after.
            //
            // `published_at` holds the source's own string: JST for
            // fanbox/fantia, UTC for patreon and friends, whatever offset the
            // service used otherwise. That is the right thing to keep — it is
            // the source's fact — but it is not the day this install files the
            // work under. Every day-scoped read (`substr(published_at, 1, 10)`)
            // used to compare the source's date against folders named with the
            // normalized one, so a post published at JST 00:37 landed in a
            // folder dated the previous day while the coverage calendar counted
            // it on the later one. Storing the derived date once, at write
            // time, lets every query group by the same day the folder uses.
            ("published_local_date", "TEXT NOT NULL DEFAULT ''"),
        ],
    )?;
    // Created after `assessment_state` exists — the index cannot be part of the
    // `CREATE TABLE` batch above, because on an upgraded database that column
    // arrives through `ensure_columns` and the index would fail first.
    //
    // The detail backlog and the assessment sweep both drive from the per-post
    // state, and neither the state nor `id` had an index: every round planned a
    // full scan of `kemono_posts` and then sorted it, for a queue that is
    // usually a small tail of the library.
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_kemono_posts_state
             ON kemono_posts(assessment_state, id);",
    )?;
    ensure_columns(
        conn,
        "kemono_files",
        &[
            // What `source_identity` rests on: the source's own attachment id
            // (`source_id`) or the served path standing in for one (`path`).
            // Without this a later read cannot tell an identity from a location,
            // and the two answer the "was this replaced?" question differently.
            ("identity_basis", "TEXT NOT NULL DEFAULT 'path'"),
            // Where the delivered bytes came from. Empty means "nothing is
            // proven yet"; `download` is this install's own verified fetch,
            // `present` is content observed on disk without a receipt, and
            // `legacy` is inherited from the retired directory rule.
            ("delivery_source", "TEXT NOT NULL DEFAULT ''"),
            // Reserved once, when the task is created. A later retry must not
            // recompute it: the template and the attachment order can change,
            // and the published file stays where it was actually put.
            ("target_path", "TEXT NOT NULL DEFAULT ''"),
            ("attempt_count", "INTEGER NOT NULL DEFAULT 0"),
            ("error_class", "TEXT NOT NULL DEFAULT ''"),
            // Set only for a class the retry rules defer; a NULL means the
            // resource is claimable now, which is what the queue tests.
            ("next_attempt_at", "TEXT"),
            ("local_hash", "TEXT NOT NULL DEFAULT ''"),
            // Whether the bytes on disk are still the resource. Empty means
            // nobody has compared them; `mismatched`, `missing` and
            // `unreadable` all revoke the proof the delivery once carried,
            // without turning the resource back into a fresh download.
            ("integrity", "TEXT NOT NULL DEFAULT ''"),
            // Where `expected_blake3` came from: `source` when the site
            // published it, `local` when this install computed it from the
            // bytes it received. A locally computed digest proves the copy has
            // not changed since; it is not the source's own checksum.
            ("hash_source", "TEXT NOT NULL DEFAULT ''"),
            ("claimed_at", "TEXT"),
            // The worker that holds the claim, and the fencing token it was
            // granted. `reset_stale_download_claims` returns an expired row to
            // the queue without knowing whether the worker is still writing, so
            // the worker's authority has to be revocable by the database rather
            // than by agreement: a reclaim bumps the token, and every write the
            // worker makes is conditional on the pair it was granted. Without
            // this a receive that outlived its lease published over the row a
            // newer owner was already working on.
            ("claimed_by", "TEXT NOT NULL DEFAULT ''"),
            ("claim_token", "INTEGER NOT NULL DEFAULT 0"),
            ("verified_at", "TEXT"),
            // ETag/Last-Modified plus the declared length of the partial
            // receive, so a resume is only ever appended to its own version.
            ("resume_validator", "TEXT NOT NULL DEFAULT ''"),
            // Whether the source still lists this resource. A removed
            // attachment keeps its row — and whatever was downloaded from it —
            // but leaves the current requirement, so the work is not held open
            // by a file the source has withdrawn.
            ("present_in_manifest", "INTEGER NOT NULL DEFAULT 1"),
            ("retired_at", "TEXT"),
            // The media-library row this delivery became. Tags and everything
            // else bind to `items.id`, and a file the user later moves keeps
            // that id while its path changes, so both are stored.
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

        -- Reversible user decisions. A decision records what the user said
        -- about a manifest version; it never rewrites delivery evidence.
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

        -- What the user selected, frozen. The selection is not a filter that is
        -- re-applied later: a manifest that changes between the review and the
        -- request must not silently widen or narrow what was asked for, and the
        -- panel has to be able to say what the task was created against.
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
            -- `fetch` is a resource the selection still needs; `covered` is one
            -- the run decided already has evidence and therefore will not
            -- re-fetch unless the attempt asks for it explicitly.
            planned_state TEXT NOT NULL DEFAULT 'fetch',
            PRIMARY KEY (selection_id, post_id, resource_key)
        );

        CREATE INDEX IF NOT EXISTS idx_pawchive_selection_members_post
            ON pawchive_selection_members(post_id);

        -- One explicit request. An attempt is what the user asked for at one
        -- moment; the ledger of what was fetched stays separate, so a failed
        -- attempt cannot erase a success and a repeated request is one task.
        -- The request id is the idempotency key: the same request is the same
        -- task, and a later request is a new one even if it names the same work.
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

        CREATE INDEX IF NOT EXISTS idx_pawchive_attempts_selection
            ON pawchive_attempts(selection_id);
        CREATE INDEX IF NOT EXISTS idx_pawchive_attempts_state
            ON pawchive_attempts(state, updated_at);

        -- One row per post of the attempt, so a partial failure is recorded
        -- against the post it belongs to and the panel can say which work is
        -- still outstanding.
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

        -- One observation-only reconciliation pass. It reads the library and
        -- writes assessments; it never downloads and never claims a post.
        CREATE TABLE IF NOT EXISTS pawchive_reconcile_runs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            trigger TEXT NOT NULL,
            started_at TEXT NOT NULL,
            finished_at TEXT,
            status TEXT NOT NULL DEFAULT 'running',
            summary TEXT NOT NULL DEFAULT ''
        );

        -- External-downloader receipts. The unique key is what makes a repeated
        -- delivery idempotent: the same task reporting the same version twice
        -- settles once. The bridge that would produce these is not verified
        -- against a real installation yet, so nothing writes here by itself.
        -- Deleting a subscription must not wipe historical external receipts,
        -- so post_id carries no foreign key cascade into the ephemeral post row.
        CREATE TABLE IF NOT EXISTS pawchive_external_receipts (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            work_id TEXT NOT NULL DEFAULT '',
            post_id INTEGER,
            manifest_version INTEGER NOT NULL,
            task_id TEXT NOT NULL,
            result TEXT NOT NULL,
            output_paths TEXT NOT NULL DEFAULT '',
            note TEXT NOT NULL DEFAULT '',
            recorded_at TEXT NOT NULL,
            UNIQUE(post_id, manifest_version, task_id)
        );",
    )?;
    ensure_columns(
        conn,
        "pawchive_external_receipts",
        &[
            // Long-term work identity so receipt history survives subscription deletion.
            ("work_id", "TEXT NOT NULL DEFAULT ''"),
            // Which bridge reported this. A receipt without a paired bridge is
            // history only: it can never settle the work it names.
            ("bridge_id", "TEXT NOT NULL DEFAULT ''"),
            // The digest of what this report said, so a repeated report is
            // recognised as the same fact rather than as a new delivery.
            ("content_fingerprint", "TEXT NOT NULL DEFAULT ''"),
            // Whether this row actually settled the post. A rejected receipt
            // stays in the table so the reason is auditable.
            ("settled", "INTEGER NOT NULL DEFAULT 0"),
            ("rejected_reason", "TEXT NOT NULL DEFAULT ''"),
        ],
    )?;
    let old_receipt_ddl: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'pawchive_external_receipts'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(sql) = old_receipt_ddl {
        if sql.contains("REFERENCES kemono_posts") && sql.contains("CASCADE") {
            conn.execute_batch(
                "CREATE TABLE pawchive_external_receipts_migrated (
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
                );
                INSERT INTO pawchive_external_receipts_migrated
                    (id, work_id, post_id, manifest_version, task_id, result, output_paths, note,
                     recorded_at, bridge_id, content_fingerprint, settled, rejected_reason)
                SELECT id,
                       COALESCE(work_id, ''),
                       post_id, manifest_version, task_id, result, output_paths, note,
                       recorded_at, bridge_id, content_fingerprint, settled, rejected_reason
                FROM pawchive_external_receipts;
                DROP TABLE pawchive_external_receipts;
                ALTER TABLE pawchive_external_receipts_migrated RENAME TO pawchive_external_receipts;
                CREATE UNIQUE INDEX IF NOT EXISTS idx_pawchive_external_receipts_work
                    ON pawchive_external_receipts(work_id, manifest_version, task_id) WHERE work_id != '';
                CREATE INDEX IF NOT EXISTS idx_pawchive_external_receipts_post
                    ON pawchive_external_receipts(post_id);",
            )?;
        }
    }
    // ── Long-term acquisition ledger ───────────────────────────────────────
    //
    // Everything above is the working ledger: a post row belongs to a
    // subscription and dies with it, and a file row is re-derived from whatever
    // the source lists today. Neither can answer "was this resource ever
    // fetched", which is exactly what has to survive a re-discovery, a rename,
    // an extraction, or the user dropping and re-adding the subscription.
    //
    // These tables hold that answer. They carry no foreign key into the working
    // ledger on purpose: deleting a subscription unbinds scheduling, it does
    // not delete history, so a cascade must not be able to reach them.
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

        -- Which subscriptions have discovered this work. A row here is a
        -- scheduling relation, not the work's existence: dropping it removes
        -- the binding and leaves the work itself in place.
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

        -- A resource identity and a version are separate facts. The key is the
        -- source's own stable identity for the resource; the version says which
        -- bytes it held. `version_key = 'unknown'` is a real answer meaning the
        -- source offered no revision, strong digest or strong validator, and it
        -- must not be read as unchanged. An older version is never overwritten
        -- by a newer one: a replacement inserts a second row.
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

        -- One observation of a work's resource set. An incomplete observation
        -- is stored beside the confirmed complete one instead of replacing it:
        -- a summary that omitted `attachments` is not evidence that the
        -- attachments were withdrawn.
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

        -- An append-only fact: these bytes were fetched, by this attempt, from
        -- this resource version, and here is what proved it. The idempotency key
        -- is what makes a repeated report the same fact rather than a new one.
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
        -- A second name, not a rewrite of the one above: `CREATE INDEX IF NOT
        -- EXISTS` skips an existing name, so an upgraded database would keep the
        -- old `work_id`-only index and never gain the covering one. The narrow
        -- index is then dropped, because the wider one answers everything it did.
        CREATE INDEX IF NOT EXISTS idx_pawchive_acquisition_work
            ON pawchive_acquisition_events(work_id);
        CREATE INDEX IF NOT EXISTS idx_pawchive_acquisition_work_evidence
            ON pawchive_acquisition_events(work_id, resource_version_id, evidence_strength);
        DROP INDEX IF EXISTS idx_pawchive_acquisition_work;

        -- What the user said, kept apart from what was fetched. `scope_kind`
        -- records whether the decision named an exact resource set or inherited
        -- the older, unrecorded one: a legacy confirmation said I have this
        -- work, not I have these files, and must not be widened later into
        -- covering a type the user never selected.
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

        -- Migration bookkeeping. The high-water mark is what lets a long
        -- backfill stop and resume instead of holding one transaction over the
        -- whole working ledger.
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

/// Version recorded in `app_settings` for the derived external-link backfill.
pub(super) const PAWCHIVE_EXTERNAL_LINKS_MIGRATION_KEY: &str = "pawchive_external_links_migration";
/// Bumped whenever `extract_external_links` returns something different for the
/// same body, so a corrected derivation reaches the rows the old one wrote.
pub(super) const PAWCHIVE_EXTERNAL_LINKS_MIGRATION_VERSION: &str = "1";

/// Re-derive `kemono_posts.external_links` from the stored post body.
///
/// The column is derived from `content`, and it is only rewritten when a detail
/// response replaces the post — which never happens for a work whose manifest is
/// already complete (`posts_awaiting_detail` reads only incomplete ones). So a
/// fix to the extractor would leave every row it already wrote stale, and those
/// rows are what the netdisk dispatch sends to the downloader and what the work
/// list counts. The stored body is the source of truth, so the rows are simply
/// re-derived from it.
///
/// Versioned and idempotent: the marker stops the pass until the version moves,
/// and a row whose stored links already match is never written. Batched by id so
/// a library larger than one batch is walked without one transaction over every
/// post.
pub(super) fn backfill_external_links(conn: &Connection) -> Result<()> {
    const BATCH: i64 = 2000;

    // A schema old enough to have lost either column has nothing to derive from
    // and nowhere to write; the pass simply does not apply there.
    if !column_present(conn, "kemono_posts", "content")
        || !column_present(conn, "kemono_posts", "external_links")
    {
        return Ok(());
    }

    let has_settings_table = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'app_settings'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .is_some();
    if has_settings_table {
        let done: Option<String> = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key = ?1",
                params![PAWCHIVE_EXTERNAL_LINKS_MIGRATION_KEY],
                |row| row.get(0),
            )
            .optional()?;
        if done.as_deref() == Some(PAWCHIVE_EXTERNAL_LINKS_MIGRATION_VERSION) {
            return Ok(());
        }
    }

    let mut last_id = 0i64;
    loop {
        let rows: Vec<(i64, String, String)> = {
            let mut stmt = conn.prepare(
                "SELECT id, COALESCE(content, ''), COALESCE(external_links, '')
                 FROM kemono_posts
                 WHERE COALESCE(content, '') <> '' AND id > ?1
                 ORDER BY id ASC
                 LIMIT ?2",
            )?;
            let mapped = stmt
                .query_map(params![last_id, BATCH], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            mapped
        };
        if rows.is_empty() {
            break;
        }
        let batch_len = rows.len();
        last_id = rows.last().map(|row| row.0).unwrap_or(last_id);
        for (id, content, stored) in rows {
            let links = extract_external_links(&content);
            if links.is_empty() && stored.trim().is_empty() {
                continue;
            }
            if stored_links_match(&stored, &links) {
                continue;
            }
            conn.execute(
                "UPDATE kemono_posts SET external_links = ?1 WHERE id = ?2",
                params![serde_json::to_string(&links)?, id],
            )?;
        }
        if batch_len < BATCH as usize {
            break;
        }
    }

    if has_settings_table {
        conn.execute(
            "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, strftime('%s','now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![
                PAWCHIVE_EXTERNAL_LINKS_MIGRATION_KEY,
                PAWCHIVE_EXTERNAL_LINKS_MIGRATION_VERSION
            ],
        )?;
    }
    Ok(())
}

/// Whether the stored JSON already holds exactly `links`.
///
/// Compared as JSON rather than as text so a row written with different spacing
/// still counts as matching, and order is compared too because the extractor
/// returns document order.
fn stored_links_match(stored: &str, links: &[String]) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(stored) else {
        return false;
    };
    match value.as_array() {
        Some(items) => {
            items.len() == links.len()
                && items
                    .iter()
                    .zip(links)
                    .all(|(item, link)| item.as_str() == Some(link.as_str()))
        }
        None => false,
    }
}

/// Version recorded in `app_settings` for the derived-date backfill.
pub(super) const PAWCHIVE_LOCAL_DATE_MIGRATION_KEY: &str = "pawchive_local_date_migration";
pub(super) const PAWCHIVE_LOCAL_DATE_MIGRATION_VERSION: &str = "1";

/// Fill `published_local_date` for rows written before the column existed.
///
/// The shift depends on the service's timezone (JST for fanbox/fantia, UTC for
/// patreon and friends, whatever offset an RFC 3339 stamp carries), which is
/// what `normalize_post_date` encodes and what a bare SQL expression cannot
/// reproduce. So the rows are read here and written back with the same function
/// the naming context uses — the folder name and the stored day come from one
/// implementation, which is the whole point of the exercise.
///
/// Bounded per call and idempotent: a library larger than one batch is filled
/// over successive startups rather than by holding one transaction over every
/// post. `published_local_date = ''` is the work list, so a row already filled
/// is never rewritten, and the version marker stops the read once there is
/// nothing left.
pub(super) fn backfill_published_local_date(conn: &Connection) -> Result<()> {
    const BATCH: i64 = 2000;

    // Both halves of this migration have to survive a schema old enough to
    // have lost the source stamp: the read below would not resolve, and the
    // `UPDATE` would freeze a day derived from nothing. Substituting `''` for
    // the missing column keeps those rows on the reader's `created_at`
    // fallback, which is where they already were.
    let source_date = post_source_date_column(conn);
    // An id cursor, not an offset. Rows the write below refuses — an empty
    // `published_at`, or a schema whose source column is gone so `source_date`
    // is the literal `''` — keep `published_local_date = ''` and would be
    // selected again from the same offset forever. Advancing past the last id
    // read makes the loop terminate even when an entire batch is unfillable.
    let rows_sql = format!(
        "SELECT p.id, {source_date}, s.service
         FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         WHERE p.published_local_date = ''
           AND p.id > ?2
         ORDER BY p.id ASC
         LIMIT ?1"
    );
    let write_sql = format!(
        "UPDATE kemono_posts SET published_local_date = ?1 WHERE id = ?2 AND {source_date} <> ''"
    );

    let has_settings_table = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'app_settings'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .is_some();
    if has_settings_table {
        let done: Option<String> = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key = ?1",
                params![PAWCHIVE_LOCAL_DATE_MIGRATION_KEY],
                |row| row.get(0),
            )
            .optional()?;
        if done.as_deref() == Some(PAWCHIVE_LOCAL_DATE_MIGRATION_VERSION) {
            return Ok(());
        }
    }

    let mut after_id = 0_i64;
    loop {
        let rows: Vec<(i64, Option<String>, String)> = {
            let mut stmt = conn.prepare(&rows_sql)?;
            let mapped = stmt
                .query_map(params![BATCH, after_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            mapped
        };
        if rows.is_empty() {
            break;
        }
        let filled = rows.len();
        for (id, published_at, service) in rows {
            after_id = id;
            // A post whose `published_at` is empty keeps an empty derived date:
            // the SQL readers fall back to `created_at` for exactly that case,
            // and writing a value derived from nothing would freeze the wrong
            // day into the row.
            let date = normalize_post_date(published_at.as_deref(), Some(service.as_str()));
            conn.execute(&write_sql, params![date, id])?;
        }
        if filled < BATCH as usize {
            break;
        }
    }

    if has_settings_table {
        conn.execute(
            "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, strftime('%s','now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![
                PAWCHIVE_LOCAL_DATE_MIGRATION_KEY,
                PAWCHIVE_LOCAL_DATE_MIGRATION_VERSION
            ],
        )?;
    }
    Ok(())
}

/// Add the columns a legacy database is missing.
///
/// `ALTER TABLE ADD COLUMN` has no `IF NOT EXISTS`, so an unconditional run
/// would fail startup on the second boot of an upgraded database.
pub(super) fn ensure_columns(
    conn: &Connection,
    table: &str,
    columns: &[(&str, &str)],
) -> Result<()> {
    let existing = conn
        .prepare(&format!("PRAGMA table_info({table})"))?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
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
/// Marker for the one-time move from the directory rule to delivery evidence.
pub(super) const PAWCHIVE_EVIDENCE_MIGRATION_KEY: &str = "pawchive_evidence_migration";
pub(super) const PAWCHIVE_EVIDENCE_MIGRATION_VERSION: &str = "1";

/// Marker for the one-time translation of `enabled` into a subscription mode.
pub(super) const PAWCHIVE_MODE_MIGRATION_KEY: &str = "pawchive_mode_migration";
pub(super) const PAWCHIVE_MODE_MIGRATION_VERSION: &str = "1";

/// Give subscriptions that existed before `mode` the intent they already had.
///
/// `mode` defaults to manual, which is the right answer for a subscription
/// created today: the user should see what the source has before anything is
/// fetched. It is not the right answer for a row that was already switched on —
/// `enabled = 1` is the user having asked for automatic rounds, and reading it
/// as manual would silently stop a running install. The translation runs once,
/// keyed on a marker, because after it a manual row is a decision the user made
/// and re-running would overwrite it.
pub(super) fn migrate_subscription_modes(conn: &Connection) -> Result<()> {
    let has_settings_table = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'app_settings'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .is_some();
    if has_settings_table {
        let applied: Option<String> = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key = ?1",
                params![PAWCHIVE_MODE_MIGRATION_KEY],
                |row| row.get(0),
            )
            .optional()?;
        if applied.as_deref() == Some(PAWCHIVE_MODE_MIGRATION_VERSION) {
            return Ok(());
        }
    }
    conn.execute(
        "UPDATE kemono_subscriptions SET mode = 'auto'
         WHERE enabled = 1 AND (mode IS NULL OR mode = '' OR mode = 'manual')",
        [],
    )?;
    if has_settings_table {
        conn.execute(
            "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, strftime('%s','now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![
                PAWCHIVE_MODE_MIGRATION_KEY,
                PAWCHIVE_MODE_MIGRATION_VERSION
            ],
        )?;
    }
    Ok(())
}

/// Move a pre-evidence ledger onto the evidence model, once.
///
/// Additive on purpose. The retired rule — "the post's folder holds a file, so
/// the post is downloaded" — cannot be re-run to check a verdict later, so the
/// migration records what it can no longer prove and marks the rest for review
/// instead of either trusting the old `done` or resetting it to `pending` (a
/// reset would re-download a library the user already has).
pub(super) fn migrate_pawchive_evidence(conn: &Connection) -> Result<()> {
    // A legacy database handed to this function on its own (a fixture, or a
    // pre-`app_settings` install) has nowhere to store the marker. The steps
    // below are idempotent, so running them again is harmless; failing startup
    // over a missing marker table is not.
    let has_settings_table = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'app_settings'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .is_some();
    if has_settings_table {
        let applied: Option<String> = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key = ?1",
                params![PAWCHIVE_EVIDENCE_MIGRATION_KEY],
                |row| row.get(0),
            )
            .optional()?;
        if applied.as_deref() == Some(PAWCHIVE_EVIDENCE_MIGRATION_VERSION) {
            return Ok(());
        }
    }

    conn.execute(
        "UPDATE kemono_posts SET legacy_status = status WHERE legacy_status IS NULL",
        [],
    )?;

    // Resource identity used to be `{array index}_{remote path}`. The index is
    // a position, not an identity: inserting an attachment renumbered every
    // later row and inserted a second row for a resource already stored.
    // Collapse the duplicates onto the path, then rewrite the key to it.
    conn.execute(
        "DELETE FROM kemono_files
         WHERE id NOT IN (SELECT MIN(id) FROM kemono_files GROUP BY post_id, remote_path)",
        [],
    )?;
    conn.execute(
        "UPDATE kemono_files SET source_identity = remote_path WHERE source_identity != remote_path",
        [],
    )?;

    // An already-`done` row proves that something was settled once, not that
    // this install fetched it. Keep the task state and label the evidence so
    // the evaluator reports the post as 待核验 rather than verified.
    conn.execute(
        "UPDATE kemono_files SET delivery_source = 'legacy'
         WHERE status = 'done' AND delivery_source = ''",
        [],
    )?;

    if has_settings_table {
        conn.execute(
            "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, strftime('%s','now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![
                PAWCHIVE_EVIDENCE_MIGRATION_KEY,
                PAWCHIVE_EVIDENCE_MIGRATION_VERSION
            ],
        )?;
    }
    Ok(())
}

/// What caused a sync round. The per-subscription `enabled` flag only gates
/// automatic rounds; plan section 3.1 lets a manual round cover every
/// subscription once without changing any subscription's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncTrigger {
    /// The user pressed 立即同步全部.
    Manual,
    /// The background interval round.
    Scheduled,
    /// The user pressed 检查缺哪些: discover and recompute coverage, then stop.
    /// Nothing is downloaded and no ingest is claimed.
    Check,
}

impl SyncTrigger {
    /// Stable token for the status payload and the event log.
    pub fn as_str(self) -> &'static str {
        match self {
            SyncTrigger::Manual => "manual",
            SyncTrigger::Scheduled => "scheduled",
            SyncTrigger::Check => "check",
        }
    }

    /// A check never downloads, so it must not claim the pending posts.
    pub(super) fn downloads(self) -> bool {
        self != SyncTrigger::Check
    }
}

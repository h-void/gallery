//! Read-only daily/rolling download summary for Pawchive subscriptions.
//!
//! Designed for external automation bots and AI agents (REST `GET /api/pawchive/daily-summary`
//! and MCP tool `pawchive_daily_summary`) to generate daily download digests without
//! scanning raw event logs or confusing post publication dates with actual download timestamps.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use anyhow::{anyhow, Result};
use chrono::{
    DateTime, Duration, FixedOffset, Local, NaiveDate, NaiveDateTime, SecondsFormat, Utc,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::db::{query_vec, table_exists_bool, ClientError};
use crate::sfw_filter::{check_item_allowed_with_settings, load_sfw_settings, SfwSettings};

pub const DEFAULT_DAILY_SUMMARY_MAX_POSTS: usize = 100;
pub const MAX_DAILY_SUMMARY_POSTS: usize = 500;
const MAX_SAMPLE_ITEMS_PER_POST: usize = 6;
const MAX_SAMPLE_PREVIEWS_PER_ARTIST: usize = 4;
const MAX_FAILURES_RETURNED: usize = 50;
const MAX_SYNC_RUNS_RETURNED: usize = 50;
const MAX_HOURS_WINDOW: u32 = 168;
const MIN_TZ_OFFSET_MINUTES: i32 = -720;
const MAX_TZ_OFFSET_MINUTES: i32 = 840;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PawchiveDailySummaryQuery {
    pub date: Option<String>,
    pub hours: Option<u32>,
    pub tz_offset_minutes: Option<i32>,
    pub subscription_id: Option<i64>,
    pub artist_id: Option<i64>,
    pub include_items: Option<bool>,
    pub max_posts: Option<usize>,
}

#[derive(Debug, Clone)]
struct SummaryWindow {
    mode: &'static str,
    date_label: Option<String>,
    hours: Option<u32>,
    tz_offset_minutes: i32,
    start_utc: DateTime<Utc>,
    end_utc: DateTime<Utc>,
    sql_prefix: String,
}

#[derive(Debug, Clone)]
struct SubMeta {
    subscription_id: i64,
    artist_id: Option<i64>,
    artist_name: String,
    service: String,
    user_id: String,
    enabled: bool,
}

#[derive(Debug, Clone, Serialize)]
struct SampleItemSummary {
    item_id: i64,
    file_name: String,
    media_type: String,
    preview_url: String,
}

#[derive(Debug, Clone, Serialize)]
struct FailedFileSummary {
    file_id: i64,
    file_name: String,
    error_class: String,
    error_message: String,
    updated_at: String,
}

#[derive(Debug, Clone)]
struct PostAcc {
    id: i64,
    subscription_id: i64,
    artist_id: Option<i64>,
    artist_name: String,
    service: String,
    post_id: String,
    title: String,
    published_at: String,
    assessment_state: String,
    discovered_in_window: bool,
    external_delivered_in_window: bool,
    external_links: Vec<String>,
    files_downloaded: usize,
    files_downloaded_bytes: i64,
    files_failed: usize,
    sample_items: Vec<SampleItemSummary>,
    seen_item_ids: HashSet<i64>,
    failed_files: Vec<FailedFileSummary>,
    latest_activity: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct ArtistAcc {
    subscription_id: i64,
    artist_id: Option<i64>,
    artist_name: String,
    service: String,
    user_id: String,
    posts_discovered: usize,
    posts_with_downloads: usize,
    files_downloaded: usize,
    files_downloaded_bytes: i64,
    files_failed: usize,
    external_posts: usize,
    sample_preview_urls: Vec<String>,
}

fn bad_request(msg: impl Into<String>) -> anyhow::Error {
    anyhow!(ClientError::bad_request(msg))
}

fn parse_pawchive_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(naive.and_utc());
        }
    }
    None
}

fn in_window(raw: Option<&str>, window: &SummaryWindow) -> Option<DateTime<Utc>> {
    let ts = parse_pawchive_timestamp(raw?)?;
    (ts >= window.start_utc && ts < window.end_utc).then_some(ts)
}

fn resolve_window(
    query: &PawchiveDailySummaryQuery,
    now_utc: DateTime<Utc>,
) -> Result<SummaryWindow> {
    let date_trimmed = query
        .date
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if date_trimmed.is_some() && query.hours.is_some() {
        return Err(bad_request("date and hours are mutually exclusive"));
    }
    let tz_offset_minutes = match query.tz_offset_minutes {
        Some(m) if (MIN_TZ_OFFSET_MINUTES..=MAX_TZ_OFFSET_MINUTES).contains(&m) => m,
        Some(_) => {
            return Err(bad_request(format!(
                "tz_offset_minutes must be between {MIN_TZ_OFFSET_MINUTES} and {MAX_TZ_OFFSET_MINUTES}"
            )));
        }
        None => Local::now().offset().local_minus_utc() / 60,
    };
    let offset = FixedOffset::east_opt(tz_offset_minutes * 60)
        .ok_or_else(|| bad_request("invalid tz_offset_minutes"))?;

    let (mode, date_label, hours, start_utc, end_utc) = if let Some(h) = query.hours {
        if h == 0 || h > MAX_HOURS_WINDOW {
            return Err(bad_request(format!(
                "hours must be between 1 and {MAX_HOURS_WINDOW}"
            )));
        }
        (
            "rolling_hours",
            None,
            Some(h),
            now_utc - Duration::hours(i64::from(h)),
            now_utc,
        )
    } else {
        let target_date = match date_trimmed {
            Some(raw) => NaiveDate::parse_from_str(raw, "%Y-%m-%d")
                .map_err(|_| bad_request("date must be formatted as YYYY-MM-DD"))?,
            None => now_utc.with_timezone(&offset).date_naive(),
        };
        let start_naive = target_date
            .and_hms_opt(0, 0, 0)
            .ok_or_else(|| bad_request("invalid date"))?;
        let end_naive = (target_date + Duration::days(1))
            .and_hms_opt(0, 0, 0)
            .ok_or_else(|| bad_request("invalid date"))?;
        let start_local = start_naive
            .and_local_timezone(offset)
            .single()
            .ok_or_else(|| bad_request("invalid date timezone offset"))?;
        let end_local = end_naive
            .and_local_timezone(offset)
            .single()
            .ok_or_else(|| bad_request("invalid date timezone offset"))?;
        (
            "date",
            Some(target_date.format("%Y-%m-%d").to_string()),
            None,
            start_local.with_timezone(&Utc),
            end_local.with_timezone(&Utc),
        )
    };

    // Subtract 1 full day for the coarse SQL prefix check to handle any timezone/format variance.
    let sql_prefix = (start_utc - Duration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    Ok(SummaryWindow {
        mode,
        date_label,
        hours,
        tz_offset_minutes,
        start_utc,
        end_utc,
        sql_prefix,
    })
}

fn parse_external_links_list(raw: Option<&str>) -> Vec<String> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    if let Ok(val) = serde_json::from_str::<Value>(text) {
        if let Some(arr) = val.as_array() {
            let mut links = Vec::new();
            for entry in arr {
                if let Some(s) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    links.push(s.to_string());
                } else if let Some(u) = entry
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    links.push(u.to_string());
                }
            }
            return links;
        }
    }
    text.lines()
        .map(str::trim)
        .filter(|line| line.starts_with("http://") || line.starts_with("https://"))
        .map(str::to_string)
        .collect()
}

fn fallback_artist_name(target_dir: &str, user_id: &str) -> String {
    Path::new(target_dir.trim())
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(user_id)
        .to_string()
}

fn format_bytes_human(bytes: i64) -> String {
    let b = bytes.max(0) as f64;
    if b >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.2} GiB", b / (1024.0 * 1024.0 * 1024.0))
    } else if b >= 1024.0 * 1024.0 {
        format!("{:.1} MiB", b / (1024.0 * 1024.0))
    } else if b >= 1024.0 {
        format!("{:.1} KiB", b / 1024.0)
    } else {
        format!("{} B", bytes.max(0))
    }
}

fn resolve_item_summary(
    conn: &Connection,
    sfw: &SfwSettings,
    evidence_item_id: Option<i64>,
    target_path: &str,
    fallback_file_name: &str,
    fallback_media_type: &str,
) -> Option<SampleItemSummary> {
    let row: Option<(i64, String, String)> = if let Some(id) = evidence_item_id.filter(|&v| v > 0) {
        conn.query_row(
            "SELECT id, file_name, media_type FROM items WHERE id = ?1 AND missing = 0",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .ok()
        .flatten()
    } else if !target_path.trim().is_empty() {
        let normalized = target_path.trim().replace('\\', "/");
        conn.query_row(
            "SELECT id, file_name, media_type FROM items
             WHERE (file_path = ?1 OR file_path = ?2) AND missing = 0
             LIMIT 1",
            params![target_path.trim(), normalized],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .ok()
        .flatten()
    } else {
        None
    };

    let (item_id, file_name, media_type) = row?;
    if sfw.enabled && !check_item_allowed_with_settings(conn, item_id, sfw).unwrap_or(false) {
        return None;
    }
    Some(SampleItemSummary {
        item_id,
        file_name: if file_name.trim().is_empty() {
            fallback_file_name.to_string()
        } else {
            file_name
        },
        media_type: if media_type.trim().is_empty() {
            fallback_media_type.to_string()
        } else {
            media_type
        },
        preview_url: format!("/api/file/preview?item_id={item_id}&max_edge=800"),
    })
}

struct DigestTotals {
    artists_with_activity: usize,
    posts_discovered: usize,
    files_downloaded: usize,
    files_downloaded_bytes: i64,
    files_failed: usize,
    posts_external_only: usize,
}

fn build_markdown_digest(
    window: &SummaryWindow,
    totals: &DigestTotals,
    by_artist: &[ArtistAcc],
) -> String {
    let label = match (&window.date_label, window.hours) {
        (Some(d), _) => d.clone(),
        (None, Some(h)) => format!("最近 {h} 小时"),
        _ => "今日".to_string(),
    };
    if totals.artists_with_activity == 0
        && totals.posts_discovered == 0
        && totals.files_downloaded == 0
        && totals.files_failed == 0
    {
        return format!("{label} Pawchive 自动下载总结：暂无新增发现或下载记录。");
    }
    let mut lines = vec![format!(
        "{label} Pawchive 自动下载总结：涉及 {} 位画师，新发现 {} 篇帖子，下载 {} 个文件（{}），失败 {} 个，待网盘外链处理 {} 篇。",
        totals.artists_with_activity,
        totals.posts_discovered,
        totals.files_downloaded,
        format_bytes_human(totals.files_downloaded_bytes),
        totals.files_failed,
        totals.posts_external_only,
    )];
    for artist in by_artist.iter().take(15) {
        let mut parts = Vec::new();
        if artist.files_downloaded > 0 {
            parts.push(format!(
                "下载 {} 个文件（{}）",
                artist.files_downloaded,
                format_bytes_human(artist.files_downloaded_bytes)
            ));
        }
        if artist.posts_discovered > 0 {
            parts.push(format!("新发现 {} 篇", artist.posts_discovered));
        }
        if artist.external_posts > 0 {
            parts.push(format!("网盘外链 {} 篇", artist.external_posts));
        }
        if artist.files_failed > 0 {
            parts.push(format!("失败 {} 个", artist.files_failed));
        }
        if !parts.is_empty() {
            lines.push(format!(
                "- {}（{}）：{}",
                artist.artist_name,
                artist.service,
                parts.join("，")
            ));
        }
    }
    if by_artist.len() > 15 {
        lines.push(format!(
            "- ……其余 {} 位画师请见明细列表",
            by_artist.len() - 15
        ));
    }
    lines.join("\n")
}

/// Public entry point using the current wall-clock time.
pub fn pawchive_daily_summary(
    conn: &Connection,
    query: &PawchiveDailySummaryQuery,
) -> Result<Value> {
    pawchive_daily_summary_at(conn, query, Utc::now())
}

/// Deterministic entry point parameterized by `now_utc` for unit tests.
pub fn pawchive_daily_summary_at(
    conn: &Connection,
    query: &PawchiveDailySummaryQuery,
    now_utc: DateTime<Utc>,
) -> Result<Value> {
    if query.subscription_id.is_some_and(|id| id <= 0) {
        return Err(bad_request("subscription_id must be positive"));
    }
    if query.artist_id.is_some_and(|id| id <= 0) {
        return Err(bad_request("artist_id must be positive"));
    }
    let window = resolve_window(query, now_utc)?;
    let include_items = query.include_items.unwrap_or(true);
    let max_posts = query
        .max_posts
        .unwrap_or(DEFAULT_DAILY_SUMMARY_MAX_POSTS)
        .clamp(1, MAX_DAILY_SUMMARY_POSTS);

    let window_json = json!({
        "mode": window.mode,
        "date": window.date_label,
        "hours": window.hours,
        "start_utc": window.start_utc.to_rfc3339_opts(SecondsFormat::Secs, true),
        "end_utc": window.end_utc.to_rfc3339_opts(SecondsFormat::Secs, true),
        "tz_offset_minutes": window.tz_offset_minutes,
    });

    if !table_exists_bool(conn, "kemono_subscriptions")
        || !table_exists_bool(conn, "kemono_posts")
        || !table_exists_bool(conn, "kemono_files")
    {
        let digest = build_markdown_digest(
            &window,
            &DigestTotals {
                artists_with_activity: 0,
                posts_discovered: 0,
                files_downloaded: 0,
                files_downloaded_bytes: 0,
                files_failed: 0,
                posts_external_only: 0,
            },
            &[],
        );
        return Ok(json!({
            "ok": true,
            "window": window_json,
            "totals": {
                "active_subscriptions": 0,
                "artists_with_activity": 0,
                "posts_discovered": 0,
                "posts_with_downloads": 0,
                "posts_external_only": 0,
                "posts_with_failures": 0,
                "files_downloaded": 0,
                "files_downloaded_bytes": 0,
                "files_failed": 0,
                "files_by_type": {},
                "sync_runs": 0,
                "sync_runs_failed": 0,
            },
            "by_artist": [],
            "posts": [],
            "posts_truncated": false,
            "failures": [],
            "failures_truncated": false,
            "sync_runs": [],
            "markdown_digest": digest,
        }));
    }

    let sfw = load_sfw_settings(conn).unwrap_or_default();
    let has_artists_table = table_exists_bool(conn, "artists");
    let sub_sql = if has_artists_table {
        "SELECT s.id, s.artist_id, COALESCE(NULLIF(a.name, ''), ''), s.target_dir, s.service, s.user_id, s.enabled
         FROM kemono_subscriptions s
         LEFT JOIN artists a ON a.id = s.artist_id"
    } else {
        "SELECT s.id, s.artist_id, '', s.target_dir, s.service, s.user_id, s.enabled
         FROM kemono_subscriptions s"
    };
    let mut subs: HashMap<i64, SubMeta> = HashMap::new();
    let mut active_subscriptions = 0usize;
    for (id, artist_id, artist_name_db, target_dir, service, user_id, enabled) in
        query_vec(conn, sub_sql, [], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)? != 0,
            ))
        })?
    {
        if query.subscription_id.is_some_and(|want| want != id) {
            continue;
        }
        if query.artist_id.is_some_and(|want| artist_id != Some(want)) {
            continue;
        }
        if enabled {
            active_subscriptions += 1;
        }
        let artist_name = if artist_name_db.trim().is_empty() {
            fallback_artist_name(&target_dir, &user_id)
        } else {
            artist_name_db
        };
        subs.insert(
            id,
            SubMeta {
                subscription_id: id,
                artist_id,
                artist_name,
                service,
                user_id,
                enabled,
            },
        );
    }

    let mut posts_map: HashMap<i64, PostAcc> = HashMap::new();

    // 1) Posts discovered or externally settled within the window.
    let post_rows = query_vec(
        conn,
        "SELECT p.id, p.subscription_id, p.post_id, COALESCE(p.title, ''),
                COALESCE(p.published_at, ''), COALESCE(p.assessment_state, 'unassessed'),
                p.external_links, p.created_at, p.external_delivered_at
         FROM kemono_posts p
         WHERE p.created_at >= ?1
            OR (p.external_delivered_at IS NOT NULL AND p.external_delivered_at >= ?1)",
        params![window.sql_prefix],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, Option<String>>(8)?,
            ))
        },
    )?;

    for (
        id,
        sub_id,
        post_id,
        title,
        published_at,
        assessment_state,
        ext_links_raw,
        created_at,
        external_delivered_at,
    ) in post_rows
    {
        let Some(sub) = subs.get(&sub_id) else {
            continue;
        };
        let discovered_ts = in_window(Some(&created_at), &window);
        let ext_ts = in_window(external_delivered_at.as_deref(), &window);
        let Some(latest_ts) = discovered_ts.max(ext_ts) else {
            continue;
        };
        let external_links = parse_external_links_list(ext_links_raw.as_deref());
        posts_map.insert(
            id,
            PostAcc {
                id,
                subscription_id: sub.subscription_id,
                artist_id: sub.artist_id,
                artist_name: sub.artist_name.clone(),
                service: sub.service.clone(),
                post_id,
                title,
                published_at,
                assessment_state,
                discovered_in_window: discovered_ts.is_some(),
                external_delivered_in_window: ext_ts.is_some(),
                external_links,
                files_downloaded: 0,
                files_downloaded_bytes: 0,
                files_failed: 0,
                sample_items: Vec::new(),
                seen_item_ids: HashSet::new(),
                failed_files: Vec::new(),
                latest_activity: latest_ts,
            },
        );
    }

    // 2) Files downloaded (status='done' AND delivery_source='download') or failed in window.
    let file_rows = query_vec(
        conn,
        "SELECT f.id, f.post_id, f.file_name, f.file_type, COALESCE(f.expected_length, 0),
                f.status, COALESCE(f.delivery_source, ''), COALESCE(f.target_path, ''),
                COALESCE(f.error_class, ''), COALESCE(f.error_message, ''),
                f.verified_at, f.updated_at, f.evidence_item_id,
                p.subscription_id, p.post_id, COALESCE(p.title, ''),
                COALESCE(p.published_at, ''), COALESCE(p.assessment_state, 'unassessed'),
                p.external_links
         FROM kemono_files f
         JOIN kemono_posts p ON p.id = f.post_id
         WHERE (f.status = 'done' AND f.delivery_source = 'download'
                AND (f.updated_at >= ?1 OR (f.verified_at IS NOT NULL AND f.verified_at >= ?1)))
            OR (f.status = 'failed' AND f.updated_at >= ?1)",
        params![window.sql_prefix],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, Option<String>>(10)?,
                r.get::<_, String>(11)?,
                r.get::<_, Option<i64>>(12)?,
                r.get::<_, i64>(13)?,
                r.get::<_, String>(14)?,
                r.get::<_, String>(15)?,
                r.get::<_, String>(16)?,
                r.get::<_, String>(17)?,
                r.get::<_, Option<String>>(18)?,
            ))
        },
    )?;

    let mut files_downloaded_total = 0usize;
    let mut files_downloaded_bytes_total = 0i64;
    let mut files_failed_total = 0usize;
    let mut files_by_type: BTreeMap<String, usize> = BTreeMap::new();
    let mut failures_all: Vec<(DateTime<Utc>, Value)> = Vec::new();
    let has_items_table = include_items && table_exists_bool(conn, "items");

    for (
        file_id,
        post_db_id,
        file_name,
        file_type,
        expected_length,
        status,
        delivery_source,
        target_path,
        error_class,
        error_message,
        verified_at,
        updated_at,
        evidence_item_id,
        sub_id,
        remote_post_id,
        post_title,
        published_at,
        assessment_state,
        ext_links_raw,
    ) in file_rows
    {
        let Some(sub) = subs.get(&sub_id) else {
            continue;
        };
        let is_downloaded = status == "done" && delivery_source == "download";
        let is_failed = status == "failed";
        let activity_ts = if is_downloaded {
            let preferred = verified_at
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(updated_at.as_str());
            in_window(Some(preferred), &window)
        } else if is_failed {
            in_window(Some(&updated_at), &window)
        } else {
            None
        };
        let Some(activity_ts) = activity_ts else {
            continue;
        };

        let entry = posts_map.entry(post_db_id).or_insert_with(|| PostAcc {
            id: post_db_id,
            subscription_id: sub.subscription_id,
            artist_id: sub.artist_id,
            artist_name: sub.artist_name.clone(),
            service: sub.service.clone(),
            post_id: remote_post_id,
            title: post_title.clone(),
            published_at,
            assessment_state,
            discovered_in_window: false,
            external_delivered_in_window: false,
            external_links: parse_external_links_list(ext_links_raw.as_deref()),
            files_downloaded: 0,
            files_downloaded_bytes: 0,
            files_failed: 0,
            sample_items: Vec::new(),
            seen_item_ids: HashSet::new(),
            failed_files: Vec::new(),
            latest_activity: activity_ts,
        });
        if activity_ts > entry.latest_activity {
            entry.latest_activity = activity_ts;
        }

        if is_downloaded {
            let bytes = expected_length.max(0);
            entry.files_downloaded += 1;
            entry.files_downloaded_bytes = entry.files_downloaded_bytes.saturating_add(bytes);
            files_downloaded_total += 1;
            files_downloaded_bytes_total = files_downloaded_bytes_total.saturating_add(bytes);
            let ftype = if file_type.trim().is_empty() {
                "other".to_string()
            } else {
                file_type.trim().to_ascii_lowercase()
            };
            *files_by_type.entry(ftype).or_insert(0) += 1;

            if has_items_table && entry.sample_items.len() < MAX_SAMPLE_ITEMS_PER_POST {
                if let Some(sample) = resolve_item_summary(
                    conn,
                    &sfw,
                    evidence_item_id,
                    &target_path,
                    &file_name,
                    &file_type,
                ) {
                    if entry.seen_item_ids.insert(sample.item_id) {
                        entry.sample_items.push(sample);
                    }
                }
            }
        } else if is_failed {
            entry.files_failed += 1;
            files_failed_total += 1;
            let fail = FailedFileSummary {
                file_id,
                file_name: file_name.clone(),
                error_class: error_class.clone(),
                error_message: error_message.clone(),
                updated_at: updated_at.clone(),
            };
            if entry.failed_files.len() < MAX_FAILURES_RETURNED {
                entry.failed_files.push(fail);
            }
            failures_all.push((
                activity_ts,
                json!({
                    "post_db_id": post_db_id,
                    "subscription_id": sub.subscription_id,
                    "artist_id": sub.artist_id,
                    "artist_name": sub.artist_name,
                    "post_title": post_title,
                    "file_id": file_id,
                    "file_name": file_name,
                    "error_class": error_class,
                    "error_message": error_message,
                    "updated_at": updated_at,
                }),
            ));
        }
    }

    // 3) Reconcile/sync rounds started in window.
    let mut sync_runs_all: Vec<(DateTime<Utc>, Value, bool)> = Vec::new();
    if table_exists_bool(conn, "pawchive_reconcile_runs") {
        let run_rows = query_vec(
            conn,
            "SELECT id, trigger, started_at, finished_at, status, summary
             FROM pawchive_reconcile_runs
             WHERE started_at >= ?1
             ORDER BY id DESC",
            params![window.sql_prefix],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )?;
        for (id, trigger, started_at, finished_at, status, summary) in run_rows {
            let Some(ts) = in_window(Some(&started_at), &window) else {
                continue;
            };
            let is_failed = status == "failed";
            sync_runs_all.push((
                ts,
                json!({
                    "id": id,
                    "trigger": trigger,
                    "started_at": started_at,
                    "finished_at": finished_at,
                    "status": status,
                    "summary": summary,
                }),
                is_failed,
            ));
        }
    }
    let sync_runs_total = sync_runs_all.len();
    let sync_runs_failed = sync_runs_all.iter().filter(|(_, _, f)| *f).count();
    let sync_runs: Vec<Value> = sync_runs_all
        .into_iter()
        .take(MAX_SYNC_RUNS_RETURNED)
        .map(|(_, v, _)| v)
        .collect();

    // 4) Roll up per-artist and overall post totals.
    let mut posts_vec: Vec<PostAcc> = posts_map.into_values().collect();
    posts_vec.sort_by(|a, b| {
        b.latest_activity
            .cmp(&a.latest_activity)
            .then_with(|| b.files_downloaded.cmp(&a.files_downloaded))
            .then_with(|| b.id.cmp(&a.id))
    });

    let mut artist_map: HashMap<i64, ArtistAcc> = HashMap::new();
    let mut posts_discovered_total = 0usize;
    let mut posts_with_downloads_total = 0usize;
    let mut posts_external_only_total = 0usize;
    let mut posts_with_failures_total = 0usize;

    for p in &posts_vec {
        let is_external = p.assessment_state == "external"
            || (!p.external_links.is_empty() && p.files_downloaded == 0);
        if p.discovered_in_window {
            posts_discovered_total += 1;
        }
        if p.files_downloaded > 0 {
            posts_with_downloads_total += 1;
        }
        if is_external {
            posts_external_only_total += 1;
        }
        if p.files_failed > 0 {
            posts_with_failures_total += 1;
        }

        let Some(sub) = subs.get(&p.subscription_id) else {
            continue;
        };
        let acc = artist_map
            .entry(p.subscription_id)
            .or_insert_with(|| ArtistAcc {
                subscription_id: sub.subscription_id,
                artist_id: sub.artist_id,
                artist_name: sub.artist_name.clone(),
                service: sub.service.clone(),
                user_id: sub.user_id.clone(),
                posts_discovered: 0,
                posts_with_downloads: 0,
                files_downloaded: 0,
                files_downloaded_bytes: 0,
                files_failed: 0,
                external_posts: 0,
                sample_preview_urls: Vec::new(),
            });
        if p.discovered_in_window {
            acc.posts_discovered += 1;
        }
        if p.files_downloaded > 0 {
            acc.posts_with_downloads += 1;
        }
        if is_external {
            acc.external_posts += 1;
        }
        acc.files_downloaded += p.files_downloaded;
        acc.files_downloaded_bytes = acc
            .files_downloaded_bytes
            .saturating_add(p.files_downloaded_bytes);
        acc.files_failed += p.files_failed;
        for sample in &p.sample_items {
            if acc.sample_preview_urls.len() >= MAX_SAMPLE_PREVIEWS_PER_ARTIST {
                break;
            }
            if !acc.sample_preview_urls.contains(&sample.preview_url) {
                acc.sample_preview_urls.push(sample.preview_url.clone());
            }
        }
    }

    let mut by_artist: Vec<ArtistAcc> = artist_map.into_values().collect();
    by_artist.sort_by(|a, b| {
        b.files_downloaded
            .cmp(&a.files_downloaded)
            .then_with(|| b.posts_discovered.cmp(&a.posts_discovered))
            .then_with(|| a.artist_name.cmp(&b.artist_name))
    });

    failures_all.sort_by_key(|a| std::cmp::Reverse(a.0));
    let failures_truncated = failures_all.len() > MAX_FAILURES_RETURNED;
    let failures: Vec<Value> = failures_all
        .into_iter()
        .take(MAX_FAILURES_RETURNED)
        .map(|(_, v)| v)
        .collect();

    let digest = build_markdown_digest(
        &window,
        &DigestTotals {
            artists_with_activity: by_artist.len(),
            posts_discovered: posts_discovered_total,
            files_downloaded: files_downloaded_total,
            files_downloaded_bytes: files_downloaded_bytes_total,
            files_failed: files_failed_total,
            posts_external_only: posts_external_only_total,
        },
        &by_artist,
    );

    let posts_truncated = posts_vec.len() > max_posts;
    let posts_json: Vec<Value> = posts_vec
        .into_iter()
        .take(max_posts)
        .map(|p| {
            json!({
                "id": p.id,
                "subscription_id": p.subscription_id,
                "artist_id": p.artist_id,
                "artist_name": p.artist_name,
                "service": p.service,
                "post_id": p.post_id,
                "title": p.title,
                "published_at": p.published_at,
                "discovered_in_window": p.discovered_in_window,
                "external_delivered_in_window": p.external_delivered_in_window,
                "assessment_state": p.assessment_state,
                "files_downloaded": p.files_downloaded,
                "files_downloaded_bytes": p.files_downloaded_bytes,
                "files_failed": p.files_failed,
                "has_external_links": !p.external_links.is_empty(),
                "external_links": p.external_links,
                "sample_items": p.sample_items,
                "failed_files": p.failed_files,
            })
        })
        .collect();

    let by_artist_json: Vec<Value> = by_artist
        .into_iter()
        .map(|a| {
            let enabled = subs.get(&a.subscription_id).is_some_and(|s| s.enabled);
            json!({
                "subscription_id": a.subscription_id,
                "artist_id": a.artist_id,
                "artist_name": a.artist_name,
                "service": a.service,
                "user_id": a.user_id,
                "enabled": enabled,
                "posts_discovered": a.posts_discovered,
                "posts_with_downloads": a.posts_with_downloads,
                "files_downloaded": a.files_downloaded,
                "files_downloaded_bytes": a.files_downloaded_bytes,
                "files_failed": a.files_failed,
                "external_posts": a.external_posts,
                "sample_preview_urls": a.sample_preview_urls,
            })
        })
        .collect();

    Ok(json!({
        "ok": true,
        "window": window_json,
        "totals": {
            "active_subscriptions": active_subscriptions,
            "artists_with_activity": by_artist_json.len(),
            "posts_discovered": posts_discovered_total,
            "posts_with_downloads": posts_with_downloads_total,
            "posts_external_only": posts_external_only_total,
            "posts_with_failures": posts_with_failures_total,
            "files_downloaded": files_downloaded_total,
            "files_downloaded_bytes": files_downloaded_bytes_total,
            "files_failed": files_failed_total,
            "files_by_type": files_by_type,
            "sync_runs": sync_runs_total,
            "sync_runs_failed": sync_runs_failed,
        },
        "by_artist": by_artist_json,
        "posts": posts_json,
        "posts_truncated": posts_truncated,
        "failures": failures,
        "failures_truncated": failures_truncated,
        "sync_runs": sync_runs,
        "markdown_digest": digest,
    }))
}

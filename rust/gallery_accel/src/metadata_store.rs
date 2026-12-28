//! SQLite persistence, `(mtime, size)` on-demand extraction cache, batch backfill,
//! and SQLite FTS5 full-text search for `item_metadata`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{params, types::Value as SqlValue, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::db::{aux_table_exists, DbPool};
use crate::item_dates::canonical_of_raw;
use crate::item_detail::effective_display_date;
use crate::media_roots::MediaRoots;
use crate::media_serve::{file_mtime_nanos_size, resolve_allowed_path};
use crate::metadata_extract::{
    extract_file_metadata, read_cached_workflow, trimmed_non_empty, ExtractedMetadata,
};
use crate::model_config::{in_immediate_tx, query_all, query_i64, query_opt, SqlWhere};

pub const DEFAULT_METADATA_SEARCH_LIMIT: i64 = 40;
pub const MAX_METADATA_SEARCH_LIMIT: i64 = 200;
pub const DEFAULT_METADATA_BACKFILL_LIMIT: usize = 100;
pub const MAX_METADATA_BACKFILL_LIMIT: usize = 500;
const MAX_FTS_QUERY_CHARS: usize = 512;
const MAX_FTS_QUERY_TERMS: usize = 16;

const UNEXTRACTED_IMAGES_FROM: &str = "FROM items i \
    LEFT JOIN item_metadata m ON m.item_id = i.id \
    WHERE i.missing = 0 AND i.media_type = 'image' \
      AND (m.item_id IS NULL OR m.file_mtime IS NULL OR m.file_mtime < CAST(i.file_mtime AS INTEGER))";

const SEARCH_HIT_COLUMNS: &str = "m.item_id, i.artist_id, a.name AS artist_name, i.file_path, \
    i.file_name, i.folder_name, i.media_type, i.width, i.height, i.date, i.detected_date, \
    i.manual_date, m.source_kind, m.prompt, m.negative_prompt, m.model_name, m.seed, m.sampler, \
    m.steps, m.cfg_scale, m.software, m.camera_make, m.camera_model, m.date_taken, m.source_url, \
    m.post_id, m.sidecar_title, m.sidecar_tags_json, m.workflow_cache_key, m.raw_summary_json";

/// Idempotently initialize `item_metadata`, indexes, `item_metadata_fts`, and sync triggers.
pub fn ensure_metadata_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS item_metadata (
            item_id INTEGER PRIMARY KEY,
            source_kind TEXT NOT NULL DEFAULT '', prompt TEXT NOT NULL DEFAULT '',
            negative_prompt TEXT NOT NULL DEFAULT '', model_name TEXT NOT NULL DEFAULT '',
            seed TEXT NOT NULL DEFAULT '', sampler TEXT NOT NULL DEFAULT '',
            steps INTEGER, cfg_scale REAL,
            software TEXT NOT NULL DEFAULT '', camera_make TEXT NOT NULL DEFAULT '',
            camera_model TEXT NOT NULL DEFAULT '', date_taken TEXT NOT NULL DEFAULT '',
            source_url TEXT NOT NULL DEFAULT '', post_id TEXT NOT NULL DEFAULT '',
            sidecar_title TEXT NOT NULL DEFAULT '', sidecar_tags_json TEXT NOT NULL DEFAULT '[]',
            workflow_cache_key TEXT, raw_summary_json TEXT NOT NULL DEFAULT '{}',
            file_mtime INTEGER, file_size INTEGER, extracted_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_item_metadata_source_kind
            ON item_metadata(source_kind) WHERE source_kind != '';
        CREATE INDEX IF NOT EXISTS idx_item_metadata_model_name
            ON item_metadata(model_name) WHERE model_name != '';
        CREATE VIRTUAL TABLE IF NOT EXISTS item_metadata_fts USING fts5(
            prompt, negative_prompt, model_name, software, source_url, sidecar_title, sidecar_tags_json,
            content='item_metadata', content_rowid='item_id', tokenize='unicode61'
        );
        CREATE TRIGGER IF NOT EXISTS trg_item_metadata_fts_ai AFTER INSERT ON item_metadata BEGIN
            INSERT INTO item_metadata_fts(rowid, prompt, negative_prompt, model_name, software, source_url, sidecar_title, sidecar_tags_json)
            VALUES (new.item_id, new.prompt, new.negative_prompt, new.model_name, new.software, new.source_url, new.sidecar_title, new.sidecar_tags_json);
        END;
        CREATE TRIGGER IF NOT EXISTS trg_item_metadata_fts_ad AFTER DELETE ON item_metadata BEGIN
            INSERT INTO item_metadata_fts(item_metadata_fts, rowid, prompt, negative_prompt, model_name, software, source_url, sidecar_title, sidecar_tags_json)
            VALUES ('delete', old.item_id, old.prompt, old.negative_prompt, old.model_name, old.software, old.source_url, old.sidecar_title, old.sidecar_tags_json);
        END;
        CREATE TRIGGER IF NOT EXISTS trg_item_metadata_fts_au AFTER UPDATE ON item_metadata BEGIN
            INSERT INTO item_metadata_fts(item_metadata_fts, rowid, prompt, negative_prompt, model_name, software, source_url, sidecar_title, sidecar_tags_json)
            VALUES ('delete', old.item_id, old.prompt, old.negative_prompt, old.model_name, old.software, old.source_url, old.sidecar_title, old.sidecar_tags_json);
            INSERT INTO item_metadata_fts(rowid, prompt, negative_prompt, model_name, software, source_url, sidecar_title, sidecar_tags_json)
            VALUES (new.item_id, new.prompt, new.negative_prompt, new.model_name, new.software, new.source_url, new.sidecar_title, new.sidecar_tags_json);
        END;
        "#,
    )
    .context("ensure item_metadata and item_metadata_fts schema")
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MetadataExtensions {
    pub auto_tags: Option<Value>,
    pub rating: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ItemMetadataView {
    pub item_id: i64,
    pub cache_hit: bool,
    pub source_kind: String,
    pub prompt: String,
    pub negative_prompt: String,
    pub model_name: String,
    pub model_hash: String,
    pub seed: String,
    pub sampler: String,
    pub steps: Option<i64>,
    pub cfg_scale: Option<f64>,
    pub size: String,
    pub software: String,
    pub camera_make: String,
    pub camera_model: String,
    pub date_taken: String,
    pub suggested_date: Option<String>,
    pub source_url: String,
    pub post_id: String,
    pub sidecar_site: String,
    pub sidecar_title: String,
    pub sidecar_author: String,
    pub sidecar_tags: Vec<String>,
    pub workflow_available: bool,
    pub workflow_cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow: Option<Value>,
    pub raw_summary: Value,
    pub file_mtime: Option<i64>,
    pub file_size: Option<i64>,
    pub extracted_at: String,
    pub extensions: MetadataExtensions,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ExtractItemOptions {
    pub force_refresh: bool,
    pub include_workflow: bool,
    pub backfill_empty_detected_date: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataSearchHit {
    pub item_id: i64,
    pub artist_id: i64,
    pub artist_name: String,
    pub file_path: String,
    pub file_name: String,
    pub folder_name: String,
    pub media_type: String,
    pub width: i64,
    pub height: i64,
    pub display_date: String,
    pub source_kind: String,
    pub prompt: String,
    pub negative_prompt: String,
    pub model_name: String,
    pub seed: String,
    pub sampler: String,
    pub steps: Option<i64>,
    pub cfg_scale: Option<f64>,
    pub software: String,
    pub camera_make: String,
    pub camera_model: String,
    pub date_taken: String,
    pub source_url: String,
    pub post_id: String,
    pub sidecar_title: String,
    pub sidecar_tags: Vec<String>,
    pub workflow_available: bool,
    pub rank: f64,
    pub prompt_snippet: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataSearchResult {
    pub query: String,
    pub fts_query: Option<String>,
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
    pub items: Vec<MetadataSearchHit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataStatus {
    pub ready: bool,
    pub total_images: i64,
    pub extracted: i64,
    pub remaining: i64,
    pub with_prompt: i64,
    pub with_sidecar: i64,
    pub with_workflow_cache: i64,
    pub by_source_kind: BTreeMap<String, i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataBackfillResult {
    pub ok: bool,
    pub processed: usize,
    pub updated: usize,
    pub skipped: usize,
    pub failed: usize,
    pub remaining: i64,
    pub complete: bool,
}

struct ItemLookupRow {
    id: i64,
    file_path: String,
    file_size: i64,
    file_mtime: f64,
    detected_date: String,
    manual_date: Option<String>,
    date: String,
}

impl ItemLookupRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            file_path: row.get(1)?,
            file_size: row.get(2)?,
            file_mtime: row.get(3)?,
            detected_date: row.get(4)?,
            manual_date: row.get(5)?,
            date: row.get(6)?,
        })
    }
}

struct StoredRecord {
    meta: ExtractedMetadata,
    file_mtime: Option<i64>,
    file_size: Option<i64>,
    extracted_at: String,
}

pub fn extract_and_store_item_metadata(
    conn: &Connection,
    roots: &MediaRoots,
    cache_dir: Option<&Path>,
    item_id: i64,
    force_refresh: bool,
) -> Result<Option<ItemMetadataView>> {
    extract_and_store_item_metadata_with_options(
        conn,
        roots,
        cache_dir,
        item_id,
        ExtractItemOptions {
            force_refresh,
            ..Default::default()
        },
    )
}

pub fn extract_and_store_item_metadata_with_options(
    conn: &Connection,
    roots: &MediaRoots,
    cache_dir: Option<&Path>,
    item_id: i64,
    options: ExtractItemOptions,
) -> Result<Option<ItemMetadataView>> {
    ensure_metadata_tables(conn)?;
    load_or_extract_item_metadata(conn, roots, cache_dir, item_id, options, true, true)
}

pub fn read_item_metadata_readonly(
    conn: &Connection,
    roots: &MediaRoots,
    cache_dir: Option<&Path>,
    item_id: i64,
    allow_media_io: bool,
    options: ExtractItemOptions,
) -> Result<Option<ItemMetadataView>> {
    load_or_extract_item_metadata(
        conn,
        roots,
        cache_dir,
        item_id,
        options,
        false,
        allow_media_io,
    )
}

fn load_or_extract_item_metadata(
    conn: &Connection,
    roots: &MediaRoots,
    cache_dir: Option<&Path>,
    item_id: i64,
    options: ExtractItemOptions,
    write_db: bool,
    allow_media_io: bool,
) -> Result<Option<ItemMetadataView>> {
    let Some(item) = lookup_item_row(conn, item_id)? else {
        return Ok(None);
    };
    let resolved = allow_media_io
        .then(|| resolve_allowed_path(&item.file_path, roots).ok())
        .flatten();
    let (fs_mtime, fs_size) = current_file_stat(resolved.as_deref(), &item);

    let can_use_cache = (write_db || aux_table_exists(conn, "item_metadata")?)
        && (!options.force_refresh || !allow_media_io);
    let cached = if can_use_cache {
        load_stored_record(conn, item_id)?.filter(|s| {
            !allow_media_io || (s.file_mtime == Some(fs_mtime) && s.file_size == Some(fs_size))
        })
    } else {
        None
    };

    let (rec, cache_hit) = if let Some(stored) = cached {
        (stored, true)
    } else {
        let write_cache = write_db.then_some(cache_dir).flatten();
        let extracted = match resolved.as_deref().filter(|_| allow_media_io) {
            Some(full_path) => extract_file_metadata(full_path, roots, write_cache)?,
            None => ExtractedMetadata::default(),
        };
        let extracted_at = Utc::now().to_rfc3339();
        if write_db {
            upsert_metadata_row(conn, item_id, &extracted, fs_mtime, fs_size, &extracted_at)?;
            if options.backfill_empty_detected_date {
                if let Some(ref candidate) = extracted.candidate_date {
                    let _ = apply_suggested_date_if_empty(conn, &item, candidate);
                }
            }
        }
        (
            StoredRecord {
                meta: extracted,
                file_mtime: Some(fs_mtime),
                file_size: Some(fs_size),
                extracted_at,
            },
            false,
        )
    };
    Ok(Some(build_item_view(
        rec,
        &item,
        cache_hit,
        options.include_workflow,
        cache_dir,
    )))
}

pub fn apply_suggested_date_to_item(
    conn: &Connection,
    item_id: i64,
    candidate_date: &str,
) -> Result<bool> {
    let Some(item) = lookup_item_row(conn, item_id)? else {
        return Ok(false);
    };
    apply_suggested_date_if_empty(conn, &item, candidate_date)
}

fn apply_suggested_date_if_empty(
    conn: &Connection,
    item: &ItemLookupRow,
    candidate_date: &str,
) -> Result<bool> {
    if !item.detected_date.trim().is_empty() {
        return Ok(false);
    }
    let canonical = canonical_of_raw(candidate_date);
    if canonical.is_empty() {
        return Ok(false);
    }
    let update_legacy = item
        .manual_date
        .as_deref()
        .and_then(trimmed_non_empty)
        .is_none()
        && (item.date.trim().is_empty() || item.date.starts_with("0000"));
    let sql = if update_legacy {
        "UPDATE items SET detected_date = ?1, date = ?1 WHERE id = ?2 AND COALESCE(detected_date, '') = ''"
    } else {
        "UPDATE items SET detected_date = ?1 WHERE id = ?2 AND COALESCE(detected_date, '') = ''"
    };
    Ok(conn.execute(sql, params![canonical, item.id])? > 0)
}

pub fn backfill_metadata_batch(
    pool: &Arc<DbPool>,
    roots: &MediaRoots,
    cache_dir: Option<&Path>,
    limit: usize,
) -> Result<MetadataBackfillResult> {
    let clamped = limit.clamp(1, MAX_METADATA_BACKFILL_LIMIT) as i64;
    let candidates = {
        let conn = pool.get()?;
        ensure_metadata_tables(&conn)?;
        let sql = format!(
            "SELECT i.id, i.file_path, i.file_size, i.file_mtime, i.detected_date, i.manual_date, i.date \
             {UNEXTRACTED_IMAGES_FROM} ORDER BY i.id ASC LIMIT ?1"
        );
        query_all(&conn, &sql, [clamped], ItemLookupRow::from_row)?
    };

    let processed = candidates.len();
    let mut ready_rows = Vec::with_capacity(processed);
    let (mut failed, mut skipped) = (0usize, 0usize);
    for item in candidates {
        let Ok(full_path) = resolve_allowed_path(&item.file_path, roots) else {
            skipped += 1;
            continue;
        };
        let (fs_mtime, fs_size) = current_file_stat(Some(&full_path), &item);
        match extract_file_metadata(&full_path, roots, cache_dir) {
            Ok(extracted) => ready_rows.push((item.id, extracted, fs_mtime, fs_size)),
            Err(_) => failed += 1,
        }
    }

    let extracted_at = Utc::now().to_rfc3339();
    let updated = ready_rows.len();
    let remaining: i64 = {
        let conn = pool.get()?;
        if !ready_rows.is_empty() {
            in_immediate_tx(&conn, |tx| {
                for (item_id, extracted, mtime, size) in &ready_rows {
                    upsert_metadata_row(tx, *item_id, extracted, *mtime, *size, &extracted_at)?;
                }
                Ok(())
            })?;
        }
        query_i64(
            &conn,
            &format!("SELECT COUNT(*) {UNEXTRACTED_IMAGES_FROM}"),
            [],
        )?
    };

    Ok(MetadataBackfillResult {
        ok: true,
        processed,
        updated,
        skipped,
        failed,
        remaining,
        complete: remaining == 0 || (processed == 0 && failed == 0),
    })
}

pub fn metadata_status(conn: &Connection) -> Result<MetadataStatus> {
    let total_images = query_i64(
        conn,
        "SELECT COUNT(*) FROM items WHERE missing = 0 AND media_type = 'image'",
        [],
    )?;
    let (ready, extracted, with_prompt, with_sidecar, with_workflow_cache, by_source_kind) =
        if aux_table_exists(conn, "item_metadata")? {
            let (e, p, s, w): (i64, i64, i64, i64) = conn.query_row(
                "SELECT \
                    COALESCE(SUM(CASE WHEN i.media_type = 'image' THEN 1 ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN m.prompt != '' THEN 1 ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN m.source_url != '' OR m.post_id != '' OR m.sidecar_title != '' THEN 1 ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN m.workflow_cache_key IS NOT NULL AND m.workflow_cache_key != '' THEN 1 ELSE 0 END), 0) \
                 FROM item_metadata m JOIN items i ON i.id = m.item_id WHERE i.missing = 0",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            let by_kind: BTreeMap<String, i64> = query_all(
                conn,
                "SELECT CASE WHEN m.source_kind = '' THEN 'none' ELSE m.source_kind END AS kind, COUNT(*) \
                 FROM item_metadata m JOIN items i ON i.id = m.item_id WHERE i.missing = 0 GROUP BY kind ORDER BY kind ASC",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
            .into_iter()
            .collect();
            (
                aux_table_exists(conn, "item_metadata_fts")?,
                e,
                p,
                s,
                w,
                by_kind,
            )
        } else {
            (false, 0, 0, 0, 0, BTreeMap::new())
        };

    Ok(MetadataStatus {
        ready,
        total_images,
        extracted,
        remaining: (total_images - extracted).max(0),
        with_prompt,
        with_sidecar,
        with_workflow_cache,
        by_source_kind,
    })
}

/// Safely convert arbitrary user input into a valid SQLite FTS5 `MATCH` expression.
pub fn build_safe_fts5_query(raw: &str) -> Option<String> {
    let bounded: String = trimmed_non_empty(raw)?
        .chars()
        .take(MAX_FTS_QUERY_CHARS)
        .collect();
    let (mut rest, mut terms) = (bounded.as_str(), Vec::new());
    while terms.len() < MAX_FTS_QUERY_TERMS {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let (seg, is_phrase) = if let Some(after) = rest.strip_prefix('"') {
            let Some((phrase, tail)) = after.split_once('"') else {
                rest = after;
                continue;
            };
            rest = tail;
            (phrase, true)
        } else {
            let end = rest
                .find(|c: char| c.is_whitespace() || c == '"')
                .unwrap_or(rest.len());
            let word = &rest[..end];
            rest = &rest[end..];
            (word, false)
        };
        let cleaned = seg.trim_matches(|ch: char| !ch.is_alphanumeric());
        if !cleaned.chars().any(char::is_alphanumeric) {
            continue;
        }
        let esc = cleaned.replace('"', "\"\"");
        let prefix = !is_phrase
            && cleaned.chars().all(char::is_alphanumeric)
            && cleaned.chars().count() >= 2;
        terms.push(if prefix {
            format!("\"{esc}\"*")
        } else {
            format!("\"{esc}\"")
        });
    }
    (!terms.is_empty()).then(|| terms.join(" "))
}

pub fn search_metadata_fts(
    conn: &Connection,
    query: &str,
    artist_id: Option<i64>,
    source_kind: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<MetadataSearchResult> {
    search_metadata_fts_with_sfw_params(conn, query, artist_id, source_kind, limit, offset, None)
}

pub fn search_metadata_fts_with_sfw(
    conn: &Connection,
    query: &str,
    artist_id: Option<i64>,
    source_kind: Option<&str>,
    limit: i64,
    offset: i64,
    sfw_sql_clause: Option<&str>,
) -> Result<MetadataSearchResult> {
    search_metadata_fts_with_sfw_params(
        conn,
        query,
        artist_id,
        source_kind,
        limit,
        offset,
        sfw_sql_clause.map(|c| (c, &[][..])),
    )
}

pub fn search_metadata_fts_with_sfw_params(
    conn: &Connection,
    query: &str,
    artist_id: Option<i64>,
    source_kind: Option<&str>,
    limit: i64,
    offset: i64,
    sfw_filter: Option<(&str, &[SqlValue])>,
) -> Result<MetadataSearchResult> {
    let norm_limit = if limit > 0 {
        limit.min(MAX_METADATA_SEARCH_LIMIT)
    } else {
        DEFAULT_METADATA_SEARCH_LIMIT
    };
    let norm_offset = offset.max(0);
    let source_filter = source_kind.and_then(trimmed_non_empty);
    let sfw_filter = sfw_filter.and_then(|(c, p)| {
        let t = c.trim();
        (!t.is_empty() && t != "1 = 1").then_some((t, p))
    });
    let make_res = |fts_query, total, items| MetadataSearchResult {
        query: query.to_string(),
        fts_query,
        total,
        limit: norm_limit,
        offset: norm_offset,
        items,
    };

    let trimmed_query = query.trim();
    let fts_query = build_safe_fts5_query(trimmed_query);
    if !aux_table_exists(conn, "item_metadata")? || !aux_table_exists(conn, "item_metadata_fts")? {
        return Ok(make_res(fts_query, 0, Vec::new()));
    }
    if (!trimmed_query.is_empty() && fts_query.is_none())
        || (fts_query.is_none() && artist_id.is_none() && source_filter.is_none())
    {
        return Ok(make_res(None, 0, Vec::new()));
    }

    let mut w = SqlWhere::default();
    let (from_join, rank_expr, order_sql) = if let Some(ref match_expr) = fts_query {
        w.push_bind("item_metadata_fts MATCH ?", match_expr.clone());
        (
            "FROM item_metadata_fts JOIN item_metadata m ON m.item_id = item_metadata_fts.rowid JOIN items i ON i.id = m.item_id",
            "bm25(item_metadata_fts, 4.0, 1.0, 3.0, 1.5, 2.0, 2.5, 2.0) AS rank, snippet(item_metadata_fts, 0, '', '', '...', 24) AS prompt_snippet",
            "ORDER BY rank ASC, m.item_id DESC",
        )
    } else {
        (
            "FROM item_metadata m JOIN items i ON i.id = m.item_id",
            "0.0 AS rank, substr(m.prompt, 1, 160) AS prompt_snippet",
            "ORDER BY m.item_id DESC",
        )
    };
    w.push("i.missing = 0");
    w.push_opt("i.artist_id = ?", artist_id.filter(|&id| id > 0));
    w.push_opt("m.source_kind = ?", source_filter.map(str::to_string));
    if let Some((clause, sfw_params)) = sfw_filter {
        w.push(format!("({clause})"));
        w.bind.extend(sfw_params.iter().cloned());
    }
    let where_sql = w.clause();
    let total = query_i64(
        conn,
        &format!("SELECT COUNT(*) {from_join} {where_sql}"),
        w.params(),
    )?;
    w.bind.extend([
        SqlValue::Integer(norm_limit),
        SqlValue::Integer(norm_offset),
    ]);
    let items = query_all(
        conn,
        &format!(
            "SELECT {SEARCH_HIT_COLUMNS}, {rank_expr} {from_join} JOIN artists a ON a.id = i.artist_id \
             {where_sql} {order_sql} LIMIT ? OFFSET ?"
        ),
        w.params(),
        map_search_hit_row,
    )?;

    Ok(make_res(fts_query, total, items))
}

fn map_search_hit_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MetadataSearchHit> {
    let display_date = effective_display_date(
        &row.get::<_, String>(10)?,
        row.get::<_, Option<String>>(11)?.as_deref(),
        &row.get::<_, String>(9)?,
    );
    let sidecar_tags = serde_json::from_str(&row.get::<_, String>(27)?).unwrap_or_default();
    let wf_key: Option<String> = row.get(28)?;
    let raw_summary: Value =
        serde_json::from_str(&row.get::<_, String>(29)?).unwrap_or_else(|_| json!({}));
    let workflow_available = wf_key.as_deref().is_some_and(|k| !k.is_empty())
        || summary_opt_str(&raw_summary, "inline_workflow").is_some();

    Ok(MetadataSearchHit {
        item_id: row.get(0)?,
        artist_id: row.get(1)?,
        artist_name: row.get(2)?,
        file_path: row.get(3)?,
        file_name: row.get(4)?,
        folder_name: row.get(5)?,
        media_type: row.get(6)?,
        width: row.get::<_, i64>(7).unwrap_or(0),
        height: row.get::<_, i64>(8).unwrap_or(0),
        display_date,
        source_kind: row.get(12)?,
        prompt: row.get(13)?,
        negative_prompt: row.get(14)?,
        model_name: row.get(15)?,
        seed: row.get(16)?,
        sampler: row.get(17)?,
        steps: row.get(18)?,
        cfg_scale: row.get(19)?,
        software: row.get(20)?,
        camera_make: row.get(21)?,
        camera_model: row.get(22)?,
        date_taken: row.get(23)?,
        source_url: row.get(24)?,
        post_id: row.get(25)?,
        sidecar_title: row.get(26)?,
        sidecar_tags,
        workflow_available,
        rank: row.get(30)?,
        prompt_snippet: row.get::<_, Option<String>>(31)?.unwrap_or_default(),
    })
}

fn lookup_item_row(conn: &Connection, item_id: i64) -> Result<Option<ItemLookupRow>> {
    Ok(query_opt(
        conn,
        "SELECT id, file_path, file_size, file_mtime, detected_date, manual_date, date FROM items WHERE id = ?1",
        [item_id],
        ItemLookupRow::from_row,
    )?)
}

fn current_file_stat(resolved: Option<&Path>, item: &ItemLookupRow) -> (i64, i64) {
    resolved
        .and_then(file_mtime_nanos_size)
        .map_or((item.file_mtime as i64, item.file_size), |(ns, size)| {
            ((ns / 1_000_000_000) as i64, size as i64)
        })
}

fn load_stored_record(conn: &Connection, item_id: i64) -> Result<Option<StoredRecord>> {
    Ok(query_opt(
        conn,
        "SELECT source_kind, prompt, negative_prompt, model_name, seed, sampler, steps, cfg_scale, \
         software, camera_make, camera_model, date_taken, source_url, post_id, sidecar_title, \
         sidecar_tags_json, workflow_cache_key, raw_summary_json, file_mtime, file_size, extracted_at \
         FROM item_metadata WHERE item_id = ?1",
        [item_id],
        |row| {
            let raw_summary: Value =
                serde_json::from_str(&row.get::<_, String>(17)?).unwrap_or_else(|_| json!({}));
            let s = |k| summary_opt_str(&raw_summary, k);
            let meta = ExtractedMetadata {
                source_kind: row.get(0)?,
                prompt: row.get(1)?,
                negative_prompt: row.get(2)?,
                model_name: row.get(3)?,
                model_hash: s("model_hash").unwrap_or_default(),
                seed: row.get(4)?,
                sampler: row.get(5)?,
                steps: row.get(6)?,
                cfg_scale: row.get(7)?,
                size: s("size").unwrap_or_default(),
                software: row.get(8)?,
                camera_make: row.get(9)?,
                camera_model: row.get(10)?,
                date_taken: row.get(11)?,
                candidate_date: s("candidate_date"),
                source_url: row.get(12)?,
                post_id: row.get(13)?,
                sidecar_site: s("sidecar_site").unwrap_or_default(),
                sidecar_title: row.get(14)?,
                sidecar_author: s("sidecar_author").unwrap_or_default(),
                sidecar_tags: serde_json::from_str(&row.get::<_, String>(15)?).unwrap_or_default(),
                workflow_cache_key: row.get(16)?,
                inline_workflow_json: None,
                raw_summary,
            };
            Ok(StoredRecord {
                meta,
                file_mtime: row.get(18)?,
                file_size: row.get(19)?,
                extracted_at: row.get(20)?,
            })
        },
    )?)
}

/// Upsert using `ON CONFLICT(item_id) DO UPDATE` so the external-content FTS5 trigger stays in sync.
fn upsert_metadata_row(
    conn: &Connection,
    item_id: i64,
    meta: &ExtractedMetadata,
    file_mtime: i64,
    file_size: i64,
    extracted_at: &str,
) -> Result<()> {
    let sidecar_tags_json = serde_json::to_string(&meta.sidecar_tags)?;
    let raw_summary_json = serde_json::to_string(&meta.raw_summary)?;
    conn.execute(
        "INSERT INTO item_metadata (item_id, source_kind, prompt, negative_prompt, model_name, \
            seed, sampler, steps, cfg_scale, software, camera_make, camera_model, date_taken, \
            source_url, post_id, sidecar_title, sidecar_tags_json, workflow_cache_key, \
            raw_summary_json, file_mtime, file_size, extracted_at) \
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22) \
         ON CONFLICT(item_id) DO UPDATE SET \
            source_kind=excluded.source_kind, prompt=excluded.prompt, \
            negative_prompt=excluded.negative_prompt, model_name=excluded.model_name, \
            seed=excluded.seed, sampler=excluded.sampler, steps=excluded.steps, \
            cfg_scale=excluded.cfg_scale, software=excluded.software, \
            camera_make=excluded.camera_make, camera_model=excluded.camera_model, \
            date_taken=excluded.date_taken, source_url=excluded.source_url, \
            post_id=excluded.post_id, sidecar_title=excluded.sidecar_title, \
            sidecar_tags_json=excluded.sidecar_tags_json, \
            workflow_cache_key=excluded.workflow_cache_key, \
            raw_summary_json=excluded.raw_summary_json, \
            file_mtime=excluded.file_mtime, file_size=excluded.file_size, \
            extracted_at=excluded.extracted_at",
        params![
            item_id,
            meta.source_kind,
            meta.prompt,
            meta.negative_prompt,
            meta.model_name,
            meta.seed,
            meta.sampler,
            meta.steps,
            meta.cfg_scale,
            meta.software,
            meta.camera_make,
            meta.camera_model,
            meta.date_taken,
            meta.source_url,
            meta.post_id,
            meta.sidecar_title,
            sidecar_tags_json,
            meta.workflow_cache_key,
            raw_summary_json,
            file_mtime,
            file_size,
            extracted_at,
        ],
    )?;
    Ok(())
}

fn build_item_view(
    rec: StoredRecord,
    item: &ItemLookupRow,
    cache_hit: bool,
    include_workflow: bool,
    cache_dir: Option<&Path>,
) -> ItemMetadataView {
    let StoredRecord {
        mut meta,
        file_mtime,
        file_size,
        extracted_at,
    } = rec;
    let summary_inline = meta
        .raw_summary
        .as_object_mut()
        .and_then(|o| o.remove("inline_workflow"))
        .and_then(|v| v.as_str().map(str::to_string));
    let inline_wf = meta.inline_workflow_json.take().or(summary_inline);
    let workflow_available = meta
        .workflow_cache_key
        .as_deref()
        .is_some_and(|k| !k.is_empty())
        || inline_wf.as_deref().is_some_and(|s| !s.is_empty());
    let workflow = include_workflow
        .then(|| {
            meta.workflow_cache_key
                .as_deref()
                .zip(cache_dir)
                .and_then(|(k, d)| read_cached_workflow(d, k).ok().flatten())
                .or(inline_wf)
                .map(|t| serde_json::from_str::<Value>(&t).unwrap_or(Value::String(t)))
        })
        .flatten();
    let suggested_date = item
        .detected_date
        .trim()
        .is_empty()
        .then_some(meta.candidate_date)
        .flatten();

    ItemMetadataView {
        item_id: item.id,
        cache_hit,
        source_kind: meta.source_kind,
        prompt: meta.prompt,
        negative_prompt: meta.negative_prompt,
        model_name: meta.model_name,
        model_hash: meta.model_hash,
        seed: meta.seed,
        sampler: meta.sampler,
        steps: meta.steps,
        cfg_scale: meta.cfg_scale,
        size: meta.size,
        software: meta.software,
        camera_make: meta.camera_make,
        camera_model: meta.camera_model,
        date_taken: meta.date_taken,
        suggested_date,
        source_url: meta.source_url,
        post_id: meta.post_id,
        sidecar_site: meta.sidecar_site,
        sidecar_title: meta.sidecar_title,
        sidecar_author: meta.sidecar_author,
        sidecar_tags: meta.sidecar_tags,
        workflow_available,
        workflow_cache_key: meta.workflow_cache_key,
        workflow,
        raw_summary: meta.raw_summary,
        file_mtime,
        file_size,
        extracted_at,
        extensions: MetadataExtensions::default(),
    }
}

fn summary_opt_str(summary: &Value, key: &str) -> Option<String> {
    summary
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

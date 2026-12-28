use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use rusqlite::{params_from_iter, types::Value as SqlValue, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::db::{escape_like, sql_placeholders};
use crate::folder_tree::normalize_folder;
use crate::item_detail::{ItemDetailRow, ItemDetailTagRow};
use crate::media_roots::split_csv;
use crate::tags::compare_tag_order;
use crate::DEFAULT_LIMIT;

#[derive(Clone, Debug, Default)]
pub struct ItemsPageQuery<'a> {
    pub artist_id: Option<i64>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub sort: Option<&'a str>,
    pub media_type: Option<&'a str>,
    pub folder: Option<&'a str>,
    pub date_from: Option<&'a str>,
    pub date_to: Option<&'a str>,
    pub image_only: Option<bool>,
    pub untagged: Option<bool>,
    pub tag_id: Option<i64>,
    pub duplicates_only: Option<bool>,
    pub tag_names: Option<&'a str>,
    pub search: Option<&'a str>,
    pub search_tags_only: bool,
    pub favorite_only: Option<bool>,
    pub inbox: Option<bool>,
    pub undated: Option<bool>,
    pub cursor: Option<&'a str>,
    pub cursor_mode: bool,
    pub advanced: Option<&'a crate::tag_taxonomy::AdvancedItemFilters>,
    pub random_seed: Option<u64>,
}

struct CachedItemCount {
    total: i64,
    cached_at: Instant,
    epoch: u64,
}

struct ItemCountCache {
    entries: Mutex<HashMap<[u8; 32], CachedItemCount>>,
}

impl ItemCountCache {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::with_capacity(64)),
        }
    }

    fn get_or_query(
        &self,
        count_where_sql: &str,
        count_params: &[SqlValue],
        query_fn: impl FnOnce() -> Result<i64>,
    ) -> Result<i64> {
        let epoch = crate::db::db_write_generation();
        let key = count_query_cache_key(count_where_sql, count_params);
        if let Ok(guard) = self.entries.lock() {
            if let Some(entry) = guard.get(&key) {
                if entry.epoch == epoch && entry.cached_at.elapsed() < ITEM_COUNT_CACHE_TTL {
                    return Ok(entry.total);
                }
            }
        }
        let total = query_fn()?;
        if let Ok(mut guard) = self.entries.lock() {
            if crate::db::db_write_generation() == epoch {
                if guard.len() >= MAX_ITEM_COUNT_CACHE {
                    guard.clear();
                }
                guard.insert(
                    key,
                    CachedItemCount {
                        total,
                        cached_at: Instant::now(),
                        epoch,
                    },
                );
            }
        }
        Ok(total)
    }
}

static ITEM_COUNT_CACHE: OnceLock<ItemCountCache> = OnceLock::new();
const ITEM_COUNT_CACHE_TTL: Duration = Duration::from_secs(30);
const MAX_ITEM_COUNT_CACHE: usize = 512;

fn count_query_cache_key(where_sql: &str, params: &[SqlValue]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&(where_sql.len() as u64).to_le_bytes());
    hasher.update(where_sql.as_bytes());
    hasher.update(&(params.len() as u64).to_le_bytes());
    for param in params {
        match param {
            SqlValue::Null => {
                hasher.update(&[0]);
            }
            SqlValue::Integer(v) => {
                hasher.update(&[1]);
                hasher.update(&v.to_le_bytes());
            }
            SqlValue::Real(v) => {
                hasher.update(&[2]);
                hasher.update(&v.to_bits().to_le_bytes());
            }
            SqlValue::Text(s) => {
                hasher.update(&[3]);
                hasher.update(&(s.len() as u64).to_le_bytes());
                hasher.update(s.as_bytes());
            }
            SqlValue::Blob(b) => {
                hasher.update(&[4]);
                hasher.update(&(b.len() as u64).to_le_bytes());
                hasher.update(b);
            }
        }
    }
    *hasher.finalize().as_bytes()
}

fn execute_filtered_item_count(
    conn: &Connection,
    count_where_sql: &str,
    count_params: &[SqlValue],
) -> Result<i64> {
    let sql = format!("SELECT COUNT(*) FROM items i WHERE {count_where_sql}");
    let total = if count_params.len() <= 32 {
        let mut stmt = conn.prepare_cached(&sql)?;
        stmt.query_row(params_from_iter(count_params.iter()), |row| {
            row.get::<_, i64>(0)
        })?
    } else {
        conn.query_row(&sql, params_from_iter(count_params.iter()), |row| {
            row.get::<_, i64>(0)
        })?
    };
    Ok(total)
}

fn query_filtered_item_count(
    conn: &Connection,
    count_where_sql: &str,
    count_params: &[SqlValue],
) -> Result<i64> {
    {
        let cache = ITEM_COUNT_CACHE.get_or_init(ItemCountCache::new);
        cache.get_or_query(count_where_sql, count_params, || {
            execute_filtered_item_count(conn, count_where_sql, count_params)
        })
    }
}

fn query_cached_custom_count(
    cache_tag: &str,
    cache_params: &[SqlValue],
    query_fn: impl FnOnce() -> Result<i64>,
) -> Result<i64> {
    {
        let cache = ITEM_COUNT_CACHE.get_or_init(ItemCountCache::new);
        cache.get_or_query(cache_tag, cache_params, query_fn)
    }
}

struct CachedDistinctTagNames {
    names: Vec<String>,
    epoch: u64,
}

static DISTINCT_TAG_NAMES_CACHE: OnceLock<Mutex<Option<CachedDistinctTagNames>>> = OnceLock::new();
const MAX_CACHED_DISTINCT_TAG_NAMES: usize = 65_536;

#[derive(Clone, Debug)]
enum MatchedTags {
    Empty,
    /// Per-artist matched tag IDs (all owned by `artist_id`), or global
    /// fallback when >256 distinct tag names match.
    Ids(Vec<i64>),
    /// Distinct tag names matching `query` across all artists (<=256 names).
    GlobalNames(Vec<String>),
}

impl MatchedTags {
    fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }
}

#[derive(Clone, Debug)]
enum FtsSearchPlan {
    /// Zero items in the library contain the queried substring.
    Empty,
    /// Exact FTS5 trigram / 2-char-vocab match (`detail=full`,
    /// `case_sensitive 1` over ASCII-lowercased text): zero false positives and
    /// zero false negatives relative to SQLite ASCII-case-insensitive `LIKE`.
    Match {
        match_expr: String,
        est_hits: i64,
        artist_scoped: bool,
        exact: bool,
    },
    /// Fall back to raw SQL `LIKE ... ESCAPE '\'` (1-char queries, broad 2-char
    /// prefixes with >128 distinct trigrams, control/PUA chars, or legacy/test
    /// DBs lacking `items_search_fts`).
    FallbackLike,
}

enum OffsetSkip {
    None,
    PastEnd {
        total: i64,
    },
    Narrowed {
        clause: &'static str,
        bound: String,
        remaining_offset: i64,
    },
}

const FTS_BROAD_DATE_DRIVE_THRESHOLD: i64 = 4_000;
const FAVORITES_DATE_DRIVE_THRESHOLD: i64 = 1_500;
const MAX_TWO_CHAR_VOCAB_TERMS: usize = 128;
const MAX_GLOBAL_TAG_NAME_BINDS: usize = 256;

fn fts_quote(term: &str) -> String {
    let mut out = String::with_capacity(term.len() + 2);
    out.push('"');
    for ch in term.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

fn next_prefix_bound(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    let last = chars.pop()?;
    let next_cp = match last as u32 {
        0xD7FF => 0xE000,
        cp if cp < 0x10_FFFF => cp + 1,
        _ => return None,
    };
    let next_ch = char::from_u32(next_cp)?;
    chars.push(next_ch);
    Some(chars.into_iter().collect())
}

fn query_safe_for_fts(query: &str) -> bool {
    !query.is_empty()
        && !query
            .chars()
            .any(|ch| ch == '\0' || ch == '\x1f' || ('\u{E000}'..='\u{E0FF}').contains(&ch))
}

fn resolve_fts_search(
    conn: &Connection,
    query: &str,
    artist_id: Option<i64>,
) -> Result<FtsSearchPlan> {
    if !query_safe_for_fts(query) {
        return Ok(FtsSearchPlan::FallbackLike);
    }
    let q_lower = query.to_ascii_lowercase();
    let chars: Vec<char> = q_lower.chars().collect();
    if chars.len() < 2 {
        return Ok(FtsSearchPlan::FallbackLike);
    }

    let artist_tok = artist_id.and_then(crate::db::fts_artist_token);
    let artist_scoped = artist_id.is_none() || artist_tok.is_some();

    if chars.len() == 2 {
        let Some(hi) = next_prefix_bound(&q_lower) else {
            return Ok(FtsSearchPlan::FallbackLike);
        };
        let mut stmt = match conn.prepare_cached(
            "SELECT term, doc FROM items_search_fts_vocab
             WHERE term >= ?1 AND term < ?2
             LIMIT 129",
        ) {
            Ok(stmt) => stmt,
            Err(err) if crate::db::is_missing_aux_table_error(&err, "items_search_fts_vocab") => {
                return Ok(FtsSearchPlan::FallbackLike);
            }
            Err(err) => return Err(err.into()),
        };
        let rows = stmt
            .query_map(rusqlite::params![&q_lower, &hi], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.is_empty() {
            return Ok(FtsSearchPlan::Empty);
        }
        if rows.len() > MAX_TWO_CHAR_VOCAB_TERMS {
            return Ok(FtsSearchPlan::FallbackLike);
        }
        let mut est_hits = 0i64;
        let mut parts = Vec::with_capacity(rows.len());
        for (term, doc) in rows {
            est_hits = est_hits.saturating_add(doc);
            parts.push(fts_quote(&term));
        }
        let terms_expr = if parts.len() == 1 {
            parts.pop().unwrap_or_default()
        } else {
            format!("({})", parts.join(" OR "))
        };
        let match_expr = match artist_tok {
            Some(tok) => format!("{} AND {terms_expr}", fts_quote(&tok)),
            None => terms_expr,
        };
        return Ok(FtsSearchPlan::Match {
            match_expr,
            est_hits,
            artist_scoped,
            exact: true,
        });
    }

    // >= 3 characters: collect distinct overlapping trigrams (up to 24), probe
    // up to 8 of them in `items_search_fts_vocab` to short-circuit impossible
    // searches in <0.1ms and get a tight upper bound on matching cardinality.
    let mut trigrams: Vec<String> = Vec::with_capacity((chars.len() - 2).min(24));
    let total_windows = chars.len() - 2;
    let step = if total_windows <= 24 {
        1
    } else {
        (total_windows / 23).max(1)
    };
    let mut idx = 0usize;
    while idx < total_windows && trigrams.len() < 24 {
        let tri: String = chars[idx..idx + 3].iter().collect();
        if !trigrams.contains(&tri) {
            trigrams.push(tri);
        }
        idx += step;
    }
    let last_tri: String = chars[total_windows - 1..total_windows + 2].iter().collect();
    if trigrams.len() < 24 && !trigrams.contains(&last_tri) {
        trigrams.push(last_tri);
    }

    let probe_slice = &trigrams[..trigrams.len().min(8)];
    let placeholders = sql_placeholders(probe_slice.len());
    let probe_sql = format!(
        "SELECT COALESCE(MIN(doc), 0), COUNT(*) FROM items_search_fts_vocab WHERE term IN ({placeholders})"
    );
    let mut probe_stmt = match conn.prepare_cached(&probe_sql) {
        Ok(stmt) => stmt,
        Err(err) if crate::db::is_missing_aux_table_error(&err, "items_search_fts_vocab") => {
            return Ok(FtsSearchPlan::FallbackLike);
        }
        Err(err) => return Err(err.into()),
    };
    let (min_doc, found_count): (i64, i64) = probe_stmt.query_row(
        params_from_iter(probe_slice.iter().map(String::as_str)),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if (found_count as usize) < probe_slice.len() || min_doc <= 0 {
        return Ok(FtsSearchPlan::Empty);
    }
    let phrase = fts_quote(&q_lower);
    let match_expr = match artist_tok {
        Some(tok) => format!("{} AND {phrase}", fts_quote(&tok)),
        None => phrase,
    };
    // With `detail=full` and `tokenize='trigram case_sensitive 1'` over
    // ASCII-lowercased text, a quoted phrase query matches contiguous trigrams
    // with zero false positives and zero false negatives relative to SQLite LIKE.
    Ok(FtsSearchPlan::Match {
        match_expr,
        est_hits: min_doc,
        artist_scoped,
        exact: true,
    })
}

fn try_fast_summary_item_count(
    conn: &Connection,
    q: &ItemsPageQuery<'_>,
    folder: &str,
    date_from: Option<&str>,
    date_to: Option<&str>,
    has_tag_names: bool,
) -> Result<Option<i64>> {
    if !folder.is_empty()
        || q.tag_id.is_some()
        || has_tag_names
        || q.search.is_some()
        || q.duplicates_only.unwrap_or(false)
    {
        return Ok(None);
    }

    let norm_media = q
        .media_type
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    let is_image_only = q.image_only.unwrap_or(false) && norm_media.is_none();
    let is_untagged = q.untagged.unwrap_or(false);
    let is_fav = q.favorite_only.unwrap_or(false);

    if (date_from.is_some() || date_to.is_some())
        && q.artist_id.is_none()
        && norm_media.is_none()
        && !is_image_only
        && !is_untagged
        && !is_fav
        && q.inbox.is_none()
        && q.undated.is_none()
    {
        let mut conds = Vec::new();
        let mut params = Vec::new();
        if let Some(df) = date_from {
            conds.push("date >= ?");
            params.push(SqlValue::Text(df.to_string()));
        }
        if let Some(dt) = date_to {
            conds.push("date <= ?");
            params.push(SqlValue::Text(dt.to_string()));
        }
        let sql = format!(
            "SELECT COALESCE(SUM(visible_count), 0) FROM date_item_counts WHERE {}",
            conds.join(" AND ")
        );
        return match conn.prepare_cached(&sql) {
            Ok(mut stmt) => Ok(Some(
                stmt.query_row(params_from_iter(params.iter()), |row| row.get(0))?,
            )),
            Err(err) if crate::db::is_missing_aux_table_error(&err, "date_item_counts") => Ok(None),
            Err(err) => Err(err.into()),
        };
    }

    if date_from.is_some() || date_to.is_some() {
        return Ok(None);
    }

    let expr: Option<&'static str> =
        if !is_untagged && !is_fav && q.inbox.is_none() && q.undated.is_none() {
            match norm_media.as_deref() {
                None if !is_image_only => Some("visible_count"),
                None => Some("image_only_count"),
                Some("image") => Some("image_count"),
                Some("video") => Some("video_count"),
                Some("source") => Some("source_count"),
                Some("text") => Some("text_count"),
                Some("archive") => Some("archive_count"),
                Some(_) => return Ok(Some(0)),
            }
        } else if norm_media.is_none() && !is_image_only {
            let active_bools = usize::from(is_untagged)
                + usize::from(is_fav)
                + usize::from(q.inbox.is_some())
                + usize::from(q.undated.is_some());
            if active_bools == 1 {
                if is_fav {
                    Some("visible_favorite_count")
                } else if is_untagged {
                    Some("visible_count - tagged_count")
                } else if q.undated == Some(true) {
                    Some("undated_count")
                } else if q.undated == Some(false) {
                    Some("visible_count - undated_count")
                } else if q.inbox == Some(true) {
                    Some("visible_count - organized_count")
                } else if q.inbox == Some(false) {
                    Some("organized_count")
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

    let Some(expr) = expr else {
        return Ok(None);
    };

    if let Some(aid) = q.artist_id {
        let sql = format!("SELECT {expr} FROM artist_item_counts WHERE artist_id = ?");
        match conn.prepare_cached(&sql) {
            Ok(mut stmt) => Ok(Some(
                stmt.query_row([aid], |row| row.get::<_, i64>(0))
                    .optional()?
                    .unwrap_or(0),
            )),
            Err(err) if crate::db::is_missing_aux_table_error(&err, "artist_item_counts") => {
                Ok(None)
            }
            Err(err) => Err(err.into()),
        }
    } else {
        let sql = format!("SELECT COALESCE(SUM({expr}), 0) FROM artist_item_counts");
        match conn.prepare_cached(&sql) {
            Ok(mut stmt) => Ok(Some(stmt.query_row([], |row| row.get(0))?)),
            Err(err) if crate::db::is_missing_aux_table_error(&err, "artist_item_counts") => {
                Ok(None)
            }
            Err(err) => Err(err.into()),
        }
    }
}

fn format_tag_id_list(tag_ids: &[i64], params: &mut Vec<SqlValue>, repeat: usize) -> String {
    if tag_ids.len() <= 256 {
        for _ in 0..repeat {
            params.extend(tag_ids.iter().copied().map(SqlValue::Integer));
        }
        sql_placeholders(tag_ids.len())
    } else {
        tag_ids
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }
}

fn exec_count_query(conn: &Connection, sql: &str, params: &[SqlValue]) -> Result<i64> {
    if params.len() <= 32 {
        Ok(conn
            .prepare_cached(sql)?
            .query_row(params_from_iter(params.iter()), |row| row.get::<_, i64>(0))?)
    } else {
        Ok(conn.query_row(sql, params_from_iter(params.iter()), |row| {
            row.get::<_, i64>(0)
        })?)
    }
}

#[allow(clippy::too_many_arguments)]
fn try_fast_fts_search_count(
    conn: &Connection,
    q: &ItemsPageQuery<'_>,
    folder: &str,
    date_from: Option<&str>,
    date_to: Option<&str>,
    has_tag_names: bool,
    fts_plan: Option<&FtsSearchPlan>,
    matched_tags: Option<&MatchedTags>,
) -> Result<Option<i64>> {
    if q.search_tags_only
        || q.media_type.map(str::trim).is_some_and(|s| !s.is_empty())
        || q.image_only.unwrap_or(false)
        || !folder.is_empty()
        || date_from.is_some()
        || date_to.is_some()
        || q.untagged.unwrap_or(false)
        || q.tag_id.is_some()
        || has_tag_names
        || q.duplicates_only.unwrap_or(false)
        || q.favorite_only.unwrap_or(false)
        || q.inbox.is_some()
        || q.undated.is_some()
    {
        return Ok(None);
    }
    let Some(FtsSearchPlan::Match {
        match_expr,
        artist_scoped: true,
        exact: true,
        ..
    }) = fts_plan
    else {
        return Ok(None);
    };

    match matched_tags {
        None | Some(MatchedTags::Empty) => {
            let params = [SqlValue::Text(match_expr.clone())];
            let total = query_cached_custom_count("fts_exact_count", &params, || {
                let mut stmt = conn.prepare_cached(
                    "SELECT COUNT(*) FROM items_search_fts WHERE items_search_fts MATCH ?1",
                )?;
                Ok(stmt.query_row([match_expr.as_str()], |row| row.get::<_, i64>(0))?)
            })?;
            Ok(Some(total))
        }
        Some(MatchedTags::Ids(ids)) => {
            let mut params = vec![SqlValue::Text(match_expr.clone())];
            let list_sql = format_tag_id_list(ids, &mut params, 1);
            let sql = if let Some(aid) = q.artist_id {
                params.push(SqlValue::Integer(aid));
                format!(
                    "SELECT COUNT(*) FROM (
                        SELECT rowid AS id FROM items_search_fts WHERE items_search_fts MATCH ?
                        UNION
                        SELECT sit.item_id AS id
                        FROM item_tags sit
                        JOIN items i ON i.id = sit.item_id
                        WHERE sit.tag_id IN ({list_sql})
                          AND i.artist_id = ?
                          AND i.missing = 0
                          AND (i.media_type IN ('image', 'video', 'source', 'archive', 'text') OR i.is_archive = 1)
                    )"
                )
            } else {
                format!(
                    "SELECT COUNT(*) FROM (
                        SELECT rowid AS id FROM items_search_fts WHERE items_search_fts MATCH ?
                        UNION
                        SELECT sit.item_id AS id
                        FROM item_tags sit
                        JOIN tags st ON st.id = sit.tag_id
                        JOIN items i ON i.id = sit.item_id
                        WHERE sit.tag_id IN ({list_sql})
                          AND i.artist_id = st.artist_id
                          AND i.missing = 0
                          AND (i.media_type IN ('image', 'video', 'source', 'archive', 'text') OR i.is_archive = 1)
                    )"
                )
            };
            Ok(Some(query_cached_custom_count(&sql, &params, || {
                exec_count_query(conn, &sql, &params)
            })?))
        }
        Some(MatchedTags::GlobalNames(names)) => {
            let mut params = Vec::with_capacity(names.len() + 1);
            params.push(SqlValue::Text(match_expr.clone()));
            params.extend(names.iter().cloned().map(SqlValue::Text));
            let placeholders = sql_placeholders(names.len());
            let sql = format!(
                "SELECT COUNT(*) FROM (
                    SELECT rowid AS id FROM items_search_fts WHERE items_search_fts MATCH ?
                    UNION
                    SELECT sit.item_id AS id
                    FROM tags st
                    JOIN item_tags sit ON sit.tag_id = st.id
                    JOIN items i ON i.id = sit.item_id
                    WHERE st.name IN ({placeholders})
                      AND i.artist_id = st.artist_id
                      AND i.missing = 0
                      AND (i.media_type IN ('image', 'video', 'source', 'archive', 'text') OR i.is_archive = 1)
                )"
            );
            Ok(Some(query_cached_custom_count(&sql, &params, || {
                exec_count_query(conn, &sql, &params)
            })?))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn try_date_bucket_offset_skip(
    conn: &Connection,
    q: &ItemsPageQuery<'_>,
    sort: &str,
    page_offset: i64,
    folder: &str,
    date_from: Option<&str>,
    date_to: Option<&str>,
    has_tag_names: bool,
) -> Result<OffsetSkip> {
    if page_offset < 100
        || !matches!(sort, "date_desc" | "date_asc")
        || q.media_type.map(str::trim).is_some_and(|s| !s.is_empty())
        || q.image_only.unwrap_or(false)
        || !folder.is_empty()
        || q.untagged.unwrap_or(false)
        || q.tag_id.is_some()
        || has_tag_names
        || q.search.is_some()
        || q.duplicates_only.unwrap_or(false)
        || q.favorite_only.unwrap_or(false)
        || q.inbox.is_some()
        || q.undated.is_some()
    {
        return Ok(OffsetSkip::None);
    }

    let desc = sort == "date_desc";
    if let Some(aid) = q.artist_id {
        if date_from.is_some() || date_to.is_some() {
            return Ok(OffsetSkip::None);
        }
        let sql = if desc {
            "SELECT ym, visible_count FROM artist_month_item_counts WHERE artist_id = ? ORDER BY ym DESC"
        } else {
            "SELECT ym, visible_count FROM artist_month_item_counts WHERE artist_id = ? ORDER BY ym ASC"
        };
        let mut stmt = match conn.prepare_cached(sql) {
            Ok(stmt) => stmt,
            Err(err) if crate::db::is_missing_aux_table_error(&err, "artist_month_item_counts") => {
                return Ok(OffsetSkip::None);
            }
            Err(err) => return Err(err.into()),
        };
        let mut rows = stmt.query([aid])?;
        let mut skipped = 0i64;
        let mut prev_ym: Option<String> = None;
        let mut target_ym: Option<String> = None;
        while let Some(row) = rows.next()? {
            let ym = row.get_ref(0)?.as_str()?;
            let cnt: i64 = row.get(1)?;
            if cnt <= 0 {
                continue;
            }
            if skipped.saturating_add(cnt) <= page_offset {
                skipped = skipped.saturating_add(cnt);
                prev_ym = Some(ym.to_string());
            } else {
                target_ym = Some(ym.to_string());
                break;
            }
        }
        let Some(target) = target_ym else {
            return Ok(OffsetSkip::PastEnd { total: skipped });
        };
        if skipped == 0 {
            return Ok(OffsetSkip::None);
        }
        if desc {
            let Some(prev) = prev_ym else {
                return Ok(OffsetSkip::None);
            };
            return Ok(OffsetSkip::Narrowed {
                clause: "i.date < ?",
                bound: prev,
                remaining_offset: page_offset - skipped,
            });
        }
        return Ok(OffsetSkip::Narrowed {
            clause: "i.date >= ?",
            bound: target,
            remaining_offset: page_offset - skipped,
        });
    }

    let mut conds = Vec::new();
    let mut params = Vec::new();
    if let Some(df) = date_from {
        conds.push("date >= ?");
        params.push(SqlValue::Text(df.to_string()));
    }
    if let Some(dt) = date_to {
        conds.push("date <= ?");
        params.push(SqlValue::Text(dt.to_string()));
    }
    let where_clause = if conds.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conds.join(" AND "))
    };
    let order_dir = if desc { "DESC" } else { "ASC" };
    let sql = format!(
        "SELECT date, visible_count FROM date_item_counts{where_clause} ORDER BY date {order_dir}"
    );
    let mut stmt = match conn.prepare_cached(&sql) {
        Ok(stmt) => stmt,
        Err(err) if crate::db::is_missing_aux_table_error(&err, "date_item_counts") => {
            return Ok(OffsetSkip::None);
        }
        Err(err) => return Err(err.into()),
    };
    let mut rows = stmt.query(params_from_iter(params.iter()))?;
    let mut skipped = 0i64;
    let mut target_date: Option<String> = None;
    while let Some(row) = rows.next()? {
        let d = row.get_ref(0)?.as_str()?;
        let cnt: i64 = row.get(1)?;
        if cnt <= 0 {
            continue;
        }
        if skipped.saturating_add(cnt) <= page_offset {
            skipped = skipped.saturating_add(cnt);
        } else {
            target_date = Some(d.to_string());
            break;
        }
    }
    let Some(target) = target_date else {
        return Ok(OffsetSkip::PastEnd { total: skipped });
    };
    if skipped == 0 {
        return Ok(OffsetSkip::None);
    }
    Ok(OffsetSkip::Narrowed {
        clause: if desc { "i.date <= ?" } else { "i.date >= ?" },
        bound: target,
        remaining_offset: page_offset - skipped,
    })
}

#[derive(Default)]
struct PageMediaRoots {
}

impl PageMediaRoots {
    fn get(&mut self) -> &crate::media_roots::MediaRoots {
        {
            static ROOTS: OnceLock<crate::media_roots::MediaRoots> = OnceLock::new();
            ROOTS.get_or_init(crate::media_roots::env_media_roots)
        }
    }
}

pub fn query_items_page(conn: &Connection, q: &ItemsPageQuery<'_>) -> Result<Value> {
    let parsed_cursor = if q.cursor_mode {
        q.cursor.map(|v| parse_item_cursor(v, q.sort)).transpose()?
    } else {
        None
    };
    items_page_query_response_inner(conn, q, parsed_cursor.as_ref())
}

#[allow(clippy::too_many_arguments)]
pub fn items_page_query_response_with_undated(
    conn: &Connection,
    artist_id: Option<i64>,
    limit: Option<i64>,
    offset: Option<i64>,
    sort: Option<&str>,
    media_type: Option<&str>,
    folder: Option<&str>,
    date_from: Option<&str>,
    date_to: Option<&str>,
    image_only: Option<bool>,
    untagged: Option<bool>,
    tag_id: Option<i64>,
    duplicates_only: Option<bool>,
    tag_names: Option<&str>,
    search: Option<&str>,
    search_tags_only: bool,
    favorite_only: Option<bool>,
    inbox: Option<bool>,
    undated: Option<bool>,
) -> Result<Value> {
    query_items_page(
        conn,
        &ItemsPageQuery {
            artist_id,
            limit,
            offset,
            sort,
            media_type,
            folder,
            date_from,
            date_to,
            image_only,
            untagged,
            tag_id,
            duplicates_only,
            tag_names,
            search,
            search_tags_only,
            favorite_only,
            inbox,
            undated,
            ..Default::default()
        },
    )
}

fn items_page_query_response_inner(
    conn: &Connection,
    q: &ItemsPageQuery<'_>,
    cursor: Option<&ItemCursor>,
) -> Result<Value> {
    let page_limit = q
        .limit
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, crate::MAX_PAGINATION_LIMIT);
    let page_offset = if q.cursor_mode {
        0
    } else {
        q.offset.unwrap_or(0).max(0)
    };
    let has_advanced = q.advanced.is_some_and(|f| !f.is_empty());
    let sort_key = normalized_sort(q.sort);
    let effective_sort_key = if sort_key == "pool_order"
        && !q.advanced.and_then(|f| f.pool_id).is_some_and(|id| id > 0)
    {
        "date_desc"
    } else {
        sort_key
    };
    let is_random_sort = effective_sort_key == "random";
    let is_pool_order = effective_sort_key == "pool_order";
    let norm_folder = normalize_folder(q.folder.unwrap_or(""));
    let norm_date_from = q.date_from.map(str::trim).filter(|s| !s.is_empty());
    let norm_date_to = q.date_to.map(str::trim).filter(|s| !s.is_empty());
    let has_media_filter = q.media_type.map(str::trim).is_some_and(|s| !s.is_empty());
    let has_tag_names = q.tag_names.map(str::trim).is_some_and(|s| !s.is_empty())
        || q.advanced
            .is_some_and(|f| f.include_tags.iter().any(|s| !s.trim().is_empty()));
    let trimmed_search = q.search.map(str::trim);
    let has_search_filter = trimmed_search.is_some_and(|s| !s.is_empty());
    let has_folder_filter = !norm_folder.is_empty();

    let empty_page_response = |total: i64| -> Value {
        let mut body = json!({
            "items": [],
            "total": total,
            "offset": page_offset,
            "limit": page_limit,
        });
        if q.cursor_mode {
            body["has_more"] = json!(false);
            body["next_cursor"] = Value::Null;
        }
        body
    };

    let (prematched_tags, fts_plan) = match trimmed_search {
        Some("") => return Ok(empty_page_response(0)),
        Some(sq) => {
            let tags = matching_tags(conn, sq, q.artist_id)?;
            let fts = (!q.search_tags_only)
                .then(|| resolve_fts_search(conn, sq, q.artist_id))
                .transpose()?;
            if (q.search_tags_only || matches!(fts, Some(FtsSearchPlan::Empty))) && tags.is_empty()
            {
                return Ok(empty_page_response(0));
            }
            (Some(tags), fts)
        }
        None => (None, None),
    };

    let sfw = crate::sfw_filter::load_sfw_settings(conn)?;

    let fast_summary_total = if sfw.enabled || has_advanced || is_random_sort || is_pool_order {
        None
    } else {
        try_fast_summary_item_count(
            conn,
            q,
            &norm_folder,
            norm_date_from,
            norm_date_to,
            has_tag_names,
        )?
    };

    let offset_skip =
        if !q.cursor_mode && !sfw.enabled && !has_advanced && !is_random_sort && !is_pool_order {
            try_date_bucket_offset_skip(
                conn,
                q,
                effective_sort_key,
                page_offset,
                &norm_folder,
                norm_date_from,
                norm_date_to,
                has_tag_names,
            )?
        } else {
            OffsetSkip::None
        };
    if let OffsetSkip::PastEnd { total } = offset_skip {
        return Ok(empty_page_response(total));
    }

    let drive_search_from_date_index = matches!(effective_sort_key, "date_desc" | "date_asc")
        && !has_advanced
        && q.artist_id.is_none()
        && !q.search_tags_only
        && !q.favorite_only.unwrap_or(false)
        && q.tag_id.is_none()
        && !has_tag_names
        && !q.duplicates_only.unwrap_or(false)
        && !has_folder_filter
        && !q.untagged.unwrap_or(false)
        && q.inbox.is_none()
        && q.undated != Some(false)
        && !has_media_filter
        && !q.image_only.unwrap_or(false)
        && matches!(
            fts_plan,
            Some(FtsSearchPlan::Match { est_hits, .. }) if est_hits > FTS_BROAD_DATE_DRIVE_THRESHOLD
        );

    let drive_favorites_from_date_index = matches!(effective_sort_key, "date_desc" | "date_asc")
        && !has_advanced
        && q.artist_id.is_none()
        && q.favorite_only.unwrap_or(false)
        && !has_search_filter
        && q.tag_id.is_none()
        && !has_tag_names
        && !q.duplicates_only.unwrap_or(false)
        && !has_folder_filter
        && !q.untagged.unwrap_or(false)
        && q.inbox.is_none()
        && q.undated.is_none()
        && !has_media_filter
        && !q.image_only.unwrap_or(false)
        && fast_summary_total.is_some_and(|total| total > FAVORITES_DATE_DRIVE_THRESHOLD);

    let (count_where_sql, count_params) = item_page_where_with_plans(
        conn,
        q,
        prematched_tags.as_ref(),
        fts_plan.as_ref(),
        false,
        false,
        Some(&sfw),
        None,
    )?;
    let (mut where_sql, mut page_params) =
        if drive_search_from_date_index || drive_favorites_from_date_index {
            item_page_where_with_plans(
                conn,
                q,
                prematched_tags.as_ref(),
                fts_plan.as_ref(),
                drive_search_from_date_index,
                drive_favorites_from_date_index,
                Some(&sfw),
                None,
            )?
        } else {
            (count_where_sql.clone(), count_params.clone())
        };

    let mut effective_offset = page_offset;
    let mut has_date_skip_bound = false;
    if let OffsetSkip::Narrowed {
        clause,
        bound,
        remaining_offset,
    } = offset_skip
    {
        where_sql.push_str(" AND ");
        where_sql.push_str(clause);
        page_params.push(SqlValue::Text(bound));
        effective_offset = remaining_offset;
        has_date_skip_bound = true;
    }

    let need_date_range_hint = !has_date_skip_bound
        && !has_advanced
        && cursor.is_none()
        && norm_date_from.is_none()
        && norm_date_to.is_none()
        && ((matches!(effective_sort_key, "date_desc" | "date_asc")
            && !q.favorite_only.unwrap_or(false)
            && q.tag_id.is_none()
            && !has_tag_names
            && !q.search_tags_only
            && !has_search_filter
            && !q.duplicates_only.unwrap_or(false)
            && !has_folder_filter
            && (q.artist_id.is_some() || !q.untagged.unwrap_or(false))
            && (q.artist_id.is_some() || q.inbox.is_none())
            && q.undated != Some(false)
            && !(q.undated == Some(true) && (q.artist_id.is_some() || has_media_filter)))
            || drive_search_from_date_index
            || drive_favorites_from_date_index);
    if need_date_range_hint {
        where_sql.push_str(" AND i.date >= ''");
    }
    if let Some(cursor) = cursor {
        let mut cursor_conditions = Vec::with_capacity(1);
        append_cursor_condition(&mut cursor_conditions, &mut page_params, cursor);
        if let Some(cond) = cursor_conditions.pop() {
            where_sql.push_str(" AND ");
            where_sql.push_str(&cond);
        }
    }
    page_params.push(SqlValue::Integer(page_limit.saturating_add(1)));
    page_params.push(SqlValue::Integer(effective_offset));
    let order_sql: std::borrow::Cow<'static, str> = match effective_sort_key {
        "random" => std::borrow::Cow::Owned(crate::tag_taxonomy::seeded_random_order_sql(
            "i",
            q.random_seed
                .unwrap_or_else(|| crate::tag_taxonomy::parse_random_seed(None)),
        )),
        "pool_order" => std::borrow::Cow::Owned(crate::tag_taxonomy::pool_order_sql(
            "i",
            q.advanced.and_then(|f| f.pool_id).unwrap_or(0),
        )),
        _ => std::borrow::Cow::Borrowed(item_order_sql(
            Some(effective_sort_key),
            q.duplicates_only.unwrap_or(false) && !q.cursor_mode,
        )),
    };
    let sql = item_page_sql(&where_sql, &order_sql);
    let mut page_items = if page_params.len() <= 32 && !is_random_sort {
        crate::db::query_vec_cached(
            conn,
            &sql,
            params_from_iter(page_params.iter()),
            item_detail_row,
        )?
    } else {
        crate::db::query_vec(
            conn,
            &sql,
            params_from_iter(page_params.iter()),
            item_detail_row,
        )?
    };
    let raw_has_more = page_items.len() > page_limit as usize;
    if raw_has_more {
        page_items.truncate(page_limit as usize);
    }
    let has_more = q.cursor_mode && raw_has_more;
    let mut page_roots = PageMediaRoots::default();
    populate_page_extractable_archives(&mut page_items, &mut page_roots);
    attach_page_tags(conn, &mut page_items)?;
    attach_page_stacks(conn, &mut page_items)?;
    attach_page_stars(conn, &mut page_items)?;
    let page_len = page_items.len() as i64;
    let total = if !raw_has_more
        && ((q.cursor_mode && cursor.is_none()) || (!q.cursor_mode && page_offset == 0))
    {
        page_len
    } else if !q.cursor_mode && page_offset > 0 && page_len > 0 && !raw_has_more {
        page_offset.saturating_add(page_len)
    } else if let Some(summary_total) = fast_summary_total {
        summary_total
    } else if let Some(fts_total) = if sfw.enabled || has_advanced {
        None
    } else {
        try_fast_fts_search_count(
            conn,
            q,
            &norm_folder,
            norm_date_from,
            norm_date_to,
            has_tag_names,
            fts_plan.as_ref(),
            prematched_tags.as_ref(),
        )?
    } {
        fts_total
    } else {
        query_filtered_item_count(conn, &count_where_sql, &count_params)?
    };
    fill_missing_page_image_dimensions(conn, &mut page_items, &mut page_roots);
    let next_cursor = if has_more {
        page_items
            .last()
            .map(|item| serde_json::to_string(&item_cursor(item, q.sort)))
            .transpose()?
    } else {
        None
    };
    let mut body = json!({
        "items": page_items,
        "total": total,
        "offset": page_offset,
        "limit": page_limit,
    });
    if q.cursor_mode {
        body["has_more"] = json!(has_more);
        body["next_cursor"] = next_cursor.map(Value::String).unwrap_or(Value::Null);
    }
    Ok(body)
}

fn populate_page_extractable_archives(
    items: &mut [ItemDetailRow],
    page_roots: &mut PageMediaRoots,
) {
    for item in items.iter_mut() {
        if item.is_archive != 0 || item.media_type == "archive" {
            let roots = page_roots.get();
            item.extractable_archive = crate::archive_ops::is_extractable_archive_with_roots(
                &item.file_path,
                &item.file_name,
                item.file_size,
                item.file_mtime,
                Some(roots),
            );
        }
    }
}

static DIMENSION_PROBE_FAIL_CACHE: OnceLock<Mutex<HashMap<(i64, u64), Instant>>> = OnceLock::new();
const MAX_DIMENSION_PROBE_FAIL_CACHE: usize = 16_384;
const DIMENSION_PROBE_FAIL_TTL: Duration = Duration::from_secs(300);

fn dimension_probe_previously_failed(item_id: i64, file_mtime: f64) -> bool {
    {
        let key = (item_id, file_mtime.to_bits());
        DIMENSION_PROBE_FAIL_CACHE
            .get_or_init(|| Mutex::new(HashMap::with_capacity(256)))
            .lock()
            .ok()
            .and_then(|guard| guard.get(&key).copied())
            .is_some_and(|failed_at| failed_at.elapsed() < DIMENSION_PROBE_FAIL_TTL)
    }
}

fn record_dimension_probe_failure(item_id: i64, file_mtime: f64) {
    {
        let key = (item_id, file_mtime.to_bits());
        if let Ok(mut guard) = DIMENSION_PROBE_FAIL_CACHE
            .get_or_init(|| Mutex::new(HashMap::with_capacity(256)))
            .lock()
        {
            if guard.len() >= MAX_DIMENSION_PROBE_FAIL_CACHE {
                guard.retain(|_, failed_at| failed_at.elapsed() < DIMENSION_PROBE_FAIL_TTL);
                if guard.len() >= MAX_DIMENSION_PROBE_FAIL_CACHE {
                    guard.clear();
                }
            }
            guard.insert(key, Instant::now());
        }
    }
}

/// Probe intrinsic dimensions for image rows on the current page whose database
/// dimensions are still unset, updating both the response items and SQLite so
/// justified rows (especially hover-only GIF cards) lay out at their real
/// aspect ratio on initial render without waiting for a hover preview.
fn fill_missing_page_image_dimensions(
    conn: &Connection,
    items: &mut [ItemDetailRow],
    page_roots: &mut PageMediaRoots,
) {
    let mut updates = Vec::new();
    for item in items.iter_mut() {
        if item.missing != 0
            || item.media_type != "image"
            || (item.width > 0 && item.height > 0)
            || dimension_probe_previously_failed(item.id, item.file_mtime)
        {
            continue;
        }
        let direct = std::path::Path::new(&item.file_path);
        let mapped;
        let target = if direct.is_file() {
            Some(direct)
        } else {
            let roots = page_roots.get();
            mapped = roots.map_to_real(&item.file_path).ok();
            mapped.as_deref().filter(|path| path.is_file())
        };
        let Some(path) = target else {
            record_dimension_probe_failure(item.id, item.file_mtime);
            continue;
        };
        match crate::dimensions::media_dimensions(path, "image") {
            Ok((width, height)) if width > 0 && height > 0 => {
                item.width = i64::from(width);
                item.height = i64::from(height);
                updates.push((item.id, item.width, item.height));
            }
            _ => {
                record_dimension_probe_failure(item.id, item.file_mtime);
            }
        }
    }
    if updates.is_empty() {
        return;
    }
    let query_only = conn
        .query_row("PRAGMA query_only", [], |row| row.get::<_, i64>(0))
        .unwrap_or(0)
        != 0;
    if query_only {
        return;
    }
    // Intrinsic `width`/`height` are never queried by any filtered count
    // predicate, so persisting them must not thrash `ITEM_COUNT_CACHE`.
    let _suppress = crate::db::suppress_item_count_invalidation();
    if let Ok(tx) =
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
    {
        if let Ok(mut stmt) = tx.prepare_cached(
            "UPDATE items
             SET width=?, height=?
             WHERE id=? AND missing=0 AND (width <= 0 OR height <= 0)",
        ) {
            for (id, width, height) in updates {
                if stmt.execute(rusqlite::params![width, height, id]).is_err() {
                    return;
                }
            }
        }
        let _ = tx.commit();
    }
}

#[allow(clippy::too_many_arguments)]
fn item_base_conditions(
    conn: &Connection,
    alias: &str,
    q: &ItemsPageQuery<'_>,
    matched_tags: Option<&MatchedTags>,
    fts_plan: Option<&FtsSearchPlan>,
    drive_search_from_date_index: bool,
    drive_favorites_from_date_index: bool,
    sfw: Option<&crate::sfw_filter::SfwSettings>,
) -> Result<(Vec<String>, Vec<SqlValue>)> {
    let mut conditions = vec![format!("{alias}.missing=0")];
    let mut params = Vec::new();
    if let Some(artist_id) = q.artist_id {
        conditions.push(format!("{alias}.artist_id=?"));
        params.push(SqlValue::Integer(artist_id));
    }
    if q.favorite_only.unwrap_or(false) {
        let id_expr = if drive_favorites_from_date_index {
            format!("+{alias}.id")
        } else {
            format!("{alias}.id")
        };
        conditions.push(format!(
            "{id_expr} IN (SELECT f.item_id FROM item_favorites f)"
        ));
    }

    if let Some(inbox_val) = q.inbox {
        if inbox_val {
            conditions.push(format!(
                "(NOT EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id={alias}.id)                  OR (COALESCE({alias}.manual_date, '') = '' AND COALESCE({alias}.detected_date, '') = '' AND (COALESCE({alias}.date, '') = '' OR substr({alias}.date, 1, 4) = '0000'))                  OR COALESCE({alias}.folder_name, '') = '')"
            ));
        } else {
            conditions.push(format!(
                "(EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id={alias}.id)                  AND (COALESCE({alias}.manual_date, '') != '' OR COALESCE({alias}.detected_date, '') != '' OR (COALESCE({alias}.date, '') != '' AND substr({alias}.date, 1, 4) != '0000'))                  AND COALESCE({alias}.folder_name, '') != '')"
            ));
        }
    }

    if let Some(undated_val) = q.undated {
        if undated_val {
            conditions.push(format!(
                "(COALESCE({alias}.manual_date, '') = '' AND COALESCE({alias}.detected_date, '') = '' AND (COALESCE({alias}.date, '') = '' OR substr({alias}.date, 1, 4) = '0000'))"
            ));
        } else {
            conditions.push(format!(
                "(COALESCE({alias}.manual_date, '') != '' OR COALESCE({alias}.detected_date, '') != '' OR (COALESCE({alias}.date, '') != '' AND substr({alias}.date, 1, 4) != '0000'))"
            ));
        }
    }

    if q.tag_id.is_some()
        || q.tag_names.is_some()
        || q.advanced.is_some_and(|f| !f.include_tags.is_empty())
        || q.untagged.unwrap_or(false)
        || q.search_tags_only
    {
        conditions.push(format!(
            "({alias}.media_type IN ('image', 'video', 'source', 'archive', 'text') OR {alias}.is_archive=1)"
        ));
    }
    if q.image_only.unwrap_or(false) && q.media_type.is_none() {
        conditions.push(format!(
            "{alias}.media_type IN ('image', 'video', 'source')"
        ));
    }
    let media_type = q
        .media_type
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    match media_type.as_deref() {
        Some("archive") => conditions.push(format!(
            "({alias}.media_type='archive' OR {alias}.is_archive=1)"
        )),
        Some(kind @ ("image" | "video" | "source" | "text")) => {
            conditions.push(format!("{alias}.media_type=?"));
            conditions.push(format!("{alias}.is_archive=0"));
            params.push(SqlValue::Text(kind.to_string()));
        }
        Some(_) => conditions.push("1=0".to_string()),
        None => conditions.push(format!(
            "({alias}.media_type IN ('image', 'video', 'source', 'archive', 'text') OR {alias}.is_archive=1)"
        )),
    }

    if let Some(tag_id) = q.tag_id {
        if let Some(aid) = q.artist_id {
            conditions.push(format!(
                "{alias}.id IN (SELECT it.item_id FROM item_tags it JOIN tags t ON t.id=it.tag_id WHERE it.tag_id=? AND t.artist_id=?)"
            ));
            params.push(SqlValue::Integer(tag_id));
            params.push(SqlValue::Integer(aid));
        } else {
            conditions.push(format!(
                "({alias}.id IN (SELECT it.item_id FROM item_tags it WHERE it.tag_id=?) \
                 AND EXISTS (SELECT 1 FROM item_tags it JOIN tags t ON t.id=it.tag_id \
                  WHERE it.item_id={alias}.id AND it.tag_id=? AND t.artist_id={alias}.artist_id))"
            ));
            params.push(SqlValue::Integer(tag_id));
            params.push(SqlValue::Integer(tag_id));
        }
    }
    for name in q
        .tag_names
        .into_iter()
        .flat_map(|names| split_csv(names, false))
    {
        conditions.push(format!(
            "({alias}.id IN (SELECT it.item_id FROM item_tags it JOIN tags t ON t.id=it.tag_id WHERE t.name=?) \
             AND EXISTS (SELECT 1 FROM item_tags it JOIN tags t ON t.id=it.tag_id \
              WHERE it.item_id={alias}.id AND t.artist_id={alias}.artist_id AND t.name=?))"
        ));
        params.push(SqlValue::Text(name.clone()));
        params.push(SqlValue::Text(name));
    }
    if q.untagged.unwrap_or(false) {
        conditions.push(format!(
            "NOT EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id={alias}.id)"
        ));
    }

    let folder = normalize_folder(q.folder.unwrap_or(""));
    if !folder.is_empty() {
        let artist_path = q
            .artist_id
            .map(|id| {
                conn.query_row("SELECT path FROM artists WHERE id=?", [id], |row| {
                    row.get::<_, String>(0)
                })
                .optional()
            })
            .transpose()?;
        if let Some(artist_path) = artist_path.flatten() {
            if artist_path.contains('\\') {
                let prefix = format!(
                    "{}/{}/",
                    artist_path.replace('\\', "/").trim_end_matches('/'),
                    folder
                );
                conditions.push(format!(
                    r#"substr(replace({alias}.file_path, '\', '/'), 1, ?) = ?"#
                ));
                params.push(SqlValue::Integer(prefix.chars().count() as i64));
                params.push(SqlValue::Text(prefix));
            } else {
                let base = artist_path.trim_end_matches('/');
                let prefix = format!("{base}/{folder}/");
                let upper = format!("{base}/{folder}0");
                conditions.push(format!(
                    "({alias}.file_path >= ? AND {alias}.file_path < ?)"
                ));
                params.push(SqlValue::Text(prefix));
                params.push(SqlValue::Text(upper));
            }
        } else {
            conditions.push("1=0".to_string());
        }
    }

    if let Some(query) = q.search {
        let query = query.trim();
        if query.is_empty() {
            conditions.push("1=0".to_string());
        } else {
            let owned_tags;
            let tags: &MatchedTags = match matched_tags {
                Some(tags) => tags,
                None => {
                    owned_tags = matching_tags(conn, query, q.artist_id)?;
                    &owned_tags
                }
            };
            let owned_fts;
            let fts: Option<&FtsSearchPlan> = if q.search_tags_only {
                None
            } else {
                match fts_plan {
                    Some(plan) => Some(plan),
                    None => {
                        owned_fts = resolve_fts_search(conn, query, q.artist_id)?;
                        Some(&owned_fts)
                    }
                }
            };

            let append_tag_clause = |params: &mut Vec<SqlValue>| -> String {
                match tags {
                    MatchedTags::Empty => "1=0".to_string(),
                    MatchedTags::GlobalNames(names) => {
                        let placeholders = sql_placeholders(names.len());
                        params.extend(names.iter().cloned().map(SqlValue::Text));
                        params.extend(names.iter().cloned().map(SqlValue::Text));
                        format!(
                            "({alias}.id IN (SELECT sit.item_id FROM tags st JOIN item_tags sit ON sit.tag_id=st.id WHERE st.name IN ({placeholders})) \
                             AND EXISTS (SELECT 1 FROM item_tags sit JOIN tags st ON st.id=sit.tag_id \
                              WHERE sit.item_id={alias}.id AND st.artist_id={alias}.artist_id AND st.name IN ({placeholders})))"
                        )
                    }
                    MatchedTags::Ids(tag_ids) => {
                        if q.artist_id.is_some() {
                            let list_sql = format_tag_id_list(tag_ids, params, 1);
                            format!(
                                "{alias}.id IN (SELECT sit.item_id FROM item_tags sit WHERE sit.tag_id IN ({list_sql}))"
                            )
                        } else {
                            let list_sql = format_tag_id_list(tag_ids, params, 2);
                            format!(
                                "({alias}.id IN (SELECT sit.item_id FROM item_tags sit WHERE sit.tag_id IN ({list_sql})) \
                                 AND EXISTS (SELECT 1 FROM item_tags sit JOIN tags st ON st.id=sit.tag_id \
                                  WHERE sit.item_id={alias}.id AND st.artist_id={alias}.artist_id AND sit.tag_id IN ({list_sql})))"
                            )
                        }
                    }
                }
            };

            let append_candidate_tag_id_subquery = |params: &mut Vec<SqlValue>| -> Option<String> {
                match tags {
                    MatchedTags::Empty => None,
                    MatchedTags::GlobalNames(names) => {
                        let placeholders = sql_placeholders(names.len());
                        params.extend(names.iter().cloned().map(SqlValue::Text));
                        Some(format!(
                            "SELECT sit.item_id FROM tags st JOIN item_tags sit ON sit.tag_id=st.id WHERE st.name IN ({placeholders})"
                        ))
                    }
                    MatchedTags::Ids(tag_ids) => {
                        let list_sql = format_tag_id_list(tag_ids, params, 1);
                        Some(format!(
                            "SELECT sit.item_id FROM item_tags sit WHERE sit.tag_id IN ({list_sql})"
                        ))
                    }
                }
            };

            let append_tag_exists_check = |params: &mut Vec<SqlValue>| -> String {
                match tags {
                    MatchedTags::Empty => "1=0".to_string(),
                    MatchedTags::GlobalNames(names) => {
                        let placeholders = sql_placeholders(names.len());
                        params.extend(names.iter().cloned().map(SqlValue::Text));
                        format!(
                            "EXISTS (SELECT 1 FROM item_tags sit JOIN tags st ON st.id=sit.tag_id \
                             WHERE sit.item_id={alias}.id AND st.artist_id={alias}.artist_id AND st.name IN ({placeholders}))"
                        )
                    }
                    MatchedTags::Ids(tag_ids) => {
                        let list_sql = format_tag_id_list(tag_ids, params, 1);
                        if q.artist_id.is_some() {
                            format!(
                                "EXISTS (SELECT 1 FROM item_tags sit WHERE sit.item_id={alias}.id AND sit.tag_id IN ({list_sql}))"
                            )
                        } else {
                            format!(
                                "EXISTS (SELECT 1 FROM item_tags sit JOIN tags st ON st.id=sit.tag_id \
                                 WHERE sit.item_id={alias}.id AND st.artist_id={alias}.artist_id AND sit.tag_id IN ({list_sql}))"
                            )
                        }
                    }
                }
            };

            if q.search_tags_only || matches!(fts, Some(FtsSearchPlan::Empty)) {
                conditions.push(if tags.is_empty() {
                    "1=0".to_string()
                } else {
                    append_tag_clause(&mut params)
                });
            } else {
                match fts {
                    Some(FtsSearchPlan::Match {
                        match_expr, exact, ..
                    }) => {
                        let id_expr = if drive_search_from_date_index {
                            format!("+{alias}.id")
                        } else {
                            format!("{alias}.id")
                        };
                        params.push(SqlValue::Text(match_expr.clone()));
                        if let Some(tag_subquery) = append_candidate_tag_id_subquery(&mut params) {
                            conditions.push(format!(
                                "{id_expr} IN (SELECT rowid FROM items_search_fts WHERE items_search_fts MATCH ? UNION ALL {tag_subquery})"
                            ));
                            if !*exact || q.artist_id.is_none() {
                                let like = format!("%{}%", escape_like(query));
                                params.extend((0..3).map(|_| SqlValue::Text(like.clone())));
                                let tag_exists = append_tag_exists_check(&mut params);
                                conditions.push(format!(
                                    "({alias}.file_name LIKE ? ESCAPE '\\' OR {alias}.folder_name LIKE ? ESCAPE '\\' \
                                     OR {alias}.file_path LIKE ? ESCAPE '\\' OR {tag_exists})"
                                ));
                            }
                        } else {
                            conditions.push(format!(
                                "{id_expr} IN (SELECT rowid FROM items_search_fts WHERE items_search_fts MATCH ?)"
                            ));
                            if !*exact {
                                let like = format!("%{}%", escape_like(query));
                                params.extend((0..3).map(|_| SqlValue::Text(like.clone())));
                                conditions.push(format!(
                                    "({alias}.file_name LIKE ? ESCAPE '\\' OR {alias}.folder_name LIKE ? ESCAPE '\\' \
                                     OR {alias}.file_path LIKE ? ESCAPE '\\')"
                                ));
                            }
                        }
                    }
                    Some(FtsSearchPlan::FallbackLike) | None => {
                        let like = format!("%{}%", escape_like(query));
                        params.extend((0..3).map(|_| SqlValue::Text(like.clone())));
                        if tags.is_empty() {
                            conditions.push(format!(
                                "({alias}.file_name LIKE ? ESCAPE '\\' OR {alias}.folder_name LIKE ? ESCAPE '\\' \
                                 OR {alias}.file_path LIKE ? ESCAPE '\\')"
                            ));
                        } else {
                            let tag_clause = append_tag_clause(&mut params);
                            conditions.push(format!(
                                "({alias}.file_name LIKE ? ESCAPE '\\' OR {alias}.folder_name LIKE ? ESCAPE '\\' \
                                 OR {alias}.file_path LIKE ? ESCAPE '\\' OR {tag_clause})"
                            ));
                        }
                    }
                    Some(FtsSearchPlan::Empty) => unreachable!(),
                }
            }
        }
    }

    if let Some(date_from) = q.date_from.map(str::trim).filter(|value| !value.is_empty()) {
        conditions.push(format!("{alias}.date >= ?"));
        params.push(SqlValue::Text(date_from.to_string()));
    }
    if let Some(date_to) = q.date_to.map(str::trim).filter(|value| !value.is_empty()) {
        conditions.push(format!("{alias}.date <= ?"));
        params.push(SqlValue::Text(date_to.to_string()));
    }
    if let Some(sfw_settings) = sfw.filter(|s| s.enabled) {
        let (sfw_clause, sfw_params) =
            crate::sfw_filter::sfw_item_allowed_sql_for_conn(conn, alias, sfw_settings);
        if sfw_clause != "1 = 1" {
            conditions.push(sfw_clause);
            params.extend(sfw_params);
        }
    }
    if let Some(adv) = q.advanced.filter(|f| !f.is_empty()) {
        let (adv_conds, adv_params) =
            crate::tag_taxonomy::build_advanced_filter_sql(conn, alias, adv)?;
        conditions.extend(adv_conds);
        params.extend(adv_params);
    }
    Ok((conditions, params))
}

#[allow(clippy::too_many_arguments)]
fn item_page_where_with_plans(
    conn: &Connection,
    q: &ItemsPageQuery<'_>,
    prematched_tags: Option<&MatchedTags>,
    fts_plan: Option<&FtsSearchPlan>,
    drive_search_from_date_index: bool,
    drive_favorites_from_date_index: bool,
    sfw: Option<&crate::sfw_filter::SfwSettings>,
    cursor: Option<&ItemCursor>,
) -> Result<(String, Vec<SqlValue>)> {
    let (mut conditions, mut params) = item_base_conditions(
        conn,
        "i",
        q,
        prematched_tags,
        fts_plan,
        drive_search_from_date_index,
        drive_favorites_from_date_index,
        sfw,
    )?;
    if q.duplicates_only.unwrap_or(false) {
        let (mut duplicate_conditions, duplicate_params) =
            item_base_conditions(conn, "d", q, prematched_tags, fts_plan, false, false, sfw)?;
        conditions.push("i.media_type IN ('image', 'video', 'source')".to_string());
        conditions.push("i.is_archive=0".to_string());
        conditions.push("i.hash_status='done'".to_string());
        conditions.push("i.content_hash != ''".to_string());
        duplicate_conditions.insert(0, "d.hash_status='done'".to_string());
        duplicate_conditions.insert(1, "d.content_hash != ''".to_string());
        conditions.push(format!(
            "EXISTS (SELECT 1 FROM items d WHERE d.artist_id=i.artist_id AND d.id != i.id \
             AND d.content_hash=i.content_hash AND {})",
            duplicate_conditions.join(" AND ")
        ));
        params.extend(duplicate_params);
    }
    if let Some(cursor) = cursor {
        append_cursor_condition(&mut conditions, &mut params, cursor);
    }
    Ok((conditions.join(" AND "), params))
}

fn append_cursor_condition(
    conditions: &mut Vec<String>,
    params: &mut Vec<SqlValue>,
    cursor: &ItemCursor,
) {
    // Include an explicit leading range bound (`<=` / `>=`) alongside the
    // tie-breaker disjunction so SQLite seeks directly into the sort index
    // instead of scanning from the newest/largest row down to the cursor.
    let condition = match cursor.sort.as_str() {
        "date_asc" => "(i.date >= ? AND (i.date > ? OR (i.date = ? AND (i.file_name COLLATE NATURAL_NOCASE > ? OR (i.file_name COLLATE NATURAL_NOCASE = ? AND i.id > ?)))))",
        "name" => "(i.file_name COLLATE NATURAL_NOCASE > ? OR (i.file_name COLLATE NATURAL_NOCASE = ? AND i.id > ?))",
        "name_desc" => "(i.file_name COLLATE NATURAL_NOCASE < ? OR (i.file_name COLLATE NATURAL_NOCASE = ? AND i.id < ?))",
        "size" => "(i.file_size <= ? AND (i.file_size < ? OR (i.file_size = ? AND i.id < ?)))",
        "size_asc" => "(i.file_size >= ? AND (i.file_size > ? OR (i.file_size = ? AND i.id > ?)))",
        "scanned_desc" => "(i.scanned_at <= ? AND (i.scanned_at < ? OR (i.scanned_at = ? AND i.id < ?)))",
        _ => "(i.date <= ? AND (i.date < ? OR (i.date = ? AND (i.file_name COLLATE NATURAL_NOCASE > ? OR (i.file_name COLLATE NATURAL_NOCASE = ? AND i.id > ?)))))",
    };
    conditions.push(condition.to_string());
    match cursor.sort.as_str() {
        "date_asc" | "date_desc" => {
            params.push(SqlValue::Text(cursor.date.clone()));
            params.push(SqlValue::Text(cursor.date.clone()));
            params.push(SqlValue::Text(cursor.date.clone()));
            params.push(SqlValue::Text(cursor.file_name.clone()));
            params.push(SqlValue::Text(cursor.file_name.clone()));
            params.push(SqlValue::Integer(cursor.id));
        }
        "name" | "name_desc" => {
            params.push(SqlValue::Text(cursor.file_name.clone()));
            params.push(SqlValue::Text(cursor.file_name.clone()));
            params.push(SqlValue::Integer(cursor.id));
        }
        "size" | "size_asc" => {
            params.push(SqlValue::Integer(cursor.file_size));
            params.push(SqlValue::Integer(cursor.file_size));
            params.push(SqlValue::Integer(cursor.file_size));
            params.push(SqlValue::Integer(cursor.id));
        }
        "scanned_desc" => {
            params.push(SqlValue::Integer(cursor.scanned_at));
            params.push(SqlValue::Integer(cursor.scanned_at));
            params.push(SqlValue::Integer(cursor.scanned_at));
            params.push(SqlValue::Integer(cursor.id));
        }
        _ => unreachable!(),
    }
}

fn distinct_tag_names(conn: &Connection) -> Result<Vec<String>> {
    let epoch = crate::db::db_write_generation();
    {
        let cache = DISTINCT_TAG_NAMES_CACHE.get_or_init(|| Mutex::new(None));
        if let Ok(guard) = cache.lock() {
            if let Some(entry) = guard.as_ref() {
                if entry.epoch == epoch {
                    return Ok(entry.names.clone());
                }
            }
        }
    }
    // `idx_tags_name ON tags(name, artist_id)` lets `SELECT DISTINCT name FROM tags`
    // stream unique tag names without touching the `tags` table heap.
    let mut stmt = conn.prepare_cached("SELECT DISTINCT name FROM tags")?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if names.len() <= MAX_CACHED_DISTINCT_TAG_NAMES {
        let cache = DISTINCT_TAG_NAMES_CACHE.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = cache.lock() {
            if crate::db::db_write_generation() == epoch {
                *guard = Some(CachedDistinctTagNames {
                    names: names.clone(),
                    epoch,
                });
            }
        }
    }
    Ok(names)
}

fn matching_tags(conn: &Connection, query: &str, artist_id: Option<i64>) -> Result<MatchedTags> {
    let prepared = crate::pinyin_search::PreparedSearchQuery::new(query);
    match artist_id {
        Some(artist_id) => {
            let mut out = Vec::new();
            let mut stmt = conn.prepare_cached("SELECT id, name FROM tags WHERE artist_id=?")?;
            let mut rows = stmt.query([artist_id])?;
            while let Some(row) = rows.next()? {
                let name = row.get_ref(1)?.as_str()?;
                if prepared.matches_single(name) {
                    out.push(row.get::<_, i64>(0)?);
                }
            }
            if out.is_empty() {
                Ok(MatchedTags::Empty)
            } else {
                Ok(MatchedTags::Ids(out))
            }
        }
        None => {
            let names = distinct_tag_names(conn)?;
            let matched: Vec<String> = names
                .into_iter()
                .filter(|name| prepared.matches_single(name))
                .collect();
            if matched.is_empty() {
                return Ok(MatchedTags::Empty);
            }
            if matched.len() <= MAX_GLOBAL_TAG_NAME_BINDS {
                return Ok(MatchedTags::GlobalNames(matched));
            }
            // Broad query matching >256 distinct tag names: resolve concrete IDs.
            let matched_set: std::collections::HashSet<&str> =
                matched.iter().map(String::as_str).collect();
            let mut out = Vec::new();
            let mut stmt = conn.prepare_cached("SELECT id, name FROM tags")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let name = row.get_ref(1)?.as_str()?;
                if matched_set.contains(name) {
                    out.push(row.get::<_, i64>(0)?);
                }
            }
            if out.is_empty() {
                Ok(MatchedTags::Empty)
            } else {
                Ok(MatchedTags::Ids(out))
            }
        }
    }
}

/// The page query. Kept as its own function so the join-order guarantee below
/// can be asserted by a test instead of living only in a comment.
///
/// `CROSS JOIN` returns exactly the same rows as `JOIN` here; its only effect is
/// that SQLite may not reorder the two tables. That pin is deliberate. With
/// planner statistics present (the normal state: writable startup bootstraps
/// `ANALYZE`), the planner otherwise drives this query from `artists` and probes
/// `items` once per artist -- 488 nested index scans -- which measured 1.7-2.2x
/// slower than the single `idx_items_hash_queue` range scan it picks when
/// `items` is the outer loop.
///
/// Measured with bundled SQLite on 755,548 items / 488 artists, query-only
/// medians: default sort 347ms -> 209ms, offset 5000 532ms -> 233ms, sort=name
/// 428ms -> 197ms, by-artist unchanged at 0.8ms. End-to-end HTTP on the same
/// library agreed: 595.7 -> 430.7, 770.6 -> 436.5, 598.3 -> 414.3. With the pin,
/// statistics cost 1.03-1.04x instead of 1.42-1.76x, so the pin removes the
/// regression rather than trading it for a different one.
///
/// Do not "simplify" this back to `JOIN`.
fn item_page_sql(where_sql: &str, order_sql: &str) -> String {
    format!(
        "SELECT i.id, i.artist_id, i.file_path, i.file_name, i.file_size, i.file_mtime,
                i.folder_name, i.date, i.detected_date, i.manual_date, i.auto_role,
                i.manual_role, i.is_archive, i.media_type,
                i.content_hash, i.hash_status, i.hash_updated_at, i.st_dev, i.st_ino, i.missing,
                i.missing_at, i.scanned_at, i.width, i.height,
                EXISTS(SELECT 1 FROM item_favorites f WHERE f.item_id=i.id) AS favorite,
                a.name AS artist_name, a.path AS artist_path
         FROM items i CROSS JOIN artists a ON a.id=i.artist_id
         WHERE {where_sql} ORDER BY {order_sql} LIMIT ? OFFSET ?"
    )
}

fn item_order_sql(sort: Option<&str>, group_duplicates: bool) -> &'static str {
    if group_duplicates {
        return match sort.unwrap_or("date_desc") {
            "date_asc" => {
                "i.content_hash ASC, i.date ASC, i.file_name COLLATE NATURAL_NOCASE ASC, i.id ASC"
            }
            "name" => "i.content_hash ASC, i.file_name COLLATE NATURAL_NOCASE ASC, i.id ASC",
            "name_desc" => "i.content_hash ASC, i.file_name COLLATE NATURAL_NOCASE DESC, i.id DESC",
            "size" => "i.content_hash ASC, i.file_size DESC, i.id DESC",
            "size_asc" => "i.content_hash ASC, i.file_size ASC, i.id ASC",
            "scanned_desc" => "i.content_hash ASC, i.scanned_at DESC, i.id DESC",
            _ => {
                "i.content_hash ASC, i.date DESC, i.file_name COLLATE NATURAL_NOCASE ASC, i.id ASC"
            }
        };
    }
    match sort.unwrap_or("date_desc") {
        "date_asc" => "i.date ASC, i.file_name COLLATE NATURAL_NOCASE ASC, i.id ASC",
        "name" => "i.file_name COLLATE NATURAL_NOCASE ASC, i.id ASC",
        "name_desc" => "i.file_name COLLATE NATURAL_NOCASE DESC, i.id DESC",
        "size" => "i.file_size DESC, i.id DESC",
        "size_asc" => "i.file_size ASC, i.id ASC",
        "scanned_desc" => "i.scanned_at DESC, i.id DESC",
        _ => "i.date DESC, i.file_name COLLATE NATURAL_NOCASE ASC, i.id ASC",
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct ItemCursor {
    sort: String,
    date: String,
    file_name: String,
    file_size: i64,
    scanned_at: i64,
    id: i64,
}

fn item_cursor(item: &ItemDetailRow, sort: Option<&str>) -> ItemCursor {
    ItemCursor {
        sort: normalized_sort(sort).to_string(),
        date: item.date.clone(),
        file_name: item.file_name.clone(),
        file_size: item.file_size,
        scanned_at: item.scanned_at,
        id: item.id,
    }
}

fn normalized_sort(sort: Option<&str>) -> &'static str {
    match sort.unwrap_or("date_desc") {
        "date_asc" => "date_asc",
        "name" => "name",
        "name_desc" => "name_desc",
        "size" => "size",
        "size_asc" => "size_asc",
        "scanned_desc" => "scanned_desc",
        "random" => "random",
        "pool_order" => "pool_order",
        _ => "date_desc",
    }
}

fn parse_item_cursor(value: &str, sort: Option<&str>) -> Result<ItemCursor> {
    let cursor: ItemCursor =
        serde_json::from_str(value).map_err(|error| anyhow!("invalid cursor: {error}"))?;
    if cursor.sort != normalized_sort(sort) || cursor.id <= 0 {
        return Err(anyhow!("invalid cursor for requested sort"));
    }
    Ok(cursor)
}

fn item_detail_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ItemDetailRow> {
    let file_path: String = row.get(2)?;
    let file_name: String = row.get(3)?;
    let file_size: i64 = row.get(4)?;
    let file_mtime: f64 = row.get(5)?;
    let legacy_date: String = row.get(7)?;
    let detected_date: String = row.get(8)?;
    let manual_date: Option<String> = row.get(9)?;
    let display_date = crate::item_detail::effective_display_date(
        &detected_date,
        manual_date.as_deref(),
        &legacy_date,
    );
    let is_archive: i64 = row.get(12)?;
    let media_type: String = row.get(13)?;
    Ok(ItemDetailRow {
        id: row.get(0)?,
        artist_id: row.get(1)?,
        file_path,
        file_name,
        file_size,
        file_mtime,
        folder_name: row.get(6)?,
        date: legacy_date,
        detected_date,
        manual_date,
        display_date,
        auto_role: row.get(10)?,
        manual_role: row.get(11)?,
        tags: Vec::new(),
        is_archive,
        media_type,
        content_hash: row.get(14)?,
        hash_status: row.get(15)?,
        hash_updated_at: row.get(16)?,
        st_dev: row.get(17)?,
        st_ino: row.get(18)?,
        missing: row.get(19)?,
        missing_at: row.get(20)?,
        scanned_at: row.get(21)?,
        width: row.get(22).unwrap_or(0),
        height: row.get(23).unwrap_or(0),
        favorite: row.get(24)?,
        stars: 0,
        artist_name: row.get(25)?,
        artist_path: row.get(26)?,
        extractable_archive: false,
        stack_id: None,
        stack_count: None,
        stack_kind: None,
    })
}

pub fn set_item_favorite_response(
    conn: &Connection,
    item_id: i64,
    favorite: bool,
) -> Result<Value> {
    let exists = conn
        .query_row("SELECT 1 FROM items WHERE id=?", [item_id], |_| Ok(()))
        .optional()?
        .is_some();
    if !exists {
        return Ok(Value::Null);
    }
    if favorite {
        conn.execute(
            "INSERT OR IGNORE INTO item_favorites (item_id) VALUES (?)",
            [item_id],
        )?;
    } else {
        conn.execute("DELETE FROM item_favorites WHERE item_id=?", [item_id])?;
    }
    Ok(json!({"item_id": item_id, "favorite": favorite}))
}

fn attach_page_tags(conn: &Connection, items: &mut [ItemDetailRow]) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let ids = items.iter().map(|item| item.id).collect::<Vec<_>>();
    let placeholders = sql_placeholders(ids.len());
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT it.item_id, t.id, t.name, t.sort_order FROM item_tags it JOIN tags t ON t.id=it.tag_id \
         WHERE it.item_id IN ({placeholders})"
    ))?;
    let mut by_item = HashMap::<i64, Vec<ItemDetailTagRow>>::new();
    let mut rows = stmt.query(params_from_iter(ids.iter()))?;
    while let Some(row) = rows.next()? {
        by_item
            .entry(row.get(0)?)
            .or_default()
            .push(ItemDetailTagRow {
                id: row.get(1)?,
                name: row.get(2)?,
                sort_order: row.get(3)?,
            });
    }
    for tags in by_item.values_mut() {
        tags.sort_by(|left, right| {
            compare_tag_order(left.sort_order, &left.name, right.sort_order, &right.name)
        });
    }
    for item in items {
        item.tags = by_item.remove(&item.id).unwrap_or_default();
    }
    Ok(())
}

fn attach_page_stacks(conn: &Connection, items: &mut [ItemDetailRow]) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let ids = items.iter().map(|item| item.id).collect::<Vec<_>>();
    let mut summaries = crate::item_stacks::get_item_stack_summary_map(conn, &ids)?;
    for item in items {
        if let Some(summary) = summaries.remove(&item.id) {
            item.stack_id = Some(summary.stack_id);
            item.stack_count = Some(summary.stack_count);
            item.stack_kind = Some(summary.stack_kind);
        }
    }
    Ok(())
}

fn attach_page_stars(conn: &Connection, items: &mut [ItemDetailRow]) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let ids = items.iter().map(|item| item.id).collect::<Vec<_>>();
    let mut stars_map = crate::tag_taxonomy::get_item_stars_map(conn, &ids)?;
    for item in items {
        if let Some(stars) = stars_map.remove(&item.id) {
            item.stars = stars;
        }
    }
    Ok(())
}

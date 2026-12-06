use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rusqlite::Connection;
use serde::Serialize;
use serde_json::{json, Value};

use crate::pinyin_search::cached_pinyin_search_text;
use crate::tags::compare_tag_order;

struct CachedArtistStats {
    response: Value,
    cached_at: Instant,
    epoch: u64,
}

static ARTIST_STATS_CACHE: OnceLock<Mutex<HashMap<i64, CachedArtistStats>>> = OnceLock::new();
const ARTIST_STATS_CACHE_TTL: Duration = Duration::from_secs(30);
const MAX_ARTIST_STATS_CACHE: usize = 256;

#[derive(Clone, Serialize, Debug)]
struct StatsTagRow {
    id: i64,
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    search_text: String,
    count: i64,
    #[serde(skip_serializing)]
    sort_order: i64,
}

pub fn artist_stats_response(conn: &Connection, artist_id: i64) -> Result<Value> {
    let epoch = crate::db::db_write_generation();
    {
        let cache = ARTIST_STATS_CACHE.get_or_init(|| Mutex::new(HashMap::with_capacity(64)));
        if let Ok(guard) = cache.lock() {
            if let Some(entry) = guard.get(&artist_id) {
                if entry.epoch == epoch && entry.cached_at.elapsed() < ARTIST_STATS_CACHE_TTL {
                    return Ok(entry.response.clone());
                }
            }
        }
    }

    let response = compute_artist_stats_response(conn, artist_id)?;

    {
        let cache = ARTIST_STATS_CACHE.get_or_init(|| Mutex::new(HashMap::with_capacity(64)));
        if let Ok(mut guard) = cache.lock() {
            if crate::db::db_write_generation() == epoch {
                if guard.len() >= MAX_ARTIST_STATS_CACHE {
                    guard.clear();
                }
                guard.insert(
                    artist_id,
                    CachedArtistStats {
                        response: response.clone(),
                        cached_at: Instant::now(),
                        epoch,
                    },
                );
            }
        }
    }
    Ok(response)
}

fn compute_artist_stats_response(conn: &Connection, artist_id: i64) -> Result<Value> {
    // Materialize `item_flags` so `EXISTS (item_tags)` is probed once per row
    // instead of twice (`untagged` + `inbox`), and count `item_favorites` in a
    // dedicated indexed join instead of probing `item_favorites` for every
    // active item of the artist.
    let mut stats_stmt = conn
        .prepare_cached(
            "
            WITH item_flags AS MATERIALIZED (
                SELECT
                    media_type,
                    is_archive,
                    CASE WHEN media_type IN ('image', 'video', 'source', 'archive', 'text') OR is_archive=1 THEN 1 ELSE 0 END AS is_visible,
                    CASE WHEN (media_type IN ('image', 'video', 'source', 'archive', 'text') OR is_archive=1)
                        THEN EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id = items.id)
                        ELSE 1 END AS has_tag,
                    CASE WHEN COALESCE(manual_date, '') = '' AND COALESCE(detected_date, '') = '' AND (COALESCE(date, '') = '' OR substr(date, 1, 4) = '0000')
                        THEN 1 ELSE 0 END AS missing_date,
                    CASE WHEN COALESCE(folder_name, '') = '' THEN 1 ELSE 0 END AS empty_folder
                FROM items
                WHERE artist_id=? AND missing=0
            )
            SELECT
                COALESCE(SUM(is_visible), 0),
                COALESCE(SUM(CASE WHEN media_type='video' AND is_archive=0 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN media_type='source' AND is_archive=0 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN is_archive=1 OR media_type='archive' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN is_visible=1 AND has_tag=0 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN is_visible=1 AND missing_date=1 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN is_visible=1 AND (has_tag=0 OR missing_date=1 OR empty_folder=1) THEN 1 ELSE 0 END), 0)
            FROM item_flags
            ",
        )
        .context("prepare artist item stats")?;
    let (total, videos, sources, archives, untagged, undated, inbox) = stats_stmt
        .query_row([artist_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })
        .context("count artist items")?;
    let favorites: i64 = conn
        .prepare_cached(
            "SELECT COUNT(*)
             FROM item_favorites f
             JOIN items i ON i.id = f.item_id
             WHERE i.artist_id=? AND i.missing=0",
        )
        .context("prepare artist favorites count")?
        .query_row([artist_id], |row| row.get(0))
        .context("count artist favorites")?;
    let extractable_archives = if archives > 0 {
        count_extractable_artist_archives(conn, artist_id)?
    } else {
        0
    };
    let tags = list_stats_tags(conn, artist_id)?;
    Ok(json!({
        "total": total,
        "archives": archives,
        "extractable_archives": extractable_archives,
        "videos": videos,
        "sources": sources,
        "untagged": untagged,
        "undated": undated,
        "inbox": inbox,
        "favorites": favorites,
        "tags": tags,
    }))
}

fn cached_archive_roots() -> crate::media_roots::MediaRoots {
    {
        static ROOTS: OnceLock<crate::media_roots::MediaRoots> = OnceLock::new();
        ROOTS
            .get_or_init(crate::media_roots::env_media_roots)
            .clone()
    }
}

fn count_extractable_artist_archives(conn: &Connection, artist_id: i64) -> Result<i64> {
    let archives = {
        let mut stmt = conn.prepare_cached(
            "
            SELECT file_path, file_name, file_size, file_mtime
            FROM items
            WHERE artist_id=? AND missing=0 AND (is_archive=1 OR media_type='archive')
            ",
        )?;
        let rows = stmt
            .query_map([artist_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, f64>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let mut lazy_roots: Option<crate::media_roots::MediaRoots> = None;
    let mut count = 0i64;
    for (file_path, file_name, file_size, file_mtime) in archives {
        let roots = lazy_roots.get_or_insert_with(cached_archive_roots);
        if crate::archive_ops::is_extractable_archive_with_roots(
            &file_path,
            &file_name,
            file_size,
            file_mtime,
            Some(roots),
        ) {
            count += 1;
        }
    }
    Ok(count)
}

fn list_stats_tags(conn: &Connection, artist_id: i64) -> Result<Vec<StatsTagRow>> {
    // `tags` has `UNIQUE(artist_id, name)` (`sqlite_autoindex_tags_1`), so
    // grouping by `t.name` under `WHERE t.artist_id=?` streams in index order
    // without allocating a temp B-tree for `GROUP BY t.id`.
    let mut stmt = conn.prepare_cached(
        "
        SELECT t.id, t.name, t.sort_order, COUNT(i.id) AS item_count
        FROM tags t
        LEFT JOIN item_tags it ON it.tag_id = t.id
        LEFT JOIN items i ON i.id = it.item_id
            AND i.missing=0
            AND (i.media_type IN ('image', 'video', 'source', 'archive', 'text') OR i.is_archive=1)
        WHERE t.artist_id=?
        GROUP BY t.name
        ",
    )?;
    let mut tags = stmt
        .query_map([artist_id], |row| {
            let name: String = row.get(1)?;
            let search_text = cached_pinyin_search_text(&name);
            Ok(StatsTagRow {
                id: row.get(0)?,
                name,
                search_text,
                sort_order: row.get(2)?,
                count: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    tags.sort_by(|left, right| {
        compare_tag_order(left.sort_order, &left.name, right.sort_order, &right.name)
    });
    Ok(tags)
}

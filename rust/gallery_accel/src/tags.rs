use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::Connection;
use serde::Serialize;
use serde_json::{json, Value};

use crate::natural_sort::natural_compare;
use crate::pinyin_search::cached_pinyin_search_text;

struct CachedArtistTags {
    response: Value,
    cached_at: Instant,
    epoch: u64,
}

static ARTIST_TAGS_CACHE: OnceLock<Mutex<HashMap<i64, CachedArtistTags>>> = OnceLock::new();
const ARTIST_TAGS_CACHE_TTL: Duration = Duration::from_secs(30);
const MAX_ARTIST_TAGS_CACHE: usize = 256;

#[derive(Clone, Serialize, Debug)]
struct TagRow {
    id: i64,
    artist_id: i64,
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    search_text: String,
    sort_order: i64,
    item_count: i64,
}

/// Historical FastAPI contract: bare JSON **array** of tags for `/api/tags?artist_id=`.
/// Static UI does `state.tags = asArray(await API.get(...))`.
pub fn tags_response(conn: &Connection, artist_id: i64) -> Result<Value> {
    let epoch = crate::db::db_write_generation();
    {
        let cache = ARTIST_TAGS_CACHE.get_or_init(|| Mutex::new(HashMap::with_capacity(64)));
        if let Ok(guard) = cache.lock() {
            if let Some(entry) = guard.get(&artist_id) {
                if entry.epoch == epoch && entry.cached_at.elapsed() < ARTIST_TAGS_CACHE_TTL {
                    return Ok(entry.response.clone());
                }
            }
        }
    }

    let response = json!(list_tags(conn, artist_id)?);

    {
        let cache = ARTIST_TAGS_CACHE.get_or_init(|| Mutex::new(HashMap::with_capacity(64)));
        if let Ok(mut guard) = cache.lock() {
            if crate::db::db_write_generation() == epoch {
                if guard.len() >= MAX_ARTIST_TAGS_CACHE {
                    guard.clear();
                }
                guard.insert(
                    artist_id,
                    CachedArtistTags {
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

fn list_tags(conn: &Connection, artist_id: i64) -> Result<Vec<TagRow>> {
    // `UNIQUE(artist_id, name)` allows `GROUP BY t.name` to stream directly
    // from `sqlite_autoindex_tags_1` without a temp B-tree sort.
    let mut stmt = conn.prepare_cached(
        "
        SELECT t.id, t.artist_id, t.name, t.sort_order, COUNT(i.id) AS item_count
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
            let name: String = row.get(2)?;
            let search_text = cached_pinyin_search_text(&name);
            Ok(TagRow {
                id: row.get(0)?,
                artist_id: row.get(1)?,
                name,
                search_text,
                sort_order: row.get(3)?,
                item_count: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    tags.sort_by(|left, right| {
        compare_tag_order(left.sort_order, &left.name, right.sort_order, &right.name)
    });
    Ok(tags)
}

pub(crate) fn compare_tag_order(
    left_sort_order: i64,
    left_name: &str,
    right_sort_order: i64,
    right_name: &str,
) -> Ordering {
    left_sort_order
        .cmp(&right_sort_order)
        .then_with(|| natural_compare(left_name, right_name))
}

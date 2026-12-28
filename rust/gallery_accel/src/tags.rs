use std::cmp::Ordering;

use anyhow::Result;
use rusqlite::Connection;
use serde::Serialize;
use serde_json::{json, Value};

use crate::db::{query_vec_cached, EpochValueCache};
use crate::natural_sort::natural_compare;
use crate::pinyin_search::cached_pinyin_search_text;

static ARTIST_TAGS_CACHE: EpochValueCache = EpochValueCache::new(30, 256);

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

/// Bare JSON array of tags for `/api/tags?artist_id=`.
pub fn tags_response(conn: &Connection, artist_id: i64) -> Result<Value> {
    ARTIST_TAGS_CACHE.get_or_try_insert(artist_id, || {
        let mut tags = query_vec_cached(
            conn,
            "SELECT t.id, t.artist_id, t.name, t.sort_order, COUNT(i.id) AS item_count
             FROM tags t
             LEFT JOIN item_tags it ON it.tag_id = t.id
             LEFT JOIN items i ON i.id = it.item_id
                 AND i.missing=0
                 AND (i.media_type IN ('image', 'video', 'source', 'archive', 'text') OR i.is_archive=1)
             WHERE t.artist_id=?
             GROUP BY t.name",
            [artist_id],
            |r| {
                let name: String = r.get(2)?;
                let search_text = cached_pinyin_search_text(&name);
                Ok(TagRow {
                    id: r.get(0)?,
                    artist_id: r.get(1)?,
                    name,
                    search_text,
                    sort_order: r.get(3)?,
                    item_count: r.get(4)?,
                })
            },
        )?;
        tags.sort_by(|l, r| compare_tag_order(l.sort_order, &l.name, r.sort_order, &r.name));
        Ok(json!(tags))
    })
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

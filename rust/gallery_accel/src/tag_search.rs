use anyhow::Result;
use rusqlite::Connection;
use serde::Serialize;
use serde_json::{json, Value};

use crate::natural_sort::natural_compare;

#[derive(Clone, Serialize, Debug)]
struct TagSearchRow {
    id: i64,
    artist_id: i64,
    name: String,
    sort_order: i64,
    artist_name: String,
    artist_path: String,
    item_count: i64,
}

pub fn tag_search_response(
    conn: &Connection,
    artist_id: Option<i64>,
    search: Option<&str>,
    limit: Option<usize>,
) -> Result<Value> {
    Ok(json!({ "tags": list_tag_search(conn, artist_id, search, limit)? }))
}

struct ArtistSearchMatch {
    full_matched: bool,
    token_matched: Vec<bool>,
}

fn tag_matches_prepared(
    full: &crate::pinyin_search::PreparedSearchQuery,
    tokens: &[crate::pinyin_search::PreparedSearchQuery],
    name: &str,
    artist_name: &str,
    cached_artist: Option<&ArtistSearchMatch>,
) -> bool {
    let artist_full = cached_artist
        .map(|cached| cached.full_matched)
        .unwrap_or_else(|| full.matches_single(artist_name));
    if artist_full || full.matches_single(name) {
        return true;
    }
    if tokens.len() <= 1 {
        return false;
    }
    tokens.iter().enumerate().all(|(idx, token)| {
        let artist_hit = cached_artist
            .and_then(|cached| cached.token_matched.get(idx).copied())
            .unwrap_or_else(|| token.matches_single(artist_name));
        artist_hit || token.matches_single(name)
    })
}

fn list_tag_search(
    conn: &Connection,
    artist_id: Option<i64>,
    search: Option<&str>,
    limit: Option<usize>,
) -> Result<Vec<TagSearchRow>> {
    // Type-ahead fires this per keystroke. Aggregating item_count joins
    // item_tags x items for every tag in the library; the search path runs
    // the pinyin match against the lightweight tag/artist names first and
    // only aggregates counts for the matched ids.
    let limit = limit.unwrap_or(100).clamp(1, 500);
    let trimmed_query = search.map(str::trim).filter(|q| !q.is_empty());

    // Fast path for empty search: compute tag counts in a single SQL aggregate
    // query instead of loading every tag and issuing N/400 dynamic `IN (...)`
    // statements.
    if trimmed_query.is_none() {
        let mut rows_out = if let Some(aid) = artist_id {
            let mut stmt = conn.prepare_cached(
                "
                SELECT
                    t.id,
                    t.artist_id,
                    t.name,
                    t.sort_order,
                    a.name AS artist_name,
                    a.path AS artist_path,
                    COUNT(i.id) AS item_count
                FROM tags t
                JOIN artists a ON a.id = t.artist_id
                LEFT JOIN item_tags it ON it.tag_id = t.id
                LEFT JOIN items i ON i.id = it.item_id
                    AND i.missing=0
                    AND (i.media_type IN ('image', 'video', 'source', 'archive', 'text') OR i.is_archive=1)
                WHERE t.artist_id=?
                GROUP BY t.name
                ",
            )?;
            let mapped = stmt
                .query_map([aid], |row| {
                    Ok(TagSearchRow {
                        id: row.get(0)?,
                        artist_id: row.get(1)?,
                        name: row.get(2)?,
                        sort_order: row.get(3)?,
                        artist_name: row.get(4)?,
                        artist_path: row.get(5)?,
                        item_count: row.get(6)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            mapped
        } else {
            let mut stmt = conn.prepare_cached(
                "
                SELECT
                    t.id,
                    t.artist_id,
                    t.name,
                    t.sort_order,
                    a.name AS artist_name,
                    a.path AS artist_path,
                    COUNT(i.id) AS item_count
                FROM tags t
                JOIN artists a ON a.id = t.artist_id
                LEFT JOIN item_tags it ON it.tag_id = t.id
                LEFT JOIN items i ON i.id = it.item_id
                    AND i.missing=0
                    AND (i.media_type IN ('image', 'video', 'source', 'archive', 'text') OR i.is_archive=1)
                GROUP BY t.id
                ",
            )?;
            let mapped = stmt
                .query_map([], |row| {
                    Ok(TagSearchRow {
                        id: row.get(0)?,
                        artist_id: row.get(1)?,
                        name: row.get(2)?,
                        sort_order: row.get(3)?,
                        artist_name: row.get(4)?,
                        artist_path: row.get(5)?,
                        item_count: row.get(6)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            mapped
        };
        rows_out.sort_by(|left, right| {
            right
                .item_count
                .cmp(&left.item_count)
                .then_with(|| natural_compare(&left.name, &right.name))
                .then_with(|| natural_compare(&left.artist_name, &right.artist_name))
        });
        rows_out.truncate(limit);
        return Ok(rows_out);
    }

    let query = trimmed_query.unwrap();
    let prepared_full = crate::pinyin_search::PreparedSearchQuery::new(query);
    let prepared_tokens: Vec<crate::pinyin_search::PreparedSearchQuery> = query
        .split_whitespace()
        .map(crate::pinyin_search::PreparedSearchQuery::new)
        .collect();
    let mut artist_match_cache: std::collections::HashMap<i64, ArtistSearchMatch> =
        std::collections::HashMap::new();
    let mut light_rows = Vec::new();
    let mut collect_rows =
        |stmt: &mut rusqlite::Statement<'_>, params: &[i64]| -> rusqlite::Result<()> {
            let mut rows = stmt.query(rusqlite::params_from_iter(params.iter()))?;
            while let Some(row) = rows.next()? {
                let row_artist_id: i64 = row.get(1)?;
                let name_ref = row.get_ref(2)?.as_str()?;
                let artist_name_ref = row.get_ref(4)?.as_str()?;
                let cached_artist = artist_match_cache.entry(row_artist_id).or_insert_with(|| {
                    let full_matched = prepared_full.matches_single(artist_name_ref);
                    let token_matched = if !full_matched && prepared_tokens.len() > 1 {
                        prepared_tokens
                            .iter()
                            .map(|tok| tok.matches_single(artist_name_ref))
                            .collect()
                    } else {
                        Vec::new()
                    };
                    ArtistSearchMatch {
                        full_matched,
                        token_matched,
                    }
                });
                if !tag_matches_prepared(
                    &prepared_full,
                    &prepared_tokens,
                    name_ref,
                    artist_name_ref,
                    Some(cached_artist),
                ) {
                    continue;
                }
                light_rows.push(TagSearchRow {
                    id: row.get(0)?,
                    artist_id: row_artist_id,
                    name: name_ref.to_string(),
                    sort_order: row.get(3)?,
                    artist_name: artist_name_ref.to_string(),
                    artist_path: row.get(5)?,
                    item_count: 0,
                });
            }
            Ok(())
        };
    if let Some(aid) = artist_id {
        let mut stmt = conn.prepare_cached(
            "
            SELECT
                t.id,
                t.artist_id,
                t.name,
                t.sort_order,
                a.name AS artist_name,
                a.path AS artist_path
            FROM tags t
            JOIN artists a ON a.id = t.artist_id
            WHERE t.artist_id=?
            ORDER BY t.id
            ",
        )?;
        collect_rows(&mut stmt, &[aid])?;
    } else {
        let mut stmt = conn.prepare_cached(
            "
            SELECT
                t.id,
                t.artist_id,
                t.name,
                t.sort_order,
                a.name AS artist_name,
                a.path AS artist_path
            FROM tags t
            JOIN artists a ON a.id = t.artist_id
            ORDER BY t.id
            ",
        )?;
        collect_rows(&mut stmt, &[])?;
    }

    // Cap the aggregate work: counts are computed only for the first 500
    // matched ids (deterministic natural-name order).
    light_rows.sort_by(|left, right| {
        natural_compare(&left.name, &right.name)
            .then_with(|| natural_compare(&left.artist_name, &right.artist_name))
            .then_with(|| left.id.cmp(&right.id))
    });
    light_rows.truncate(MAX_SEARCH_TAG_IDS);

    // Chunked aggregate: idx_item_tags_tag makes each chunk an index lookup,
    // so no single query scans the whole join for thousands of variables.
    let mut counts: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
    let ids: Vec<i64> = light_rows.iter().map(|row| row.id).collect();
    for chunk in ids.chunks(COUNT_CHUNK_IDS) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "
            SELECT it.tag_id, COUNT(i.id)
            FROM item_tags it
            JOIN items i ON i.id = it.item_id
                AND i.missing=0
                AND (i.media_type IN ('image', 'video', 'source', 'archive', 'text') OR i.is_archive=1)
            WHERE it.tag_id IN ({placeholders})
            GROUP BY it.tag_id
            "
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;
        while let Some((tag_id, count)) = rows.next().transpose()? {
            counts.insert(tag_id, count);
        }
    }
    for row in &mut light_rows {
        row.item_count = counts.get(&row.id).copied().unwrap_or(0);
    }

    light_rows.sort_by(|left, right| {
        right
            .item_count
            .cmp(&left.item_count)
            .then_with(|| natural_compare(&left.name, &right.name))
            .then_with(|| natural_compare(&left.artist_name, &right.artist_name))
    });
    light_rows.truncate(limit);
    Ok(light_rows)
}

const MAX_SEARCH_TAG_IDS: usize = 500;
const COUNT_CHUNK_IDS: usize = 400;

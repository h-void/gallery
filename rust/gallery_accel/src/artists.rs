use std::cmp::Ordering as CmpOrdering;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};

use crate::db::{query_opt, query_vec};
use crate::media_roots::MediaRoots;
use crate::natural_sort::natural_compare;
use crate::pinyin_search::search_text_for_values;

#[derive(Clone, Serialize, Debug)]
struct ArtistRow {
    id: i64,
    name: String,
    path: String,
    missing: i64,
    missing_at: Option<f64>,
    created_at: i64,
    item_count: i64,
    /// Pinyin / search haystack (Python `list_artists` adds this for UI search).
    search_text: String,
}

#[derive(Clone, Serialize, Debug)]
struct ArtistDetailRow {
    id: i64,
    name: String,
    path: String,
    missing: i64,
    missing_at: Option<f64>,
    created_at: i64,
}

/// Historical FastAPI contract: bare JSON **array** of artists (not `{artists:[]}`).
/// Static UI does `state.artists = asArray(await API.get('/api/artists'))`.
struct CachedArtists {
    response: Arc<Value>,
    serialized: Bytes,
    cached_at: Instant,
    epoch: u64,
}

struct ArtistsCache {
    slot: Mutex<Option<CachedArtists>>,
    loading: Mutex<()>,
    epoch: AtomicU64,
}

impl ArtistsCache {
    const fn new() -> Self {
        Self {
            slot: Mutex::new(None),
            loading: Mutex::new(()),
            epoch: AtomicU64::new(1),
        }
    }

    fn invalidate(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut guard) = self.slot.lock() {
            *guard = None;
        }
    }

    fn get_or_load_entry(&self, conn: &Connection) -> Result<(Arc<Value>, Bytes)> {
        let epoch = self.epoch.load(Ordering::Acquire);
        if let Ok(guard) = self.slot.lock() {
            if let Some(cached) = &*guard {
                if cached.epoch == epoch && cached.cached_at.elapsed() < ARTISTS_CACHE_TTL {
                    return Ok((Arc::clone(&cached.response), cached.serialized.clone()));
                }
            }
        }
        // Single-flight rebuild guard: prevents thundering-herd 755k-row scans
        // right after cache invalidation or TTL expiry.
        let _load_guard = self.loading.lock().unwrap_or_else(|e| e.into_inner());
        let epoch = self.epoch.load(Ordering::Acquire);
        if let Ok(guard) = self.slot.lock() {
            if let Some(cached) = &*guard {
                if cached.epoch == epoch && cached.cached_at.elapsed() < ARTISTS_CACHE_TTL {
                    return Ok((Arc::clone(&cached.response), cached.serialized.clone()));
                }
            }
        }
        let rows = list_artists(conn)?;
        let serialized = Bytes::from(serde_json::to_vec(&rows)?);
        let res = Arc::new(json!(rows));
        if let Ok(mut guard) = self.slot.lock() {
            if self.epoch.load(Ordering::Acquire) == epoch {
                *guard = Some(CachedArtists {
                    response: Arc::clone(&res),
                    serialized: serialized.clone(),
                    cached_at: Instant::now(),
                    epoch,
                });
            }
        }
        Ok((res, serialized))
    }

    fn get_or_load(&self, conn: &Connection) -> Result<Arc<Value>> {
        self.get_or_load_entry(conn).map(|(value, _)| value)
    }

    fn get_or_load_bytes(&self, conn: &Connection) -> Result<Bytes> {
        self.get_or_load_entry(conn).map(|(_, bytes)| bytes)
    }
}

static ARTISTS_CACHE: ArtistsCache = ArtistsCache::new();
static ARTIST_SEARCH_TEXT_CACHE: OnceLock<Mutex<std::collections::HashMap<String, String>>> =
    OnceLock::new();
const ARTISTS_CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_ARTIST_SEARCH_TEXT_CACHE: usize = 4096;

fn cached_artist_search_text(name: &str) -> String {
    let mutex =
        ARTIST_SEARCH_TEXT_CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    if let Ok(guard) = mutex.lock() {
        if let Some(cached) = guard.get(name) {
            return cached.clone();
        }
    }
    let computed = search_text_for_values(&[name]);
    if let Ok(mut guard) = mutex.lock() {
        if guard.len() >= MAX_ARTIST_SEARCH_TEXT_CACHE {
            guard.clear();
        }
        guard.insert(name.to_string(), computed.clone());
    }
    computed
}

pub fn invalidate_artists_cache() {
    crate::db::bump_db_write_generation();
    ARTISTS_CACHE.invalidate();
}

pub fn artists_response_cached(conn: &Connection) -> Result<Arc<Value>> {
    {
        ARTISTS_CACHE.get_or_load(conn)
    }
}

pub fn artists_response_bytes(conn: &Connection) -> Result<Bytes> {
    {
        ARTISTS_CACHE.get_or_load_bytes(conn)
    }
}

pub fn artists_response(conn: &Connection) -> Result<Arc<Value>> {
    {
        artists_response_cached(conn)
    }
}

pub fn artist_detail_response(conn: &Connection, artist_id: i64) -> Result<Value> {
    Ok(json!({ "artist": get_artist_detail(conn, artist_id)? }))
}

fn list_artists(conn: &Connection) -> Result<Vec<ArtistRow>> {
    const FAST_SQL: &str = "
        SELECT a.id, a.name, a.path, a.missing, a.missing_at, a.created_at,
               COALESCE(c.visible_count, 0) AS item_count
        FROM artists a
        LEFT JOIN artist_item_counts c ON c.artist_id = a.id
        WHERE a.missing = 0
        ";
    const FALLBACK_SQL: &str = "
        SELECT a.id, a.name, a.path, a.missing, a.missing_at, a.created_at,
               COUNT(i.id) AS item_count
        FROM artists a
        LEFT JOIN items i ON i.artist_id = a.id
            AND i.missing = 0
            AND (i.media_type IN ('image', 'video', 'source', 'archive', 'text') OR i.is_archive = 1)
        WHERE a.missing = 0
        GROUP BY a.id
        ";
    let mut stmt = match conn.prepare_cached(FAST_SQL) {
        Ok(stmt) => stmt,
        Err(err) if crate::db::is_missing_aux_table_error(&err, "artist_item_counts") => {
            conn.prepare_cached(FALLBACK_SQL)?
        }
        Err(err) => return Err(err.into()),
    };
    let mut artists = stmt
        .query_map([], |row| {
            let name: String = row.get(1)?;
            let search_text = cached_artist_search_text(&name);
            Ok(ArtistRow {
                id: row.get(0)?,
                name,
                path: row.get(2)?,
                missing: row.get(3)?,
                missing_at: row.get(4)?,
                created_at: row.get(5)?,
                item_count: row.get(6)?,
                search_text,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    artists.sort_by(|left, right| natural_compare(&left.name, &right.name));
    Ok(artists)
}

fn get_artist_detail(conn: &Connection, artist_id: i64) -> Result<Option<ArtistDetailRow>> {
    query_opt(
        conn,
        "SELECT id, name, path, missing, missing_at, created_at FROM artists WHERE id=?",
        [artist_id],
        |row| {
            Ok(ArtistDetailRow {
                id: row.get(0)?,
                name: row.get(1)?,
                path: row.get(2)?,
                missing: row.get(3)?,
                missing_at: row.get(4)?,
                created_at: row.get(5)?,
            })
        },
    )
}

#[derive(Clone, Serialize, Debug)]
struct ArtistReferenceRow {
    id: i64,
    artist_id: i64,
    item_id: Option<i64>,
    style_group: String,
    dino_embedding_dim: Option<i64>,
    wd14_embedding_dim: Option<i64>,
    embedding_model_variant: String,
    embedding_updated_at: Option<f64>,
    created_at: f64,
    artist_name: String,
    file_path: Option<String>,
    file_name: Option<String>,
    file_size: Option<i64>,
    file_mtime: Option<f64>,
    media_type: Option<String>,
    is_archive: Option<i64>,
}

pub fn artist_references_response(
    conn: &Connection,
    artist_id: i64,
    limit: Option<i64>,
) -> Result<Value> {
    let limit = limit.unwrap_or(200).clamp(1, 500);
    let references = query_vec(
        conn,
        "SELECT ar.id, ar.artist_id, ar.item_id, ar.style_group,
                ar.dino_embedding_dim, ar.wd14_embedding_dim, ar.embedding_model_variant,
                ar.embedding_updated_at, ar.created_at, a.name AS artist_name,
                i.file_path, i.file_name, i.file_size, i.file_mtime, i.media_type, i.is_archive
         FROM artist_references ar
         JOIN artists a ON a.id = ar.artist_id
         LEFT JOIN items i ON i.id = ar.item_id
         WHERE ar.artist_id=?
         ORDER BY ar.id DESC
         LIMIT ?",
        params![artist_id, limit],
        |row| {
            Ok(ArtistReferenceRow {
                id: row.get(0)?,
                artist_id: row.get(1)?,
                item_id: row.get(2)?,
                style_group: row.get(3)?,
                dino_embedding_dim: row.get(4)?,
                wd14_embedding_dim: row.get(5)?,
                embedding_model_variant: row.get(6)?,
                embedding_updated_at: row.get(7)?,
                created_at: row.get(8)?,
                artist_name: row.get(9)?,
                file_path: row.get(10)?,
                file_name: row.get(11)?,
                file_size: row.get(12)?,
                file_mtime: row.get(13)?,
                media_type: row.get(14)?,
                is_archive: row.get(15)?,
            })
        },
    )
    .context("list artist references")?;
    Ok(json!({ "references": references }))
}

#[derive(Clone, Serialize, Debug)]
struct ArtistReferenceScore {
    artist_id: i64,
    artist_name: String,
    dino_score: f64,
    wd14_score: f64,
    fused_score: f64,
    matched_ref_id: i64,
    matched_ref_item_id: Option<i64>,
}

pub fn artist_reference_scores_response(
    conn: &Connection,
    query_dino: &[f32],
    query_wd14: &[f32],
    dino_weight: f64,
    wd14_weight: f64,
    limit: Option<i64>,
) -> Result<Value> {
    if query_dino.is_empty() || query_wd14.is_empty() {
        return Err(anyhow!("query embeddings must be non-empty"));
    }
    if query_dino.iter().any(|v| !v.is_finite()) || query_wd14.iter().any(|v| !v.is_finite()) {
        return Err(anyhow!("query embeddings must contain only finite values"));
    }
    if !dino_weight.is_finite() || !wd14_weight.is_finite() {
        return Err(anyhow!("weights must be finite"));
    }
    let mut best_by_artist: HashMap<i64, ArtistReferenceScore> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT ar.id, ar.artist_id, a.name, ar.item_id,
                ar.dino_embedding, ar.dino_embedding_dim,
                ar.wd14_embedding, ar.wd14_embedding_dim
         FROM artist_references ar
         JOIN artists a ON a.id = ar.artist_id
         WHERE ar.dino_embedding IS NOT NULL AND ar.wd14_embedding IS NOT NULL
         ORDER BY a.name COLLATE NOCASE, ar.id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let (Some(dino_dim), Some(wd14_dim)) =
            (row.get::<_, Option<i64>>(5)?, row.get::<_, Option<i64>>(7)?)
        else {
            continue;
        };
        if dino_dim as usize != query_dino.len() || wd14_dim as usize != query_wd14.len() {
            continue;
        }
        let dino_blob: Vec<u8> = row.get(4)?;
        let wd14_blob: Vec<u8> = row.get(6)?;
        let (Some(dino_score), Some(wd14_score)) = (
            dot_f32_blob(query_dino, &dino_blob),
            dot_f32_blob(query_wd14, &wd14_blob),
        ) else {
            continue;
        };
        let artist_id: i64 = row.get(1)?;
        let fused_score = (dino_weight * dino_score) + (wd14_weight * wd14_score);
        if best_by_artist
            .get(&artist_id)
            .is_some_and(|cur| cur.fused_score >= fused_score)
        {
            continue;
        }
        best_by_artist.insert(
            artist_id,
            ArtistReferenceScore {
                artist_id,
                artist_name: row.get(2)?,
                dino_score,
                wd14_score,
                fused_score,
                matched_ref_id: row.get(0)?,
                matched_ref_item_id: row.get(3)?,
            },
        );
    }

    let mut scores: Vec<_> = best_by_artist.into_values().collect();
    scores.sort_by(|left, right| {
        right
            .fused_score
            .partial_cmp(&left.fused_score)
            .unwrap_or(CmpOrdering::Equal)
            .then_with(|| {
                left.artist_name
                    .to_lowercase()
                    .cmp(&right.artist_name.to_lowercase())
            })
    });
    if let Some(limit) = limit {
        if limit >= 0 {
            scores.truncate(limit as usize);
        }
    }
    Ok(json!({ "scores": scores }))
}

fn dot_f32_blob(query: &[f32], blob: &[u8]) -> Option<f64> {
    if !blob.len().is_multiple_of(4) || blob.len() / 4 != query.len() {
        return None;
    }
    let dot: f32 = query
        .iter()
        .zip(blob.as_chunks::<4>().0)
        .map(|(&q, &chunk)| q * f32::from_le_bytes(chunk))
        .sum();
    Some(dot as f64)
}

// ---------------------------------------------------------------------------
// Artist stats (materialized fast path with fallback)
// ---------------------------------------------------------------------------

static ARTIST_STATS_CACHE: crate::db::EpochValueCache = crate::db::EpochValueCache::new(30, 256);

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
    ARTIST_STATS_CACHE.get_or_try_insert(artist_id, || {
        let (total, videos, sources, archives, untagged, undated, inbox, favorites) =
            query_artist_item_counts(conn, artist_id)?;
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
    })
}

#[allow(clippy::type_complexity)]
fn query_artist_item_counts(
    conn: &Connection,
    artist_id: i64,
) -> Result<(i64, i64, i64, i64, i64, i64, i64, i64)> {
    const FAST_SQL: &str = "
        SELECT visible_count, video_count, source_count, archive_count,
               visible_count - tagged_count, undated_count,
               visible_count - organized_count, favorite_count
        FROM artist_item_counts WHERE artist_id = ?";
    match conn.prepare_cached(FAST_SQL) {
        Ok(mut stmt) => {
            let row = stmt
                .query_row([artist_id], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                })
                .optional()
                .context("read materialized artist item stats")?;
            return Ok(row.unwrap_or((0, 0, 0, 0, 0, 0, 0, 0)));
        }
        Err(err) if crate::db::is_missing_aux_table_error(&err, "artist_item_counts") => {}
        Err(err) => return Err(err).context("prepare materialized artist item stats"),
    }

    let (total, videos, sources, archives, untagged, undated, inbox) = conn
        .prepare_cached(
            "WITH item_flags AS MATERIALIZED (
                SELECT media_type, is_archive,
                    CASE WHEN media_type IN ('image', 'video', 'source', 'archive', 'text') OR is_archive=1 THEN 1 ELSE 0 END AS is_visible,
                    CASE WHEN (media_type IN ('image', 'video', 'source', 'archive', 'text') OR is_archive=1)
                        THEN EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id = items.id) ELSE 1 END AS has_tag,
                    CASE WHEN COALESCE(manual_date, '') = '' AND COALESCE(detected_date, '') = '' AND (COALESCE(date, '') = '' OR substr(date, 1, 4) = '0000')
                        THEN 1 ELSE 0 END AS missing_date,
                    CASE WHEN COALESCE(folder_name, '') = '' THEN 1 ELSE 0 END AS empty_folder
                FROM items WHERE artist_id=? AND missing=0
            )
            SELECT
                COALESCE(SUM(is_visible), 0),
                COALESCE(SUM(CASE WHEN media_type='video' AND is_archive=0 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN media_type='source' AND is_archive=0 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN is_archive=1 OR media_type='archive' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN is_visible=1 AND has_tag=0 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN is_visible=1 AND missing_date=1 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN is_visible=1 AND (has_tag=0 OR missing_date=1 OR empty_folder=1) THEN 1 ELSE 0 END), 0)
            FROM item_flags",
        )
        .context("prepare artist item stats")?
        .query_row([artist_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })
        .context("count artist items")?;
    let favorites: i64 = conn
        .prepare_cached(
            "SELECT COUNT(*) FROM item_favorites f
             JOIN items i ON i.id = f.item_id WHERE i.artist_id=? AND i.missing=0",
        )
        .context("prepare artist favorites count")?
        .query_row([artist_id], |r| r.get(0))
        .context("count artist favorites")?;
    Ok((
        total, videos, sources, archives, untagged, undated, inbox, favorites,
    ))
}

fn cached_archive_roots() -> MediaRoots {
    {
        static ROOTS: OnceLock<MediaRoots> = OnceLock::new();
        ROOTS
            .get_or_init(crate::media_roots::env_media_roots)
            .clone()
    }
}

fn count_extractable_artist_archives(conn: &Connection, artist_id: i64) -> Result<i64> {
    let mut stmt = conn.prepare_cached(
        "SELECT file_path, file_name, file_size, file_mtime
         FROM items WHERE artist_id=? AND missing=0 AND (media_type='archive' OR is_archive=1)",
    )?;
    let mut lazy_roots: Option<MediaRoots> = None;
    let mut count = 0i64;
    let mut rows = stmt.query([artist_id])?;
    while let Some(row) = rows.next()? {
        let roots = lazy_roots.get_or_insert_with(cached_archive_roots);
        if crate::archive_ops::is_extractable_archive_with_roots(
            row.get_ref(0)?.as_str()?,
            row.get_ref(1)?.as_str()?,
            row.get(2)?,
            row.get(3)?,
            Some(roots),
        ) {
            count += 1;
        }
    }
    Ok(count)
}

fn list_stats_tags(conn: &Connection, artist_id: i64) -> Result<Vec<StatsTagRow>> {
    const FAST_SQL: &str = "
        SELECT t.id, t.name, t.sort_order, COALESCE(tc.visible_count, 0)
        FROM tags t LEFT JOIN tag_item_counts tc ON tc.tag_id = t.id WHERE t.artist_id=?";
    const FALLBACK_SQL: &str = "
        SELECT t.id, t.name, t.sort_order, COUNT(i.id)
        FROM tags t
        LEFT JOIN item_tags it ON it.tag_id = t.id
        LEFT JOIN items i ON i.id = it.item_id
            AND i.missing=0
            AND (i.media_type IN ('image', 'video', 'source', 'archive', 'text') OR i.is_archive=1)
        WHERE t.artist_id=? GROUP BY t.name";
    let mut stmt = match conn.prepare_cached(FAST_SQL) {
        Ok(stmt) => stmt,
        Err(err) if crate::db::is_missing_aux_table_error(&err, "tag_item_counts") => {
            conn.prepare_cached(FALLBACK_SQL)?
        }
        Err(err) => return Err(err.into()),
    };
    let mut tags = stmt
        .query_map([artist_id], |r| {
            let name: String = r.get(1)?;
            let search_text = crate::pinyin_search::cached_pinyin_search_text(&name);
            Ok(StatsTagRow {
                id: r.get(0)?,
                name,
                search_text,
                sort_order: r.get(2)?,
                count: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    tags.sort_by(|l, r| {
        crate::tags::compare_tag_order(l.sort_order, &l.name, r.sort_order, &r.name)
    });
    Ok(tags)
}

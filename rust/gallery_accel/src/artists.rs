use anyhow::Result;
use bytes::Bytes;
use rusqlite::Connection;
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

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

pub(crate) fn artists_response_bytes(conn: &Connection) -> Result<Bytes> {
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
    let mut stmt = conn.prepare_cached(
        "
        SELECT a.id, a.name, a.path, a.missing, a.missing_at, a.created_at,
               COUNT(i.id) AS item_count
        FROM artists a
        LEFT JOIN items i ON i.artist_id = a.id
            AND i.missing = 0
            AND (i.media_type IN ('image', 'video', 'source', 'archive', 'text') OR i.is_archive = 1)
        WHERE a.missing = 0
        GROUP BY a.id
        ",
    )?;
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
    let mut stmt = conn.prepare_cached(
        "
        SELECT id, name, path, missing, missing_at, created_at
        FROM artists
        WHERE id=?
        ",
    )?;
    let mut rows = stmt.query([artist_id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    Ok(Some(ArtistDetailRow {
        id: row.get(0)?,
        name: row.get(1)?,
        path: row.get(2)?,
        missing: row.get(3)?,
        missing_at: row.get(4)?,
        created_at: row.get(5)?,
    }))
}

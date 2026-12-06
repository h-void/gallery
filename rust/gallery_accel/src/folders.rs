use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::Connection;
use serde_json::{json, Value};

use crate::folder_paths::get_artist_path;
use crate::folder_tree::{new_folder_node, FolderTreeAccumulator};

struct CachedArtistFolders {
    response: Value,
    cached_at: Instant,
    epoch: u64,
}

static ARTIST_FOLDERS_CACHE: OnceLock<Mutex<HashMap<i64, CachedArtistFolders>>> = OnceLock::new();
const ARTIST_FOLDERS_CACHE_TTL: Duration = Duration::from_secs(30);
const MAX_ARTIST_FOLDERS_CACHE: usize = 256;

pub fn folders_response(conn: &Connection, artist_id: i64) -> Result<Value> {
    let epoch = crate::db::db_write_generation();
    {
        let cache = ARTIST_FOLDERS_CACHE.get_or_init(|| Mutex::new(HashMap::with_capacity(64)));
        if let Ok(guard) = cache.lock() {
            if let Some(entry) = guard.get(&artist_id) {
                if entry.epoch == epoch && entry.cached_at.elapsed() < ARTIST_FOLDERS_CACHE_TTL {
                    return Ok(entry.response.clone());
                }
            }
        }
    }

    let Some(artist_path) = get_artist_path(conn, artist_id)? else {
        return Ok(json!(new_folder_node("", "全部文件夹", 0)));
    };
    // Stream file_path directly from SQLite via borrowed `&str` refs without
    // allocating a 50k-150k `Vec<String>` just to extract directory prefixes.
    let mut stmt = conn.prepare_cached(
        "
        SELECT file_path FROM items
        WHERE artist_id=? AND missing=0
          AND (media_type IN ('image', 'video', 'source', 'archive', 'text') OR is_archive=1)
        ORDER BY file_path
        ",
    )?;
    let mut acc = FolderTreeAccumulator::new(&artist_path);
    let mut rows = stmt.query([artist_id])?;
    while let Some(row) = rows.next()? {
        let file_path = row.get_ref(0)?.as_str()?;
        acc.push_path(file_path);
    }
    let response = json!(acc.finish());

    {
        let cache = ARTIST_FOLDERS_CACHE.get_or_init(|| Mutex::new(HashMap::with_capacity(64)));
        if let Ok(mut guard) = cache.lock() {
            if crate::db::db_write_generation() == epoch {
                if guard.len() >= MAX_ARTIST_FOLDERS_CACHE {
                    guard.clear();
                }
                guard.insert(
                    artist_id,
                    CachedArtistFolders {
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

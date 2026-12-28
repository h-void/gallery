//! Cross-artist ordered virtual pools (`pools` + `pool_items`).
//!
//! Safety & privacy invariants:
//! - Virtual pools store pure database relationships across arbitrary artists;
//!   `delete_pool` and `remove_item_from_pool` NEVER delete or modify `items`
//!   rows or files on disk.
//! - Read queries (`list_pools`, `get_pool`, `get_pools_for_item`) strictly
//!   enforce server-side SFW privacy filters (`crate::sfw_filter`) on both item
//!   lists, counts, and cover thumbnails, and degrade gracefully on read-only
//!   databases where the pool tables do not exist yet.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result};
use rusqlite::{
    params, params_from_iter, types::Value as SqlValue, Connection, Transaction,
    TransactionBehavior,
};
use serde::{Deserialize, Deserializer, Serialize};

use crate::db::{query_opt, query_vec, sql_placeholders, table_exists, utc_now_iso};
use crate::item_detail::effective_display_date;
use crate::sfw_filter::{load_sfw_settings, sfw_item_allowed_sql_for_conn, SfwSettings};
use crate::tag_taxonomy::ensure_taxonomy_pools_tables;

const MAX_POOL_NAME_LEN: usize = 200;
const MAX_POOL_DESC_LEN: usize = 4000;
const SQL_IN_CHUNK_SIZE: usize = 450;
const MAX_POOL_BATCH_ITEMS: usize = crate::MAX_BATCH_ITEM_LIMIT as usize;

/// Structured domain error for virtual pools carrying an HTTP status code.
pub type PoolError = crate::db::ClientError;

fn bad_request(msg: impl Into<String>) -> anyhow::Error {
    PoolError::bad_request(msg).into()
}

fn not_found(msg: impl Into<String>) -> anyhow::Error {
    PoolError::not_found(msg).into()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PoolCoverInfo {
    pub item_id: i64,
    pub artist_id: i64,
    pub artist_name: String,
    pub file_path: String,
    pub file_name: String,
    pub media_type: String,
    pub width: i64,
    pub height: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PoolSummary {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub cover_item_id: Option<i64>,
    pub effective_cover_item_id: Option<i64>,
    pub cover: Option<PoolCoverInfo>,
    pub item_count: usize,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PoolItemDetail {
    pub item_id: i64,
    pub id: i64,
    pub position: i64,
    pub added_at: String,
    pub artist_id: i64,
    pub artist_name: String,
    pub file_path: String,
    pub file_name: String,
    pub file_size: i64,
    pub folder_name: String,
    pub date: String,
    pub display_date: String,
    pub media_type: String,
    pub is_archive: i64,
    pub width: i64,
    pub height: i64,
    pub favorite: bool,
    pub stars: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PoolDetail {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub cover_item_id: Option<i64>,
    pub effective_cover_item_id: Option<i64>,
    pub cover: Option<PoolCoverInfo>,
    pub item_count: usize,
    pub created_at: String,
    pub updated_at: String,
    pub items: Vec<PoolItemDetail>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PoolItemMembership {
    pub pool_id: i64,
    pub id: i64,
    pub name: String,
    pub description: String,
    pub position: i64,
    pub added_at: String,
    pub item_count: usize,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CreatePoolRequest {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub cover_item_id: Option<i64>,
    #[serde(default)]
    pub item_ids: Vec<i64>,
}

fn deserialize_double_option_i64<'de, D>(deserializer: D) -> Result<Option<Option<i64>>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Some(Option::<i64>::deserialize(deserializer)?))
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdatePoolRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// `None` = unchanged; `Some(None)` or `Some(Some(0))` = clear custom cover;
    /// `Some(Some(id))` = pin custom cover item.
    #[serde(default, deserialize_with = "deserialize_double_option_i64")]
    pub cover_item_id: Option<Option<i64>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeletePoolResult {
    pub deleted: bool,
    pub pool_id: i64,
    pub removed_item_links: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct AddPoolItemsResult {
    pub pool_id: i64,
    pub added_count: usize,
    pub already_present_count: usize,
    pub missing_item_ids: Vec<i64>,
    pub item_count: usize,
    pub pool: PoolDetail,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemovePoolItemResult {
    pub pool_id: i64,
    pub item_id: i64,
    pub removed: bool,
    pub item_count: usize,
}

fn validate_pool_name(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(bad_request("pool name must not be empty"));
    }
    if trimmed.chars().count() > MAX_POOL_NAME_LEN {
        return Err(bad_request(format!(
            "pool name exceeds maximum length of {MAX_POOL_NAME_LEN} characters"
        )));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(bad_request("pool name must not contain control characters"));
    }
    Ok(trimmed.to_string())
}

fn validate_pool_description(raw: Option<&str>) -> Result<String> {
    let desc = raw.unwrap_or("").trim();
    if desc.chars().count() > MAX_POOL_DESC_LEN {
        return Err(bad_request(format!(
            "pool description exceeds maximum length of {MAX_POOL_DESC_LEN} characters"
        )));
    }
    Ok(desc.to_string())
}

fn require_positive_id(id: i64, field: &str) -> Result<()> {
    if id <= 0 {
        return Err(bad_request(format!("{field} must be positive")));
    }
    Ok(())
}

fn dedup_positive_ids(ids: &[i64], field: &str) -> Result<Vec<i64>> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        if id <= 0 {
            return Err(bad_request(format!(
                "all {field} must be positive integers"
            )));
        }
        if seen.insert(id) {
            out.push(id);
        }
    }
    Ok(out)
}

fn fetch_existing_item_ids(conn: &Connection, ids: &[i64]) -> Result<HashSet<i64>> {
    let mut existing = HashSet::with_capacity(ids.len());
    for chunk in ids.chunks(SQL_IN_CHUNK_SIZE) {
        let sql = format!(
            "SELECT id FROM items WHERE id IN ({})",
            sql_placeholders(chunk.len())
        );
        existing.extend(query_vec(
            conn,
            &sql,
            params_from_iter(chunk.iter()),
            |r| r.get::<_, i64>(0),
        )?);
    }
    Ok(existing)
}

fn verify_cover_item_exists(conn: &Connection, cover_item_id: i64) -> Result<()> {
    require_positive_id(cover_item_id, "cover_item_id")?;
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1)",
        params![cover_item_id],
        |r| r.get(0),
    )?;
    if !exists {
        return Err(not_found(format!("cover item {cover_item_id} not found")));
    }
    Ok(())
}

fn sfw_clause_for(conn: &Connection, sfw: &SfwSettings) -> (String, Vec<SqlValue>) {
    if sfw.enabled {
        sfw_item_allowed_sql_for_conn(conn, "i", sfw)
    } else {
        ("1 = 1".to_string(), Vec::new())
    }
}

fn map_pool_cover(r: &rusqlite::Row<'_>) -> rusqlite::Result<PoolCoverInfo> {
    Ok(PoolCoverInfo {
        item_id: r.get(0)?,
        artist_id: r.get(1)?,
        artist_name: r.get(2)?,
        file_path: r.get(3)?,
        file_name: r.get(4)?,
        media_type: r.get(5)?,
        width: r.get(6)?,
        height: r.get(7)?,
    })
}

fn cover_from_item(item: &PoolItemDetail) -> PoolCoverInfo {
    PoolCoverInfo {
        item_id: item.item_id,
        artist_id: item.artist_id,
        artist_name: item.artist_name.clone(),
        file_path: item.file_path.clone(),
        file_name: item.file_name.clone(),
        media_type: item.media_type.clone(),
        width: item.width,
        height: item.height,
    }
}

fn fetch_cover_info_if_visible(
    conn: &Connection,
    item_id: i64,
    sfw: &SfwSettings,
) -> Result<Option<PoolCoverInfo>> {
    let (sfw_clause, mut bind) = sfw_clause_for(conn, sfw);
    bind.insert(0, SqlValue::Integer(item_id));
    let sql = format!(
        "SELECT i.id, i.artist_id, COALESCE(a.name, ''), i.file_path, i.file_name,
                i.media_type, COALESCE(i.width, 0), COALESCE(i.height, 0)
         FROM items i
         LEFT JOIN artists a ON a.id = i.artist_id
         WHERE i.id = ? AND i.missing = 0 AND {sfw_clause}
         LIMIT 1"
    );
    query_opt(conn, &sql, params_from_iter(bind), map_pool_cover)
}

fn fetch_first_visible_pool_cover(
    conn: &Connection,
    pool_id: i64,
    sfw: &SfwSettings,
) -> Result<Option<PoolCoverInfo>> {
    let (sfw_clause, mut bind) = sfw_clause_for(conn, sfw);
    bind.insert(0, SqlValue::Integer(pool_id));
    let sql = format!(
        "SELECT i.id, i.artist_id, COALESCE(a.name, ''), i.file_path, i.file_name,
                i.media_type, COALESCE(i.width, 0), COALESCE(i.height, 0)
         FROM pool_items pi
         JOIN items i ON i.id = pi.item_id
         LEFT JOIN artists a ON a.id = i.artist_id
         WHERE pi.pool_id = ? AND i.missing = 0 AND {sfw_clause}
         ORDER BY pi.position ASC, pi.item_id ASC
         LIMIT 1"
    );
    query_opt(conn, &sql, params_from_iter(bind), map_pool_cover)
}

fn load_visible_pool_counts(conn: &Connection, sfw: &SfwSettings) -> Result<HashMap<i64, usize>> {
    let (sfw_clause, bind) = sfw_clause_for(conn, sfw);
    let sql = format!(
        "SELECT pi.pool_id, COUNT(*)
         FROM pool_items pi
         JOIN items i ON i.id = pi.item_id
         WHERE i.missing = 0 AND {sfw_clause}
         GROUP BY pi.pool_id"
    );
    Ok(query_vec(conn, &sql, params_from_iter(bind), |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?.max(0) as usize))
    })?
    .into_iter()
    .collect())
}

fn pool_tables_exist(conn: &Connection) -> Result<bool> {
    Ok(table_exists(conn, "pools")? && table_exists(conn, "pool_items")?)
}

fn fetch_pool_item_ids(conn: &Connection, pool_id: i64) -> Result<Vec<i64>> {
    query_vec(
        conn,
        "SELECT item_id FROM pool_items WHERE pool_id = ?1 ORDER BY position ASC, item_id ASC",
        params![pool_id],
        |r| r.get(0),
    )
}

fn reindex_pool_positions(tx: &Transaction<'_>, pool_id: i64, item_ids: &[i64]) -> Result<()> {
    let mut update_stmt = tx.prepare_cached(
        "UPDATE pool_items SET position = ?1 WHERE pool_id = ?2 AND item_id = ?3",
    )?;
    for (pos, &item_id) in item_ids.iter().enumerate() {
        update_stmt.execute(params![pos as i64, pool_id, item_id])?;
    }
    Ok(())
}

type PoolHeader = (i64, String, String, Option<i64>, String, String);

fn map_pool_header(r: &rusqlite::Row<'_>) -> rusqlite::Result<PoolHeader> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
    ))
}

/// List all virtual pools with visible item counts and cover item info.
/// Read-only safe and SFW-aware.
pub fn list_pools(conn: &Connection) -> Result<Vec<PoolSummary>> {
    if !pool_tables_exist(conn)? {
        return Ok(Vec::new());
    }
    let sfw = load_sfw_settings(conn)?;
    let counts = load_visible_pool_counts(conn, &sfw)?;
    let headers = query_vec(
        conn,
        "SELECT id, name, description, cover_item_id, created_at, updated_at
         FROM pools
         ORDER BY updated_at DESC, id DESC",
        [],
        map_pool_header,
    )?;

    let mut out = Vec::with_capacity(headers.len());
    for (id, name, description, cover_item_id, created_at, updated_at) in headers {
        let item_count = counts.get(&id).copied().unwrap_or(0);
        let pinned = match cover_item_id {
            Some(cid) => fetch_cover_info_if_visible(conn, cid, &sfw)?,
            None => None,
        };
        let cover = match pinned {
            Some(info) => Some(info),
            None => fetch_first_visible_pool_cover(conn, id, &sfw)?,
        };
        let effective_cover_item_id = cover.as_ref().map(|c| c.item_id);
        out.push(PoolSummary {
            id,
            name,
            description,
            cover_item_id,
            effective_cover_item_id,
            cover,
            item_count,
            created_at,
            updated_at,
        });
    }
    Ok(out)
}

/// Fetch one virtual pool with its ordered (`position ASC`) cross-artist item list.
/// Automatically enforces server-side SFW privacy filtering and degrades cleanly
/// on read-only databases without pool tables.
pub fn get_pool(conn: &Connection, pool_id: i64) -> Result<Option<PoolDetail>> {
    if pool_id <= 0 || !pool_tables_exist(conn)? {
        return Ok(None);
    }
    let Some((id, name, description, cover_item_id, created_at, updated_at)) = query_opt(
        conn,
        "SELECT id, name, description, cover_item_id, created_at, updated_at FROM pools WHERE id = ?1",
        params![pool_id],
        map_pool_header,
    )?
    else {
        return Ok(None);
    };

    let sfw = load_sfw_settings(conn)?;
    let (sfw_clause, mut bind) = sfw_clause_for(conn, &sfw);
    bind.insert(0, SqlValue::Integer(id));

    let fav_expr = if table_exists(conn, "item_favorites")? {
        "EXISTS(SELECT 1 FROM item_favorites f WHERE f.item_id = i.id)"
    } else {
        "0"
    };
    let stars_expr = if table_exists(conn, "item_ratings")? {
        "COALESCE((SELECT r.stars FROM item_ratings r WHERE r.item_id = i.id), 0)"
    } else {
        "0"
    };

    let sql = format!(
        "SELECT pi.item_id, pi.position, pi.added_at,
                i.artist_id, COALESCE(a.name, ''), i.file_path, i.file_name,
                COALESCE(i.file_size, 0), COALESCE(i.folder_name, ''),
                COALESCE(i.date, ''), COALESCE(i.detected_date, ''), i.manual_date,
                COALESCE(i.media_type, 'image'), COALESCE(i.is_archive, 0),
                COALESCE(i.width, 0), COALESCE(i.height, 0),
                {fav_expr} AS favorite,
                {stars_expr} AS stars
         FROM pool_items pi
         JOIN items i ON i.id = pi.item_id
         LEFT JOIN artists a ON a.id = i.artist_id
         WHERE pi.pool_id = ? AND i.missing = 0 AND {sfw_clause}
         ORDER BY pi.position ASC, pi.item_id ASC"
    );
    let items = query_vec(conn, &sql, params_from_iter(bind), |r| {
        let item_id: i64 = r.get(0)?;
        let legacy_date: String = r.get(9)?;
        let detected_date: String = r.get(10)?;
        let manual_date: Option<String> = r.get(11)?;
        let display_date =
            effective_display_date(&detected_date, manual_date.as_deref(), &legacy_date);
        let stars: i64 = r.get(17)?;
        Ok(PoolItemDetail {
            item_id,
            id: item_id,
            position: r.get(1)?,
            added_at: r.get(2)?,
            artist_id: r.get(3)?,
            artist_name: r.get(4)?,
            file_path: r.get(5)?,
            file_name: r.get(6)?,
            file_size: r.get(7)?,
            folder_name: r.get(8)?,
            date: legacy_date,
            display_date,
            media_type: r.get(12)?,
            is_archive: r.get(13)?,
            width: r.get(14)?,
            height: r.get(15)?,
            favorite: r.get(16)?,
            stars: stars.clamp(0, 5),
        })
    })?;

    let pinned = match cover_item_id {
        Some(cid) => fetch_cover_info_if_visible(conn, cid, &sfw)?,
        None => None,
    };
    let cover = pinned.or_else(|| items.first().map(cover_from_item));
    let effective_cover_item_id = cover.as_ref().map(|c| c.item_id);

    Ok(Some(PoolDetail {
        id,
        name,
        description,
        cover_item_id,
        effective_cover_item_id,
        cover,
        item_count: items.len(),
        created_at,
        updated_at,
        items,
    }))
}

/// Create a new virtual pool (optionally pre-populated with cross-artist items).
pub fn create_pool(conn: &Connection, req: &CreatePoolRequest) -> Result<PoolDetail> {
    let name = validate_pool_name(&req.name)?;
    let description = validate_pool_description(req.description.as_deref())?;
    let item_ids = dedup_positive_ids(&req.item_ids, "item_ids")?;
    if item_ids.len() > MAX_POOL_BATCH_ITEMS {
        return Err(bad_request(format!(
            "too many item_ids (max {MAX_POOL_BATCH_ITEMS})"
        )));
    }
    if let Some(cid) = req.cover_item_id {
        verify_cover_item_exists(conn, cid)?;
    }

    ensure_taxonomy_pools_tables(conn)?;
    let existing = if item_ids.is_empty() {
        HashSet::new()
    } else {
        fetch_existing_item_ids(conn, &item_ids)?
    };
    let now = utc_now_iso();

    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("begin create pool")?;
    tx.execute(
        "INSERT INTO pools (name, description, cover_item_id, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![&name, &description, req.cover_item_id, &now, &now],
    )
    .context("insert pool")?;
    let pool_id = tx.last_insert_rowid();

    if !item_ids.is_empty() {
        let mut stmt = tx.prepare_cached(
            "INSERT OR IGNORE INTO pool_items (pool_id, item_id, position, added_at)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        let mut pos = 0i64;
        for &item_id in &item_ids {
            if existing.contains(&item_id) {
                stmt.execute(params![pool_id, item_id, pos, &now])?;
                pos += 1;
            }
        }
    }
    tx.commit().context("commit create pool")?;
    crate::db::bump_db_write_generation();

    get_pool(conn, pool_id)?.ok_or_else(|| anyhow::anyhow!("created pool {pool_id} disappeared"))
}

/// Update a pool's name, description, and/or custom cover item.
/// Returns `Ok(None)` if the pool does not exist.
pub fn update_pool(
    conn: &Connection,
    pool_id: i64,
    req: &UpdatePoolRequest,
) -> Result<Option<PoolDetail>> {
    require_positive_id(pool_id, "pool_id")?;
    if !table_exists(conn, "pools")? {
        return Ok(None);
    }

    let Some((cur_name, cur_desc, cur_cover)) = query_opt(
        conn,
        "SELECT name, description, cover_item_id FROM pools WHERE id = ?1",
        params![pool_id],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        },
    )?
    else {
        return Ok(None);
    };

    let next_name = match req.name.as_deref() {
        Some(n) => validate_pool_name(n)?,
        None => cur_name,
    };
    let next_desc = match req.description.as_deref() {
        Some(d) => validate_pool_description(Some(d))?,
        None => cur_desc,
    };
    let next_cover = match req.cover_item_id {
        None => cur_cover,
        Some(None) | Some(Some(0)) => None,
        Some(Some(cid)) => {
            verify_cover_item_exists(conn, cid)?;
            Some(cid)
        }
    };

    let now = utc_now_iso();
    conn.execute(
        "UPDATE pools
         SET name = ?1, description = ?2, cover_item_id = ?3, updated_at = ?4
         WHERE id = ?5",
        params![&next_name, &next_desc, next_cover, &now, pool_id],
    )
    .context("update pool")?;
    crate::db::bump_db_write_generation();

    get_pool(conn, pool_id)
}

/// Delete a virtual pool and its `pool_items` links ONLY.
///
/// Never deletes or modifies `items` rows or files on disk.
pub fn delete_pool(conn: &Connection, pool_id: i64) -> Result<Option<DeletePoolResult>> {
    require_positive_id(pool_id, "pool_id")?;
    if !table_exists(conn, "pools")? {
        return Ok(None);
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("begin delete pool")?;
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pools WHERE id = ?1)",
        params![pool_id],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let removed_item_links = if table_exists(&tx, "pool_items")? {
        tx.execute(
            "DELETE FROM pool_items WHERE pool_id = ?1",
            params![pool_id],
        )?
    } else {
        0
    };
    tx.execute("DELETE FROM pools WHERE id = ?1", params![pool_id])?;
    tx.commit().context("commit delete pool")?;
    crate::db::bump_db_write_generation();

    Ok(Some(DeletePoolResult {
        deleted: true,
        pool_id,
        removed_item_links,
    }))
}

/// Append one or more items (from any artists) to an existing pool.
/// Already-present members keep their current positions (idempotent).
pub fn add_items_to_pool(
    conn: &Connection,
    pool_id: i64,
    item_ids: &[i64],
) -> Result<AddPoolItemsResult> {
    require_positive_id(pool_id, "pool_id")?;
    let deduped = dedup_positive_ids(item_ids, "item_ids")?;
    if deduped.is_empty() {
        return Err(bad_request("item_ids must not be empty"));
    }
    if deduped.len() > MAX_POOL_BATCH_ITEMS {
        return Err(bad_request(format!(
            "too many item_ids (max {MAX_POOL_BATCH_ITEMS})"
        )));
    }
    ensure_taxonomy_pools_tables(conn)?;

    let pool_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pools WHERE id = ?1)",
        params![pool_id],
        |r| r.get(0),
    )?;
    if !pool_exists {
        return Err(not_found(format!("pool {pool_id} not found")));
    }

    let existing_items = fetch_existing_item_ids(conn, &deduped)?;
    let (valid_ids, missing_item_ids): (Vec<i64>, Vec<i64>) = deduped
        .into_iter()
        .partition(|id| existing_items.contains(id));

    let now = utc_now_iso();
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("begin add items to pool")?;
    let mut next_pos: i64 = tx.query_row(
        "SELECT COALESCE(MAX(position), -1) + 1 FROM pool_items WHERE pool_id = ?1",
        params![pool_id],
        |r| r.get(0),
    )?;
    let mut added_count = 0usize;
    let mut already_present_count = 0usize;
    {
        let mut insert_stmt = tx.prepare_cached(
            "INSERT OR IGNORE INTO pool_items (pool_id, item_id, position, added_at)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for &item_id in &valid_ids {
            if insert_stmt.execute(params![pool_id, item_id, next_pos, &now])? > 0 {
                added_count += 1;
                next_pos += 1;
            } else {
                already_present_count += 1;
            }
        }
    }
    if added_count > 0 {
        tx.execute(
            "UPDATE pools SET updated_at = ?1 WHERE id = ?2",
            params![&now, pool_id],
        )?;
    }
    tx.commit().context("commit add items to pool")?;
    if added_count > 0 {
        crate::db::bump_db_write_generation();
    }

    let pool =
        get_pool(conn, pool_id)?.ok_or_else(|| not_found(format!("pool {pool_id} not found")))?;
    let item_count = pool.item_count;
    Ok(AddPoolItemsResult {
        pool_id,
        added_count,
        already_present_count,
        missing_item_ids,
        item_count,
        pool,
    })
}

/// Reorder items inside a virtual pool according to `ordered_item_ids`.
///
/// Rejects IDs that are not members of `pool_id`. Any existing members omitted
/// from `ordered_item_ids` (for example, items temporarily hidden while SFW
/// mode is enabled) are preserved in their original relative order after the
/// explicitly ordered prefix.
pub fn reorder_pool_items(
    conn: &Connection,
    pool_id: i64,
    ordered_item_ids: &[i64],
) -> Result<PoolDetail> {
    require_positive_id(pool_id, "pool_id")?;
    let requested = dedup_positive_ids(ordered_item_ids, "item_ids")?;
    ensure_taxonomy_pools_tables(conn)?;

    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("begin reorder pool items")?;
    let pool_exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pools WHERE id = ?1)",
        params![pool_id],
        |r| r.get(0),
    )?;
    if !pool_exists {
        return Err(not_found(format!("pool {pool_id} not found")));
    }

    let current = fetch_pool_item_ids(&tx, pool_id)?;
    let current_set: HashSet<i64> = current.iter().copied().collect();
    if let Some(&bad_id) = requested.iter().find(|id| !current_set.contains(id)) {
        return Err(bad_request(format!(
            "item {bad_id} is not a member of pool {pool_id}"
        )));
    }

    let requested_set: HashSet<i64> = requested.iter().copied().collect();
    let mut final_order = requested;
    final_order.extend(current.into_iter().filter(|id| !requested_set.contains(id)));

    reindex_pool_positions(&tx, pool_id, &final_order)?;
    let now = utc_now_iso();
    tx.execute(
        "UPDATE pools SET updated_at = ?1 WHERE id = ?2",
        params![&now, pool_id],
    )?;
    tx.commit().context("commit reorder pool items")?;
    crate::db::bump_db_write_generation();

    get_pool(conn, pool_id)?.ok_or_else(|| not_found(format!("pool {pool_id} not found")))
}

/// Remove a single item link from a virtual pool (never deletes the item or disk file).
pub fn remove_item_from_pool(
    conn: &Connection,
    pool_id: i64,
    item_id: i64,
) -> Result<RemovePoolItemResult> {
    require_positive_id(pool_id, "pool_id")?;
    require_positive_id(item_id, "item_id")?;
    if !pool_tables_exist(conn)? {
        return Err(not_found(format!("pool {pool_id} not found")));
    }

    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("begin remove item from pool")?;
    let Some(cover_item_id) = query_opt(
        &tx,
        "SELECT cover_item_id FROM pools WHERE id = ?1",
        params![pool_id],
        |r| r.get::<_, Option<i64>>(0),
    )?
    else {
        return Err(not_found(format!("pool {pool_id} not found")));
    };

    let deleted = tx.execute(
        "DELETE FROM pool_items WHERE pool_id = ?1 AND item_id = ?2",
        params![pool_id, item_id],
    )?;

    if deleted > 0 {
        let remaining = fetch_pool_item_ids(&tx, pool_id)?;
        reindex_pool_positions(&tx, pool_id, &remaining)?;
        let now = utc_now_iso();
        let sql = if cover_item_id == Some(item_id) {
            "UPDATE pools SET cover_item_id = NULL, updated_at = ?1 WHERE id = ?2"
        } else {
            "UPDATE pools SET updated_at = ?1 WHERE id = ?2"
        };
        tx.execute(sql, params![&now, pool_id])?;
    }

    tx.commit().context("commit remove item from pool")?;
    if deleted > 0 {
        crate::db::bump_db_write_generation();
    }

    let item_count = get_pool(conn, pool_id)?.map(|p| p.item_count).unwrap_or(0);
    Ok(RemovePoolItemResult {
        pool_id,
        item_id,
        removed: deleted > 0,
        item_count,
    })
}

/// List all virtual pools that contain `item_id`. Read-only safe and SFW-aware.
pub fn get_pools_for_item(conn: &Connection, item_id: i64) -> Result<Vec<PoolItemMembership>> {
    if item_id <= 0 || !pool_tables_exist(conn)? {
        return Ok(Vec::new());
    }
    let sfw = load_sfw_settings(conn)?;
    let counts = load_visible_pool_counts(conn, &sfw)?;
    query_vec(
        conn,
        "SELECT p.id, p.name, p.description, pi.position, pi.added_at
         FROM pool_items pi
         JOIN pools p ON p.id = pi.pool_id
         WHERE pi.item_id = ?1
         ORDER BY p.updated_at DESC, p.id DESC",
        params![item_id],
        |r| {
            let pool_id: i64 = r.get(0)?;
            Ok(PoolItemMembership {
                pool_id,
                id: pool_id,
                name: r.get(1)?,
                description: r.get(2)?,
                position: r.get(3)?,
                added_at: r.get(4)?,
                item_count: counts.get(&pool_id).copied().unwrap_or(0),
            })
        },
    )
}

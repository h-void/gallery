//! Logical image stacks (`quality_dup` and `variant_diff`), deterministic
//! quality scoring (`recommended_keep_id`), and safe quality-best cleanup that
//! merges tags/favorites/character references before routing losers through
//! the existing dual-mode recycle bin.

use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{anyhow, Context, Result};
use axum::http::StatusCode;
use rusqlite::{params, params_from_iter, types::Value as SqlValue, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::db::{query_opt, query_vec, sql_placeholders, ClientError};
use crate::media_roots::MediaRoots;
use crate::media_serve::{delete_item_to_recycle, resolve_allowed_path};
use crate::perceptual_hash::{
    ensure_phash_tables, now_utc_iso, scan_artist_similar_groups, table_exists,
    DEFAULT_QUALITY_DUP_MAX_DIST, DEFAULT_VARIANT_DIFF_MAX_DIST,
};

pub const STACK_KIND_QUALITY_DUP: &str = "quality_dup";
pub const STACK_KIND_VARIANT_DIFF: &str = "variant_diff";
const SQL_IN_CHUNK_SIZE: usize = 450;

pub type StackError = ClientError;

fn bad_request(msg: impl Into<String>) -> anyhow::Error {
    anyhow!(StackError::bad_request(msg))
}
fn not_found(msg: impl Into<String>) -> anyhow::Error {
    anyhow!(StackError::not_found(msg))
}
fn forbidden(msg: impl Into<String>) -> anyhow::Error {
    anyhow!(StackError::forbidden(msg))
}
fn with_status(status: StatusCode, msg: impl Into<String>) -> anyhow::Error {
    anyhow!(StackError::new(status, msg))
}

fn with_immediate_tx<T>(conn: &Connection, f: impl FnOnce() -> Result<T>) -> Result<T> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    match f() {
        Ok(val) => {
            conn.execute_batch("COMMIT")?;
            Ok(val)
        }
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(err)
        }
    }
}

struct StackHeaderRow {
    id: i64,
    artist_id: Option<i64>,
    artist_name: Option<String>,
    kind: String,
    cover_item_id: Option<i64>,
    label: String,
    created_at: String,
    updated_at: String,
}

impl StackHeaderRow {
    fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            artist_id: r.get(1)?,
            artist_name: r.get(2)?,
            kind: r.get(3)?,
            cover_item_id: r.get(4)?,
            label: r.get(5)?,
            created_at: r.get(6)?,
            updated_at: r.get(7)?,
        })
    }
}

struct ActiveItemMeta {
    artist_id: i64,
    file_path: String,
    file_name: String,
    width: i64,
    height: i64,
    file_size: i64,
}

fn insert_stack_members(
    conn: &Connection,
    stack_id: i64,
    item_ids: &[i64],
    cover_item_id: Option<i64>,
) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO item_stack_members (stack_id, item_id, position, role) VALUES (?1, ?2, ?3, ?4)",
    )?;
    for (pos, &item_id) in item_ids.iter().enumerate() {
        let role = if cover_item_id == Some(item_id) {
            "cover"
        } else {
            "member"
        };
        stmt.execute(params![stack_id, item_id, pos as i64, role])?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QualityScore {
    pub score: f64,
    pub pixels: u64,
    pub format_tier: String,
    pub is_lossless: bool,
    pub file_size: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct StackMemberDetail {
    pub item_id: i64,
    pub artist_id: i64,
    pub position: i64,
    pub role: String,
    pub file_path: String,
    pub file_name: String,
    pub file_size: i64,
    pub folder_name: String,
    pub width: i64,
    pub height: i64,
    pub media_type: String,
    pub favorite: bool,
    pub tag_count: i64,
    pub quality_score: f64,
    pub format_tier: String,
    pub is_lossless: bool,
    pub is_recommended_keep: bool,
    pub is_cover: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct StackDetail {
    pub id: i64,
    pub artist_id: Option<i64>,
    pub artist_name: Option<String>,
    pub kind: String,
    pub cover_item_id: Option<i64>,
    pub label: String,
    pub created_at: String,
    pub updated_at: String,
    pub member_count: usize,
    pub recommended_keep_id: Option<i64>,
    pub members: Vec<StackMemberDetail>,
}

#[derive(Debug, Clone, Default)]
pub struct StackListFilter {
    pub artist_id: Option<i64>,
    pub kind: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StackListResponse {
    pub total: usize,
    pub count: usize,
    pub limit: usize,
    pub offset: usize,
    pub stacks: Vec<StackDetail>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateStackRequest {
    #[serde(default)]
    pub artist_id: Option<i64>,
    #[serde(default = "default_stack_kind")]
    pub kind: String,
    pub item_ids: Vec<i64>,
    #[serde(default)]
    pub cover_item_id: Option<i64>,
    #[serde(default)]
    pub label: Option<String>,
}

fn default_stack_kind() -> String {
    STACK_KIND_VARIANT_DIFF.to_string()
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdateStackRequest {
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub cover_item_id: Option<i64>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub item_ids: Option<Vec<i64>>,
    #[serde(default)]
    pub add_item_ids: Option<Vec<i64>>,
    #[serde(default)]
    pub remove_item_ids: Option<Vec<i64>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ItemStackSummary {
    pub stack_id: i64,
    pub stack_count: usize,
    pub stack_kind: String,
    pub cover_item_id: Option<i64>,
    pub is_cover: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AutoGroupResult {
    pub artist_id: i64,
    pub groups_found: usize,
    pub created_count: usize,
    pub skipped_existing: usize,
    pub quality_dup_created: usize,
    pub variant_diff_created: usize,
    pub stacks: Vec<StackDetail>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AutoGroupAllResult {
    pub artists_scanned: usize,
    pub groups_found: usize,
    pub created_count: usize,
    pub skipped_existing: usize,
    pub quality_dup_created: usize,
    pub variant_diff_created: usize,
    pub stacks: Vec<StackDetail>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResolveQualityResult {
    pub ok: bool,
    pub stack_id: i64,
    pub keep_item_id: i64,
    pub stack_dissolved: bool,
    pub merged_tag_count: usize,
    pub merged_favorite: bool,
    pub merged_character_ref_count: usize,
    pub recycled_count: usize,
    pub failed_count: usize,
    pub recycled: Vec<Value>,
    pub recycled_entries: Vec<Value>,
    pub failed: Vec<Value>,
}

pub fn validate_stack_kind(kind: &str) -> Result<&'static str> {
    match kind.trim() {
        STACK_KIND_QUALITY_DUP => Ok(STACK_KIND_QUALITY_DUP),
        STACK_KIND_VARIANT_DIFF => Ok(STACK_KIND_VARIANT_DIFF),
        other => Err(bad_request(format!(
            "invalid stack kind '{other}'; expected 'quality_dup' or 'variant_diff'"
        ))),
    }
}

/// Inspect the RIFF header of a `.webp` file to distinguish lossless (`VP8L`)
/// from lossy (`VP8 `) encoding. Returns `None` if the file cannot be read or
/// is not a valid RIFF/WEBP container.
pub fn detect_webp_is_lossless(path: &Path) -> Option<bool> {
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; 4096];
    let n = file.read(&mut buf).ok()?;
    detect_webp_is_lossless_bytes(&buf[..n])
}

/// Inspect WebP container header bytes to detect `VP8L` (lossless) vs `VP8 ` (lossy).
pub fn detect_webp_is_lossless_bytes(data: &[u8]) -> Option<bool> {
    if data.len() < 16 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return None;
    }
    match &data[12..16] {
        b"VP8L" => Some(true),
        b"VP8 " => Some(false),
        b"VP8X" => {
            // Walk RIFF sub-chunks starting after the 12-byte RIFF header.
            let mut offset = 12usize;
            while offset + 8 <= data.len() {
                let tag = &data[offset..offset + 4];
                let chunk_len = u32::from_le_bytes([
                    data[offset + 4],
                    data[offset + 5],
                    data[offset + 6],
                    data[offset + 7],
                ]) as usize;
                if tag == b"VP8L" {
                    return Some(true);
                }
                if tag == b"VP8 " {
                    return Some(false);
                }
                let padded = chunk_len.saturating_add(chunk_len & 1);
                let next = offset.checked_add(8)?.checked_add(padded)?;
                if next <= offset {
                    break;
                }
                offset = next;
            }
            None
        }
        _ => None,
    }
}

/// Deterministic quality score preferring:
/// 1. Higher pixel resolution (`width * height`)
/// 2. Lossless image formats (`PNG` / `BMP` / `TIFF` / lossless `WebP` > lossy `JPEG` / `AVIF`)
/// 3. Larger file size (less aggressive compression when resolution & format match)
pub fn score_item_quality(
    file_name: &str,
    file_path: Option<&Path>,
    width: i64,
    height: i64,
    file_size: i64,
) -> QualityScore {
    let ext = file_name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();

    let (format_tier, is_lossless, format_bonus) = match ext.as_str() {
        "png" | "bmp" | "tif" | "tiff" => ("lossless", true, 30.0f64),
        "webp" => match file_path.and_then(detect_webp_is_lossless) {
            Some(true) => ("lossless_webp", true, 30.0f64),
            Some(false) => ("lossy_webp", false, 14.0f64),
            None => ("webp", false, 15.0f64),
        },
        "gif" | "heic" | "heif" => ("modern", false, 15.0f64),
        "jpg" | "jpeg" | "jpe" | "jfif" | "avif" => ("lossy", false, 10.0f64),
        _ => ("other", false, 0.0f64),
    };

    let pixels = if width > 0 && height > 0 {
        (width as u64).saturating_mul(height as u64)
    } else {
        0
    };
    let pixel_score = if pixels > 0 {
        ((pixels as f64) + 1.0).log2() * 100.0
    } else {
        0.0
    };
    let size_score = ((file_size.max(0) as f64) + 1.0).log2().min(40.0) * 0.5;
    let total = ((pixel_score + format_bonus + size_score) * 100.0).round() / 100.0;

    QualityScore {
        score: total,
        pixels,
        format_tier: format_tier.to_string(),
        is_lossless,
        file_size: file_size.max(0),
    }
}

/// Choose the highest-quality item id deterministically from a slice of stack members.
pub fn recommend_keep_item(members: &[StackMemberDetail]) -> Option<i64> {
    members
        .iter()
        .max_by(|a, b| compare_member_quality(a, b))
        .map(|m| m.item_id)
}

fn compare_member_quality(a: &StackMemberDetail, b: &StackMemberDetail) -> std::cmp::Ordering {
    let pixels_a = if a.width > 0 && a.height > 0 {
        (a.width as u64).saturating_mul(a.height as u64)
    } else {
        0
    };
    let pixels_b = if b.width > 0 && b.height > 0 {
        (b.width as u64).saturating_mul(b.height as u64)
    } else {
        0
    };
    a.quality_score
        .total_cmp(&b.quality_score)
        .then_with(|| pixels_a.cmp(&pixels_b))
        .then_with(|| a.is_lossless.cmp(&b.is_lossless))
        .then_with(|| a.file_size.cmp(&b.file_size))
        // Smaller item_id wins exact ties deterministically.
        .then_with(|| b.item_id.cmp(&a.item_id))
}

fn load_stack_members(
    conn: &Connection,
    stack_id: i64,
    cover_item_id: Option<i64>,
) -> Result<Vec<StackMemberDetail>> {
    let has_phash = table_exists(conn, "item_perceptual_hashes")?;
    let has_fav = table_exists(conn, "item_favorites")?;
    let has_item_tags = table_exists(conn, "item_tags")?;

    let (w_expr, h_expr, phash_join) = if has_phash {
        (
            "COALESCE(NULLIF(i.width, 0), p.width, 0)",
            "COALESCE(NULLIF(i.height, 0), p.height, 0)",
            "LEFT JOIN item_perceptual_hashes p ON p.item_id = i.id",
        )
    } else {
        ("COALESCE(i.width, 0)", "COALESCE(i.height, 0)", "")
    };
    let fav_expr = if has_fav {
        "EXISTS(SELECT 1 FROM item_favorites f WHERE f.item_id = i.id)"
    } else {
        "0"
    };
    let tag_count_expr = if has_item_tags {
        "(SELECT COUNT(*) FROM item_tags it WHERE it.item_id = i.id)"
    } else {
        "0"
    };

    let sql = format!(
        "SELECT m.item_id, i.artist_id, m.position, m.role,
                i.file_path, i.file_name, i.file_size, i.folder_name,
                {w_expr} AS eff_w, {h_expr} AS eff_h, i.media_type,
                {fav_expr} AS is_fav, {tag_count_expr} AS tag_cnt
         FROM item_stack_members m
         JOIN items i ON i.id = m.item_id
         {phash_join}
         WHERE m.stack_id = ?1 AND i.missing = 0
         ORDER BY m.position ASC, m.item_id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut members: Vec<StackMemberDetail> = stmt
        .query_map(params![stack_id], |row| {
            let item_id: i64 = row.get(0)?;
            let artist_id: i64 = row.get(1)?;
            let position: i64 = row.get(2)?;
            let role: String = row.get(3)?;
            let file_path: String = row.get(4)?;
            let file_name: String = row.get(5)?;
            let file_size: i64 = row.get(6)?;
            let folder_name: String = row.get(7)?;
            let width: i64 = row.get(8)?;
            let height: i64 = row.get(9)?;
            let media_type: String = row.get(10)?;
            let favorite: bool = row.get(11)?;
            let tag_count: i64 = row.get(12)?;

            let q = score_item_quality(
                &file_name,
                Some(Path::new(&file_path)),
                width,
                height,
                file_size,
            );
            Ok(StackMemberDetail {
                item_id,
                artist_id,
                position,
                role,
                file_path,
                file_name,
                file_size,
                folder_name,
                width,
                height,
                media_type,
                favorite,
                tag_count,
                quality_score: q.score,
                format_tier: q.format_tier,
                is_lossless: q.is_lossless,
                is_recommended_keep: false,
                is_cover: cover_item_id == Some(item_id),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    if let Some(best_id) = recommend_keep_item(&members) {
        for member in &mut members {
            member.is_recommended_keep = member.item_id == best_id;
        }
    }
    Ok(members)
}

fn hydrate_stack(conn: &Connection, h: StackHeaderRow) -> Result<StackDetail> {
    let members = load_stack_members(conn, h.id, h.cover_item_id)?;
    let recommended_keep_id = recommend_keep_item(&members);
    let effective_cover = h
        .cover_item_id
        .filter(|cid| members.iter().any(|m| m.item_id == *cid))
        .or(recommended_keep_id);
    Ok(StackDetail {
        id: h.id,
        artist_id: h.artist_id,
        artist_name: h.artist_name,
        kind: h.kind,
        cover_item_id: effective_cover,
        label: h.label,
        created_at: h.created_at,
        updated_at: h.updated_at,
        member_count: members.len(),
        recommended_keep_id,
        members,
    })
}

/// Fetch one stack with members and quality recommendations. Read-only safe.
pub fn get_stack(conn: &Connection, stack_id: i64) -> Result<Option<StackDetail>> {
    if !table_exists(conn, "item_stacks")? || !table_exists(conn, "item_stack_members")? {
        return Ok(None);
    }
    let Some(header) = query_opt(
        conn,
        "SELECT s.id, s.artist_id, a.name, s.kind, s.cover_item_id, s.label,
                s.created_at, s.updated_at
         FROM item_stacks s
         LEFT JOIN artists a ON a.id = s.artist_id
         WHERE s.id = ?1",
        params![stack_id],
        StackHeaderRow::from_row,
    )?
    else {
        return Ok(None);
    };
    Ok(Some(hydrate_stack(conn, header)?))
}

/// List stacks filtered by optional `artist_id` and `kind`. Read-only safe.
pub fn list_stacks(conn: &Connection, filter: &StackListFilter) -> Result<StackListResponse> {
    let limit = filter.limit.unwrap_or(100).clamp(1, 500);
    let offset = filter.offset.unwrap_or(0);
    let normalized_kind = filter
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(validate_stack_kind)
        .transpose()?;

    if !table_exists(conn, "item_stacks")? || !table_exists(conn, "item_stack_members")? {
        return Ok(StackListResponse {
            total: 0,
            count: 0,
            limit,
            offset,
            stacks: Vec::new(),
        });
    }

    let mut clauses: Vec<&'static str> = Vec::new();
    let mut filter_params: Vec<SqlValue> = Vec::new();
    if let Some(aid) = filter.artist_id {
        clauses.push("s.artist_id = ?");
        filter_params.push(SqlValue::Integer(aid));
    }
    if let Some(kind) = normalized_kind {
        clauses.push("s.kind = ?");
        filter_params.push(SqlValue::Text(kind.to_string()));
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };

    let count_sql = format!("SELECT COUNT(*) FROM item_stacks s {where_sql}");
    let total: i64 = conn.query_row(&count_sql, params_from_iter(filter_params.clone()), |r| {
        r.get(0)
    })?;

    let mut page_params = filter_params;
    page_params.push(SqlValue::Integer(limit as i64));
    page_params.push(SqlValue::Integer(offset as i64));
    let headers = query_vec(
        conn,
        &format!(
            "SELECT s.id, s.artist_id, a.name, s.kind, s.cover_item_id, s.label,
                    s.created_at, s.updated_at
             FROM item_stacks s
             LEFT JOIN artists a ON a.id = s.artist_id
             {where_sql}
             ORDER BY s.updated_at DESC, s.id DESC
             LIMIT ? OFFSET ?"
        ),
        params_from_iter(page_params),
        StackHeaderRow::from_row,
    )?;

    let mut stacks = Vec::with_capacity(headers.len());
    for header in headers {
        stacks.push(hydrate_stack(conn, header)?);
    }

    Ok(StackListResponse {
        total: total.max(0) as usize,
        count: stacks.len(),
        limit,
        offset,
        stacks,
    })
}

fn dedup_preserve_order(ids: &[i64]) -> Vec<i64> {
    let mut seen = BTreeSet::new();
    ids.iter()
        .copied()
        .filter(|&id| id > 0 && seen.insert(id))
        .collect()
}

fn fetch_active_items_meta(
    conn: &Connection,
    item_ids: &[i64],
) -> Result<HashMap<i64, ActiveItemMeta>> {
    let mut map = HashMap::new();
    let (w_expr, h_expr, phash_join) = if table_exists(conn, "item_perceptual_hashes")? {
        (
            "COALESCE(NULLIF(i.width, 0), p.width, 0)",
            "COALESCE(NULLIF(i.height, 0), p.height, 0)",
            "LEFT JOIN item_perceptual_hashes p ON p.item_id = i.id",
        )
    } else {
        ("COALESCE(i.width, 0)", "COALESCE(i.height, 0)", "")
    };

    for chunk in item_ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = sql_placeholders(chunk.len());
        let sql = format!(
            "SELECT i.id, i.artist_id, i.file_path, i.file_name,
                    {w_expr}, {h_expr}, i.file_size
             FROM items i
             {phash_join}
             WHERE i.id IN ({placeholders}) AND i.missing = 0"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(chunk.iter()))?;
        while let Some(row) = rows.next()? {
            map.insert(
                row.get::<_, i64>(0)?,
                ActiveItemMeta {
                    artist_id: row.get(1)?,
                    file_path: row.get(2)?,
                    file_name: row.get(3)?,
                    width: row.get(4)?,
                    height: row.get(5)?,
                    file_size: row.get(6)?,
                },
            );
        }
    }
    Ok(map)
}

fn pick_best_quality_id(item_ids: &[i64], meta: &HashMap<i64, ActiveItemMeta>) -> Option<i64> {
    let mut best: Option<(i64, QualityScore)> = None;
    for &id in item_ids {
        let Some(m) = meta.get(&id) else { continue };
        let q = score_item_quality(
            &m.file_name,
            Some(Path::new(&m.file_path)),
            m.width,
            m.height,
            m.file_size,
        );
        let replace = match &best {
            None => true,
            Some((best_id, best_q)) => {
                q.score
                    .total_cmp(&best_q.score)
                    .then_with(|| q.pixels.cmp(&best_q.pixels))
                    .then_with(|| q.is_lossless.cmp(&best_q.is_lossless))
                    .then_with(|| q.file_size.cmp(&best_q.file_size))
                    .then_with(|| best_id.cmp(&id))
                    == std::cmp::Ordering::Greater
            }
        };
        if replace {
            best = Some((id, q));
        }
    }
    best.map(|(id, _)| id)
}

/// Create a new logical stack containing at least 2 active items.
pub fn create_stack(conn: &Connection, req: &CreateStackRequest) -> Result<StackDetail> {
    ensure_phash_tables(conn)?;
    let kind = validate_stack_kind(&req.kind)?;
    let item_ids = dedup_preserve_order(&req.item_ids);
    if item_ids.len() < 2 {
        return Err(bad_request("a stack requires at least 2 distinct items"));
    }

    let meta = fetch_active_items_meta(conn, &item_ids)?;
    if meta.len() != item_ids.len() {
        let missing: Vec<i64> = item_ids
            .iter()
            .copied()
            .filter(|id| !meta.contains_key(id))
            .collect();
        return Err(bad_request(format!(
            "items not found or inactive: {missing:?}"
        )));
    }

    let artist_id = req.artist_id.or_else(|| {
        let distinct: BTreeSet<i64> = meta.values().map(|m| m.artist_id).collect();
        (distinct.len() == 1)
            .then(|| distinct.into_iter().next())
            .flatten()
    });

    let cover_item_id = match req.cover_item_id {
        Some(cid) => {
            if !item_ids.contains(&cid) {
                return Err(bad_request(
                    "cover_item_id must be one of the stack members",
                ));
            }
            Some(cid)
        }
        None => pick_best_quality_id(&item_ids, &meta),
    };
    let label = req.label.as_deref().unwrap_or("").trim().to_string();
    let now = now_utc_iso();

    let stack_id = with_immediate_tx(conn, || {
        conn.execute(
            "INSERT INTO item_stacks (artist_id, kind, cover_item_id, label, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![artist_id, kind, cover_item_id, label, now, now],
        )?;
        let stack_id = conn.last_insert_rowid();
        insert_stack_members(conn, stack_id, &item_ids, cover_item_id)?;
        Ok(stack_id)
    })?;

    get_stack(conn, stack_id)?
        .ok_or_else(|| with_status(StatusCode::INTERNAL_SERVER_ERROR, "created stack vanished"))
}

/// Automatically cluster one artist's hashed images into `quality_dup` and
/// `variant_diff` stacks. Idempotent by default (`replace_existing = false`).
pub fn auto_build_artist_stacks(
    conn: &Connection,
    artist_id: i64,
    max_quality_dist: Option<u32>,
    max_variant_dist: Option<u32>,
    replace_existing: bool,
) -> Result<AutoGroupResult> {
    ensure_phash_tables(conn)?;
    let artist_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM artists WHERE id = ?1)",
        params![artist_id],
        |r| r.get(0),
    )?;
    if !artist_exists {
        return Err(not_found(format!("artist {artist_id} not found")));
    }

    let q_dist = max_quality_dist.unwrap_or(DEFAULT_QUALITY_DUP_MAX_DIST);
    let v_dist = max_variant_dist.unwrap_or(DEFAULT_VARIANT_DIFF_MAX_DIST);
    let groups = scan_artist_similar_groups(conn, artist_id, q_dist, v_dist)
        .map_err(|e| bad_request(e.to_string()))?;

    let all_group_items: Vec<i64> = groups
        .iter()
        .flat_map(|g| g.item_ids.iter().copied())
        .collect();
    let meta = fetch_active_items_meta(conn, &all_group_items)?;

    let mut created_ids = Vec::new();
    let mut skipped_existing = 0usize;
    let mut quality_dup_created = 0usize;
    let mut variant_diff_created = 0usize;
    let now = now_utc_iso();

    with_immediate_tx(conn, || {
        if replace_existing {
            conn.execute(
                "DELETE FROM item_stack_members WHERE stack_id IN (SELECT id FROM item_stacks WHERE artist_id = ?1)",
                params![artist_id],
            )?;
            conn.execute(
                "DELETE FROM item_stacks WHERE artist_id = ?1",
                params![artist_id],
            )?;
        }

        let mut already_stacked: BTreeSet<i64> = if replace_existing {
            BTreeSet::new()
        } else {
            query_vec(
                conn,
                "SELECT m.item_id FROM item_stack_members m JOIN item_stacks s ON s.id = m.stack_id WHERE s.artist_id = ?1",
                params![artist_id],
                |r| r.get::<_, i64>(0),
            )?
            .into_iter()
            .collect()
        };

        for group in &groups {
            let mut ordered: Vec<i64> = group
                .item_ids
                .iter()
                .copied()
                .filter(|id| !already_stacked.contains(id) && meta.contains_key(id))
                .collect();
            if ordered.len() < 2 {
                skipped_existing += 1;
                continue;
            }
            ordered.sort_by(|&a, &b| {
                let qa = meta.get(&a).map(|m| {
                    score_item_quality(
                        &m.file_name,
                        Some(Path::new(&m.file_path)),
                        m.width,
                        m.height,
                        m.file_size,
                    )
                });
                let qb = meta.get(&b).map(|m| {
                    score_item_quality(
                        &m.file_name,
                        Some(Path::new(&m.file_path)),
                        m.width,
                        m.height,
                        m.file_size,
                    )
                });
                match (qa, qb) {
                    (Some(qa), Some(qb)) => qb
                        .score
                        .total_cmp(&qa.score)
                        .then_with(|| qb.pixels.cmp(&qa.pixels))
                        .then_with(|| qb.is_lossless.cmp(&qa.is_lossless))
                        .then_with(|| qb.file_size.cmp(&qa.file_size))
                        .then_with(|| a.cmp(&b)),
                    _ => a.cmp(&b),
                }
            });
            let cover_id = ordered[0];
            let label = format!("{} ({} items)", group.kind, ordered.len());

            conn.execute(
                "INSERT INTO item_stacks (artist_id, kind, cover_item_id, label, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![artist_id, group.kind, cover_id, label, now, now],
            )?;
            let stack_id = conn.last_insert_rowid();
            insert_stack_members(conn, stack_id, &ordered, Some(cover_id))?;
            already_stacked.extend(ordered.iter().copied());
            created_ids.push(stack_id);
            if group.kind == STACK_KIND_QUALITY_DUP {
                quality_dup_created += 1;
            } else {
                variant_diff_created += 1;
            }
        }
        Ok(())
    })?;

    let mut stacks = Vec::with_capacity(created_ids.len());
    for stack_id in created_ids {
        if let Some(detail) = get_stack(conn, stack_id)? {
            stacks.push(detail);
        }
    }

    Ok(AutoGroupResult {
        artist_id,
        groups_found: groups.len(),
        created_count: stacks.len(),
        skipped_existing,
        quality_dup_created,
        variant_diff_created,
        stacks,
    })
}

/// Automatically build stacks across every artist that has at least 2 hashed images.
pub fn auto_build_all_artists_stacks(
    conn: &Connection,
    max_quality_dist: Option<u32>,
    max_variant_dist: Option<u32>,
    replace_existing: bool,
) -> Result<AutoGroupAllResult> {
    ensure_phash_tables(conn)?;
    let artist_ids: Vec<i64> = {
        let mut stmt = conn.prepare(
            "SELECT i.artist_id
             FROM item_perceptual_hashes p
             JOIN items i ON i.id = p.item_id
             WHERE i.missing = 0
             GROUP BY i.artist_id
             HAVING COUNT(*) >= 2
             ORDER BY i.artist_id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };

    let mut groups_found = 0usize;
    let mut created_count = 0usize;
    let mut skipped_existing = 0usize;
    let mut quality_dup_created = 0usize;
    let mut variant_diff_created = 0usize;
    let mut stacks = Vec::new();

    for aid in &artist_ids {
        let res = auto_build_artist_stacks(
            conn,
            *aid,
            max_quality_dist,
            max_variant_dist,
            replace_existing,
        )?;
        groups_found += res.groups_found;
        created_count += res.created_count;
        skipped_existing += res.skipped_existing;
        quality_dup_created += res.quality_dup_created;
        variant_diff_created += res.variant_diff_created;
        stacks.extend(res.stacks);
    }

    Ok(AutoGroupAllResult {
        artists_scanned: artist_ids.len(),
        groups_found,
        created_count,
        skipped_existing,
        quality_dup_created,
        variant_diff_created,
        stacks,
    })
}

/// Update stack metadata (`kind`, `label`, `cover_item_id`) and/or members.
pub fn update_stack(
    conn: &Connection,
    stack_id: i64,
    req: &UpdateStackRequest,
) -> Result<Option<StackDetail>> {
    ensure_phash_tables(conn)?;
    let existing = match get_stack(conn, stack_id)? {
        Some(s) => s,
        None => return Ok(None),
    };

    let new_kind = match req.kind.as_deref() {
        Some(k) => validate_stack_kind(k)?.to_string(),
        None => existing.kind.clone(),
    };
    let new_label = match req.label.as_deref() {
        Some(l) => l.trim().to_string(),
        None => existing.label.clone(),
    };

    let mut member_ids: Vec<i64> = if let Some(explicit) = req.item_ids.as_ref() {
        dedup_preserve_order(explicit)
    } else {
        existing.members.iter().map(|m| m.item_id).collect()
    };

    if let Some(adds) = req.add_item_ids.as_ref() {
        for &id in adds {
            if id > 0 && !member_ids.contains(&id) {
                member_ids.push(id);
            }
        }
    }
    if let Some(removes) = req.remove_item_ids.as_ref() {
        let remove_set: BTreeSet<i64> = removes.iter().copied().collect();
        member_ids.retain(|id| !remove_set.contains(id));
    }

    let members_changed =
        req.item_ids.is_some() || req.add_item_ids.is_some() || req.remove_item_ids.is_some();
    if members_changed && member_ids.len() < 2 {
        return Err(bad_request(
            "a stack must keep at least 2 members (use DELETE to ungroup)",
        ));
    }

    let meta = fetch_active_items_meta(conn, &member_ids)?;
    if members_changed && meta.len() != member_ids.len() {
        let missing: Vec<i64> = member_ids
            .iter()
            .copied()
            .filter(|id| !meta.contains_key(id))
            .collect();
        return Err(bad_request(format!(
            "items not found or inactive: {missing:?}"
        )));
    }

    let new_cover = match req.cover_item_id {
        Some(cid) => {
            if !member_ids.contains(&cid) {
                return Err(bad_request("cover_item_id must belong to the stack"));
            }
            Some(cid)
        }
        None => existing
            .cover_item_id
            .filter(|cid| member_ids.contains(cid))
            .or_else(|| pick_best_quality_id(&member_ids, &meta)),
    };

    let now = now_utc_iso();
    with_immediate_tx(conn, || {
        conn.execute(
            "UPDATE item_stacks SET kind = ?1, cover_item_id = ?2, label = ?3, updated_at = ?4 WHERE id = ?5",
            params![new_kind, new_cover, new_label, now, stack_id],
        )?;
        if members_changed || req.cover_item_id.is_some() {
            conn.execute(
                "DELETE FROM item_stack_members WHERE stack_id = ?1",
                params![stack_id],
            )?;
            insert_stack_members(conn, stack_id, &member_ids, new_cover)?;
        }
        Ok(())
    })?;

    get_stack(conn, stack_id)
}

/// Dissolve/ungroup a logical stack.
pub fn delete_stack(conn: &Connection, stack_id: i64) -> Result<bool> {
    if !table_exists(conn, "item_stacks")? {
        return Ok(false);
    }
    let changed = with_immediate_tx(conn, || {
        if table_exists(conn, "item_stack_members")? {
            conn.execute(
                "DELETE FROM item_stack_members WHERE stack_id = ?1",
                params![stack_id],
            )?;
        }
        Ok(conn.execute("DELETE FROM item_stacks WHERE id = ?1", params![stack_id])?)
    })?;
    Ok(changed > 0)
}

/// Batch lookup mapping `item_id -> ItemStackSummary` so grid list endpoints
/// can attach `stack_id` / `stack_count` / `stack_kind` in one bounded query.
/// Read-only safe (returns an empty map when stack tables do not exist yet).
pub fn get_item_stack_summary_map(
    conn: &Connection,
    item_ids: &[i64],
) -> Result<HashMap<i64, ItemStackSummary>> {
    let mut out = HashMap::new();
    if item_ids.is_empty()
        || !table_exists(conn, "item_stacks")?
        || !table_exists(conn, "item_stack_members")?
    {
        return Ok(out);
    }

    let unique_ids = dedup_preserve_order(item_ids);
    for chunk in unique_ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT m.item_id, s.id, s.kind, s.cover_item_id,
                    (SELECT COUNT(*)
                     FROM item_stack_members m2
                     JOIN items i2 ON i2.id = m2.item_id
                     WHERE m2.stack_id = s.id AND i2.missing = 0) AS active_cnt
             FROM item_stack_members m
             JOIN item_stacks s ON s.id = m.stack_id
             WHERE m.item_id IN ({placeholders})
             ORDER BY active_cnt DESC, s.id ASC"
        );
        let sql_params: Vec<SqlValue> = chunk.iter().map(|&id| SqlValue::Integer(id)).collect();
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(sql_params))?;
        while let Some(row) = rows.next()? {
            let item_id: i64 = row.get(0)?;
            let stack_id: i64 = row.get(1)?;
            let stack_kind: String = row.get(2)?;
            let cover_item_id: Option<i64> = row.get(3)?;
            let active_cnt: i64 = row.get(4)?;
            if active_cnt < 2 {
                continue;
            }
            out.entry(item_id).or_insert_with(|| ItemStackSummary {
                stack_id,
                stack_count: active_cnt as usize,
                stack_kind,
                cover_item_id,
                is_cover: cover_item_id == Some(item_id),
            });
        }
    }
    Ok(out)
}

fn merge_loser_metadata_to_keep(
    conn: &Connection,
    loser_id: i64,
    loser_artist_id: i64,
    keep_id: i64,
    keep_artist_id: i64,
) -> Result<(usize, bool, usize)> {
    let has_tags = table_exists(conn, "tags")? && table_exists(conn, "item_tags")?;
    let has_favorites = table_exists(conn, "item_favorites")?;
    let has_char_refs = table_exists(conn, "character_references")?;

    with_immediate_tx(conn, || {
        let mut merged_tags = 0usize;
        if has_tags {
            if loser_artist_id == keep_artist_id {
                merged_tags += conn.execute(
                    "INSERT OR IGNORE INTO item_tags (item_id, tag_id)
                     SELECT ?1, tag_id FROM item_tags WHERE item_id = ?2",
                    params![keep_id, loser_id],
                )?;
            } else {
                let tag_names = query_vec(
                    conn,
                    "SELECT t.name FROM item_tags it JOIN tags t ON t.id = it.tag_id WHERE it.item_id = ?1",
                    params![loser_id],
                    |r| r.get::<_, String>(0),
                )?;
                for name in tag_names {
                    let max_order: i64 = conn.query_row(
                        "SELECT COALESCE(MAX(sort_order), 0) FROM tags WHERE artist_id = ?1",
                        params![keep_artist_id],
                        |r| r.get(0),
                    )?;
                    conn.execute(
                        "INSERT OR IGNORE INTO tags (artist_id, name, sort_order) VALUES (?1, ?2, ?3)",
                        params![keep_artist_id, name, max_order + 1],
                    )?;
                    let target_tag_id: i64 = conn.query_row(
                        "SELECT id FROM tags WHERE artist_id = ?1 AND name = ?2",
                        params![keep_artist_id, name],
                        |r| r.get(0),
                    )?;
                    merged_tags += conn.execute(
                        "INSERT OR IGNORE INTO item_tags (item_id, tag_id) VALUES (?1, ?2)",
                        params![keep_id, target_tag_id],
                    )?;
                }
            }
        }

        let merged_favorite = if has_favorites {
            conn.execute(
                "INSERT OR IGNORE INTO item_favorites (item_id, created_at)
                 SELECT ?1, created_at FROM item_favorites WHERE item_id = ?2",
                params![keep_id, loser_id],
            )? > 0
        } else {
            false
        };

        let merged_char_refs = if has_char_refs {
            conn.execute(
                "UPDATE character_references
                 SET item_id = ?1
                 WHERE item_id = ?2
                   AND COALESCE(source_type, '') != 'tag_single'
                   AND character_id NOT IN (
                       SELECT character_id FROM character_references
                       WHERE item_id = ?1 AND COALESCE(source_type, '') != 'tag_single'
                   )",
                params![keep_id, loser_id],
            )?
        } else {
            0
        };

        Ok((merged_tags, merged_favorite, merged_char_refs))
    })
}

/// Safe quality-best resolution for a duplicate stack.
pub fn resolve_quality_dup_stack(
    conn: &Connection,
    roots: &MediaRoots,
    stack_id: i64,
    keep_item_id: i64,
) -> Result<ResolveQualityResult> {
    let query_only: i64 = conn
        .query_row("PRAGMA query_only", [], |r| r.get(0))
        .unwrap_or(0);
    if query_only != 0
        || conn
            .is_readonly(rusqlite::MAIN_DB)
            .context("check database read-only mode")?
    {
        return Err(forbidden(
            "database is read-only; cannot resolve quality stack or recycle files",
        ));
    }

    let stack = get_stack(conn, stack_id)?
        .ok_or_else(|| not_found(format!("stack {stack_id} not found")))?;

    let keep_member = stack
        .members
        .iter()
        .find(|m| m.item_id == keep_item_id)
        .ok_or_else(|| {
            bad_request(format!(
                "keep_item_id {keep_item_id} is not an active member of stack {stack_id}"
            ))
        })?
        .clone();

    let losers: Vec<StackMemberDetail> = stack
        .members
        .iter()
        .filter(|m| m.item_id != keep_item_id)
        .cloned()
        .collect();

    if losers.is_empty() {
        delete_stack(conn, stack_id)?;
        return Ok(ResolveQualityResult {
            ok: true,
            stack_id,
            keep_item_id,
            stack_dissolved: true,
            merged_tag_count: 0,
            merged_favorite: false,
            merged_character_ref_count: 0,
            recycled_count: 0,
            failed_count: 0,
            recycled: Vec::new(),
            recycled_entries: Vec::new(),
            failed: Vec::new(),
        });
    }

    for loser in &losers {
        let resolved = resolve_allowed_path(&loser.file_path, roots).map_err(|err| {
            with_status(
                StatusCode::NOT_FOUND,
                format!("preflight failed for loser item {}: {err}", loser.item_id),
            )
        })?;
        if !resolved.is_file() {
            return Err(not_found(format!(
                "loser item {} file not found on disk",
                loser.item_id
            )));
        }
    }

    let mut merged_tag_count = 0usize;
    let mut merged_favorite = false;
    let mut merged_character_ref_count = 0usize;
    let mut recycled = Vec::new();
    let mut recycled_entries = Vec::new();
    let mut failed = Vec::new();
    let mut recycled_item_ids = Vec::new();

    for loser in &losers {
        let (tags_n, fav_added, refs_n) = merge_loser_metadata_to_keep(
            conn,
            loser.item_id,
            loser.artist_id,
            keep_member.item_id,
            keep_member.artist_id,
        )?;
        merged_tag_count += tags_n;
        merged_favorite |= fav_added;
        merged_character_ref_count += refs_n;

        match delete_item_to_recycle(conn, &loser.file_path, roots) {
            Ok(outcome) => {
                recycled_entries.push(json!({
                    "item_id": loser.item_id,
                    "recycle_entry_id": outcome.get("recycle_entry_id").cloned().unwrap_or(Value::Null),
                    "restorable": outcome.get("restorable").and_then(Value::as_bool).unwrap_or(false),
                }));
                recycled.push(outcome);
                recycled_item_ids.push(loser.item_id);
            }
            Err((status, body)) => {
                failed.push(json!({
                    "item_id": loser.item_id,
                    "status": status.as_u16(),
                    "error": body.get("error").cloned().unwrap_or(body),
                }));
            }
        }
    }

    let now = now_utc_iso();
    let stack_dissolved = with_immediate_tx(conn, || {
        for &recycled_id in &recycled_item_ids {
            let _ = conn.execute(
                "DELETE FROM phash_buckets WHERE item_id = ?1",
                params![recycled_id],
            );
            let _ = conn.execute(
                "DELETE FROM item_perceptual_hashes WHERE item_id = ?1",
                params![recycled_id],
            );
            let _ = conn.execute(
                "DELETE FROM item_stack_members WHERE item_id = ?1",
                params![recycled_id],
            );
        }
        let remaining_active: i64 = conn.query_row(
            "SELECT COUNT(*) FROM item_stack_members m JOIN items i ON i.id = m.item_id WHERE m.stack_id = ?1 AND i.missing = 0",
            params![stack_id],
            |r| r.get(0),
        )?;
        if remaining_active <= 1 {
            conn.execute(
                "DELETE FROM item_stack_members WHERE stack_id = ?1",
                params![stack_id],
            )?;
            conn.execute("DELETE FROM item_stacks WHERE id = ?1", params![stack_id])?;
            Ok(true)
        } else {
            conn.execute(
                "UPDATE item_stacks SET cover_item_id = ?1, updated_at = ?2 WHERE id = ?3",
                params![keep_item_id, now, stack_id],
            )?;
            Ok(false)
        }
    })?;

    Ok(ResolveQualityResult {
        ok: failed.is_empty(),
        stack_id,
        keep_item_id,
        stack_dissolved,
        merged_tag_count,
        merged_favorite,
        merged_character_ref_count,
        recycled_count: recycled.len(),
        failed_count: failed.len(),
        recycled,
        recycled_entries,
        failed,
    })
}

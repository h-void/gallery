//! Pure-Rust 64-bit perceptual hashing (dHash + pHash) and 4×16-bit Multi-Index
//! Hashing (MIH) bucket index for millisecond similarity recall on large libraries.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::f64::consts::PI;
use std::fs::File;
use std::io::{BufRead, BufReader, Cursor, Seek};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use anyhow::{anyhow, Context, Result};
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder};
use rusqlite::{params, params_from_iter, types::Value as SqlValue, Connection, OptionalExtension};
use serde::Serialize;

use crate::db::{env_parse, query_vec, sql_placeholders, DbPool};
pub(crate) use crate::db::{table_exists, utc_now_iso as now_utc_iso};
use crate::image_preview::{existing_preview_cache_file, image_preview_bytes};
use crate::media_roots::{authorized_media_path, MediaRoots};

/// Default maximum Hamming distance for near-identical quality duplicates.
pub const DEFAULT_QUALITY_DUP_MAX_DIST: u32 = 6;
/// Default maximum Hamming distance for variant diffs (e.g. expression/clothing edits).
pub const DEFAULT_VARIANT_DIFF_MAX_DIST: u32 = 14;
/// Maximum Hamming distance guaranteed by exact 4×16-bit MIH lookup (r <= 15 => q <= 3).
pub const MAX_INDEXED_HAMMING_DIST: u32 = 15;
/// Default batch size for bounded perceptual hash backfill.
pub const DEFAULT_BACKFILL_LIMIT: usize = 200;
/// Hard ceiling for a single backfill batch request.
pub const MAX_BACKFILL_LIMIT: usize = 2000;
/// Default max pixel ceiling matching `image_preview::DEFAULT_MAX_SOURCE_PIXELS`.
const DEFAULT_MAX_SOURCE_PIXELS: u64 = 89_478_485;
/// Chunk size for short SQLite write transactions during batch backfill.
const BACKFILL_COMMIT_CHUNK_SIZE: usize = 64;
/// Chunk size for `bucket IN (?, ...)` queries, safely below `SQLITE_MAX_VARIABLE_NUMBER`.
const SQL_BUCKET_CHUNK_SIZE: usize = 400;
/// Cap on auto-clustered component size to prevent runaway transitive chaining.
const MAX_AUTO_GROUP_SIZE: usize = 64;
/// Cap on per-item error diagnostics captured during a backfill batch.
const MAX_BACKFILL_ERROR_SAMPLES: usize = 20;
/// Buffered file reader size for image decoding.
const DECODE_READ_BUFFER_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ComputedPerceptualHash {
    pub dhash: u64,
    pub phash: u64,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct PhashStatus {
    pub total_images: i64,
    pub hashed_images: i64,
    pub unhashed_images: i64,
    pub coverage_pct: f64,
    pub bucket_rows: i64,
    pub stack_count: i64,
    pub quality_dup_stacks: i64,
    pub variant_diff_stacks: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PhashBackfillReport {
    pub scanned: usize,
    pub computed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub remaining: i64,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SimilarItemMatch {
    pub item_id: i64,
    pub artist_id: i64,
    pub artist_name: String,
    pub file_path: String,
    pub file_name: String,
    pub file_size: i64,
    pub folder_name: String,
    pub width: i64,
    pub height: i64,
    pub media_type: String,
    pub distance: u32,
    pub phash_distance: u32,
    pub dhash_distance: u32,
    pub match_kind: String,
    pub phash_hex: String,
    pub dhash_hex: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SimilarItemGroup {
    pub artist_id: i64,
    pub kind: String,
    pub item_ids: Vec<i64>,
    pub min_distance: u32,
    pub max_distance: u32,
}

pub(crate) fn u64_to_sql(value: u64) -> i64 {
    value as i64
}

pub(crate) fn sql_to_u64(value: i64) -> u64 {
    value as u64
}

fn max_source_pixels() -> u64 {
    env_parse("IMAGE_PREVIEW_MAX_SOURCE_PIXELS", DEFAULT_MAX_SOURCE_PIXELS)
}

/// Self-contained schema bootstrap for perceptual hashes, 4×16-bit MIH buckets,
/// and logical item stacks. Safe to call repeatedly.
pub fn ensure_phash_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS item_perceptual_hashes (
            item_id INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
            dhash INTEGER NOT NULL,
            phash INTEGER NOT NULL,
            width INTEGER,
            height INTEGER,
            updated_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS phash_buckets (
            band INTEGER NOT NULL,
            bucket INTEGER NOT NULL,
            item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
            PRIMARY KEY (band, bucket, item_id)
        );
        CREATE INDEX IF NOT EXISTS idx_phash_buckets_item
            ON phash_buckets(item_id);
        CREATE TABLE IF NOT EXISTS item_stacks (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            artist_id INTEGER,
            kind TEXT NOT NULL CHECK (kind IN ('quality_dup', 'variant_diff')),
            cover_item_id INTEGER,
            label TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_item_stacks_artist_kind
            ON item_stacks(artist_id, kind, updated_at DESC, id DESC);
        CREATE INDEX IF NOT EXISTS idx_item_stacks_kind
            ON item_stacks(kind, updated_at DESC, id DESC);
        CREATE TABLE IF NOT EXISTS item_stack_members (
            stack_id INTEGER NOT NULL REFERENCES item_stacks(id) ON DELETE CASCADE,
            item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
            position INTEGER NOT NULL DEFAULT 0,
            role TEXT NOT NULL DEFAULT 'member',
            PRIMARY KEY (stack_id, item_id)
        );
        CREATE INDEX IF NOT EXISTS idx_item_stack_members_item
            ON item_stack_members(item_id);
        "#,
    )
    .context("ensure perceptual hash and stack tables")?;
    Ok(())
}

/// Hamming distance between two 64-bit hashes.
#[inline]
pub fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Split a 64-bit perceptual hash into four 16-bit bands (MSB to LSB).
#[inline]
pub fn phash_bands(phash: u64) -> [u16; 4] {
    [
        ((phash >> 48) & 0xFFFF) as u16,
        ((phash >> 32) & 0xFFFF) as u16,
        ((phash >> 16) & 0xFFFF) as u16,
        (phash & 0xFFFF) as u16,
    ]
}

/// Exact Multi-Index Hashing per-band search radii for `m = 4` bands of 16 bits.
///
/// For any `max_distance <= 15`: let `q = max_distance / 4`, `rem = max_distance % 4`.
/// Probing bands `0..=rem` up to radius `q` and bands `(rem + 1)..4` up to radius `q - 1`
/// (skipping when `q == 0`) guarantees 100% recall: if a candidate fails every band probe,
/// its total Hamming distance is at least `(rem + 1) * (q + 1) + (3 - rem) * q = max_distance + 1`.
pub(crate) fn mih_band_radii(max_distance: u32) -> [Option<u32>; 4] {
    let q = max_distance / 4;
    let rem = (max_distance % 4) as usize;
    let mut radii = [None; 4];
    for (band, slot) in radii.iter_mut().enumerate() {
        if band <= rem {
            *slot = Some(q);
        } else if q > 0 {
            *slot = Some(q - 1);
        }
    }
    radii
}

/// Enumerate all 16-bit bucket values within Hamming distance `<= max_radius` (supports `0..=3`).
pub(crate) fn expand_band_neighbors(bucket: u16, max_radius: u32) -> Vec<u16> {
    let cap = match max_radius {
        0 => 1,
        1 => 1 + 16,
        2 => 1 + 16 + 120,
        _ => 1 + 16 + 120 + 560,
    };
    let mut out = Vec::with_capacity(cap);
    out.push(bucket);
    if max_radius == 0 {
        return out;
    }
    for i in 0..16u32 {
        out.push(bucket ^ (1u16 << i));
    }
    if max_radius == 1 {
        return out;
    }
    for i in 0..16u32 {
        let b1 = bucket ^ (1u16 << i);
        for j in (i + 1)..16u32 {
            out.push(b1 ^ (1u16 << j));
        }
    }
    if max_radius == 2 {
        return out;
    }
    for i in 0..16u32 {
        let b1 = bucket ^ (1u16 << i);
        for j in (i + 1)..16u32 {
            let b2 = b1 ^ (1u16 << j);
            for k in (j + 1)..16u32 {
                out.push(b2 ^ (1u16 << k));
            }
        }
    }
    out
}

/// Compute a 64-bit difference hash (dHash) from a 9×8 grayscale horizontal gradient.
pub fn dhash64(img: &DynamicImage) -> u64 {
    let gray = img.to_luma8();
    let small = image::imageops::resize(&gray, 9, 8, FilterType::Triangle);
    let mut hash = 0u64;
    for y in 0..8u32 {
        for x in 0..8u32 {
            let left = small.get_pixel(x, y)[0];
            let right = small.get_pixel(x + 1, y)[0];
            if left > right {
                let bit = 63 - (y * 8 + x);
                hash |= 1u64 << bit;
            }
        }
    }
    hash
}

/// Precomputed orthonormal 32-point Type-II DCT basis rows for low frequencies `0..8`.
fn dct32_low8_basis() -> &'static [[f64; 32]; 8] {
    static BASIS: OnceLock<[[f64; 32]; 8]> = OnceLock::new();
    BASIS.get_or_init(|| {
        let mut table = [[0.0f64; 32]; 8];
        let alpha0 = (1.0f64 / 32.0).sqrt();
        let alpha_k = (2.0f64 / 32.0).sqrt();
        for (u, row) in table.iter_mut().enumerate() {
            let alpha = if u == 0 { alpha0 } else { alpha_k };
            for (x, cell) in row.iter_mut().enumerate() {
                *cell = alpha * (((2 * x + 1) as f64) * (u as f64) * PI / 64.0).cos();
            }
        }
        table
    })
}

/// Compute a 64-bit perceptual DCT hash (pHash) from a 32×32 grayscale 2D-DCT
/// using the top-left 8×8 low-frequency block thresholded against its AC median.
pub fn phash64(img: &DynamicImage) -> u64 {
    let gray = img.to_luma8();
    let small = image::imageops::resize(&gray, 32, 32, FilterType::Triangle);
    let basis = dct32_low8_basis();

    // Separable 2D-DCT: row pass only needs the first 8 horizontal frequencies.
    let mut row_dct = [[0.0f64; 8]; 32];
    for (y, row_out) in row_dct.iter_mut().enumerate() {
        for (u, slot) in row_out.iter_mut().enumerate() {
            let basis_u = &basis[u];
            let mut sum = 0.0f64;
            for (x, &coeff) in basis_u.iter().enumerate() {
                sum += f64::from(small.get_pixel(x as u32, y as u32)[0]) * coeff;
            }
            *slot = sum;
        }
    }

    // Column pass produces the top-left 8×8 DCT coefficients.
    let mut low = [[0.0f64; 8]; 8];
    let mut ac = [0.0f64; 63];
    let mut ac_idx = 0usize;
    for (v, low_row) in low.iter_mut().enumerate() {
        let basis_v = &basis[v];
        for (u, slot) in low_row.iter_mut().enumerate() {
            let mut sum = 0.0f64;
            for (y, &coeff) in basis_v.iter().enumerate() {
                sum += row_dct[y][u] * coeff;
            }
            *slot = sum;
            if v != 0 || u != 0 {
                ac[ac_idx] = sum;
                ac_idx += 1;
            }
        }
    }

    ac.sort_unstable_by(f64::total_cmp);
    let median = ac[31];

    let mut hash = 0u64;
    for (v, low_row) in low.iter().enumerate() {
        for (u, &coeff) in low_row.iter().enumerate() {
            if coeff > median {
                let bit = 63 - (v * 8 + u);
                hash |= 1u64 << bit;
            }
        }
    }
    hash
}

/// Compute both 64-bit dHash and pHash from an already decoded image.
pub fn compute_hashes_from_image(img: &DynamicImage) -> (u64, u64) {
    (dhash64(img), phash64(img))
}

/// Safely decode an image from a seekable reader while enforcing `IMAGE_PREVIEW_MAX_SOURCE_PIXELS`.
fn decode_safe_image_from_reader<R: BufRead + Seek>(
    reader: R,
    source_limit: u64,
) -> Result<(DynamicImage, u32, u32)> {
    let mut decode_reader = image::ImageReader::new(reader)
        .with_guessed_format()
        .context("identify image format")?;
    if source_limit > 0 {
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(source_limit.saturating_mul(4));
        decode_reader.limits(limits);
    }
    let mut decoder = decode_reader.into_decoder().context("read image headers")?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        anyhow::bail!("invalid image dimensions");
    }
    if source_limit > 0 && u64::from(width).saturating_mul(u64::from(height)) > source_limit {
        anyhow::bail!(
            "image exceeds max source pixels limit ({}x{} > {})",
            width,
            height,
            source_limit
        );
    }
    let orientation = decoder.orientation().ok();
    let mut img = DynamicImage::from_decoder(decoder).context("decode image pixels")?;
    if let Some(orient) = orientation {
        img.apply_orientation(orient);
    }
    let final_w = img.width();
    let final_h = img.height();
    Ok((img, final_w, final_h))
}

fn read_header_dimensions(path: &Path) -> Option<(u32, u32)> {
    let file = File::open(path).ok()?;
    let reader = BufReader::with_capacity(64 * 1024, file);
    let img_reader = image::ImageReader::new(reader).with_guessed_format().ok()?;
    img_reader.into_dimensions().ok()
}

/// Compute perceptual hashes from in-memory image bytes (original or thumbnail)
/// while enforcing `IMAGE_PREVIEW_MAX_SOURCE_PIXELS`.
pub fn compute_image_perceptual_hashes_from_bytes(bytes: &[u8]) -> Result<ComputedPerceptualHash> {
    let source_limit = max_source_pixels();
    let (img, width, height) = decode_safe_image_from_reader(Cursor::new(bytes), source_limit)?;
    let (dhash, phash) = compute_hashes_from_image(&img);
    Ok(ComputedPerceptualHash {
        dhash,
        phash,
        width,
        height,
    })
}

/// Compute perceptual hashes for an image on disk.
///
/// Enforces `IMAGE_PREVIEW_MAX_SOURCE_PIXELS` before full pixel allocation, reuses
/// an already-generated preview thumbnail when available for speed on large originals,
/// and falls back to `image_preview_bytes` for non-native formats (e.g. AVIF/HEIC).
pub fn compute_image_perceptual_hashes(abs_path: &Path) -> Result<ComputedPerceptualHash> {
    if !abs_path.is_file() {
        anyhow::bail!("image file not found: {}", abs_path.display());
    }
    let source_limit = max_source_pixels();
    let orig_dims = read_header_dimensions(abs_path);
    if let Some((w, h)) = orig_dims {
        if w == 0 || h == 0 {
            anyhow::bail!("invalid image dimensions");
        }
        if source_limit > 0 && u64::from(w).saturating_mul(u64::from(h)) > source_limit {
            anyhow::bail!(
                "image exceeds max source pixels limit ({}x{} > {})",
                w,
                h,
                source_limit
            );
        }
    }

    // Fast path: reuse an existing preview cache JPEG if present.
    if let Some(thumb_path) = existing_preview_cache_file(abs_path) {
        if let Ok(file) = File::open(&thumb_path) {
            if let Ok((img, tw, th)) = decode_safe_image_from_reader(
                BufReader::with_capacity(DECODE_READ_BUFFER_BYTES, file),
                source_limit,
            ) {
                let (dhash, phash) = compute_hashes_from_image(&img);
                let (width, height) = orig_dims.unwrap_or((tw, th));
                return Ok(ComputedPerceptualHash {
                    dhash,
                    phash,
                    width,
                    height,
                });
            }
        }
    }

    let file = File::open(abs_path)
        .with_context(|| format!("open image for perceptual hash: {}", abs_path.display()))?;
    match decode_safe_image_from_reader(
        BufReader::with_capacity(DECODE_READ_BUFFER_BYTES, file),
        source_limit,
    ) {
        Ok((img, width, height)) => {
            let (dhash, phash) = compute_hashes_from_image(&img);
            Ok(ComputedPerceptualHash {
                dhash,
                phash,
                width,
                height,
            })
        }
        Err(direct_err) => {
            let err_text = direct_err.to_string();
            if err_text.contains("max source pixels") {
                return Err(direct_err);
            }
            // Fallback through existing preview decoder (covers AVIF/HEIC/embedded previews).
            let path_str = abs_path.to_string_lossy();
            let preview_bytes = image_preview_bytes(&path_str, 256).map_err(|_| direct_err)?;
            let (img, tw, th) =
                decode_safe_image_from_reader(Cursor::new(preview_bytes), source_limit)?;
            let (dhash, phash) = compute_hashes_from_image(&img);
            let (width, height) = orig_dims.unwrap_or((tw, th));
            Ok(ComputedPerceptualHash {
                dhash,
                phash,
                width,
                height,
            })
        }
    }
}

/// Upsert one item's dHash/pHash and its 4×16-bit bucket rows atomically.
/// Safe to invoke either standalone or inside an outer SQLite transaction.
pub fn store_item_perceptual_hash(
    conn: &Connection,
    item_id: i64,
    dhash: u64,
    phash: u64,
    width: Option<u32>,
    height: Option<u32>,
) -> Result<()> {
    let now = now_utc_iso();
    conn.execute_batch("SAVEPOINT phash_store_item")?;
    let write_res =
        store_item_perceptual_hash_inner(conn, item_id, dhash, phash, width, height, &now);
    match write_res {
        Ok(()) => {
            conn.execute_batch("RELEASE SAVEPOINT phash_store_item")?;
            Ok(())
        }
        Err(err) => {
            let _ = conn.execute_batch(
                "ROLLBACK TO SAVEPOINT phash_store_item; RELEASE SAVEPOINT phash_store_item;",
            );
            Err(err)
        }
    }
}

fn store_item_perceptual_hash_inner(
    conn: &Connection,
    item_id: i64,
    dhash: u64,
    phash: u64,
    width: Option<u32>,
    height: Option<u32>,
    updated_at: &str,
) -> Result<()> {
    let w_sql = width.map(i64::from);
    let h_sql = height.map(i64::from);
    conn.prepare_cached(
        "INSERT INTO item_perceptual_hashes (item_id, dhash, phash, width, height, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(item_id) DO UPDATE SET
             dhash = excluded.dhash,
             phash = excluded.phash,
             width = COALESCE(excluded.width, item_perceptual_hashes.width),
             height = COALESCE(excluded.height, item_perceptual_hashes.height),
             updated_at = excluded.updated_at",
    )?
    .execute(params![
        item_id,
        u64_to_sql(dhash),
        u64_to_sql(phash),
        w_sql,
        h_sql,
        updated_at,
    ])?;

    conn.prepare_cached("DELETE FROM phash_buckets WHERE item_id = ?1")?
        .execute(params![item_id])?;

    let mut insert_bucket = conn.prepare_cached(
        "INSERT OR IGNORE INTO phash_buckets (band, bucket, item_id) VALUES (?1, ?2, ?3)",
    )?;
    for (band, bucket) in phash_bands(phash).into_iter().enumerate() {
        insert_bucket.execute(params![band as i64, i64::from(bucket), item_id])?;
    }
    Ok(())
}

/// Single-image entry point: compute dHash + pHash for `abs_path` and persist
/// both `item_perceptual_hashes` and its 4×16-bit `phash_buckets` rows.
pub fn compute_and_store_item_phash(
    conn: &Connection,
    item_id: i64,
    abs_path: &Path,
) -> Result<(u64, u64)> {
    ensure_phash_tables(conn)?;
    let computed = compute_image_perceptual_hashes(abs_path)?;
    store_item_perceptual_hash(
        conn,
        item_id,
        computed.dhash,
        computed.phash,
        Some(computed.width),
        Some(computed.height),
    )?;
    Ok((computed.dhash, computed.phash))
}

/// Bounded perceptual-hash backfill over active unhashed library images.
pub fn backfill_perceptual_hashes_batch(
    pool: &Arc<DbPool>,
    roots: &MediaRoots,
    limit: usize,
) -> Result<PhashBackfillReport> {
    backfill_perceptual_hashes_batch_for_artist(pool, roots, None, limit)
}

/// Bounded perceptual-hash backfill, optionally scoped to one `artist_id`.
pub fn backfill_perceptual_hashes_batch_for_artist(
    pool: &Arc<DbPool>,
    roots: &MediaRoots,
    artist_id: Option<i64>,
    limit: usize,
) -> Result<PhashBackfillReport> {
    let clamped_limit = if limit == 0 {
        DEFAULT_BACKFILL_LIMIT
    } else {
        limit.min(MAX_BACKFILL_LIMIT)
    };

    // Fetch candidate batch, then release the connection before touching disk.
    let candidates: Vec<(i64, String)> = {
        let conn = pool.get()?;
        ensure_phash_tables(&conn)?;
        let (clause, mut bind) = artist_id.map_or(("", Vec::new()), |aid| {
            (" AND i.artist_id = ?", vec![SqlValue::Integer(aid)])
        });
        bind.push(SqlValue::Integer(clamped_limit as i64));
        let sql = format!(
            "SELECT i.id, i.file_path
             FROM items i
             LEFT JOIN item_perceptual_hashes p ON p.item_id = i.id
             WHERE p.item_id IS NULL
               AND i.missing = 0
               AND i.is_archive = 0
               AND i.media_type = 'image'{clause}
             ORDER BY i.id ASC
             LIMIT ?"
        );
        query_vec(&conn, &sql, params_from_iter(bind), |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
    };

    let scanned = candidates.len();
    let mut ready: Vec<(i64, ComputedPerceptualHash)> = Vec::with_capacity(scanned);
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let mut errors = Vec::new();

    for (item_id, file_path) in candidates {
        let abs_path = match authorized_media_path(roots, &file_path) {
            Ok(p) => p,
            Err(err) => {
                skipped += 1;
                if errors.len() < MAX_BACKFILL_ERROR_SAMPLES {
                    errors.push(format!("item {item_id}: {err}"));
                }
                continue;
            }
        };
        if !abs_path.is_file() {
            skipped += 1;
            continue;
        }
        match compute_image_perceptual_hashes(&abs_path) {
            Ok(computed) => ready.push((item_id, computed)),
            Err(err) => {
                failed += 1;
                if errors.len() < MAX_BACKFILL_ERROR_SAMPLES {
                    errors.push(format!("item {item_id}: {err}"));
                }
            }
        }
    }

    let mut computed_count = 0usize;
    if !ready.is_empty() {
        let conn = pool.get()?;
        let now = now_utc_iso();
        for chunk in ready.chunks(BACKFILL_COMMIT_CHUNK_SIZE) {
            conn.execute_batch("BEGIN IMMEDIATE")?;
            let tx_res = (|| -> Result<usize> {
                let mut written = 0usize;
                for &(item_id, ref h) in chunk {
                    // Guard against an item that was removed while hashing off-lock.
                    let exists: bool = conn
                        .prepare_cached(
                            "SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1 AND missing = 0)",
                        )?
                        .query_row([item_id], |r| r.get(0))?;
                    if !exists {
                        continue;
                    }
                    store_item_perceptual_hash_inner(
                        &conn,
                        item_id,
                        h.dhash,
                        h.phash,
                        Some(h.width),
                        Some(h.height),
                        &now,
                    )?;
                    written += 1;
                }
                Ok(written)
            })();
            match tx_res {
                Ok(n) => {
                    conn.execute_batch("COMMIT")?;
                    computed_count += n;
                }
                Err(err) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    return Err(err);
                }
            }
        }
    }

    let remaining = {
        let conn = pool.get()?;
        count_unhashed_images(&conn, artist_id)?
    };

    Ok(PhashBackfillReport {
        scanned,
        computed: computed_count,
        failed,
        skipped,
        remaining,
        errors,
    })
}

fn count_unhashed_images(conn: &Connection, artist_id: Option<i64>) -> Result<i64> {
    if !table_exists(conn, "item_perceptual_hashes")? {
        return count_total_images(conn, artist_id);
    }
    let (clause, bind) = artist_id.map_or(("", Vec::new()), |aid| {
        (" AND i.artist_id = ?", vec![SqlValue::Integer(aid)])
    });
    let sql = format!(
        "SELECT COUNT(*) FROM items i
         LEFT JOIN item_perceptual_hashes p ON p.item_id = i.id
         WHERE p.item_id IS NULL AND i.missing = 0 AND i.is_archive = 0 AND i.media_type = 'image'{clause}"
    );
    Ok(conn.query_row(&sql, params_from_iter(bind), |r| r.get(0))?)
}

fn count_total_images(conn: &Connection, artist_id: Option<i64>) -> Result<i64> {
    let (clause, bind) = artist_id.map_or(("", Vec::new()), |aid| {
        (" AND artist_id = ?", vec![SqlValue::Integer(aid)])
    });
    let sql = format!(
        "SELECT COUNT(*) FROM items WHERE missing = 0 AND is_archive = 0 AND media_type = 'image'{clause}"
    );
    Ok(conn.query_row(&sql, params_from_iter(bind), |r| r.get(0))?)
}

/// Read-only safe coverage and index status for perceptual hashing and stacks.
pub fn phash_status(conn: &Connection) -> Result<PhashStatus> {
    let total_images = count_total_images(conn, None)?;
    let has_phash = table_exists(conn, "item_perceptual_hashes")?;
    let has_buckets = table_exists(conn, "phash_buckets")?;
    let has_stacks = table_exists(conn, "item_stacks")?;

    let hashed_images: i64 = if has_phash {
        conn.query_row(
            "SELECT COUNT(*)
             FROM item_perceptual_hashes p
             JOIN items i ON i.id = p.item_id
             WHERE i.missing = 0 AND i.is_archive = 0 AND i.media_type = 'image'",
            [],
            |r| r.get(0),
        )?
    } else {
        0
    };
    let unhashed_images = (total_images - hashed_images).max(0);
    let coverage_pct = if total_images > 0 {
        ((hashed_images as f64) * 10000.0 / (total_images as f64)).round() / 100.0
    } else {
        100.0
    };
    let bucket_rows: i64 = if has_buckets {
        conn.query_row("SELECT COUNT(*) FROM phash_buckets", [], |r| r.get(0))?
    } else {
        0
    };
    let (stack_count, quality_dup_stacks, variant_diff_stacks) = if has_stacks {
        let total: i64 = conn.query_row("SELECT COUNT(*) FROM item_stacks", [], |r| r.get(0))?;
        let q: i64 = conn.query_row(
            "SELECT COUNT(*) FROM item_stacks WHERE kind = 'quality_dup'",
            [],
            |r| r.get(0),
        )?;
        let v: i64 = conn.query_row(
            "SELECT COUNT(*) FROM item_stacks WHERE kind = 'variant_diff'",
            [],
            |r| r.get(0),
        )?;
        (total, q, v)
    } else {
        (0, 0, 0)
    };

    Ok(PhashStatus {
        total_images,
        hashed_images,
        unhashed_images,
        coverage_pct,
        bucket_rows,
        stack_count,
        quality_dup_stacks,
        variant_diff_stacks,
    })
}

/// Recall candidate `item_id`s from `phash_buckets` using exact 4×16-bit MIH.
fn recall_mih_candidate_ids(
    conn: &Connection,
    target_item_id: i64,
    target_phash: u64,
    max_distance: u32,
) -> Result<BTreeSet<i64>> {
    let mut candidate_ids = BTreeSet::new();
    let bands = phash_bands(target_phash);
    let radii = mih_band_radii(max_distance);

    for (band, radius_opt) in radii.into_iter().enumerate() {
        let Some(radius) = radius_opt else {
            continue;
        };
        let neighbors = expand_band_neighbors(bands[band], radius);
        for chunk in neighbors.chunks(SQL_BUCKET_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = format!(
                "SELECT item_id FROM phash_buckets
                 WHERE band = ? AND bucket IN ({placeholders}) AND item_id != ?"
            );
            let mut sql_params: Vec<SqlValue> = Vec::with_capacity(chunk.len() + 2);
            sql_params.push(SqlValue::Integer(band as i64));
            for &bucket in chunk {
                sql_params.push(SqlValue::Integer(i64::from(bucket)));
            }
            sql_params.push(SqlValue::Integer(target_item_id));
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query(params_from_iter(sql_params))?;
            while let Some(row) = rows.next()? {
                candidate_ids.insert(row.get(0)?);
            }
        }
    }
    Ok(candidate_ids)
}

/// Find visually similar library items for `item_id` within `max_distance` on pHash.
///
/// For `max_distance <= 15`, candidates are recalled exclusively via the 4×16-bit
/// `phash_buckets` Multi-Index Hashing table (never a full-table pairwise scan),
/// guaranteed mathematically equivalent to an exhaustive scan.
pub fn find_similar_items(
    conn: &Connection,
    item_id: i64,
    max_distance: u32,
    limit: usize,
) -> Result<Vec<SimilarItemMatch>> {
    find_similar_items_filtered(conn, item_id, max_distance, limit, false)
}

/// Find similar items with an optional `same_artist_only` filter.
pub fn find_similar_items_filtered(
    conn: &Connection,
    item_id: i64,
    max_distance: u32,
    limit: usize,
    same_artist_only: bool,
) -> Result<Vec<SimilarItemMatch>> {
    let limit = limit.clamp(1, 500);
    if !table_exists(conn, "item_perceptual_hashes")? || !table_exists(conn, "phash_buckets")? {
        return Ok(Vec::new());
    }

    let target: Option<(i64, i64, i64)> = conn
        .query_row(
            "SELECT p.dhash, p.phash, i.artist_id
             FROM item_perceptual_hashes p
             JOIN items i ON i.id = p.item_id
             WHERE p.item_id = ?1 AND i.missing = 0",
            params![item_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((target_dhash_sql, target_phash_sql, target_artist_id)) = target else {
        return Ok(Vec::new());
    };
    let target_dhash = sql_to_u64(target_dhash_sql);
    let target_phash = sql_to_u64(target_phash_sql);

    const SIMILAR_ITEM_SELECT: &str = "SELECT p.item_id, p.dhash, p.phash,
            COALESCE(NULLIF(i.width, 0), p.width, 0) AS eff_w,
            COALESCE(NULLIF(i.height, 0), p.height, 0) AS eff_h,
            i.artist_id, a.name, i.file_path, i.file_name,
            i.file_size, i.folder_name, i.media_type
         FROM item_perceptual_hashes p
         JOIN items i ON i.id = p.item_id
         JOIN artists a ON a.id = i.artist_id";
    let artist_clause = if same_artist_only {
        " AND i.artist_id = ?"
    } else {
        ""
    };

    let mut matches = Vec::new();
    if max_distance <= MAX_INDEXED_HAMMING_DIST {
        let candidate_ids = recall_mih_candidate_ids(conn, item_id, target_phash, max_distance)?;
        if candidate_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids_vec: Vec<i64> = candidate_ids.into_iter().collect();
        for chunk in ids_vec.chunks(SQL_BUCKET_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = format!(
                "{SIMILAR_ITEM_SELECT} WHERE p.item_id IN ({placeholders}) AND i.missing = 0{artist_clause}"
            );
            let mut sql_params: Vec<SqlValue> =
                chunk.iter().map(|&cid| SqlValue::Integer(cid)).collect();
            if same_artist_only {
                sql_params.push(SqlValue::Integer(target_artist_id));
            }
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query(params_from_iter(sql_params))?;
            while let Some(row) = rows.next()? {
                push_if_within_distance(
                    &mut matches,
                    row,
                    target_dhash,
                    target_phash,
                    max_distance,
                )?;
            }
        }
    } else {
        // Unindexed fallback only for callers explicitly requesting Hamming radius > 15.
        let sql =
            format!("{SIMILAR_ITEM_SELECT} WHERE p.item_id != ? AND i.missing = 0{artist_clause}");
        let mut sql_params = vec![SqlValue::Integer(item_id)];
        if same_artist_only {
            sql_params.push(SqlValue::Integer(target_artist_id));
        }
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(sql_params))?;
        while let Some(row) = rows.next()? {
            push_if_within_distance(&mut matches, row, target_dhash, target_phash, max_distance)?;
        }
    }

    matches.sort_unstable_by(|a, b| {
        a.phash_distance
            .cmp(&b.phash_distance)
            .then_with(|| a.dhash_distance.cmp(&b.dhash_distance))
            .then_with(|| a.item_id.cmp(&b.item_id))
    });
    matches.truncate(limit);
    Ok(matches)
}

fn push_if_within_distance(
    out: &mut Vec<SimilarItemMatch>,
    row: &rusqlite::Row<'_>,
    target_dhash: u64,
    target_phash: u64,
    max_distance: u32,
) -> Result<()> {
    let cand_item_id: i64 = row.get(0)?;
    let cand_dhash = sql_to_u64(row.get::<_, i64>(1)?);
    let cand_phash = sql_to_u64(row.get::<_, i64>(2)?);
    let phash_distance = hamming_distance(target_phash, cand_phash);
    if phash_distance > max_distance {
        return Ok(());
    }
    let dhash_distance = hamming_distance(target_dhash, cand_dhash);
    let match_kind = if phash_distance <= DEFAULT_QUALITY_DUP_MAX_DIST {
        "quality_dup"
    } else {
        "variant_diff"
    };
    out.push(SimilarItemMatch {
        item_id: cand_item_id,
        width: row.get(3)?,
        height: row.get(4)?,
        artist_id: row.get(5)?,
        artist_name: row.get(6)?,
        file_path: row.get(7)?,
        file_name: row.get(8)?,
        file_size: row.get(9)?,
        folder_name: row.get(10)?,
        media_type: row.get(11)?,
        distance: phash_distance,
        phash_distance,
        dhash_distance,
        match_kind: match_kind.to_string(),
        phash_hex: format!("{cand_phash:016x}"),
        dhash_hex: format!("{cand_dhash:016x}"),
    });
    Ok(())
}

/// Check whether `item_id` currently has a stored perceptual hash.
pub fn item_has_perceptual_hash(conn: &Connection, item_id: i64) -> Result<bool> {
    if !table_exists(conn, "item_perceptual_hashes")? {
        return Ok(false);
    }
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM item_perceptual_hashes WHERE item_id = ?1)",
        params![item_id],
        |r| r.get(0),
    )?;
    Ok(exists)
}

#[derive(Clone, Copy)]
struct ArtistHashEntry {
    item_id: i64,
    dhash: u64,
    phash: u64,
}

/// Scan an artist's hashed images into disjoint candidate groups of
/// `quality_dup` (`d <= max_quality_dist`, default 6) and `variant_diff`
/// (`max_quality_dist < d <= max_variant_dist`, default 7..=14).
///
/// Uses an in-memory 4×16-bit Multi-Index Hashing bucket table so large artists
/// never perform `O(N^2)` all-pairs comparisons, and anchor-guarded Union-Find
/// to avoid runaway single-linkage chaining.
pub fn scan_artist_similar_groups(
    conn: &Connection,
    artist_id: i64,
    max_quality_dist: u32,
    max_variant_dist: u32,
) -> Result<Vec<SimilarItemGroup>> {
    if max_variant_dist < max_quality_dist {
        return Err(anyhow!(
            "max_variant_dist ({max_variant_dist}) must be >= max_quality_dist ({max_quality_dist})"
        ));
    }
    if max_variant_dist > MAX_INDEXED_HAMMING_DIST {
        return Err(anyhow!(
            "max_variant_dist ({max_variant_dist}) exceeds indexed MIH ceiling ({MAX_INDEXED_HAMMING_DIST})"
        ));
    }
    if !table_exists(conn, "item_perceptual_hashes")? {
        return Ok(Vec::new());
    }

    let entries: Vec<ArtistHashEntry> = query_vec(
        conn,
        "SELECT p.item_id, p.dhash, p.phash
         FROM item_perceptual_hashes p
         JOIN items i ON i.id = p.item_id
         WHERE i.artist_id = ?1 AND i.missing = 0
         ORDER BY p.item_id ASC",
        params![artist_id],
        |r| {
            Ok(ArtistHashEntry {
                item_id: r.get(0)?,
                dhash: sql_to_u64(r.get::<_, i64>(1)?),
                phash: sql_to_u64(r.get::<_, i64>(2)?),
            })
        },
    )?;

    if entries.len() < 2 {
        return Ok(Vec::new());
    }

    // Build 4×16-bit MIH index over this artist's items.
    let mut band_tables: [HashMap<u16, Vec<usize>>; 4] = [
        HashMap::with_capacity(entries.len()),
        HashMap::with_capacity(entries.len()),
        HashMap::with_capacity(entries.len()),
        HashMap::with_capacity(entries.len()),
    ];
    for (idx, entry) in entries.iter().enumerate() {
        for (band, bucket) in phash_bands(entry.phash).into_iter().enumerate() {
            band_tables[band].entry(bucket).or_default().push(idx);
        }
    }

    let radii = mih_band_radii(max_variant_dist);
    let mut seen_stamp = vec![0u32; entries.len()];
    let mut edges: Vec<(u32, u32, usize, usize)> = Vec::new();

    for (i, entry_i) in entries.iter().enumerate() {
        let stamp = (i as u32).saturating_add(1);
        let bands = phash_bands(entry_i.phash);
        for (band, radius_opt) in radii.into_iter().enumerate() {
            let Some(radius) = radius_opt else {
                continue;
            };
            let table = &band_tables[band];
            for neighbor_bucket in expand_band_neighbors(bands[band], radius) {
                let Some(bucket_members) = table.get(&neighbor_bucket) else {
                    continue;
                };
                for &j in bucket_members {
                    if j <= i || seen_stamp[j] == stamp {
                        continue;
                    }
                    seen_stamp[j] = stamp;
                    let p_dist = hamming_distance(entry_i.phash, entries[j].phash);
                    if p_dist <= max_variant_dist {
                        let d_dist = hamming_distance(entry_i.dhash, entries[j].dhash);
                        edges.push((p_dist, d_dist, i, j));
                    }
                }
            }
        }
    }

    if edges.is_empty() {
        return Ok(Vec::new());
    }

    // Cluster closest pairs first with anchor-guarded Union-Find.
    edges.sort_unstable();
    let mut parent: Vec<usize> = (0..entries.len()).collect();
    let mut members_by_root: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..entries.len() {
        members_by_root.insert(i, vec![i]);
    }

    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }

    for &(_p_dist, _d_dist, u, v) in &edges {
        let ru = find(&mut parent, u);
        let rv = find(&mut parent, v);
        if ru == rv {
            continue;
        }
        let (keep_root, merge_root) = if ru < rv { (ru, rv) } else { (rv, ru) };
        let keep_len = members_by_root.get(&keep_root).map_or(0, Vec::len);
        let merge_len = members_by_root.get(&merge_root).map_or(0, Vec::len);
        if keep_len + merge_len > MAX_AUTO_GROUP_SIZE {
            continue;
        }
        // Prevent false transitive chaining: every member of merge_root must stay
        // within `max_variant_dist` of keep_root's anchor item.
        let anchor_phash = entries[keep_root].phash;
        let can_merge = members_by_root.get(&merge_root).is_some_and(|group| {
            group
                .iter()
                .all(|&idx| hamming_distance(anchor_phash, entries[idx].phash) <= max_variant_dist)
        });
        if !can_merge {
            continue;
        }
        parent[merge_root] = keep_root;
        if let Some(mut moved) = members_by_root.remove(&merge_root) {
            members_by_root
                .entry(keep_root)
                .or_default()
                .append(&mut moved);
        }
    }

    let mut groups = Vec::new();
    for (_, mut indices) in members_by_root {
        if indices.len() < 2 {
            continue;
        }
        indices.sort_unstable();
        let mut min_d = u32::MAX;
        let mut max_d = 0u32;
        for a in 0..indices.len() {
            for b in (a + 1)..indices.len() {
                let d = hamming_distance(entries[indices[a]].phash, entries[indices[b]].phash);
                min_d = min_d.min(d);
                max_d = max_d.max(d);
            }
        }
        let kind = if max_d <= max_quality_dist {
            "quality_dup"
        } else {
            "variant_diff"
        };
        let item_ids: Vec<i64> = indices
            .into_iter()
            .map(|idx| entries[idx].item_id)
            .collect();
        groups.push(SimilarItemGroup {
            artist_id,
            kind: kind.to_string(),
            item_ids,
            min_distance: min_d,
            max_distance: max_d,
        });
    }

    groups.sort_by(|a, b| {
        a.min_distance
            .cmp(&b.min_distance)
            .then_with(|| a.item_ids.first().cmp(&b.item_ids.first()))
    });
    Ok(groups)
}

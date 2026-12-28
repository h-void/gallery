use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Command, Stdio};

use crate::db::query_vec_cached;
use crate::media_roots::MediaRoots;
use crate::media_serve::resolve_allowed_path;

const MAX_BATCH_SIZE: i64 = 64;
const IMAGE_DIMENSION_READ_LIMIT: u64 = 1024 * 1024;
const ISOBMFF_MAX_TOP_BOXES: usize = 64;
const ISOBMFF_MAX_META_BYTES: usize = 1024 * 1024;
const FFPROBE_JSON_MAX_STDOUT_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AudioTrackInfo {
    pub index: usize,
    pub stream_index: Option<i64>,
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
    pub channels: Option<u32>,
    pub sample_rate: Option<u32>,
    pub default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SubtitleTrackInfo {
    pub index: usize,
    pub stream_index: Option<i64>,
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
    pub default: bool,
    pub external: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VideoStreamInfo {
    pub duration_ms: Option<u64>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub pix_fmt: Option<String>,
    pub container_format: Option<String>,
    pub bit_rate: Option<u64>,
    pub audio_tracks: Vec<AudioTrackInfo>,
    pub subtitle_tracks: Vec<SubtitleTrackInfo>,
}

struct DimensionRow {
    id: i64,
    file_path: String,
    media_type: String,
}

/// Fill missing intrinsic dimensions without touching media files.
///
/// `after_id` makes a batch resumable without storing job state in SQLite;
/// failed rows remain eligible for a later pass.
pub fn count_missing_item_dimensions(conn: &Connection) -> Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM items
         WHERE missing=0
           AND media_type IN ('image', 'video')
           AND (width <= 0 OR height <= 0)",
        [],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

pub fn backfill_item_dimensions(
    conn: &Connection,
    roots: &MediaRoots,
    after_id: i64,
    requested_limit: i64,
) -> Result<Value> {
    backfill_item_dimensions_with_count(conn, roots, after_id, requested_limit, true)
}

pub fn backfill_item_dimensions_with_count(
    conn: &Connection,
    roots: &MediaRoots,
    after_id: i64,
    requested_limit: i64,
    exact_remaining: bool,
) -> Result<Value> {
    let limit = requested_limit.clamp(1, MAX_BATCH_SIZE);
    let after_id = after_id.max(0);
    let rows = query_vec_cached(
        conn,
        "SELECT id, file_path, media_type
         FROM items
         WHERE id > ?
           AND missing=0
           AND media_type IN ('image', 'video')
           AND (width <= 0 OR height <= 0)
         ORDER BY id
         LIMIT ?",
        params![after_id, limit],
        |row| {
            Ok(DimensionRow {
                id: row.get(0)?,
                file_path: row.get(1)?,
                media_type: row.get(2)?,
            })
        },
    )?;

    let mut updates = Vec::new();
    let mut failed = 0;
    for row in &rows {
        let path = match resolve_allowed_path(&row.file_path, roots) {
            Ok(path) => path,
            Err(_) => {
                failed += 1;
                continue;
            }
        };
        match media_dimensions(&path, &row.media_type) {
            Ok((width, height)) if width > 0 && height > 0 => {
                updates.push((row.id, width as i64, height as i64));
            }
            Ok(_) | Err(_) => failed += 1,
        }
    }

    let mut updated = 0usize;
    if !updates.is_empty() {
        let transaction = crate::db::begin_immediate_tx(conn)?;
        {
            let mut update_stmt = transaction.prepare_cached(
                "UPDATE items
                 SET width=?, height=?
                 WHERE id=? AND missing=0 AND (width <= 0 OR height <= 0)",
            )?;
            for (id, width, height) in updates {
                updated += update_stmt.execute(params![width, height, id])?;
            }
        }
        transaction.commit()?;
    }

    let cursor_done = rows.len() < limit as usize;
    let remaining = if exact_remaining || cursor_done {
        Some(count_missing_item_dimensions(conn)?)
    } else {
        None
    };
    let next_after_id = rows.last().map(|row| row.id);
    Ok(json!({
        "ok": true,
        "processed": rows.len(),
        "updated": updated,
        "failed": failed,
        "remaining": remaining,
        "next_after_id": next_after_id,
        "cursor_done": cursor_done,
        "complete": remaining == Some(0),
    }))
}

pub(crate) fn media_dimensions(path: &Path, media_type: &str) -> Result<(u32, u32)> {
    match media_type {
        "image" => image_dimensions(path),
        "video" => video_dimensions(path),
        _ => anyhow::bail!("unsupported media type"),
    }
}

fn fast_header_dimensions(prefix: &[u8]) -> Option<(u32, u32)> {
    if prefix.len() >= 10 && (&prefix[..6] == b"GIF87a" || &prefix[..6] == b"GIF89a") {
        let width = u32::from(u16::from_le_bytes([prefix[6], prefix[7]]));
        let height = u32::from(u16::from_le_bytes([prefix[8], prefix[9]]));
        if width > 0 && height > 0 {
            return Some((width, height));
        }
    }
    if prefix.len() >= 24 && &prefix[..8] == b"\x89PNG\r\n\x1a\n" && &prefix[12..16] == b"IHDR" {
        let width = u32::from_be_bytes([prefix[16], prefix[17], prefix[18], prefix[19]]);
        let height = u32::from_be_bytes([prefix[20], prefix[21], prefix[22], prefix[23]]);
        if width > 0 && height > 0 {
            return Some((width, height));
        }
    }
    if prefix.len() >= 30 && &prefix[..4] == b"RIFF" && &prefix[8..12] == b"WEBP" {
        match &prefix[12..16] {
            b"VP8 " if prefix[23] == 0x9D && prefix[24] == 0x01 && prefix[25] == 0x2A => {
                let width = u32::from(u16::from_le_bytes([prefix[26], prefix[27]]) & 0x3FFF);
                let height = u32::from(u16::from_le_bytes([prefix[28], prefix[29]]) & 0x3FFF);
                if width > 0 && height > 0 {
                    return Some((width, height));
                }
            }
            b"VP8L" if prefix[20] == 0x2F => {
                let bits = u32::from_le_bytes([prefix[21], prefix[22], prefix[23], prefix[24]]);
                let width = (bits & 0x3FFF) + 1;
                let height = ((bits >> 14) & 0x3FFF) + 1;
                if width > 0 && height > 0 {
                    return Some((width, height));
                }
            }
            b"VP8X" => {
                let width = u32::from_le_bytes([prefix[24], prefix[25], prefix[26], 0]) + 1;
                let height = u32::from_le_bytes([prefix[27], prefix[28], prefix[29], 0]) + 1;
                if width > 0 && height > 0 {
                    return Some((width, height));
                }
            }
            _ => {}
        }
    }
    None
}

fn fast_jpeg_sof_dimensions(file: &mut File) -> Option<(u32, u32)> {
    let mut reader = BufReader::with_capacity(8192, file);
    let mut soi = [0u8; 2];
    if reader.read_exact(&mut soi).is_err() || soi != [0xFF, 0xD8] {
        return None;
    }
    let mut scanned = 2u64;
    let mut byte = [0u8; 1];
    let mut sof_dims: Option<(u32, u32)> = None;
    let mut orientation: Option<u8> = None;
    while scanned < IMAGE_DIMENSION_READ_LIMIT {
        if reader.read_exact(&mut byte).is_err() {
            break;
        }
        scanned += 1;
        if byte[0] != 0xFF {
            continue;
        }
        let marker = loop {
            if reader.read_exact(&mut byte).is_err() {
                return sof_dims.map(|(w, h)| {
                    if matches!(orientation, Some(5..=8)) {
                        (h, w)
                    } else {
                        (w, h)
                    }
                });
            }
            scanned += 1;
            if byte[0] != 0xFF {
                break byte[0];
            }
        };
        if marker == 0x00 || (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        let mut len_bytes = [0u8; 2];
        if reader.read_exact(&mut len_bytes).is_err() {
            break;
        }
        scanned += 2;
        let seg_len = u16::from_be_bytes(len_bytes) as u64;
        if seg_len < 2 {
            break;
        }
        let payload_len = seg_len - 2;
        if marker == 0xE1 && orientation.is_none() && payload_len >= 6 {
            let mut app1 = vec![0u8; payload_len as usize];
            if reader.read_exact(&mut app1).is_err() {
                break;
            }
            scanned = scanned.saturating_add(payload_len);
            if app1.starts_with(b"Exif\0\0") {
                if let Some(val) = crate::image_preview::parse_tiff_orientation(&app1[6..]) {
                    orientation = Some(val);
                    if sof_dims.is_some() {
                        break;
                    }
                }
            }
            continue;
        }
        if sof_dims.is_none()
            && matches!(
                marker,
                0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
            )
        {
            if seg_len < 7 {
                return None;
            }
            let mut sof = [0u8; 5];
            if reader.read_exact(&mut sof).is_err() {
                return None;
            }
            scanned += 5;
            let height = u32::from(u16::from_be_bytes([sof[1], sof[2]]));
            let width = u32::from(u16::from_be_bytes([sof[3], sof[4]]));
            if width == 0 || height == 0 {
                return None;
            }
            sof_dims = Some((width, height));
            if orientation.is_some() {
                break;
            }
            let rem = seg_len - 7;
            if rem > 0 {
                if reader.seek(std::io::SeekFrom::Current(rem as i64)).is_err() {
                    break;
                }
                scanned = scanned.saturating_add(rem);
            }
            continue;
        }
        if reader
            .seek(std::io::SeekFrom::Current(payload_len as i64))
            .is_err()
        {
            break;
        }
        scanned = scanned.saturating_add(payload_len);
    }
    sof_dims.map(|(w, h)| {
        if matches!(orientation, Some(5..=8)) {
            (h, w)
        } else {
            (w, h)
        }
    })
}

fn is_isobmff_image_brand(brand: &[u8]) -> bool {
    matches!(
        brand,
        b"avif"
            | b"avis"
            | b"heic"
            | b"heix"
            | b"hevc"
            | b"hevx"
            | b"heif"
            | b"heim"
            | b"heis"
            | b"mif1"
            | b"msf1"
            | b"avci"
            | b"avcs"
    )
}

fn is_isobmff_image_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some(extension)
            if extension.eq_ignore_ascii_case("avif")
                || extension.eq_ignore_ascii_case("heic")
                || extension.eq_ignore_ascii_case("heif")
    )
}

fn parse_box_header(data: &[u8], offset: usize) -> Option<([u8; 4], usize, usize)> {
    if offset.checked_add(8)? > data.len() {
        return None;
    }
    let size32 = u32::from_be_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ]) as u64;
    let box_type = [
        data[offset + 4],
        data[offset + 5],
        data[offset + 6],
        data[offset + 7],
    ];
    let (header_len, total_size) = match size32 {
        0 => (8usize, (data.len() - offset) as u64),
        1 => {
            if offset.checked_add(16)? > data.len() {
                return None;
            }
            let size64 = u64::from_be_bytes([
                data[offset + 8],
                data[offset + 9],
                data[offset + 10],
                data[offset + 11],
                data[offset + 12],
                data[offset + 13],
                data[offset + 14],
                data[offset + 15],
            ]);
            (16usize, size64)
        }
        other => (8usize, other),
    };
    if total_size < header_len as u64 {
        return None;
    }
    let end = offset.checked_add(usize::try_from(total_size).ok()?)?;
    if end > data.len() {
        return None;
    }
    Some((box_type, offset + header_len, end))
}

fn ftyp_is_heif_or_avif(payload: &[u8]) -> bool {
    if payload.len() < 8 {
        return false;
    }
    if is_isobmff_image_brand(&payload[0..4]) {
        return true;
    }
    let mut pos = 8usize;
    while pos + 4 <= payload.len() {
        if is_isobmff_image_brand(&payload[pos..pos + 4]) {
            return true;
        }
        pos += 4;
    }
    false
}

#[derive(Debug, Clone, Copy)]
enum IsoProperty {
    SpatialExtents(u32, u32),
    RotationQuarterTurns(u8),
    Other,
}

fn parse_meta_box_dimensions(meta_payload: &[u8]) -> Option<(u32, u32)> {
    // ISO/IEC 14496-12 defines `meta` as a FullBox (4-byte version/flags).
    // Try standard FullBox offset first, and fall back to offset 0 for legacy writers.
    if meta_payload.len() >= 12 {
        if let Some(dims) = parse_meta_children_dimensions(&meta_payload[4..]) {
            return Some(dims);
        }
    }
    parse_meta_children_dimensions(meta_payload)
}

fn parse_meta_children_dimensions(children: &[u8]) -> Option<(u32, u32)> {
    let mut primary_item_id: Option<u32> = None;
    let mut properties: Vec<IsoProperty> = Vec::new();
    let mut associations: HashMap<u32, Vec<usize>> = HashMap::new();

    let mut pos = 0usize;
    let mut count = 0usize;
    while pos < children.len() && count < 128 {
        let Some((box_type, payload_start, box_end)) = parse_box_header(children, pos) else {
            break;
        };
        let payload = &children[payload_start..box_end];
        match &box_type {
            b"pitm" if payload.len() >= 6 => {
                let version = payload[0];
                if version == 0 {
                    primary_item_id = Some(u16::from_be_bytes([payload[4], payload[5]]) as u32);
                } else if payload.len() >= 8 {
                    primary_item_id = Some(u32::from_be_bytes([
                        payload[4], payload[5], payload[6], payload[7],
                    ]));
                }
            }
            b"iprp" => {
                parse_iprp_box(payload, &mut properties, &mut associations);
            }
            _ => {}
        }
        pos = box_end;
        count += 1;
    }

    if let Some(pid) = primary_item_id {
        if let Some(prop_indices) = associations.get(&pid) {
            let mut dims: Option<(u32, u32)> = None;
            let mut swap_axes = false;
            for &idx in prop_indices {
                if let Some(&prop) = idx.checked_sub(1).and_then(|i| properties.get(i)) {
                    match prop {
                        IsoProperty::SpatialExtents(w, h) if w > 0 && h > 0 => dims = Some((w, h)),
                        IsoProperty::RotationQuarterTurns(angle) if angle % 2 == 1 => {
                            swap_axes = !swap_axes;
                        }
                        _ => {}
                    }
                }
            }
            if let Some((w, h)) = dims {
                return Some(if swap_axes { (h, w) } else { (w, h) });
            }
        }
    }

    let mut best_dims: Option<(u32, u32)> = None;
    let mut ispe_count = 0usize;
    let mut sole_rot: Option<u8> = None;
    let mut rot_count = 0usize;
    for prop in properties {
        match prop {
            IsoProperty::SpatialExtents(w, h) if w > 0 && h > 0 => {
                ispe_count += 1;
                let area = u64::from(w).saturating_mul(u64::from(h));
                let best_area = best_dims
                    .map(|(bw, bh)| u64::from(bw).saturating_mul(u64::from(bh)))
                    .unwrap_or(0);
                if area > best_area {
                    best_dims = Some((w, h));
                }
            }
            IsoProperty::RotationQuarterTurns(angle) => {
                rot_count += 1;
                sole_rot = Some(angle);
            }
            _ => {}
        }
    }
    best_dims.map(|(w, h)| {
        if ispe_count == 1 && rot_count == 1 && sole_rot.is_some_and(|a| a % 2 == 1) {
            (h, w)
        } else {
            (w, h)
        }
    })
}

fn parse_iprp_box(
    payload: &[u8],
    properties: &mut Vec<IsoProperty>,
    associations: &mut HashMap<u32, Vec<usize>>,
) {
    let mut pos = 0usize;
    let mut count = 0usize;
    while pos < payload.len() && count < 64 {
        let Some((box_type, start, end)) = parse_box_header(payload, pos) else {
            break;
        };
        let sub = &payload[start..end];
        match &box_type {
            b"ipco" => parse_ipco_box(sub, properties),
            b"ipma" => parse_ipma_box(sub, associations),
            _ => {}
        }
        pos = end;
        count += 1;
    }
}

fn parse_ipco_box(payload: &[u8], properties: &mut Vec<IsoProperty>) {
    let mut pos = 0usize;
    let mut count = 0usize;
    while pos < payload.len() && count < 256 {
        let Some((box_type, start, end)) = parse_box_header(payload, pos) else {
            break;
        };
        let sub = &payload[start..end];
        let prop = match &box_type {
            b"ispe" if sub.len() >= 12 => {
                let w = u32::from_be_bytes([sub[4], sub[5], sub[6], sub[7]]);
                let h = u32::from_be_bytes([sub[8], sub[9], sub[10], sub[11]]);
                if w > 0 && h > 0 {
                    IsoProperty::SpatialExtents(w, h)
                } else {
                    IsoProperty::Other
                }
            }
            b"irot" if !sub.is_empty() => IsoProperty::RotationQuarterTurns(sub[0] & 0x03),
            _ => IsoProperty::Other,
        };
        properties.push(prop);
        pos = end;
        count += 1;
    }
}

fn parse_ipma_box(payload: &[u8], associations: &mut HashMap<u32, Vec<usize>>) {
    if payload.len() < 8 {
        return;
    }
    let version = payload[0];
    let flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
    let entry_count = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
    let wide_index = (flags & 1) != 0;
    let mut pos = 8usize;
    for _ in 0..entry_count.min(4096) {
        let item_id = if version < 1 {
            if pos + 2 > payload.len() {
                break;
            }
            let id = u16::from_be_bytes([payload[pos], payload[pos + 1]]) as u32;
            pos += 2;
            id
        } else {
            if pos + 4 > payload.len() {
                break;
            }
            let id = u32::from_be_bytes([
                payload[pos],
                payload[pos + 1],
                payload[pos + 2],
                payload[pos + 3],
            ]);
            pos += 4;
            id
        };
        if pos >= payload.len() {
            break;
        }
        let assoc_count = payload[pos] as usize;
        pos += 1;
        let entry_vec = associations.entry(item_id).or_default();
        for _ in 0..assoc_count {
            let prop_idx = if wide_index {
                if pos + 2 > payload.len() {
                    return;
                }
                let raw = u16::from_be_bytes([payload[pos], payload[pos + 1]]);
                pos += 2;
                (raw & 0x7FFF) as usize
            } else {
                if pos >= payload.len() {
                    return;
                }
                let raw = payload[pos];
                pos += 1;
                (raw & 0x7F) as usize
            };
            if prop_idx > 0 {
                entry_vec.push(prop_idx);
            }
        }
    }
}

/// Lightweight pure-Rust ISOBMFF (`avif` / `heic` / `heif`) `ispe` + `irot`
/// dimension parser over an in-memory buffer.
pub(crate) fn parse_isobmff_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let mut saw_valid_ftyp = false;
    let mut pos = 0usize;
    let mut boxes = 0usize;
    while pos < data.len() && boxes < ISOBMFF_MAX_TOP_BOXES {
        let Some((box_type, start, end)) = parse_box_header(data, pos) else {
            break;
        };
        match &box_type {
            b"ftyp" => {
                if ftyp_is_heif_or_avif(&data[start..end]) {
                    saw_valid_ftyp = true;
                } else {
                    return None;
                }
            }
            b"meta" if saw_valid_ftyp => {
                if let Some(dims) = parse_meta_box_dimensions(&data[start..end]) {
                    return Some(dims);
                }
            }
            _ => {}
        }
        pos = end;
        boxes += 1;
    }
    None
}

/// Stream-scan top-level ISOBMFF boxes from a file handle so `mdat`-first
/// AVIF/HEIC files can skip past media payloads via `seek` without buffering them.
pub(crate) fn fast_isobmff_dimensions(file: &mut File) -> Option<(u32, u32)> {
    let file_len = file.metadata().ok()?.len();
    if file_len <= ISOBMFF_MAX_META_BYTES as u64 {
        file.seek(SeekFrom::Start(0)).ok()?;
        let mut buf = Vec::with_capacity(file_len as usize);
        file.read_to_end(&mut buf).ok()?;
        return parse_isobmff_dimensions(&buf);
    }
    let mut offset = 0u64;
    let mut saw_valid_ftyp = false;
    for _ in 0..ISOBMFF_MAX_TOP_BOXES {
        if offset + 8 > file_len {
            break;
        }
        file.seek(SeekFrom::Start(offset)).ok()?;
        let mut hdr = [0u8; 8];
        file.read_exact(&mut hdr).ok()?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (header_len, total_size) = match size32 {
            0 => (8u64, file_len.saturating_sub(offset)),
            1 => {
                if offset + 16 > file_len {
                    break;
                }
                let mut ext = [0u8; 8];
                file.read_exact(&mut ext).ok()?;
                (16u64, u64::from_be_bytes(ext))
            }
            other => (8u64, other),
        };
        if total_size < header_len {
            break;
        }
        let next_offset = offset.checked_add(total_size)?;
        if next_offset > file_len {
            break;
        }
        let payload_len = total_size - header_len;
        match &box_type {
            b"ftyp" => {
                if payload_len > 4096 {
                    return None;
                }
                let mut payload = vec![0u8; payload_len as usize];
                file.read_exact(&mut payload).ok()?;
                if ftyp_is_heif_or_avif(&payload) {
                    saw_valid_ftyp = true;
                } else {
                    return None;
                }
            }
            b"meta" if saw_valid_ftyp && payload_len <= ISOBMFF_MAX_META_BYTES as u64 => {
                let mut payload = vec![0u8; payload_len as usize];
                file.read_exact(&mut payload).ok()?;
                if let Some(dims) = parse_meta_box_dimensions(&payload) {
                    return Some(dims);
                }
            }
            _ => {}
        }
        offset = next_offset;
    }
    None
}

pub(crate) fn fast_isobmff_dimensions_from_path(path: &Path) -> Option<(u32, u32)> {
    let mut file = File::open(path).ok()?;
    fast_isobmff_dimensions(&mut file)
}

fn image_dimensions(path: &Path) -> Result<(u32, u32)> {
    let mut file =
        File::open(path).with_context(|| format!("open image dimensions: {}", path.display()))?;
    let mut header = [0u8; 30];
    let header_len = file
        .read(&mut header)
        .with_context(|| format!("read image header: {}", path.display()))?;
    if let Some(dimensions) = fast_header_dimensions(&header[..header_len]) {
        return Ok(dimensions);
    }
    file.seek(std::io::SeekFrom::Start(0))
        .with_context(|| format!("rewind image dimensions: {}", path.display()))?;

    let is_isobmff_magic = header_len >= 12 && &header[4..8] == b"ftyp";
    let is_isobmff_candidate = is_isobmff_magic || is_isobmff_image_path(path);
    if is_isobmff_candidate {
        if let Some(dimensions) = fast_isobmff_dimensions(&mut file) {
            return Ok(dimensions);
        }
        file.seek(std::io::SeekFrom::Start(0))
            .with_context(|| format!("rewind image dimensions: {}", path.display()))?;
    }

    // `image` 0.25 buffers JPEG input to EOF before returning dimensions.
    // Scan JPEG SOF markers first without allocating 1 MiB, then fall back to a
    // bounded prefix and finally the full reader.
    let is_jpeg_magic = header_len >= 2 && header[0] == 0xFF && header[1] == 0xD8;
    if is_jpeg_magic || is_jpeg_path(path) {
        if is_jpeg_magic {
            if let Some(dimensions) = fast_jpeg_sof_dimensions(&mut file) {
                return Ok(dimensions);
            }
            file.seek(std::io::SeekFrom::Start(0))
                .with_context(|| format!("rewind image dimensions: {}", path.display()))?;
        }
        let apply_exif = |(width, height): (u32, u32)| -> (u32, u32) {
            if is_jpeg_magic && matches!(crate::image_preview::jpeg_exif_orientation(path), 5..=8) {
                (height, width)
            } else {
                (width, height)
            }
        };
        let prefix = read_prefix(file, IMAGE_DIMENSION_READ_LIMIT)
            .with_context(|| format!("read image dimensions: {}", path.display()))?;
        if let Ok(dimensions) = image_dimensions_from_reader(Cursor::new(prefix)) {
            return Ok(apply_exif(dimensions));
        }
        let file = File::open(path)
            .with_context(|| format!("open image dimensions: {}", path.display()))?;
        let reader = image::ImageReader::new(BufReader::new(file))
            .with_guessed_format()
            .context("identify image format")?;
        return reader
            .into_dimensions()
            .map(apply_exif)
            .context("read image dimensions");
    }
    let reader = image::ImageReader::new(BufReader::new(file))
        .with_guessed_format()
        .context("identify image format");
    if let Ok(reader) = reader {
        if let Ok(dims) = reader.into_dimensions() {
            return Ok(dims);
        }
    }
    if is_isobmff_candidate {
        return ffprobe_or_ffmpeg_image_dimensions(path);
    }
    anyhow::bail!("read image dimensions")
}

fn ffprobe_or_ffmpeg_image_dimensions(path: &Path) -> Result<(u32, u32)> {
    if let Ok((w, h)) = video_dimensions(path) {
        if w > 0 && h > 0 {
            return Ok((w, h));
        }
    }
    let jpeg = crate::image_preview::extract_still_image_jpeg_via_ffmpeg(path)?;
    image_dimensions_from_reader(Cursor::new(jpeg))
}

fn is_jpeg_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some(extension) if extension.eq_ignore_ascii_case("jpg")
            || extension.eq_ignore_ascii_case("jpeg")
            || extension.eq_ignore_ascii_case("jpe")
            || extension.eq_ignore_ascii_case("jfif")
    )
}

fn image_dimensions_from_reader<R>(reader: R) -> Result<(u32, u32)>
where
    R: Read + Seek,
{
    let reader = image::ImageReader::new(BufReader::new(reader))
        .with_guessed_format()
        .context("identify image format")?;
    reader.into_dimensions().context("read image dimensions")
}

fn read_prefix<R>(reader: R, limit: u64) -> std::io::Result<Vec<u8>>
where
    R: Read,
{
    let mut prefix = Vec::new();
    reader.take(limit).read_to_end(&mut prefix)?;
    Ok(prefix)
}

const FFPROBE_VIDEO_DIM_ARGS: &[&str] = &[
    "-v",
    "error",
    "-select_streams",
    "v:0",
    "-analyzeduration",
    "1000000",
    "-probesize",
    "2000000",
    "-show_entries",
    "stream=width,height",
    "-of",
    "csv=p=0:s=x",
];

/// Spawn `ffprobe` under the shared `FfmpegSlotGuard` with bounded timeout and
/// pipe draining threads. Never pass `-nostdin` (`ffmpeg`-only); `Stdio::null()`
/// handles stdin cleanly.
fn run_ffprobe_stdout(path: &Path, args: &[&str], max_stdout_bytes: u64) -> Result<Vec<u8>> {
    const FFPROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
    let _ffmpeg_slot = crate::media_serve::FfmpegSlotGuard::acquire_blocking()?;
    let mut child = Command::new("ffprobe")
        .args(args)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn ffprobe")?;
    let mut stdout_pipe = child.stdout.take().context("ffprobe stdout")?;
    let mut stderr_pipe = child.stderr.take().context("ffprobe stderr")?;
    let stdout_drain = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut buffer = Vec::new();
        stdout_pipe
            .by_ref()
            .take(max_stdout_bytes)
            .read_to_end(&mut buffer)?;
        let _ = std::io::copy(&mut stdout_pipe, &mut std::io::sink());
        Ok(buffer)
    });
    let stderr_drain = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut buffer = Vec::new();
        stderr_pipe
            .by_ref()
            .take(256 * 1024)
            .read_to_end(&mut buffer)?;
        let _ = std::io::copy(&mut stderr_pipe, &mut std::io::sink());
        Ok(buffer)
    });
    let deadline = std::time::Instant::now() + FFPROBE_TIMEOUT;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break Some(status),
            None if std::time::Instant::now() >= deadline => break None,
            None => std::thread::sleep(std::time::Duration::from_millis(20)),
        }
    };
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = stdout_drain.join();
        let _ = stderr_drain.join();
        anyhow::bail!("ffprobe timed out");
    };
    let stdout = stdout_drain
        .join()
        .map_err(|_| anyhow::anyhow!("ffprobe stdout reader failed"))?
        .context("read ffprobe stdout")?;
    let _stderr = stderr_drain
        .join()
        .map_err(|_| anyhow::anyhow!("ffprobe stderr reader failed"))?
        .context("read ffprobe stderr")?;
    if !status.success() {
        anyhow::bail!("ffprobe failed");
    }
    Ok(stdout)
}

fn video_dimensions(path: &Path) -> Result<(u32, u32)> {
    let stdout = run_ffprobe_stdout(path, FFPROBE_VIDEO_DIM_ARGS, 64 * 1024)?;
    let dimensions = String::from_utf8_lossy(&stdout);
    let first_line = dimensions
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let (width, height) = first_line
        .split_once('x')
        .context("ffprobe returned no video dimensions")?;
    Ok((
        width.parse().context("parse video width")?,
        height.parse().context("parse video height")?,
    ))
}

fn parse_ffprobe_rational(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "0/0" {
        return None;
    }
    let fps = match trimmed.split_once('/') {
        Some((num_s, den_s)) => {
            let num: f64 = num_s.trim().parse().ok()?;
            let den: f64 = den_s.trim().parse().ok()?;
            if !num.is_finite() || !den.is_finite() || num <= 0.0 || den <= 0.0 {
                return None;
            }
            num / den
        }
        None => trimmed.parse::<f64>().ok()?,
    };
    (fps.is_finite() && fps > 0.0 && fps <= 1000.0).then(|| (fps * 1000.0).round() / 1000.0)
}

fn parse_ffprobe_duration_ms(val: Option<&Value>) -> Option<u64> {
    let secs = match val? {
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        Value::Number(n) => n.as_f64()?,
        _ => return None,
    };
    if secs.is_finite() && secs >= 0.0 {
        Some((secs * 1000.0).round() as u64)
    } else {
        None
    }
}

fn parse_ffprobe_u64(val: Option<&Value>) -> Option<u64> {
    match val? {
        Value::String(s) => s.trim().parse::<u64>().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

fn parse_ffprobe_u32(val: Option<&Value>) -> Option<u32> {
    parse_ffprobe_u64(val).and_then(|v| u32::try_from(v).ok())
}

fn stream_tag_str(stream: &Value, key: &str) -> Option<String> {
    let tags = stream.get("tags")?.as_object()?;
    for (k, v) in tags {
        if k.eq_ignore_ascii_case(key) {
            if let Some(s) = v.as_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

fn stream_rotation_degrees(stream: &Value) -> i64 {
    if let Some(rot) = stream_tag_str(stream, "rotate").and_then(|s| s.parse::<i64>().ok()) {
        return rot;
    }
    if let Some(side_data) = stream.get("side_data_list").and_then(Value::as_array) {
        for item in side_data {
            if let Some(rot) = item.get("rotation").and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_f64().map(|f| f.round() as i64))
                    .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
            }) {
                return rot;
            }
        }
    }
    0
}

/// Parse `ffprobe -print_format json -show_format -show_streams` output into
/// a structured `VideoStreamInfo`.
pub(crate) fn parse_ffprobe_stream_info(raw_json: &[u8]) -> Result<VideoStreamInfo> {
    let root: Value = serde_json::from_slice(raw_json).context("parse ffprobe json")?;
    let format = root.get("format");
    let mut duration_ms = format.and_then(|f| parse_ffprobe_duration_ms(f.get("duration")));
    let container_format = format
        .and_then(|f| f.get("format_name"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let bit_rate = format.and_then(|f| parse_ffprobe_u64(f.get("bit_rate")));

    let mut video_codec: Option<String> = None;
    let mut audio_codec: Option<String> = None;
    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;
    let mut fps: Option<f64> = None;
    let mut pix_fmt: Option<String> = None;
    let mut audio_tracks = Vec::new();
    let mut subtitle_tracks = Vec::new();

    if let Some(streams) = root.get("streams").and_then(Value::as_array) {
        for stream in streams {
            let codec_type = stream
                .get("codec_type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let codec_name = stream
                .get("codec_name")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            let stream_index = stream.get("index").and_then(Value::as_i64);
            let is_default = stream
                .get("disposition")
                .and_then(|d| d.get("default"))
                .and_then(Value::as_i64)
                == Some(1);
            let is_attached_pic = stream
                .get("disposition")
                .and_then(|d| d.get("attached_pic"))
                .and_then(Value::as_i64)
                == Some(1);

            match codec_type {
                "video" if !is_attached_pic && video_codec.is_none() => {
                    video_codec = codec_name;
                    let raw_w = parse_ffprobe_u32(stream.get("width")).filter(|&v| v > 0);
                    let raw_h = parse_ffprobe_u32(stream.get("height")).filter(|&v| v > 0);
                    let rot = stream_rotation_degrees(stream).rem_euclid(360);
                    if rot == 90 || rot == 270 {
                        width = raw_h;
                        height = raw_w;
                    } else {
                        width = raw_w;
                        height = raw_h;
                    }
                    pix_fmt = stream
                        .get("pix_fmt")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty());
                    fps = stream
                        .get("avg_frame_rate")
                        .and_then(Value::as_str)
                        .and_then(parse_ffprobe_rational)
                        .or_else(|| {
                            stream
                                .get("r_frame_rate")
                                .and_then(Value::as_str)
                                .and_then(parse_ffprobe_rational)
                        });
                    if duration_ms.is_none() {
                        duration_ms = parse_ffprobe_duration_ms(stream.get("duration"));
                    }
                }
                "audio" => {
                    let codec = codec_name.unwrap_or_else(|| "unknown".to_string());
                    if audio_codec.is_none() || is_default {
                        audio_codec = Some(codec.clone());
                    }
                    audio_tracks.push(AudioTrackInfo {
                        index: audio_tracks.len(),
                        stream_index,
                        codec,
                        language: stream_tag_str(stream, "language"),
                        title: stream_tag_str(stream, "title"),
                        channels: parse_ffprobe_u32(stream.get("channels")),
                        sample_rate: parse_ffprobe_u32(stream.get("sample_rate")),
                        default: is_default,
                    });
                }
                "subtitle" => {
                    let codec = codec_name.unwrap_or_else(|| "unknown".to_string());
                    subtitle_tracks.push(SubtitleTrackInfo {
                        index: subtitle_tracks.len(),
                        stream_index,
                        codec,
                        language: stream_tag_str(stream, "language"),
                        title: stream_tag_str(stream, "title"),
                        default: is_default,
                        external: false,
                        filename: None,
                    });
                }
                _ => {}
            }
        }
    }

    Ok(VideoStreamInfo {
        duration_ms,
        video_codec,
        audio_codec,
        width,
        height,
        fps,
        pix_fmt,
        container_format,
        bit_rate,
        audio_tracks,
        subtitle_tracks,
    })
}

const FFPROBE_STREAM_INFO_ARGS: &[&str] = &[
    "-v",
    "error",
    "-print_format",
    "json",
    "-show_format",
    "-show_streams",
];

/// Probe full video/audio/subtitle stream metadata via `ffprobe` under the
/// shared `FfmpegSlotGuard` and a bounded timeout.
pub(crate) fn probe_video_stream_info(path: &Path) -> Result<VideoStreamInfo> {
    let stdout = run_ffprobe_stdout(
        path,
        FFPROBE_STREAM_INFO_ARGS,
        FFPROBE_JSON_MAX_STDOUT_BYTES,
    )?;
    parse_ffprobe_stream_info(&stdout)
}

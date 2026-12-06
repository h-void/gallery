use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use image::{DynamicImage, ImageDecoder};
use sha2::{Digest, Sha256};

use crate::fs_util::safe_canonicalize;

const PREVIEW_BG: [u8; 3] = [15, 23, 42];
const DEFAULT_QUALITY: u8 = 72;
pub const DEFAULT_MAX_EDGE: u32 = 512;
const MIN_EDGE: u32 = 64;
const MAX_EDGE_LIMIT: u32 = 2048;
const PREVIEW_CACHE_VERSION: u32 = 1;
const DEFAULT_MAX_SOURCE_PIXELS: u64 = 89_478_485;
const PREVIEW_CACHE_CLEANUP_INTERVAL: u64 = 1800;
const PREVIEW_CACHE_PART_SWEEP_FLOOR: u64 = 6 * 3600;
const DEFAULT_IMAGE_PREVIEW_MAX_CONCURRENCY: usize = 4;
const DEFAULT_IMAGE_PREVIEW_WAIT_TIMEOUT_MS: u64 = 30_000;
static PREVIEW_CACHE_LAST_CLEANUP: AtomicU64 = AtomicU64::new(0);
static PREVIEW_CACHE_CLEANUP_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static PREVIEW_CACHE_ESTIMATED_BYTES: AtomicU64 = AtomicU64::new(u64::MAX);

struct CleanupFlightGuard(&'static AtomicBool);

impl Drop for CleanupFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn preview_decode_limit() -> usize {
    {
        static LIMIT: OnceLock<usize> = OnceLock::new();
        *LIMIT.get_or_init(|| {
            std::env::var("IMAGE_PREVIEW_MAX_CONCURRENCY")
                .ok()
                .and_then(|value| value.trim().parse::<usize>().ok())
                .filter(|value| *value > 0)
                .unwrap_or(DEFAULT_IMAGE_PREVIEW_MAX_CONCURRENCY)
                .clamp(1, 16)
        })
    }
}

#[derive(Debug)]
pub struct PreviewBusyError(pub &'static str);

impl std::fmt::Display for PreviewBusyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for PreviewBusyError {}

fn preview_decode_wait_timeout() -> Duration {
    {
        static TIMEOUT_MS: OnceLock<u64> = OnceLock::new();
        let ms = *TIMEOUT_MS.get_or_init(|| {
            std::env::var("IMAGE_PREVIEW_SLOT_WAIT_MS")
                .ok()
                .and_then(|value| value.trim().parse::<u64>().ok())
                .filter(|value| *value > 0)
                .unwrap_or(DEFAULT_IMAGE_PREVIEW_WAIT_TIMEOUT_MS)
        });
        Duration::from_millis(ms)
    }
}

fn preview_decode_gate() -> &'static (Mutex<usize>, Condvar) {
    static GATE: OnceLock<(Mutex<usize>, Condvar)> = OnceLock::new();
    GATE.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

struct PreviewDecodeSlotGuard;

impl PreviewDecodeSlotGuard {
    fn acquire() -> Result<Self> {
        Self::acquire_with_timeout(preview_decode_wait_timeout())
    }

    fn acquire_with_timeout(wait_limit: Duration) -> Result<Self> {
        let limit = preview_decode_limit();
        let (lock, cv) = preview_decode_gate();
        let mut active = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let deadline = std::time::Instant::now() + wait_limit;
        while *active >= limit {
            let now = std::time::Instant::now();
            if now >= deadline {
                return Err(PreviewBusyError("image preview decode concurrency slot busy").into());
            }
            let (guard, _) = cv
                .wait_timeout(active, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            active = guard;
        }
        *active += 1;
        Ok(Self)
    }
}

impl Drop for PreviewDecodeSlotGuard {
    fn drop(&mut self) {
        let (lock, cv) = preview_decode_gate();
        let mut active = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *active = active.saturating_sub(1);
        cv.notify_one();
    }
}

type InFlightSignal = Arc<(Mutex<bool>, Condvar)>;

fn preview_inflight_map() -> &'static Mutex<HashMap<PathBuf, InFlightSignal>> {
    static MAP: OnceLock<Mutex<HashMap<PathBuf, InFlightSignal>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

struct InFlightPreviewGuard {
    key: PathBuf,
    signal: InFlightSignal,
}

impl Drop for InFlightPreviewGuard {
    fn drop(&mut self) {
        {
            let mut map = preview_inflight_map()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.remove(&self.key);
        }
        let (done, cv) = &*self.signal;
        let mut finished = done.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *finished = true;
        cv.notify_all();
    }
}

enum PreviewFlightTicket {
    Leader(InFlightPreviewGuard),
    Follower(InFlightSignal),
}

fn claim_preview_flight(cache_path: &Path) -> PreviewFlightTicket {
    let mut map = preview_inflight_map()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = map.get(cache_path) {
        return PreviewFlightTicket::Follower(Arc::clone(existing));
    }
    let signal = Arc::new((Mutex::new(false), Condvar::new()));
    let key = cache_path.to_path_buf();
    map.insert(key.clone(), Arc::clone(&signal));
    PreviewFlightTicket::Leader(InFlightPreviewGuard { key, signal })
}

fn max_source_pixels() -> u64 {
    std::env::var("IMAGE_PREVIEW_MAX_SOURCE_PIXELS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MAX_SOURCE_PIXELS)
}

fn quality() -> u8 {
    std::env::var("IMAGE_PREVIEW_QUALITY")
        .ok()
        .and_then(|value| value.trim().parse::<u8>().ok())
        .unwrap_or(DEFAULT_QUALITY)
        .clamp(1, 100)
}

fn preview_cache_root_path() -> Option<PathBuf> {
    let root = std::env::var("IMAGE_PREVIEW_CACHE_DIR").ok()?;
    let root = root.trim();
    if root.is_empty() {
        return None;
    }
    Some(PathBuf::from(root))
}

fn preview_cache_root() -> Option<PathBuf> {
    let path = preview_cache_root_path()?;
    let _ = std::fs::create_dir_all(&path);
    Some(path)
}

fn preview_cache_max_bytes() -> u64 {
    std::env::var("IMAGE_PREVIEW_CACHE_MAX_BYTES")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(10_000_000_000)
}

fn file_mtime_ns_size(path: &Path) -> Option<(i64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let size = meta.len();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Match Python st_mtime_ns (seconds*1e9 + nsec).
        let ns = (meta.mtime() as i64)
            .saturating_mul(1_000_000_000)
            .saturating_add(meta.mtime_nsec() as i64);
        return Some((ns, size));
    }
    #[cfg(not(unix))]
    {
        use std::time::SystemTime;
        let mtime = meta.modified().ok()?;
        let ns = mtime
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()?
            .as_nanos() as i64;
        Some((ns, size))
    }
}

/// Match Python `app/api/files.py:_image_preview_cache_path` key + layout.
/// Content-addressed preview cache path. Cached files are indexed by source
/// path, modification time, size, and target `max_edge`.
pub fn preview_cache_path_for_source(full: &Path, max_edge: u32) -> Option<PathBuf> {
    let full = safe_canonicalize(full).ok()?;
    preview_cache_path_for_canonical(&full, max_edge)
}

pub(crate) fn preview_cache_path_for_canonical(full: &Path, max_edge: u32) -> Option<PathBuf> {
    if max_edge == 0 || preview_cache_max_bytes() == 0 {
        return None;
    }
    let root = preview_cache_root_path()?;
    let (mtime_ns, size) = file_mtime_ns_size(full)?;
    let path_str = full.to_string_lossy().replace('\\', "/");
    // Python: json.dumps(key_data, sort_keys=True, ensure_ascii=False)
    // separators default → spaces after ':' and ','.
    let path_json = serde_json::to_string(&path_str).ok()?;
    let payload = format!(
        "{{\"format\": \"jpeg\", \"max_edge\": {}, \"mtime_ns\": {}, \"path\": {}, \"quality\": {}, \"size\": {}, \"version\": {}}}",
        max_edge,
        mtime_ns,
        path_json,
        quality(),
        size,
        PREVIEW_CACHE_VERSION
    );
    let mut hasher = Sha256::new();
    hasher.update(payload.as_bytes());
    let key = format!("{:x}", hasher.finalize());
    if key.len() < 4 {
        return None;
    }
    Some(
        root.join(&key[..2])
            .join(&key[2..4])
            .join(format!("{key}.jpg")),
    )
}

/// Return existing on-disk preview JPEG if the shared cache has one.
pub fn existing_preview_cache_file(full: &Path) -> Option<PathBuf> {
    let cache = preview_cache_path_for_source(full, DEFAULT_MAX_EDGE)?;
    if cache.is_file() {
        Some(cache)
    } else {
        None
    }
}

pub(crate) fn write_preview_cache(cache_path: &Path, body: &[u8]) {
    if let Some(root) = preview_cache_root() {
        maybe_cleanup_preview_cache(&root, body.len() as u64);
    }
    if write_exclusive_jpeg_cache(cache_path, body) {
        let added = body.len() as u64;
        let mut current = PREVIEW_CACHE_ESTIMATED_BYTES.load(Ordering::Relaxed);
        while current != u64::MAX {
            match PREVIEW_CACHE_ESTIMATED_BYTES.compare_exchange_weak(
                current,
                current.saturating_add(added),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(next) => current = next,
            }
        }
    }
}

/// Sequence number for unique `.part` temp names: two concurrent writers of
/// the same cache key must never share one temp file, or an interleaved write
/// publishes a corrupt JPEG the content-addressed cache would serve forever.
static PART_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Minimal structural JPEG check (SOI ... EOI) before publishing a cached
/// image.
pub(crate) fn looks_like_jpeg(body: &[u8]) -> bool {
    body.len() >= 4 && body.starts_with(&[0xFF, 0xD8]) && body.ends_with(&[0xFF, 0xD9])
}

/// Exclusively write `body` to `cache_path` through a per-writer temp file and
/// publish it with an atomic rename. Temp files are cleaned up on any failure;
/// the destination is only ever a structurally valid JPEG.
pub(crate) fn write_exclusive_jpeg_cache(cache_path: &Path, body: &[u8]) -> bool {
    let Some(parent) = cache_path.parent() else {
        return false;
    };
    let _ = std::fs::create_dir_all(parent);
    let file_name = cache_path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    if file_name.is_empty() {
        return false;
    }
    let part = parent.join(format!(
        "{file_name}.part-{}-{}",
        std::process::id(),
        PART_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let published = std::fs::write(&part, body).is_ok() && looks_like_jpeg(body) && {
        #[cfg(windows)]
        {
            // A concurrent reader holding the destination open makes
            // rename fail on Windows; drop the stale destination once.
            if std::fs::rename(&part, cache_path).is_err() {
                let _ = std::fs::remove_file(cache_path);
                std::fs::rename(&part, cache_path).is_ok()
            } else {
                true
            }
        }
        #[cfg(not(windows))]
        {
            std::fs::rename(&part, cache_path).is_ok()
        }
    };
    if !published {
        let _ = std::fs::remove_file(&part);
    }
    published
}

/// Clamp the requested preview edge to the allowed range, mirroring
/// `app/api/files.py` (`max(64, min(parsed, IMAGE_PREVIEW_MAX_EDGE_LIMIT))`).
pub fn clamp_max_edge(requested: Option<u32>) -> u32 {
    let raw = requested.unwrap_or(DEFAULT_MAX_EDGE);
    raw.clamp(MIN_EDGE, MAX_EDGE_LIMIT)
}

pub(crate) fn jpeg_exif_orientation(path: &Path) -> u8 {
    exif_orientation(path)
}

fn exif_orientation(path: &Path) -> u8 {
    read_jpeg_exif_orientation(path).unwrap_or(1)
}

/// Minimal dependency-free reader for the EXIF `Orientation` tag (0x0112) of a
/// JPEG file. Returns 1 when no orientation is present or parsing fails, which
/// matches the "normal" orientation.
///
/// Only a bounded prefix of the file is read: EXIF lives in segments before
/// the JPEG scan data, so megabyte-scale sources never need a full read.
fn read_jpeg_exif_orientation(path: &Path) -> Option<u8> {
    let file_len = std::fs::metadata(path).ok()?.len();
    let mut data = read_file_prefix(path, EXIF_HEAD_INITIAL_BYTES)?;
    loop {
        match scan_jpeg_exif_orientation(&data) {
            ExifScan::Value(value) => return Some(value),
            ExifScan::Missing => return None,
            ExifScan::Truncated => {
                if data.len() as u64 >= file_len || data.len() >= EXIF_HEAD_MAX_BYTES {
                    return None;
                }
                let next = (data.len() * 4).clamp(EXIF_HEAD_INITIAL_BYTES, EXIF_HEAD_MAX_BYTES);
                data = read_file_prefix(path, next)?;
            }
        }
    }
}

const EXIF_HEAD_INITIAL_BYTES: usize = 64 * 1024;
const EXIF_HEAD_MAX_BYTES: usize = 1024 * 1024;

fn read_file_prefix(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; max_bytes];
    let mut filled = 0usize;
    while filled < max_bytes {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return None,
        }
    }
    buf.truncate(filled);
    Some(buf)
}

enum ExifScan {
    Value(u8),
    Missing,
    Truncated,
}

fn scan_jpeg_exif_orientation(data: &[u8]) -> ExifScan {
    if data.len() < 4 || data[0..2] != [0xFF, 0xD8] {
        return ExifScan::Missing;
    }
    let mut pos = 2usize;
    while pos + 4 <= data.len() {
        if data[pos] != 0xFF {
            return ExifScan::Missing;
        }
        while pos + 1 < data.len() && data[pos + 1] == 0xFF {
            pos += 1;
        }
        if pos + 4 > data.len() {
            return ExifScan::Truncated;
        }
        let marker = data[pos + 1];
        if marker == 0x00 || (0xD0..=0xD9).contains(&marker) {
            pos += 2;
            continue;
        }
        let seg_len = u16::from_be_bytes([data[pos + 2], data[pos + 3]]) as usize;
        let segment_end = match pos
            .checked_add(2)
            .and_then(|value| value.checked_add(seg_len))
        {
            Some(end) => end,
            None => return ExifScan::Missing,
        };
        if seg_len < 2 {
            return ExifScan::Missing;
        }
        if marker == 0xDA {
            return ExifScan::Missing;
        }
        if segment_end > data.len() {
            return ExifScan::Truncated;
        }
        if marker == 0xE1 {
            let exif_start = pos + 4;
            let exif_end = match exif_start.checked_add(6) {
                Some(end) => end,
                None => return ExifScan::Missing,
            };
            if exif_end > segment_end {
                return ExifScan::Missing;
            }
            if data[exif_start..exif_end].iter().eq(b"Exif\0\0".iter()) {
                return match parse_tiff_orientation(&data[exif_start + 6..]) {
                    Some(value) => ExifScan::Value(value),
                    None => ExifScan::Missing,
                };
            }
            // Not EXIF (XMP and some phone/editor writers put their own APP1
            // first). Keep scanning: returning here skipped a later Exif
            // segment, so the orientation was never applied and the preview
            // came out rotated.
        }
        pos = segment_end;
    }
    ExifScan::Truncated
}

pub(crate) fn parse_tiff_orientation(tiff: &[u8]) -> Option<u8> {
    if tiff.len() < 8 {
        return None;
    }
    let little = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let read_u16 = |offset: usize| -> Option<u16> {
        if offset + 2 > tiff.len() {
            return None;
        }
        Some(if little {
            u16::from_le_bytes([tiff[offset], tiff[offset + 1]])
        } else {
            u16::from_be_bytes([tiff[offset], tiff[offset + 1]])
        })
    };
    let read_u32 = |offset: usize| -> Option<u32> {
        if offset + 4 > tiff.len() {
            return None;
        }
        let bytes = [
            tiff[offset],
            tiff[offset + 1],
            tiff[offset + 2],
            tiff[offset + 3],
        ];
        Some(if little {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        })
    };
    let _magic = read_u16(2)?;
    let ifd0 = read_u32(4)? as usize;
    let entry_count = read_u16(ifd0)? as usize;
    let entries_start = ifd0.checked_add(2)?;
    for i in 0..entry_count {
        let entry = entries_start.checked_add(i.checked_mul(12)?)?;
        if entry.checked_add(12)? > tiff.len() {
            return None;
        }
        let tag = read_u16(entry)?;
        if tag == 0x0112 {
            return Some((read_u16(entry + 8)? & 0xFF) as u8);
        }
    }
    None
}

fn apply_orientation(img: DynamicImage, orientation: u8) -> DynamicImage {
    match orientation {
        1 => img,
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    }
}

/// Render a JPEG preview of `path` with the longest edge at most `max_edge`,
/// mirroring `app/api/files.py:_image_to_jpeg_preview`.
///
/// When `max_edge` is the default (512), reads/writes `IMAGE_PREVIEW_CACHE_DIR`
/// using the same key layout as Python so recognition can reuse thumbs.
pub fn image_preview_bytes(path: &str, max_edge: u32) -> Result<Vec<u8>> {
    let path = Path::new(path);
    let cache = preview_cache_path_for_source(path, max_edge);
    image_preview_bytes_with_cache(path, max_edge, cache)
}

pub(crate) fn image_preview_bytes_from_canonical(
    canonical_path: &Path,
    max_edge: u32,
) -> Result<Vec<u8>> {
    let cache = preview_cache_path_for_canonical(canonical_path, max_edge);
    image_preview_bytes_with_cache(canonical_path, max_edge, cache)
}

#[derive(Debug)]
pub struct NoEmbeddedPreviewError(pub &'static str);

impl std::fmt::Display for NoEmbeddedPreviewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for NoEmbeddedPreviewError {}

fn source_preview_gate() -> &'static (std::sync::Mutex<usize>, std::sync::Condvar) {
    static GATE: std::sync::OnceLock<(std::sync::Mutex<usize>, std::sync::Condvar)> =
        std::sync::OnceLock::new();
    GATE.get_or_init(|| (std::sync::Mutex::new(0), std::sync::Condvar::new()))
}

fn source_preview_max_concurrency() -> usize {
    static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("SOURCE_PREVIEW_MAX_CONCURRENCY")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(2)
    })
}

struct SourcePreviewSlotGuard;

impl SourcePreviewSlotGuard {
    fn acquire_blocking() -> Result<Self> {
        let (lock, condvar) = source_preview_gate();
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        let wait_limit = Duration::from_secs(30);
        let deadline = std::time::Instant::now() + wait_limit;
        while *active >= source_preview_max_concurrency() {
            let now = std::time::Instant::now();
            if now >= deadline {
                return Err(PreviewBusyError("source preview concurrency slot busy").into());
            }
            let (guard, _) = condvar
                .wait_timeout(active, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            active = guard;
        }
        *active += 1;
        Ok(SourcePreviewSlotGuard)
    }
}

impl Drop for SourcePreviewSlotGuard {
    fn drop(&mut self) {
        let (lock, condvar) = source_preview_gate();
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        condvar.notify_one();
    }
}

fn is_source_preview_format(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("psd") || ext.eq_ignore_ascii_case("psb") {
        Some("psd")
    } else if ext.eq_ignore_ascii_case("clip") {
        Some("clip")
    } else {
        None
    }
}

enum PsdEmbeddedPreview {
    Jpeg { bytes: Vec<u8>, swap_rb: bool },
    RawRgb(image::RgbImage),
}

/// Stream-extract Photoshop Image Resource `0x040C` (`1036`, RGB) or `0x0409`
/// (`1033`, BGR) in either `kJpegRGB` (`format = 1`) or `kRawRGB` (`format = 0`)
/// without decoding or reading layer pixel data.
fn extract_psd_embedded_preview(path: &Path) -> Result<PsdEmbeddedPreview> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(path)
        .with_context(|| format!("open psd for preview: {}", path.display()))?;
    let mut header = [0u8; 26];
    if file.read_exact(&mut header).is_err() || &header[0..4] != b"8BPS" {
        return Err(NoEmbeddedPreviewError("invalid PSD/PSB header").into());
    }
    let version = u16::from_be_bytes([header[4], header[5]]);
    if version != 1 && version != 2 {
        return Err(NoEmbeddedPreviewError("unsupported PSD/PSB version").into());
    }

    let mut u32_buf = [0u8; 4];
    file.read_exact(&mut u32_buf)
        .map_err(|_| NoEmbeddedPreviewError("truncated PSD color mode section"))?;
    let color_len = u32::from_be_bytes(u32_buf) as i64;
    file.seek(SeekFrom::Current(color_len))
        .map_err(|_| NoEmbeddedPreviewError("invalid PSD color mode length"))?;

    file.read_exact(&mut u32_buf)
        .map_err(|_| NoEmbeddedPreviewError("truncated PSD image resources"))?;
    let mut remaining = (u32::from_be_bytes(u32_buf) as u64).min(64 * 1024 * 1024);

    let mut fallback_1033: Option<PsdEmbeddedPreview> = None;
    while remaining >= 12 {
        let mut res_hdr = [0u8; 7];
        if file.read_exact(&mut res_hdr).is_err() {
            break;
        }
        let sig = &res_hdr[0..4];
        if !matches!(sig, b"8BIM" | b"MeSa" | b"PHUT" | b"AgHg" | b"DCSR") {
            break;
        }
        let res_id = u16::from_be_bytes([res_hdr[4], res_hdr[5]]);
        let name_len = res_hdr[6] as u64;
        let name_padded_total = (1 + name_len + 1) & !1;
        let name_rem = name_padded_total - 1;
        if name_rem > 0 && file.seek(SeekFrom::Current(name_rem as i64)).is_err() {
            break;
        }
        if file.read_exact(&mut u32_buf).is_err() {
            break;
        }
        let data_len = u32::from_be_bytes(u32_buf) as u64;
        let padded_data_len = (data_len + 1) & !1;
        let consumed_hdr = 7 + name_rem + 4;
        if remaining < consumed_hdr + padded_data_len {
            break;
        }
        remaining -= consumed_hdr + padded_data_len;

        if (res_id == 1036 || res_id == 1033) && data_len > 28 && data_len <= 32 * 1024 * 1024 {
            let mut thumb_hdr = [0u8; 28];
            if file.read_exact(&mut thumb_hdr).is_err() {
                break;
            }
            let fmt = u32::from_be_bytes([thumb_hdr[0], thumb_hdr[1], thumb_hdr[2], thumb_hdr[3]]);
            let payload_len = (data_len - 28) as usize;
            let swap_rb = res_id == 1033;
            if fmt == 1 && payload_len >= 4 {
                let mut jpeg_bytes = vec![0u8; payload_len];
                if file.read_exact(&mut jpeg_bytes).is_err() {
                    break;
                }
                let parsed = PsdEmbeddedPreview::Jpeg {
                    bytes: jpeg_bytes,
                    swap_rb,
                };
                if res_id == 1036 {
                    return Ok(parsed);
                }
                fallback_1033 = Some(parsed);
                if padded_data_len > data_len {
                    let _ = file.seek(SeekFrom::Current(1));
                }
                continue;
            } else if fmt == 0 {
                let width =
                    u32::from_be_bytes([thumb_hdr[4], thumb_hdr[5], thumb_hdr[6], thumb_hdr[7]]);
                let height =
                    u32::from_be_bytes([thumb_hdr[8], thumb_hdr[9], thumb_hdr[10], thumb_hdr[11]]);
                let width_bytes = u32::from_be_bytes([
                    thumb_hdr[12],
                    thumb_hdr[13],
                    thumb_hdr[14],
                    thumb_hdr[15],
                ]) as usize;
                let bpp = u16::from_be_bytes([thumb_hdr[24], thumb_hdr[25]]);
                let planes = u16::from_be_bytes([thumb_hdr[26], thumb_hdr[27]]);
                let min_row = (width as usize).saturating_mul(3);
                let row_stride = if width_bytes >= min_row {
                    width_bytes
                } else {
                    min_row
                };
                let needed = row_stride.checked_mul(height as usize);
                if (1..=4096).contains(&width)
                    && (1..=4096).contains(&height)
                    && bpp == 24
                    && planes == 1
                    && needed.is_some_and(|n| n <= payload_len && n <= 32 * 1024 * 1024)
                {
                    let read_len = needed.unwrap_or(0);
                    let mut raw_buf = vec![0u8; read_len];
                    if file.read_exact(&mut raw_buf).is_err() {
                        break;
                    }
                    let rgb = image::RgbImage::from_fn(width, height, |x, y| {
                        let off = (y as usize) * row_stride + (x as usize) * 3;
                        if swap_rb {
                            image::Rgb([raw_buf[off + 2], raw_buf[off + 1], raw_buf[off]])
                        } else {
                            image::Rgb([raw_buf[off], raw_buf[off + 1], raw_buf[off + 2]])
                        }
                    });
                    let parsed = PsdEmbeddedPreview::RawRgb(rgb);
                    if res_id == 1036 {
                        return Ok(parsed);
                    }
                    fallback_1033 = Some(parsed);
                    let extra = (padded_data_len as usize).saturating_sub(28 + read_len) as i64;
                    if extra > 0 && file.seek(SeekFrom::Current(extra)).is_err() {
                        break;
                    }
                    continue;
                }
            }
            let leftover = (padded_data_len - 28) as i64;
            if file.seek(SeekFrom::Current(leftover)).is_err() {
                break;
            }
        } else if file
            .seek(SeekFrom::Current(padded_data_len as i64))
            .is_err()
        {
            break;
        }
    }

    if let Some(preview) = fallback_1033 {
        return Ok(preview);
    }
    Err(NoEmbeddedPreviewError("PSD/PSB has no embedded thumbnail resource").into())
}

/// Stream-extract Clip Studio Paint `.clip` (`CSFCHUNK`) embedded SQLite `CanvasPreview` PNG.
fn extract_clip_embedded_preview_png(path: &Path) -> Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(path)
        .with_context(|| format!("open clip for preview: {}", path.display()))?;
    let file_len = file.metadata()?.len();
    if file_len < 40 {
        return Err(NoEmbeddedPreviewError("CLIP file too small").into());
    }

    let mut sqlite_bytes: Option<Vec<u8>> = None;
    let mut csf_hdr = [0u8; 24];
    if file.read_exact(&mut csf_hdr).is_ok() && &csf_hdr[0..8] == b"CSFCHUNK" {
        let declared_first = u64::from_be_bytes([
            csf_hdr[16],
            csf_hdr[17],
            csf_hdr[18],
            csf_hdr[19],
            csf_hdr[20],
            csf_hdr[21],
            csf_hdr[22],
            csf_hdr[23],
        ]);
        let start_pos = if (24..file_len).contains(&declared_first) {
            declared_first
        } else {
            24
        };
        if file.seek(SeekFrom::Start(start_pos)).is_ok() {
            for _ in 0..256 {
                let mut chnk = [0u8; 16];
                if file.read_exact(&mut chnk).is_err() || &chnk[0..4] != b"CHNK" {
                    break;
                }
                let chnk_len = u64::from_be_bytes([
                    chnk[8], chnk[9], chnk[10], chnk[11], chnk[12], chnk[13], chnk[14], chnk[15],
                ]);
                if &chnk[0..8] == b"CHNKSQLi" {
                    if (100..=64 * 1024 * 1024).contains(&chnk_len) {
                        let mut buf = vec![0u8; chnk_len as usize];
                        if file.read_exact(&mut buf).is_ok() {
                            sqlite_bytes = Some(buf);
                        }
                    }
                    break;
                }
                if chnk_len > file_len || file.seek(SeekFrom::Current(chnk_len as i64)).is_err() {
                    break;
                }
            }
        }
    }

    if sqlite_bytes.is_none() {
        let tail_window = file_len.min(16 * 1024 * 1024);
        if file.seek(SeekFrom::Start(file_len - tail_window)).is_ok() {
            let mut tail = vec![0u8; tail_window as usize];
            if file.read_exact(&mut tail).is_ok() {
                const MAGIC: &[u8; 16] = b"SQLite format 3\0";
                if let Some(pos) = tail.windows(16).rposition(|w| w == MAGIC) {
                    let slice = &tail[pos..];
                    if slice.len() >= 100 {
                        let raw_ps = u16::from_be_bytes([slice[16], slice[17]]);
                        let page_size: usize = if raw_ps == 1 { 65536 } else { raw_ps as usize };
                        let page_count =
                            u32::from_be_bytes([slice[28], slice[29], slice[30], slice[31]])
                                as usize;
                        let db_len = page_size.saturating_mul(page_count);
                        if db_len >= 100 && db_len <= slice.len() {
                            sqlite_bytes = Some(slice[..db_len].to_vec());
                        } else if slice.len() <= 32 * 1024 * 1024 {
                            sqlite_bytes = Some(slice.to_vec());
                        }
                    }
                }
            }
        }
    }

    let Some(db_bytes) = sqlite_bytes else {
        return Err(NoEmbeddedPreviewError("CLIP file has no SQLite preview chunk").into());
    };

    struct TempFileGuard(PathBuf);
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let tmp_path = std::env::temp_dir().join(format!(
        "gallery_clip_prev_{}_{}.sqlite",
        std::process::id(),
        PART_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let _guard = TempFileGuard(tmp_path.clone());
    std::fs::write(&tmp_path, &db_bytes).context("write temporary clip sqlite")?;

    let conn = rusqlite::Connection::open_with_flags(
        &tmp_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| NoEmbeddedPreviewError("failed to open embedded CLIP SQLite"))?;

    let png_bytes: Vec<u8> = conn
        .query_row("SELECT ImageData FROM CanvasPreview LIMIT 1", [], |r| {
            r.get(0)
        })
        .map_err(|_| NoEmbeddedPreviewError("CLIP SQLite has no CanvasPreview row"))?;

    if png_bytes.is_empty() {
        return Err(NoEmbeddedPreviewError("CLIP CanvasPreview is empty").into());
    }
    Ok(png_bytes)
}

fn source_embedded_preview_bytes(
    path: &Path,
    kind: &str,
    max_edge: u32,
    cache: Option<&Path>,
) -> Result<Vec<u8>> {
    let _slot = SourcePreviewSlotGuard::acquire_blocking()?;
    if let Some(cache_path) = cache {
        if cache_path.is_file() {
            if let Ok(bytes) = std::fs::read(cache_path) {
                if looks_like_jpeg(&bytes) {
                    return Ok(bytes);
                }
            }
        }
    }

    let out_jpeg = match kind {
        "psd" => match extract_psd_embedded_preview(path)? {
            PsdEmbeddedPreview::Jpeg {
                bytes: raw_jpeg,
                swap_rb: true,
            } => {
                let mut rgb = image::load_from_memory(&raw_jpeg)
                    .context("decode PSD 1033 thumbnail")?
                    .to_rgb8();
                for px in rgb.pixels_mut() {
                    px.0.swap(0, 2);
                }
                let effective_edge = max_edge.min(rgb.width().max(rgb.height())).max(1);
                dynamic_image_to_jpeg_preview_with_orientation(
                    &DynamicImage::ImageRgb8(rgb),
                    effective_edge,
                    1,
                )?
            }
            PsdEmbeddedPreview::Jpeg {
                bytes: raw_jpeg,
                swap_rb: false,
            } => {
                let reader = image::ImageReader::new(Cursor::new(&raw_jpeg))
                    .with_guessed_format()
                    .context("identify PSD 1036 thumbnail")?;
                let (w, h) = reader
                    .into_dimensions()
                    .context("read PSD 1036 dimensions")?;
                if w == 0 || h == 0 {
                    anyhow::bail!("invalid PSD 1036 dimensions");
                }
                if w <= max_edge && h <= max_edge && looks_like_jpeg(&raw_jpeg) {
                    raw_jpeg
                } else {
                    image_preview_bytes_from_memory(&raw_jpeg, max_edge)?
                }
            }
            PsdEmbeddedPreview::RawRgb(rgb) => {
                let effective_edge = max_edge.min(rgb.width().max(rgb.height())).max(1);
                dynamic_image_to_jpeg_preview_with_orientation(
                    &DynamicImage::ImageRgb8(rgb),
                    effective_edge,
                    1,
                )?
            }
        },
        "clip" => {
            let png_bytes = extract_clip_embedded_preview_png(path)?;
            let reader = image::ImageReader::new(Cursor::new(&png_bytes))
                .with_guessed_format()
                .context("identify CLIP CanvasPreview")?;
            let (w, h) = reader
                .into_dimensions()
                .context("read CLIP CanvasPreview dimensions")?;
            if w == 0 || h == 0 {
                anyhow::bail!("invalid CLIP CanvasPreview dimensions");
            }
            let effective_edge = max_edge.min(w.max(h)).max(1);
            image_preview_bytes_from_memory(&png_bytes, effective_edge)?
        }
        _ => return Err(NoEmbeddedPreviewError("unsupported source format").into()),
    };

    if let Some(cache_path) = cache {
        write_preview_cache(cache_path, &out_jpeg);
    }
    Ok(out_jpeg)
}

fn image_preview_bytes_with_cache(
    path: &Path,
    max_edge: u32,
    cache: Option<PathBuf>,
) -> Result<Vec<u8>> {
    // Derived once and reused for the write below: the key hashes the source's
    // (mtime, size), so recomputing it after the decode published the pixels we
    // read under the version key of a file that replaced it in the meantime.
    if let Some(cache) = cache.as_ref() {
        if let Ok(bytes) = std::fs::read(cache) {
            if looks_like_jpeg(&bytes) {
                return Ok(bytes);
            }
        }
    }
    let _inflight_guard = if let Some(cache_path) = cache.as_ref() {
        loop {
            match claim_preview_flight(cache_path) {
                PreviewFlightTicket::Leader(guard) => {
                    if let Ok(bytes) = std::fs::read(cache_path) {
                        if looks_like_jpeg(&bytes) {
                            return Ok(bytes);
                        }
                    }
                    break Some(guard);
                }
                PreviewFlightTicket::Follower(signal) => {
                    let (done, cv) = &*signal;
                    let mut finished = done.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let deadline = std::time::Instant::now() + preview_decode_wait_timeout();
                    while !*finished {
                        let now = std::time::Instant::now();
                        if now >= deadline {
                            return Err(PreviewBusyError(
                                "image preview decode concurrency slot busy",
                            )
                            .into());
                        }
                        let (guard, _) = cv
                            .wait_timeout(finished, deadline - now)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        finished = guard;
                    }
                    if let Ok(bytes) = std::fs::read(cache_path) {
                        if looks_like_jpeg(&bytes) {
                            return Ok(bytes);
                        }
                    }
                }
            }
        }
    } else {
        None
    };
    if let Some(source_kind) = is_source_preview_format(path) {
        return source_embedded_preview_bytes(path, source_kind, max_edge, cache.as_deref());
    }
    let _decode_slot = PreviewDecodeSlotGuard::acquire()?;
    let mut decode_reader = image::ImageReader::open(path)
        .with_context(|| format!("open image for preview: {}", path.display()))?
        .with_guessed_format()
        .context("identify image format")?;
    let source_limit = max_source_pixels();
    if source_limit > 0 {
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(source_limit.saturating_mul(4));
        decode_reader.limits(limits);
    }
    let mut decoder = decode_reader
        .into_decoder()
        .with_context(|| format!("read image dimensions: {}", path.display()))?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        anyhow::bail!("invalid image dimensions");
    }
    if source_limit > 0 && (width as u64) * (height as u64) > source_limit {
        anyhow::bail!("image is too large for preview");
    }
    let orientation = decoder
        .orientation()
        .map(|value| value.to_exif())
        .unwrap_or(1);
    let img = DynamicImage::from_decoder(decoder)
        .with_context(|| format!("decode image for preview: {}", path.display()))?;

    let bytes = dynamic_image_to_jpeg_preview_with_orientation_owned(img, max_edge, orientation)?;
    if let Some(cache) = cache.as_ref() {
        write_preview_cache(cache, &bytes);
    }
    Ok(bytes)
}

/// Convert a decoded DynamicImage into a scaled JPEG preview payload.
#[allow(dead_code)]
pub fn dynamic_image_to_jpeg_preview(img: &DynamicImage, max_edge: u32) -> Result<Vec<u8>> {
    dynamic_image_to_jpeg_preview_with_orientation(img, max_edge, 1)
}

fn dynamic_image_to_jpeg_preview_with_orientation(
    img: &DynamicImage,
    max_edge: u32,
    orientation: u8,
) -> Result<Vec<u8>> {
    let scaled = if img.width() <= max_edge && img.height() <= max_edge {
        img.clone()
    } else {
        img.thumbnail(max_edge, max_edge)
    };
    encode_thumb_jpeg_preview(apply_orientation(scaled, orientation))
}

fn dynamic_image_to_jpeg_preview_with_orientation_owned(
    img: DynamicImage,
    max_edge: u32,
    orientation: u8,
) -> Result<Vec<u8>> {
    let scaled = if img.width() <= max_edge && img.height() <= max_edge {
        img
    } else {
        img.thumbnail(max_edge, max_edge)
    };
    encode_thumb_jpeg_preview(apply_orientation(scaled, orientation))
}

fn encode_thumb_jpeg_preview(thumb: DynamicImage) -> Result<Vec<u8>> {
    let rgb = if matches!(
        thumb.color(),
        image::ColorType::Rgba8 | image::ColorType::La8
    ) || thumb.color().has_alpha()
    {
        let rgba = thumb.into_rgba8();
        let (width, height) = (rgba.width(), rgba.height());
        let mut rgb = image::RgbImage::new(width, height);
        let raw_rgba = rgba.as_raw();
        let raw_rgb = rgb.as_mut();
        for (src, dst) in raw_rgba
            .as_chunks::<4>()
            .0
            .iter()
            .zip(raw_rgb.as_chunks_mut::<3>().0.iter_mut())
        {
            let a = src[3] as u32;
            if a == 255 {
                dst[0] = src[0];
                dst[1] = src[1];
                dst[2] = src[2];
            } else if a == 0 {
                dst[0] = PREVIEW_BG[0];
                dst[1] = PREVIEW_BG[1];
                dst[2] = PREVIEW_BG[2];
            } else {
                let inv = 255 - a;
                dst[0] = ((src[0] as u32 * a + PREVIEW_BG[0] as u32 * inv + 127) / 255) as u8;
                dst[1] = ((src[1] as u32 * a + PREVIEW_BG[1] as u32 * inv + 127) / 255) as u8;
                dst[2] = ((src[2] as u32 * a + PREVIEW_BG[2] as u32 * inv + 127) / 255) as u8;
            }
        }
        rgb
    } else {
        thumb.into_rgb8()
    };

    let mut out = Cursor::new(Vec::new());
    {
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality());
        encoder
            .encode_image(&DynamicImage::ImageRgb8(rgb))
            .context("encode jpeg preview")?;
    }
    Ok(out.into_inner())
}

/// Render a JPEG preview from raw image bytes in memory (e.g. from an archive stream).
pub fn image_preview_bytes_from_memory(bytes: &[u8], max_edge: u32) -> Result<Vec<u8>> {
    let _decode_slot = PreviewDecodeSlotGuard::acquire()?;
    let source_limit = max_source_pixels();
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .context("identify in-memory image format")?;
    if source_limit > 0 {
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(source_limit.saturating_mul(4));
        reader.limits(limits);
    }
    let mut decoder = reader
        .into_decoder()
        .context("read in-memory image dimensions")?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        anyhow::bail!("invalid image dimensions");
    }
    if source_limit > 0 && (width as u64) * (height as u64) > source_limit {
        anyhow::bail!("image is too large for preview");
    }
    let orientation = decoder
        .orientation()
        .map(|value| value.to_exif())
        .unwrap_or(1);
    let img = DynamicImage::from_decoder(decoder).context("decode in-memory image for preview")?;
    dynamic_image_to_jpeg_preview_with_orientation_owned(img, max_edge, orientation)
}

fn maybe_cleanup_preview_cache(root: &Path, reserve_bytes: u64) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let last = PREVIEW_CACHE_LAST_CLEANUP.load(Ordering::Relaxed);
    if last > 0 && now.saturating_sub(last) < PREVIEW_CACHE_CLEANUP_INTERVAL {
        return;
    }
    {
        let max_bytes = preview_cache_max_bytes();
        let estimated = PREVIEW_CACHE_ESTIMATED_BYTES.load(Ordering::Relaxed);
        let target = max_bytes
            .saturating_mul(9)
            .checked_div(10)
            .unwrap_or(0)
            .saturating_sub(reserve_bytes);
        if max_bytes > 0
            && estimated != u64::MAX
            && estimated <= target
            && last > 0
            && now.saturating_sub(last) < PREVIEW_CACHE_PART_SWEEP_FLOOR
        {
            return;
        }
    }
    if PREVIEW_CACHE_CLEANUP_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let guard = CleanupFlightGuard(&PREVIEW_CACHE_CLEANUP_IN_FLIGHT);
    let last = PREVIEW_CACHE_LAST_CLEANUP.load(Ordering::Relaxed);
    if last > 0 && now.saturating_sub(last) < PREVIEW_CACHE_CLEANUP_INTERVAL {
        return;
    }
    if PREVIEW_CACHE_LAST_CLEANUP
        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    {
        let root_buf = root.to_path_buf();
        let max_bytes = preview_cache_max_bytes();
        let _ = std::thread::Builder::new()
            .name("preview-cache-gc".into())
            .spawn(move || {
                let _guard = guard;
                let _ = cleanup_preview_cache(&root_buf, max_bytes, reserve_bytes);
            });
    }
}

fn cleanup_preview_cache(
    root: &Path,
    max_bytes: u64,
    reserve_bytes: u64,
) -> std::io::Result<usize> {
    // `0` disables size-based cleanup instead of meaning "keep nothing": the
    // Python implementation reads it that way (`IMAGE_PREVIEW_CACHE_MAX_BYTES
    // <= 0` skips cleanup) and so does the sibling video-frame cache. Without
    // this, a `0` would walk the cache and delete the whole target directory —
    // the opposite of turning the feature off.
    let trim_entries = max_bytes > 0;
    let mut total = 0u64;
    let mut entries = Vec::new();
    let now = SystemTime::now();
    for entry in walkdir::WalkDir::new(root)
        .max_depth(3)
        .follow_links(false)
        .into_iter()
        .filter_map(|entry| entry.ok())
    {
        if !entry.file_type().is_file() {
            continue;
        }
        // Crash leftovers are named `<name>.part-<pid>-<seq>`, so
        // `extension()` yields `part-<pid>-<seq>` and the old
        // `extension == Some("part")` test never matched: they were neither
        // reclaimed nor counted, and the cache could grow past its budget.
        let part_name = entry.file_name().to_string_lossy();
        if part_name.ends_with(".part") || part_name.contains(".part-") {
            let stale = entry
                .metadata()
                .ok()
                .and_then(|meta| meta.modified().ok())
                .and_then(|modified| now.duration_since(modified).ok())
                .map(|age| age >= Duration::from_secs(300))
                .unwrap_or(false);
            if stale {
                let _ = std::fs::remove_file(entry.path());
            }
            continue;
        }
        if entry.path().extension().and_then(|ext| ext.to_str()) != Some("jpg") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let size = metadata.len();
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        total = total.saturating_add(size);
        if trim_entries {
            entries.push((modified, size, entry.path().to_path_buf()));
        }
    }
    let target = max_bytes
        .saturating_mul(9)
        .checked_div(10)
        .unwrap_or(0)
        .saturating_sub(reserve_bytes);
    // With cleanup disabled the walk still ran, and that is the whole point:
    // stale `.part` leftovers are removed above regardless of the size budget.
    // Skip sorting when already within budget.
    if !trim_entries || total <= target {
        PREVIEW_CACHE_ESTIMATED_BYTES.store(total, Ordering::Relaxed);
        return Ok(0);
    }
    entries.sort_by_key(|(modified, _, _)| *modified);
    let mut removed = 0usize;
    for (_, size, path) in entries {
        if total <= target {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total = total.saturating_sub(size);
            removed += 1;
        }
    }
    PREVIEW_CACHE_ESTIMATED_BYTES.store(total, Ordering::Relaxed);
    Ok(removed)
}

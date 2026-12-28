use std::io::{BufRead, BufReader, Cursor, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result};
use image::{DynamicImage, ImageDecoder};
use sha2::{Digest, Sha256};

use crate::fs_util::safe_canonicalize;
use crate::media_serve::{
    cleanup_lru_files_exts, env_non_empty, env_parse, env_parse_pos, file_mtime_nanos_size,
    has_ext_ci, next_temp_seq, read_bounded_zip_file, run_cmd_bounded, spawn_cache_gc,
    try_enter_cache_gc, wait_flight_signal, write_file_atomic, FlightTicket, InFlightMap, SlotGate,
    SlotGuard, TempPathGuard,
};
use crate::metadata_extract::{
    parse_tiff_header, rd_u16, read_arr, read_tiff_ifd, read_vec, seek_rel,
};
use crate::model_config::max_source_pixels;

const PREVIEW_READ_BUFFER_BYTES: usize = 256 * 1024;
const PREVIEW_MAX_CONCURRENCY_CAP: usize = 32;
const PREVIEW_BG: [u8; 3] = [15, 23, 42];
const DEFAULT_QUALITY: u8 = 72;
pub const DEFAULT_MAX_EDGE: u32 = 512;
const MIN_EDGE: u32 = 64;
const MAX_EDGE_LIMIT: u32 = 2048;
const PREVIEW_CACHE_VERSION: u32 = 1;
const PREVIEW_CACHE_CLEANUP_INTERVAL: u64 = 1800;
const PREVIEW_CACHE_PART_SWEEP_FLOOR: u64 = 6 * 3600;
const DEFAULT_IMAGE_PREVIEW_MAX_CONCURRENCY: usize = 4;
const DEFAULT_IMAGE_PREVIEW_WAIT_TIMEOUT_MS: u64 = 30_000;

static PREVIEW_CACHE_LAST_CLEANUP: AtomicU64 = AtomicU64::new(0);
static PREVIEW_CACHE_CLEANUP_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static PREVIEW_CACHE_ESTIMATED_BYTES: AtomicU64 = AtomicU64::new(u64::MAX);
static PREVIEW_DECODE_GATE: SlotGate = SlotGate::new();
static SOURCE_PREVIEW_GATE: SlotGate = SlotGate::new();
static PREVIEW_INFLIGHT: InFlightMap<PathBuf> = InFlightMap::new();
type PreviewFlightTicket = FlightTicket<PathBuf>;

macro_rules! static_msg_err {
    ($name:ident) => {
        #[derive(Debug)]
        pub struct $name(pub &'static str);
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.0)
            }
        }
        impl std::error::Error for $name {}
    };
}

static_msg_err!(PreviewBusyError);
static_msg_err!(NoEmbeddedPreviewError);

fn cached_in_prod<T: Copy + 'static>(cell: &'static OnceLock<T>, compute: fn() -> T) -> T {
    {
        *cell.get_or_init(compute)
    }
}

fn compute_preview_decode_limit() -> usize {
    let default_limit = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(DEFAULT_IMAGE_PREVIEW_MAX_CONCURRENCY)
        .clamp(DEFAULT_IMAGE_PREVIEW_MAX_CONCURRENCY, 16);
    env_parse_pos("IMAGE_PREVIEW_MAX_CONCURRENCY", default_limit)
        .clamp(1, PREVIEW_MAX_CONCURRENCY_CAP)
}

fn preview_decode_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    cached_in_prod(&LIMIT, compute_preview_decode_limit)
}

fn preview_decode_wait_timeout() -> Duration {
    static TIMEOUT_MS: OnceLock<u64> = OnceLock::new();
    Duration::from_millis(cached_in_prod(&TIMEOUT_MS, || {
        env_parse_pos(
            "IMAGE_PREVIEW_SLOT_WAIT_MS",
            DEFAULT_IMAGE_PREVIEW_WAIT_TIMEOUT_MS,
        )
    }))
}

struct PreviewDecodeSlotGuard(#[allow(dead_code)] SlotGuard);

impl PreviewDecodeSlotGuard {
    fn acquire() -> Result<Self> {
        Self::acquire_with_timeout(preview_decode_wait_timeout())
    }

    fn acquire_with_timeout(wait_limit: Duration) -> Result<Self> {
        PREVIEW_DECODE_GATE
            .acquire(preview_decode_limit(), wait_limit)
            .map(Self)
            .ok_or_else(|| PreviewBusyError("image preview decode concurrency slot busy").into())
    }
}

fn claim_preview_flight(cache_path: &Path) -> PreviewFlightTicket {
    PREVIEW_INFLIGHT.claim(cache_path.to_path_buf())
}

fn quality() -> u8 {
    env_parse("IMAGE_PREVIEW_QUALITY", DEFAULT_QUALITY).clamp(1, 100)
}

fn preview_cache_root_path() -> Option<PathBuf> {
    env_non_empty("IMAGE_PREVIEW_CACHE_DIR").map(PathBuf::from)
}

fn preview_cache_max_bytes() -> u64 {
    env_parse("IMAGE_PREVIEW_CACHE_MAX_BYTES", 10_000_000_000)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewFormat {
    Jpeg,
    Webp,
}

impl PreviewFormat {
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }

    pub fn cache_ext(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
        }
    }

    pub fn cache_format_tag(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Webp => "webp",
        }
    }
}

pub fn preview_format_from_env_and_accept(accept: Option<&str>) -> PreviewFormat {
    match env_non_empty("IMAGE_PREVIEW_FORMAT")
        .as_deref()
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("webp") => return PreviewFormat::Webp,
        Some("jpeg" | "jpg") => return PreviewFormat::Jpeg,
        _ => {}
    }
    let Some(raw) = accept else {
        return PreviewFormat::Jpeg;
    };
    for part in raw.split(',') {
        let mut segments = part.split(';').map(str::trim);
        let Some(media_range) = segments.next() else {
            continue;
        };
        if !media_range.eq_ignore_ascii_case("image/webp") {
            continue;
        }
        let mut q = 1.0f32;
        for param in segments {
            if let Some(val) = param
                .strip_prefix("q=")
                .or_else(|| param.strip_prefix("Q="))
            {
                q = val.trim().parse::<f32>().unwrap_or(0.0);
            }
        }
        if q > 0.0 {
            return PreviewFormat::Webp;
        }
    }
    PreviewFormat::Jpeg
}

pub fn preview_cache_path_for_source(full: &Path, max_edge: u32) -> Option<PathBuf> {
    preview_cache_path_for_canonical_with_format(
        &safe_canonicalize(full).ok()?,
        max_edge,
        PreviewFormat::Jpeg,
    )
}

pub(crate) fn preview_cache_path_for_canonical_with_format(
    full: &Path,
    max_edge: u32,
    format: PreviewFormat,
) -> Option<PathBuf> {
    if max_edge == 0 || preview_cache_max_bytes() == 0 {
        return None;
    }
    let root = preview_cache_root_path()?;
    let (mtime_ns, size) = file_mtime_nanos_size(full)?;
    let path_str = full.to_string_lossy().replace('\\', "/");
    let path_json = serde_json::to_string(&path_str).ok()?;
    // Keep exact SHA256 cache key payload layout compatible with existing JPEG caches.
    let payload = format!(
        "{{\"format\": \"{}\", \"max_edge\": {}, \"mtime_ns\": {}, \"path\": {}, \"quality\": {}, \"size\": {}, \"version\": {}}}",
        format.cache_format_tag(),
        max_edge,
        mtime_ns as i64,
        path_json,
        quality(),
        size,
        PREVIEW_CACHE_VERSION
    );
    let key = format!("{:x}", Sha256::digest(payload.as_bytes()));
    (key.len() >= 4).then(|| {
        root.join(&key[..2])
            .join(&key[2..4])
            .join(format!("{key}.{}", format.cache_ext()))
    })
}

pub fn existing_preview_cache_file(full: &Path) -> Option<PathBuf> {
    let canonical = safe_canonicalize(full).ok()?;
    for format in [PreviewFormat::Jpeg, PreviewFormat::Webp] {
        if let Some(path) =
            preview_cache_path_for_canonical_with_format(&canonical, DEFAULT_MAX_EDGE, format)
                .filter(|p| p.is_file())
        {
            return Some(path);
        }
    }
    None
}

pub(crate) fn write_preview_cache(cache_path: &Path, body: &[u8]) {
    write_preview_cache_for_format(cache_path, body, PreviewFormat::Jpeg);
}

pub(crate) fn write_preview_cache_for_format(
    cache_path: &Path,
    body: &[u8],
    format: PreviewFormat,
) {
    if let Some(root) = preview_cache_root_path() {
        let _ = std::fs::create_dir_all(&root);
        maybe_cleanup_preview_cache(&root, body.len() as u64);
    }
    let valid = match format {
        PreviewFormat::Jpeg => looks_like_jpeg(body),
        PreviewFormat::Webp => looks_like_webp(body),
    };
    if valid && write_file_atomic(cache_path, body, true) {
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

pub(crate) fn looks_like_jpeg(body: &[u8]) -> bool {
    body.len() >= 4 && body.starts_with(&[0xFF, 0xD8]) && body.ends_with(&[0xFF, 0xD9])
}

pub(crate) fn looks_like_webp(body: &[u8]) -> bool {
    body.len() >= 12 && &body[0..4] == b"RIFF" && &body[8..12] == b"WEBP"
}

fn encode_rgb_webp_preview(rgb: &image::RgbImage) -> Result<Vec<u8>> {
    let encoded = webp::Encoder::from_rgb(rgb.as_raw(), rgb.width(), rgb.height())
        .encode(quality() as f32)
        .to_vec();
    if !looks_like_webp(&encoded) {
        anyhow::bail!("webp encoder produced invalid RIFF/WEBP payload");
    }
    Ok(encoded)
}

fn encode_rgb_preview(rgb: &image::RgbImage, format: PreviewFormat) -> Result<Vec<u8>> {
    match format {
        PreviewFormat::Jpeg => encode_rgb_jpeg_preview(rgb),
        PreviewFormat::Webp => encode_rgb_webp_preview(rgb),
    }
}

pub(crate) fn write_exclusive_jpeg_cache(cache_path: &Path, body: &[u8]) -> bool {
    looks_like_jpeg(body) && write_file_atomic(cache_path, body, true)
}

pub fn clamp_max_edge(requested: Option<u32>) -> u32 {
    requested
        .unwrap_or(DEFAULT_MAX_EDGE)
        .clamp(MIN_EDGE, MAX_EDGE_LIMIT)
}

pub(crate) fn jpeg_exif_orientation(path: &Path) -> u8 {
    read_jpeg_exif_orientation(path).unwrap_or(1)
}

const EXIF_HEAD_INITIAL_BYTES: usize = 64 * 1024;
const EXIF_HEAD_MAX_BYTES: usize = 1024 * 1024;

fn read_jpeg_exif_orientation(path: &Path) -> Option<u8> {
    let file_len = std::fs::metadata(path).ok()?.len();
    let mut cap = EXIF_HEAD_INITIAL_BYTES;
    loop {
        let mut buf = Vec::with_capacity(cap.min(file_len as usize));
        std::fs::File::open(path)
            .ok()?
            .take(cap as u64)
            .read_to_end(&mut buf)
            .ok()?;
        match scan_jpeg_exif_orientation(&buf) {
            ExifScan::Value(v) => return Some(v),
            ExifScan::Missing => return None,
            ExifScan::Truncated => {
                if buf.len() as u64 >= file_len || buf.len() >= EXIF_HEAD_MAX_BYTES {
                    return None;
                }
                cap = (buf.len() * 4).clamp(EXIF_HEAD_INITIAL_BYTES, EXIF_HEAD_MAX_BYTES);
            }
        }
    }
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
        let Some(segment_end) = pos.checked_add(2).and_then(|v| v.checked_add(seg_len)) else {
            return ExifScan::Missing;
        };
        if seg_len < 2 || marker == 0xDA {
            return ExifScan::Missing;
        }
        if segment_end > data.len() {
            return ExifScan::Truncated;
        }
        if marker == 0xE1 {
            let exif_start = pos + 4;
            if exif_start + 6 > segment_end {
                return ExifScan::Missing;
            }
            if &data[exif_start..exif_start + 6] == b"Exif\0\0" {
                return parse_tiff_orientation(&data[exif_start + 6..])
                    .map_or(ExifScan::Missing, ExifScan::Value);
            }
        }
        pos = segment_end;
    }
    ExifScan::Truncated
}

pub(crate) fn parse_tiff_orientation(tiff: &[u8]) -> Option<u8> {
    let (be, ifd0) = parse_tiff_header(tiff, false)?;
    let mut orientation = None;
    read_tiff_ifd(tiff, ifd0, be, |tag, _, data| {
        if tag == 0x0112 && orientation.is_none() && data.len() >= 2 {
            orientation = Some((rd_u16(data, be) & 0xFF) as u8);
        }
    });
    orientation
}

fn parse_exif_orientation(exif: &[u8]) -> Option<u8> {
    parse_tiff_orientation(exif.strip_prefix(b"Exif\0\0").unwrap_or(exif))
}

fn fit_preview_dimensions(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    if width <= max_edge && height <= max_edge {
        return (width, height);
    }
    let ratio =
        (f64::from(max_edge) / f64::from(width)).min(f64::from(max_edge) / f64::from(height));
    let scale =
        |v: u32| ((f64::from(v) * ratio).round() as u64).clamp(1, u64::from(u32::MAX)) as u32;
    (scale(width), scale(height))
}

#[inline(always)]
fn composite_rgba_onto_bg(r: u8, g: u8, b: u8, a: u8) -> [u8; 3] {
    if a == 255 {
        [r, g, b]
    } else if a == 0 {
        PREVIEW_BG
    } else {
        let (a32, inv) = (u32::from(a), 255 - u32::from(a));
        [
            ((u32::from(r) * a32 + u32::from(PREVIEW_BG[0]) * inv + 127) / 255) as u8,
            ((u32::from(g) * a32 + u32::from(PREVIEW_BG[1]) * inv + 127) / 255) as u8,
            ((u32::from(b) * a32 + u32::from(PREVIEW_BG[2]) * inv + 127) / 255) as u8,
        ]
    }
}

fn apply_orientation_rgb(rgb: image::RgbImage, orientation: u8) -> image::RgbImage {
    let (w, h) = (rgb.width() as usize, rgb.height() as usize);
    if w == 0 || h == 0 || !matches!(orientation, 2..=8) {
        return rgb;
    }
    let src = rgb.as_raw();
    let mut dst = vec![0u8; src.len()];
    let s_stride = w * 3;
    let (out_w, out_h) = if orientation >= 5 { (h, w) } else { (w, h) };
    let d_stride = out_w * 3;
    if orientation == 4 {
        for y in 0..h {
            dst[(h - 1 - y) * d_stride..(h - y) * d_stride]
                .copy_from_slice(&src[y * s_stride..(y + 1) * s_stride]);
        }
    } else {
        for y in 0..h {
            let srow = &src[y * s_stride..(y + 1) * s_stride];
            for x in 0..w {
                let (dx, dy) = match orientation {
                    2 => (w - 1 - x, y),
                    3 => (w - 1 - x, h - 1 - y),
                    5 => (y, x),
                    6 => (h - 1 - y, x),
                    7 => (h - 1 - y, w - 1 - x),
                    8 => (y, w - 1 - x),
                    _ => unreachable!(),
                };
                let (s, d) = (x * 3, dy * d_stride + dx * 3);
                dst[d..d + 3].copy_from_slice(&srow[s..s + 3]);
            }
        }
    }
    image::RgbImage::from_raw(out_w as u32, out_h as u32, dst).expect("rgb orientation")
}

fn convert_scanline_to_rgb(src: &[u8], dst: &mut [u8], channels: usize) {
    match channels {
        3 => dst.copy_from_slice(&src[..dst.len()]),
        4 => {
            for (p, d) in src
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<3>().0.iter_mut())
            {
                *d = composite_rgba_onto_bg(p[0], p[1], p[2], p[3]);
            }
        }
        1 => {
            for (&l, d) in src.iter().zip(dst.as_chunks_mut::<3>().0.iter_mut()) {
                *d = [l, l, l];
            }
        }
        2 => {
            for (p, d) in src
                .as_chunks::<2>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<3>().0.iter_mut())
            {
                *d = composite_rgba_onto_bg(p[0], p[0], p[0], p[1]);
            }
        }
        _ => unreachable!(),
    }
}

struct StreamingBoxDownscaler {
    src_h: u32,
    dst_w: usize,
    dst_h: u32,
    channels: usize,
    x_ends: Vec<usize>,
    x_counts: Vec<u32>,
    accum: Vec<u32>,
    out_rgb: Vec<u8>,
    cur_src_y: u32,
    cur_dst_y: u32,
    next_y_end: u32,
    rows_in_band: u32,
}

impl StreamingBoxDownscaler {
    fn new(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32, channels: usize) -> Self {
        let dw = dst_w as usize;
        let (mut x_ends, mut x_counts, mut prev) =
            (Vec::with_capacity(dw), Vec::with_capacity(dw), 0usize);
        for ox in 0..dw {
            let end = (((ox as u64 + 1) * u64::from(src_w)) / u64::from(dst_w)) as usize;
            let end = end.max(prev + 1).min(src_w as usize);
            x_ends.push(end);
            x_counts.push((end - prev) as u32);
            prev = end;
        }
        Self {
            src_h,
            dst_w: dw,
            dst_h,
            channels,
            x_ends,
            x_counts,
            accum: vec![0u32; dw * channels],
            out_rgb: vec![0u8; dw * (dst_h as usize) * 3],
            cur_src_y: 0,
            cur_dst_y: 0,
            next_y_end: (u64::from(src_h) / u64::from(dst_h)).max(1) as u32,
            rows_in_band: 0,
        }
    }

    #[inline]
    fn push_const_row<const CH: usize>(&mut self, row: &[u8]) {
        debug_assert_eq!(self.channels, CH);
        let mut sx = 0usize;
        for (ox, &x_end) in self.x_ends.iter().enumerate() {
            let mut sums = [0u32; CH];
            for px in row[sx * CH..x_end * CH].as_chunks::<CH>().0 {
                for c in 0..CH {
                    sums[c] += u32::from(px[c]);
                }
            }
            let base = ox * CH;
            for (dst, sum) in self.accum[base..base + CH].iter_mut().zip(sums) {
                *dst += sum;
            }
            sx = x_end;
        }
        self.finish_row();
    }

    #[inline]
    fn push_rgb_row(&mut self, row: &[u8]) {
        self.push_const_row::<3>(row);
    }

    #[inline]
    fn push_channels_row(&mut self, row: &[u8]) {
        match self.channels {
            3 => self.push_const_row::<3>(row),
            4 => self.push_const_row::<4>(row),
            1 => self.push_const_row::<1>(row),
            2 => self.push_const_row::<2>(row),
            _ => unreachable!(),
        }
    }

    #[inline]
    fn finish_row(&mut self) {
        self.cur_src_y += 1;
        self.rows_in_band += 1;
        if self.cur_src_y < self.next_y_end || self.cur_dst_y >= self.dst_h {
            return;
        }
        let rows = self.rows_in_band;
        let out_off = (self.cur_dst_y as usize) * self.dst_w * 3;
        let out_row = &mut self.out_rgb[out_off..out_off + self.dst_w * 3];
        let ch = self.channels;
        for (ox, (&xc, dst)) in self
            .x_counts
            .iter()
            .zip(out_row.as_chunks_mut::<3>().0.iter_mut())
            .enumerate()
        {
            let count = xc * rows;
            let half = count >> 1;
            let avg = |idx: usize| ((self.accum[idx] + half) / count) as u8;
            let base = ox * ch;
            *dst = match ch {
                3 => [avg(base), avg(base + 1), avg(base + 2)],
                4 => composite_rgba_onto_bg(avg(base), avg(base + 1), avg(base + 2), avg(base + 3)),
                1 => {
                    let l = avg(base);
                    [l, l, l]
                }
                2 => {
                    let l = avg(base);
                    composite_rgba_onto_bg(l, l, l, avg(base + 1))
                }
                _ => unreachable!(),
            };
        }
        self.accum.fill(0);
        self.rows_in_band = 0;
        self.cur_dst_y += 1;
        if self.cur_dst_y < self.dst_h {
            self.next_y_end = ((((u64::from(self.cur_dst_y) + 1) * u64::from(self.src_h))
                / u64::from(self.dst_h)) as u32)
                .max(self.cur_src_y + 1)
                .min(self.src_h);
        }
    }

    fn into_rgb_image(self) -> image::RgbImage {
        image::RgbImage::from_raw(self.dst_w as u32, self.dst_h, self.out_rgb)
            .expect("streaming downscaler output dimensions")
    }
}

pub(crate) fn simd_resize_rgb8(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    alg: fast_image_resize::ResizeAlg,
) -> Option<image::RgbImage> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return None;
    }
    let expected = (src_w as usize)
        .checked_mul(src_h as usize)?
        .checked_mul(3)?;
    if src.len() < expected {
        return None;
    }
    let src_img = fast_image_resize::images::ImageRef::new(
        src_w,
        src_h,
        &src[..expected],
        fast_image_resize::PixelType::U8x3,
    )
    .ok()?;
    let mut dst_img =
        fast_image_resize::images::Image::new(dst_w, dst_h, fast_image_resize::PixelType::U8x3);
    let mut resizer = fast_image_resize::Resizer::new();
    let opts = fast_image_resize::ResizeOptions::new().resize_alg(alg);
    resizer.resize(&src_img, &mut dst_img, &opts).ok()?;
    image::RgbImage::from_raw(dst_w, dst_h, dst_img.into_vec())
}

fn downscale_rgb_area(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> image::RgbImage {
    if src_w == dst_w && src_h == dst_h {
        return image::RgbImage::from_raw(dst_w, dst_h, src.to_vec())
            .expect("exact rgb copy dimensions");
    }
    if let Some(resized) = simd_resize_rgb8(
        src,
        src_w,
        src_h,
        dst_w,
        dst_h,
        fast_image_resize::ResizeAlg::Convolution(fast_image_resize::FilterType::Box),
    ) {
        return resized;
    }
    if src_w >= dst_w * 2 && src_h >= dst_h * 2 {
        let mut ds = StreamingBoxDownscaler::new(src_w, src_h, dst_w, dst_h, 3);
        for row in src.chunks_exact((src_w as usize) * 3).take(src_h as usize) {
            ds.push_rgb_row(row);
        }
        return ds.into_rgb_image();
    }

    let (sw, sh, dw, dh) = (
        src_w as usize,
        src_h as usize,
        dst_w as usize,
        dst_h as usize,
    );
    let mut horiz = vec![0u8; dw * sh * 3];
    if sw == dw {
        horiz.copy_from_slice(&src[..dw * sh * 3]);
    } else {
        let spans: Vec<_> = (0..dw)
            .map(|ox| {
                let s = (ox as u64) * (sw as u64);
                let e = ((ox + 1) as u64) * (sw as u64);
                (
                    (s / dw as u64) as usize,
                    (dw as u32) - (s % dw as u64) as u32,
                    (e / dw as u64) as usize,
                    (e % dw as u64) as u32,
                )
            })
            .collect();
        let (denom, dw_u32) = (sw as u64, dw as u32);
        let (half, inv_sw) = (denom >> 1, (1u64 << 32).div_ceil(denom));
        for y in 0..sh {
            let srow = &src[y * sw * 3..(y + 1) * sw * 3];
            let drow = &mut horiz[y * dw * 3..(y + 1) * dw * 3];
            for (ox, &(x0, w0, x1, w1)) in spans.iter().enumerate() {
                let d = ox * 3;
                if x0 == x1 {
                    drow[d..d + 3].copy_from_slice(&srow[x0 * 3..x0 * 3 + 3]);
                    continue;
                }
                let s0 = x0 * 3;
                let mut acc = [
                    u32::from(srow[s0]) * w0,
                    u32::from(srow[s0 + 1]) * w0,
                    u32::from(srow[s0 + 2]) * w0,
                ];
                if x0 + 1 < x1 {
                    let mut mid = [0u32; 3];
                    for px in srow[(x0 + 1) * 3..x1 * 3].as_chunks::<3>().0 {
                        mid[0] += u32::from(px[0]);
                        mid[1] += u32::from(px[1]);
                        mid[2] += u32::from(px[2]);
                    }
                    for c in 0..3 {
                        acc[c] += mid[c] * dw_u32;
                    }
                }
                if w1 > 0 && x1 < sw {
                    let s1 = x1 * 3;
                    for c in 0..3 {
                        acc[c] += u32::from(srow[s1 + c]) * w1;
                    }
                }
                for c in 0..3 {
                    drow[d + c] = (((u64::from(acc[c]) + half) * inv_sw) >> 32).min(255) as u8;
                }
            }
        }
    }

    if sh == dh {
        return image::RgbImage::from_raw(dst_w, dst_h, horiz)
            .expect("horizontal-only area resize");
    }
    let row_bytes = dw * 3;
    let mut out = vec![0u8; dh * row_bytes];
    let (denom, dh_u32, dh_u64) = (sh as u64, dh as u32, dh as u64);
    let (half, inv_sh) = (denom >> 1, (1u64 << 32).div_ceil(denom));
    let mut col_acc = vec![0u32; row_bytes];
    for oy in 0..dh {
        let s = (oy as u64) * (sh as u64);
        let e = ((oy + 1) as u64) * (sh as u64);
        let (y0, w0, y1, w1) = (
            (s / dh_u64) as usize,
            (dh_u64 - (s % dh_u64)) as u32,
            (e / dh_u64) as usize,
            (e % dh_u64) as u32,
        );
        let drow = &mut out[oy * row_bytes..(oy + 1) * row_bytes];
        if y0 == y1 {
            drow.copy_from_slice(&horiz[y0 * row_bytes..(y0 + 1) * row_bytes]);
            continue;
        }
        for (acc, &v) in col_acc
            .iter_mut()
            .zip(&horiz[y0 * row_bytes..(y0 + 1) * row_bytes])
        {
            *acc = u32::from(v) * w0;
        }
        for y in (y0 + 1)..y1.min(sh) {
            for (acc, &v) in col_acc
                .iter_mut()
                .zip(&horiz[y * row_bytes..(y + 1) * row_bytes])
            {
                *acc += u32::from(v) * dh_u32;
            }
        }
        if w1 > 0 && y1 < sh {
            for (acc, &v) in col_acc
                .iter_mut()
                .zip(&horiz[y1 * row_bytes..(y1 + 1) * row_bytes])
            {
                *acc += u32::from(v) * w1;
            }
        }
        for (dst, &acc) in drow.iter_mut().zip(&col_acc) {
            *dst = (((u64::from(acc) + half) * inv_sh) >> 32).min(255) as u8;
        }
    }
    image::RgbImage::from_raw(dst_w, dst_h, out).expect("area resize output dimensions")
}

fn fast_dynamic_to_rgb_preview(img: DynamicImage, max_edge: u32) -> image::RgbImage {
    let (w, h) = (img.width(), img.height());
    let (dst_w, dst_h) = fit_preview_dimensions(w, h, max_edge);
    let needs_resize = dst_w < w || dst_h < h;
    let convert_or_scale = |raw: &[u8], channels: usize| {
        if !needs_resize {
            let mut out = vec![0u8; (w as usize) * (h as usize) * 3];
            convert_scanline_to_rgb(raw, &mut out, channels);
            image::RgbImage::from_raw(w, h, out).expect("direct rgb convert")
        } else {
            let mut ds = StreamingBoxDownscaler::new(w, h, dst_w, dst_h, channels);
            for row in raw.chunks_exact((w as usize) * channels).take(h as usize) {
                ds.push_channels_row(row);
            }
            ds.into_rgb_image()
        }
    };
    match img {
        DynamicImage::ImageRgb8(rgb) => {
            if !needs_resize {
                rgb
            } else {
                downscale_rgb_area(rgb.as_raw(), w, h, dst_w, dst_h)
            }
        }
        DynamicImage::ImageRgba8(rgba) => convert_or_scale(rgba.as_raw(), 4),
        DynamicImage::ImageLuma8(gray) => convert_or_scale(gray.as_raw(), 1),
        DynamicImage::ImageLumaA8(ga) => convert_or_scale(ga.as_raw(), 2),
        other => {
            if other.color().has_alpha() {
                fast_dynamic_to_rgb_preview(DynamicImage::ImageRgba8(other.into_rgba8()), max_edge)
            } else {
                fast_dynamic_to_rgb_preview(DynamicImage::ImageRgb8(other.into_rgb8()), max_edge)
            }
        }
    }
}

fn try_decode_png_streaming_preview<R: BufRead + Seek>(
    reader: R,
    max_edge: u32,
    source_limit: u64,
    format: PreviewFormat,
) -> Result<Option<Vec<u8>>> {
    let max_bytes = if source_limit > 0 {
        usize::try_from(source_limit.saturating_mul(4)).unwrap_or(usize::MAX)
    } else {
        usize::MAX
    };
    let mut decoder = png::Decoder::new_with_limits(reader, png::Limits { bytes: max_bytes });
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.ignore_checksums(true);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);

    let mut png_reader = decoder.read_info().context("read PNG header for preview")?;
    let (width, height, interlaced, orientation) = {
        let info = png_reader.info();
        (
            info.width,
            info.height,
            info.interlaced,
            info.exif_metadata
                .as_deref()
                .and_then(parse_exif_orientation)
                .unwrap_or(1),
        )
    };
    if width == 0 || height == 0 {
        anyhow::bail!("invalid image dimensions");
    }
    if source_limit > 0 && u64::from(width).saturating_mul(u64::from(height)) > source_limit {
        anyhow::bail!("image is too large for preview");
    }
    let (color_type, bit_depth) = png_reader.output_color_type();
    if interlaced || bit_depth != png::BitDepth::Eight {
        return Ok(None);
    }
    let channels = match color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Indexed => return Ok(None),
    };
    let (dst_w, dst_h) = fit_preview_dimensions(width, height, max_edge);
    let expected_row_len = (width as usize) * channels;
    let rgb = if dst_w == width && dst_h == height {
        let out_stride = (width as usize) * 3;
        let mut out = vec![0u8; (height as usize) * out_stride];
        for y in 0..height as usize {
            let row = png_reader
                .next_row()
                .context("decode PNG scanline for preview")?
                .ok_or_else(|| anyhow::anyhow!("truncated PNG image data"))?;
            let data = row.data();
            if data.len() < expected_row_len {
                anyhow::bail!("short PNG scanline");
            }
            convert_scanline_to_rgb(
                &data[..expected_row_len],
                &mut out[y * out_stride..(y + 1) * out_stride],
                channels,
            );
        }
        image::RgbImage::from_raw(width, height, out).expect("png direct rgb dimensions")
    } else {
        let mut ds = StreamingBoxDownscaler::new(width, height, dst_w, dst_h, channels);
        for _ in 0..height {
            let row = png_reader
                .next_row()
                .context("decode PNG scanline for preview")?
                .ok_or_else(|| anyhow::anyhow!("truncated PNG image data"))?;
            let data = row.data();
            if data.len() < expected_row_len {
                anyhow::bail!("short PNG scanline");
            }
            ds.push_channels_row(&data[..expected_row_len]);
        }
        ds.into_rgb_image()
    };
    encode_rgb_preview(&apply_orientation_rgb(rgb, orientation), format).map(Some)
}

// ---------------------------------------------------------------------------
// Fast DCT-scaled baseline JPEG preview decoder (1/8 DC-only & 1/4 2x2 IDCT)
// with single-pass zune-jpeg fallback for progressive / exotic / small JPEGs.
// ---------------------------------------------------------------------------

const JPEG_FAST_BITS: u32 = 11;
const JPEG_FAST_SIZE: usize = 1 << JPEG_FAST_BITS;

struct FastDcTable {
    fast: [u16; JPEG_FAST_SIZE], // (len << 8) | sym, or 0 for slow (>11 bits)
    maxcode_left: [u32; 17],
    valoffset: [i32; 17],
    huffval: [u8; 256],
    defined: bool,
}

impl Default for FastDcTable {
    fn default() -> Self {
        Self {
            fast: [0; JPEG_FAST_SIZE],
            maxcode_left: [0; 17],
            valoffset: [0; 17],
            huffval: [0; 256],
            defined: false,
        }
    }
}

struct FastAcTable {
    // Packed entry when code_len in 1..=11:
    // bits 0..4: code_len, bits 4..8: size, bits 8..12: run, bit 12: is_eob.
    fast: [u16; JPEG_FAST_SIZE],
    // Single-symbol AC skip table: low byte = code_len + size (0 => slow), high byte = k_inc (64 => EOB).
    skip_fast1: [u16; JPEG_FAST_SIZE],
    // Multi-symbol AC skip table (safe while k < 56): packs 1..=3 complete AC symbols per lookup.
    skip_fast2: [u16; JPEG_FAST_SIZE],
    maxcode_left: [u32; 17],
    valoffset: [i32; 17],
    huffval: [u8; 256],
    defined: bool,
}

impl Default for FastAcTable {
    fn default() -> Self {
        Self {
            fast: [0; JPEG_FAST_SIZE],
            skip_fast1: [0; JPEG_FAST_SIZE],
            skip_fast2: [0; JPEG_FAST_SIZE],
            maxcode_left: [0; 17],
            valoffset: [0; 17],
            huffval: [0; 256],
            defined: false,
        }
    }
}

fn build_huffman_canonical(
    counts: &[u8; 16],
    vals: &[u8],
    maxcode_left: &mut [u32; 17],
    valoffset: &mut [i32; 17],
    huffval: &mut [u8; 256],
) -> Option<Vec<(u8, u32, u8)>> {
    let total: usize = counts.iter().map(|&c| usize::from(c)).sum();
    if total > 256 || total > vals.len() {
        return None;
    }
    huffval[..total].copy_from_slice(&vals[..total]);
    let mut code: u32 = 0;
    let mut k = 0usize;
    let mut fast_entries = Vec::with_capacity(total);
    for (idx, &count) in counts.iter().enumerate() {
        let len = (idx + 1) as u32;
        let c = usize::from(count);
        if c == 0 {
            maxcode_left[len as usize] = 0;
            valoffset[len as usize] = 0;
        } else {
            valoffset[len as usize] = (code as i32) - (k as i32);
            for _ in 0..c {
                if code >= (1u32 << len) {
                    return None;
                }
                if len <= JPEG_FAST_BITS {
                    fast_entries.push((len as u8, code, vals[k]));
                }
                code += 1;
                k += 1;
            }
            maxcode_left[len as usize] = code << (16 - len);
        }
        code <<= 1;
    }
    Some(fast_entries)
}

impl FastDcTable {
    fn load(&mut self, counts: &[u8; 16], vals: &[u8]) -> bool {
        self.fast.fill(0);
        let Some(entries) = build_huffman_canonical(
            counts,
            vals,
            &mut self.maxcode_left,
            &mut self.valoffset,
            &mut self.huffval,
        ) else {
            return false;
        };
        for (len, code, sym) in entries {
            let shift = JPEG_FAST_BITS - u32::from(len);
            let start = (code as usize) << shift;
            let end = start + (1usize << shift);
            let packed = (u16::from(len) << 8) | u16::from(sym);
            self.fast[start..end].fill(packed);
        }
        self.defined = true;
        true
    }
}

impl FastAcTable {
    fn load(&mut self, counts: &[u8; 16], vals: &[u8]) -> bool {
        self.fast.fill(0);
        self.skip_fast1.fill(0);
        self.skip_fast2.fill(0);
        let Some(entries) = build_huffman_canonical(
            counts,
            vals,
            &mut self.maxcode_left,
            &mut self.valoffset,
            &mut self.huffval,
        ) else {
            return false;
        };
        for (len, code, sym) in entries {
            let shift = JPEG_FAST_BITS - u32::from(len);
            let start = (code as usize) << shift;
            let end = start + (1usize << shift);
            let run = u16::from(sym >> 4);
            let size = u16::from(sym & 0x0F);
            let is_eob = sym == 0x00;
            let packed = u16::from(len) | (size << 4) | (run << 8) | (u16::from(is_eob) << 12);
            self.fast[start..end].fill(packed);

            let total_bits = u16::from(len) + size;
            let k_inc: u16 = if is_eob { 64 } else { run + 1 };
            let skip1 = (k_inc << 8) | total_bits;
            self.skip_fast1[start..end].fill(skip1);
        }
        // Build multi-symbol AC skip table (safe while k < 56: k + acc_k <= 55 + 8 = 63 < 64).
        let mask = JPEG_FAST_SIZE - 1;
        for idx in 0..JPEG_FAST_SIZE {
            let e1 = self.skip_fast1[idx];
            if e1 == 0 {
                continue;
            }
            let mut acc_bits = u32::from(e1 & 0xFF);
            let mut acc_k = e1 >> 8;
            while acc_k <= 8 && acc_bits < JPEG_FAST_BITS {
                let rem = JPEG_FAST_BITS - acc_bits;
                let next_idx = (idx << acc_bits) & mask;
                let e_next = self.skip_fast1[next_idx];
                if e_next == 0 {
                    break;
                }
                let next_bits = u32::from(e_next & 0xFF);
                if next_bits > rem {
                    break;
                }
                let next_k = e_next >> 8;
                acc_bits += next_bits;
                if next_k >= 64 {
                    acc_k = 64;
                    break;
                }
                acc_k += next_k;
            }
            self.skip_fast2[idx] = (acc_k << 8) | (acc_bits as u16);
        }
        self.defined = true;
        true
    }
}

struct JpegBitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    bits: u32,
    marker: u8,
}

impl<'a> JpegBitReader<'a> {
    fn new(data: &'a [u8], start: usize) -> Self {
        Self {
            data,
            pos: start,
            buf: 0,
            bits: 0,
            marker: 0,
        }
    }

    #[inline(always)]
    fn refill(&mut self) {
        if self.marker == 0 {
            while self.bits <= 32 && self.pos + 4 <= self.data.len() {
                let word = u32::from_be_bytes([
                    self.data[self.pos],
                    self.data[self.pos + 1],
                    self.data[self.pos + 2],
                    self.data[self.pos + 3],
                ]);
                // SWAR test for any 0xFF byte in the 4-byte word.
                let inv = !word;
                if (inv.wrapping_sub(0x0101_0101) & !inv & 0x8080_8080) != 0 {
                    break;
                }
                self.buf |= u64::from(word) << (32 - self.bits);
                self.bits += 32;
                self.pos += 4;
            }
            if self.bits >= 32 {
                return;
            }
        }
        self.refill_slow();
    }

    #[cold]
    fn refill_slow(&mut self) {
        while self.bits <= 56 {
            if self.marker != 0 || self.pos >= self.data.len() {
                self.bits = 64;
                return;
            }
            let b = self.data[self.pos];
            self.pos += 1;
            if b == 0xFF {
                while self.pos < self.data.len() && self.data[self.pos] == 0xFF {
                    self.pos += 1;
                }
                if self.pos >= self.data.len() {
                    self.marker = 0xD9;
                    self.bits = 64;
                    return;
                }
                let next = self.data[self.pos];
                self.pos += 1;
                if next == 0x00 {
                    self.buf |= 0xFFu64 << (56 - self.bits);
                    self.bits += 8;
                } else {
                    self.marker = next;
                    self.bits = 64;
                    return;
                }
            } else {
                self.buf |= u64::from(b) << (56 - self.bits);
                self.bits += 8;
            }
        }
    }

    #[inline(always)]
    fn extend(v: i32, s: u32) -> i32 {
        let half = 1i32 << (s - 1);
        if v < half {
            v + ((-1i32) << s) + 1
        } else {
            v
        }
    }

    #[inline(always)]
    fn decode_slow(
        &mut self,
        maxcode_left: &[u32; 17],
        valoffset: &[i32; 17],
        huffval: &[u8; 256],
    ) -> Option<u8> {
        if self.bits < 16 {
            self.refill();
        }
        let code16 = (self.buf >> 48) as u32;
        for len in (JPEG_FAST_BITS as usize + 1)..=16 {
            if code16 < maxcode_left[len] {
                let code = (code16 >> (16 - len)) as i32;
                let idx = (code - valoffset[len]) as usize;
                if idx >= 256 {
                    return None;
                }
                self.buf <<= len as u32;
                self.bits -= len as u32;
                return Some(huffval[idx]);
            }
        }
        None
    }

    #[inline(always)]
    fn decode_dc(&mut self, table: &FastDcTable) -> Option<i32> {
        if self.bits < 27 {
            self.refill();
        }
        let entry = table.fast[(self.buf >> (64 - JPEG_FAST_BITS)) as usize];
        let s = if entry != 0 {
            let len = u32::from(entry >> 8);
            self.buf <<= len;
            self.bits -= len;
            u32::from(entry & 0xFF)
        } else {
            u32::from(self.decode_slow(&table.maxcode_left, &table.valoffset, &table.huffval)?)
        };
        if s == 0 {
            return Some(0);
        }
        if s > 15 {
            return None;
        }
        if self.bits < s {
            self.refill();
        }
        let v = (self.buf >> (64 - s)) as i32;
        self.buf <<= s;
        self.bits -= s;
        Some(Self::extend(v, s))
    }

    #[inline(always)]
    fn skip_ac_from(&mut self, mut k: usize, table: &FastAcTable) -> bool {
        let mut buf = self.buf;
        let mut bits = self.bits;
        let mut pos = self.pos;
        let data = self.data;
        let data_len = data.len();
        let skip2 = &table.skip_fast2;
        let skip1 = &table.skip_fast1;
        const SHIFT: u32 = 64 - JPEG_FAST_BITS;

        while k < 64 {
            if bits < 27 {
                if self.marker == 0 && pos + 4 <= data_len {
                    let word = u32::from_be_bytes([
                        data[pos],
                        data[pos + 1],
                        data[pos + 2],
                        data[pos + 3],
                    ]);
                    let inv = !word;
                    if (inv.wrapping_sub(0x0101_0101) & !inv & 0x8080_8080) == 0 {
                        buf |= u64::from(word) << (32 - bits);
                        bits += 32;
                        pos += 4;
                    } else {
                        self.buf = buf;
                        self.bits = bits;
                        self.pos = pos;
                        self.refill_slow();
                        buf = self.buf;
                        bits = self.bits;
                        pos = self.pos;
                    }
                } else {
                    self.buf = buf;
                    self.bits = bits;
                    self.pos = pos;
                    self.refill_slow();
                    buf = self.buf;
                    bits = self.bits;
                    pos = self.pos;
                }
            }
            let idx = (buf >> SHIFT) as usize;
            let entry = if k < 56 { skip2[idx] } else { skip1[idx] };
            if entry != 0 {
                let total = u32::from(entry & 0xFF);
                buf <<= total;
                bits -= total;
                k += usize::from(entry >> 8);
            } else {
                self.buf = buf;
                self.bits = bits;
                self.pos = pos;
                let Some(sym) =
                    self.decode_slow(&table.maxcode_left, &table.valoffset, &table.huffval)
                else {
                    return false;
                };
                if sym == 0x00 {
                    return true;
                }
                let run = usize::from(sym >> 4);
                let size = u32::from(sym & 0x0F);
                if size > 0 {
                    if self.bits < size {
                        self.refill();
                    }
                    self.buf <<= size;
                    self.bits -= size;
                }
                buf = self.buf;
                bits = self.bits;
                pos = self.pos;
                k += run + 1;
            }
        }
        self.buf = buf;
        self.bits = bits;
        self.pos = pos;
        true
    }

    /// Decode only DC (zz[0]) and skip all AC coefficients; returns `(c0 * q0)` -> 1x1 block avg.
    #[inline(always)]
    fn decode_block_1x1(
        &mut self,
        dc_pred: &mut i32,
        dc_table: &FastDcTable,
        ac_table: &FastAcTable,
        q0: i32,
    ) -> Option<i32> {
        let diff = self.decode_dc(dc_table)?;
        *dc_pred += diff;
        if !self.skip_ac_from(1, ac_table) {
            return None;
        }
        Some((((*dc_pred * q0) + 4) >> 3) + 128)
    }

    /// Decode DC (zz[0]) + top-left 2x2 AC (zz[1], zz[2], zz[4]) and fast-skip zz[5..63].
    /// Keeps bit-buffer state in local registers across DC, k=1..=4, and AC skipping.
    #[inline(always)]
    fn decode_block_2x2(
        &mut self,
        dc_pred: &mut i32,
        dc_table: &FastDcTable,
        ac_table: &FastAcTable,
        q: &[i32; 4], // [qt[0], qt[1], qt[2], qt[4]]
    ) -> Option<[i32; 4]> {
        let diff = self.decode_dc(dc_table)?;
        *dc_pred += diff;
        let c0 = *dc_pred * q[0];
        let mut c_h = 0i32;
        let mut c_v = 0i32;
        let mut c_d = 0i32;

        let mut buf = self.buf;
        let mut bits = self.bits;
        let mut pos = self.pos;
        let data = self.data;
        let data_len = data.len();
        const SHIFT: u32 = 64 - JPEG_FAST_BITS;

        let mut k = 1usize;
        while k <= 4 {
            if bits < 27 {
                if self.marker == 0 && pos + 4 <= data_len {
                    let word = u32::from_be_bytes([
                        data[pos],
                        data[pos + 1],
                        data[pos + 2],
                        data[pos + 3],
                    ]);
                    let inv = !word;
                    if (inv.wrapping_sub(0x0101_0101) & !inv & 0x8080_8080) == 0 {
                        buf |= u64::from(word) << (32 - bits);
                        bits += 32;
                        pos += 4;
                    } else {
                        self.buf = buf;
                        self.bits = bits;
                        self.pos = pos;
                        self.refill_slow();
                        buf = self.buf;
                        bits = self.bits;
                        pos = self.pos;
                    }
                } else {
                    self.buf = buf;
                    self.bits = bits;
                    self.pos = pos;
                    self.refill_slow();
                    buf = self.buf;
                    bits = self.bits;
                    pos = self.pos;
                }
            }
            let entry = ac_table.fast[(buf >> SHIFT) as usize];
            let (run, size, is_eob) = if entry != 0 {
                let code_len = u32::from(entry & 0xF);
                buf <<= code_len;
                bits -= code_len;
                (
                    usize::from((entry >> 8) & 0xF),
                    u32::from((entry >> 4) & 0xF),
                    (entry & 0x1000) != 0,
                )
            } else {
                self.buf = buf;
                self.bits = bits;
                self.pos = pos;
                let sym = self.decode_slow(
                    &ac_table.maxcode_left,
                    &ac_table.valoffset,
                    &ac_table.huffval,
                )?;
                buf = self.buf;
                bits = self.bits;
                pos = self.pos;
                (usize::from(sym >> 4), u32::from(sym & 0x0F), sym == 0x00)
            };
            if is_eob {
                k = 64;
                break;
            }
            k += run;
            if size > 0 {
                if size > 15 {
                    return None;
                }
                if bits < size {
                    self.buf = buf;
                    self.bits = bits;
                    self.pos = pos;
                    self.refill();
                    buf = self.buf;
                    bits = self.bits;
                    pos = self.pos;
                }
                let raw = (buf >> (64 - size)) as i32;
                buf <<= size;
                bits -= size;
                if k == 1 {
                    c_h = Self::extend(raw, size) * q[1];
                } else if k == 2 {
                    c_v = Self::extend(raw, size) * q[2];
                } else if k == 4 {
                    c_d = Self::extend(raw, size) * q[3];
                }
            }
            k += 1;
        }

        // Fast-skip remaining AC coefficients (k..64) using the same local registers!
        let skip2 = &ac_table.skip_fast2;
        let skip1 = &ac_table.skip_fast1;
        while k < 64 {
            if bits < 27 {
                if self.marker == 0 && pos + 4 <= data_len {
                    let word = u32::from_be_bytes([
                        data[pos],
                        data[pos + 1],
                        data[pos + 2],
                        data[pos + 3],
                    ]);
                    let inv = !word;
                    if (inv.wrapping_sub(0x0101_0101) & !inv & 0x8080_8080) == 0 {
                        buf |= u64::from(word) << (32 - bits);
                        bits += 32;
                        pos += 4;
                    } else {
                        self.buf = buf;
                        self.bits = bits;
                        self.pos = pos;
                        self.refill_slow();
                        buf = self.buf;
                        bits = self.bits;
                        pos = self.pos;
                    }
                } else {
                    self.buf = buf;
                    self.bits = bits;
                    self.pos = pos;
                    self.refill_slow();
                    buf = self.buf;
                    bits = self.bits;
                    pos = self.pos;
                }
            }
            let idx = (buf >> SHIFT) as usize;
            let entry = if k < 56 { skip2[idx] } else { skip1[idx] };
            if entry != 0 {
                let total = u32::from(entry & 0xFF);
                buf <<= total;
                bits -= total;
                k += usize::from(entry >> 8);
            } else {
                self.buf = buf;
                self.bits = bits;
                self.pos = pos;
                let sym = self.decode_slow(
                    &ac_table.maxcode_left,
                    &ac_table.valoffset,
                    &ac_table.huffval,
                )?;
                if sym == 0x00 {
                    buf = self.buf;
                    bits = self.bits;
                    pos = self.pos;
                    break;
                }
                let run = usize::from(sym >> 4);
                let size = u32::from(sym & 0x0F);
                if size > 0 {
                    if self.bits < size {
                        self.refill();
                    }
                    self.buf <<= size;
                    self.bits -= size;
                }
                buf = self.buf;
                bits = self.bits;
                pos = self.pos;
                k += run + 1;
            }
        }
        self.buf = buf;
        self.bits = bits;
        self.pos = pos;

        // Exact 4x4 quadrant average weights:
        // K  = (1/4) * sum_{x=0..3} cos((2x+1)*pi/16) * sqrt(2) = 0.906127446 ~= 232 / 256
        // K^2 = 0.821066948 ~= 210 / 256
        let h = (c_h * 232) >> 8;
        let v = (c_v * 232) >> 8;
        let d = (c_d * 210) >> 8;
        Some([
            (((c0 + h + v + d) + 4) >> 3) + 128,
            (((c0 - h + v - d) + 4) >> 3) + 128,
            (((c0 + h - v - d) + 4) >> 3) + 128,
            (((c0 - h - v + d) + 4) >> 3) + 128,
        ])
    }

    fn consume_restart_marker(&mut self, expected_rst: u8) -> bool {
        if self.marker != 0 {
            let m = self.marker;
            self.marker = 0;
            self.buf = 0;
            self.bits = 0;
            return m == expected_rst;
        }
        if self.bits >= 8 {
            return false;
        }
        self.buf = 0;
        self.bits = 0;
        while self.pos < self.data.len() && self.data[self.pos] == 0xFF {
            self.pos += 1;
        }
        if self.pos >= self.data.len() {
            return false;
        }
        let m = self.data[self.pos];
        self.pos += 1;
        m == expected_rst
    }
}

#[inline(always)]
fn ycbcr_to_rgb(y: i32, cb: i32, cr: i32) -> [u8; 3] {
    let cb = cb - 128;
    let cr = cr - 128;
    let y16 = y << 16;
    let r = ((y16 + 91_881 * cr + 32_768) >> 16).clamp(0, 255) as u8;
    let g = ((y16 - 22_554 * cb - 46_802 * cr + 32_768) >> 16).clamp(0, 255) as u8;
    let b = ((y16 + 116_130 * cb + 32_768) >> 16).clamp(0, 255) as u8;
    [r, g, b]
}

struct ParsedBaselineJpeg {
    width: u32,
    height: u32,
    orientation: u8,
    num_components: usize,
    h0: usize,
    v0: usize,
    qt_4: [[i32; 4]; 3],
    dc_id: [usize; 3],
    ac_id: [usize; 3],
    dc_tables: [FastDcTable; 4],
    ac_tables: [FastAcTable; 4],
    restart_interval: usize,
    scan_start: usize,
}

enum JpegHeaderResult {
    Baseline(Box<ParsedBaselineJpeg>),
    Fallback,
}

fn parse_baseline_jpeg_headers(data: &[u8], source_limit: u64) -> Result<JpegHeaderResult> {
    if data.len() < 4 || data[0..2] != [0xFF, 0xD8] {
        return Ok(JpegHeaderResult::Fallback);
    }
    let mut pos = 2usize;
    let mut qt_tables: [Option<[i32; 64]>; 4] = [None; 4];
    let mut dc_tables = [
        FastDcTable::default(),
        FastDcTable::default(),
        FastDcTable::default(),
        FastDcTable::default(),
    ];
    let mut ac_tables = [
        FastAcTable::default(),
        FastAcTable::default(),
        FastAcTable::default(),
        FastAcTable::default(),
    ];
    let mut orientation = 1u8;
    let mut seen_exif = false;
    let mut adobe_transform: Option<u8> = None;
    let mut restart_interval = 0usize;

    let mut width = 0u32;
    let mut height = 0u32;
    let mut num_components = 0usize;
    let mut comp_ids = [0u8; 3];
    let mut comp_h = [0usize; 3];
    let mut comp_v = [0usize; 3];
    let mut comp_qt = [0usize; 3];
    let mut seen_sof = false;

    while pos + 2 <= data.len() {
        if data[pos] != 0xFF {
            return Ok(JpegHeaderResult::Fallback);
        }
        while pos + 1 < data.len() && data[pos + 1] == 0xFF {
            pos += 1;
        }
        if pos + 2 > data.len() {
            return Ok(JpegHeaderResult::Fallback);
        }
        let marker = data[pos + 1];
        if marker == 0x00 || (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            pos += 2;
            continue;
        }
        if marker == 0xD9 {
            return Ok(JpegHeaderResult::Fallback);
        }
        if pos + 4 > data.len() {
            return Ok(JpegHeaderResult::Fallback);
        }
        let seg_len = usize::from(u16::from_be_bytes([data[pos + 2], data[pos + 3]]));
        if seg_len < 2 || pos + 2 + seg_len > data.len() {
            return Ok(JpegHeaderResult::Fallback);
        }
        let seg = &data[pos + 4..pos + 2 + seg_len];
        let seg_end = pos + 2 + seg_len;

        match marker {
            0xE1 => {
                // APP1: EXIF orientation (skip XMP and other APP1 segments).
                if !seen_exif && seg.starts_with(b"Exif\0\0") {
                    seen_exif = true;
                    if let Some(val) = parse_tiff_orientation(&seg[6..]) {
                        orientation = val;
                    }
                }
            }
            0xEE => {
                // APP14 Adobe color transform tag.
                if seg.len() >= 12 && seg.starts_with(b"Adobe") {
                    adobe_transform = Some(seg[11]);
                }
            }
            0xDB => {
                // DQT: Quantization table(s)
                let mut qpos = 0usize;
                while qpos < seg.len() {
                    let pq_tq = seg[qpos];
                    qpos += 1;
                    let pq = pq_tq >> 4;
                    let tq = usize::from(pq_tq & 0x0F);
                    if pq != 0 || tq >= 4 || qpos + 64 > seg.len() {
                        return Ok(JpegHeaderResult::Fallback);
                    }
                    let mut tbl = [0i32; 64];
                    for i in 0..64 {
                        tbl[i] = i32::from(seg[qpos + i]);
                    }
                    qt_tables[tq] = Some(tbl);
                    qpos += 64;
                }
            }
            0xC4 => {
                // DHT: Huffman table(s)
                let mut hpos = 0usize;
                while hpos < seg.len() {
                    if hpos + 17 > seg.len() {
                        return Ok(JpegHeaderResult::Fallback);
                    }
                    let tc_th = seg[hpos];
                    let tc = tc_th >> 4;
                    let th = usize::from(tc_th & 0x0F);
                    if th >= 4 || tc > 1 {
                        return Ok(JpegHeaderResult::Fallback);
                    }
                    let mut counts = [0u8; 16];
                    counts.copy_from_slice(&seg[hpos + 1..hpos + 17]);
                    let count_sum: usize = counts.iter().map(|&c| usize::from(c)).sum();
                    if hpos + 17 + count_sum > seg.len() {
                        return Ok(JpegHeaderResult::Fallback);
                    }
                    let vals = &seg[hpos + 17..hpos + 17 + count_sum];
                    let ok = if tc == 0 {
                        dc_tables[th].load(&counts, vals)
                    } else {
                        ac_tables[th].load(&counts, vals)
                    };
                    if !ok {
                        return Ok(JpegHeaderResult::Fallback);
                    }
                    hpos += 17 + count_sum;
                }
            }
            0xDD => {
                if seg.len() >= 2 {
                    restart_interval = usize::from(u16::from_be_bytes([seg[0], seg[1]]));
                }
            }
            0xC0 | 0xC1 => {
                // Baseline / Extended Sequential DCT
                if seg.len() < 6 {
                    return Ok(JpegHeaderResult::Fallback);
                }
                let precision = seg[0];
                height = u32::from(u16::from_be_bytes([seg[1], seg[2]]));
                width = u32::from(u16::from_be_bytes([seg[3], seg[4]]));
                num_components = usize::from(seg[5]);
                if width == 0 || height == 0 {
                    anyhow::bail!("invalid image dimensions");
                }
                if source_limit > 0
                    && u64::from(width).saturating_mul(u64::from(height)) > source_limit
                {
                    anyhow::bail!("image is too large for preview");
                }
                if precision != 8
                    || (num_components != 1 && num_components != 3)
                    || seg.len() < 6 + num_components * 3
                {
                    return Ok(JpegHeaderResult::Fallback);
                }
                for i in 0..num_components {
                    let off = 6 + i * 3;
                    comp_ids[i] = seg[off];
                    comp_h[i] = usize::from(seg[off + 1] >> 4);
                    comp_v[i] = usize::from(seg[off + 1] & 0x0F);
                    comp_qt[i] = usize::from(seg[off + 2]);
                    if comp_qt[i] >= 4 {
                        return Ok(JpegHeaderResult::Fallback);
                    }
                }
                seen_sof = true;
            }
            0xC2 | 0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => {
                // Progressive / lossless / arithmetic SOF: still enforce source pixel bomb limit.
                if seg.len() >= 5 {
                    let h = u32::from(u16::from_be_bytes([seg[1], seg[2]]));
                    let w = u32::from(u16::from_be_bytes([seg[3], seg[4]]));
                    if w == 0 || h == 0 {
                        anyhow::bail!("invalid image dimensions");
                    }
                    if source_limit > 0 && u64::from(w).saturating_mul(u64::from(h)) > source_limit
                    {
                        anyhow::bail!("image is too large for preview");
                    }
                }
                return Ok(JpegHeaderResult::Fallback);
            }
            0xDA => {
                // SOS: Start of Scan
                if !seen_sof || seg.len() < 1 + num_components * 2 + 3 {
                    return Ok(JpegHeaderResult::Fallback);
                }
                // Reject explicit Adobe RGB / non-YCbCr transforms and ASCII 'R','G','B' IDs.
                if num_components == 3 && (adobe_transform == Some(0) || comp_ids == *b"RGB") {
                    return Ok(JpegHeaderResult::Fallback);
                }
                // Only standard subsampling layouts:
                // 1 comp: 1x1; 3 comps: Y in {1x1, 2x1, 1x2, 2x2}, Cb/Cr = 1x1.
                if num_components == 1 {
                    if comp_h[0] != 1 || comp_v[0] != 1 {
                        return Ok(JpegHeaderResult::Fallback);
                    }
                } else if !matches!((comp_h[0], comp_v[0]), (1, 1) | (2, 1) | (1, 2) | (2, 2))
                    || comp_h[1] != 1
                    || comp_v[1] != 1
                    || comp_h[2] != 1
                    || comp_v[2] != 1
                {
                    return Ok(JpegHeaderResult::Fallback);
                }
                let ns = usize::from(seg[0]);
                if ns != num_components {
                    return Ok(JpegHeaderResult::Fallback);
                }
                let mut dc_id = [0usize; 3];
                let mut ac_id = [0usize; 3];
                for i in 0..ns {
                    let cs = seg[1 + i * 2];
                    if cs != comp_ids[i] {
                        return Ok(JpegHeaderResult::Fallback);
                    }
                    let td_ta = seg[2 + i * 2];
                    dc_id[i] = usize::from(td_ta >> 4);
                    ac_id[i] = usize::from(td_ta & 0x0F);
                    if dc_id[i] >= 4
                        || ac_id[i] >= 4
                        || !dc_tables[dc_id[i]].defined
                        || !ac_tables[ac_id[i]].defined
                    {
                        return Ok(JpegHeaderResult::Fallback);
                    }
                }
                let ss = seg[1 + ns * 2];
                let se = seg[2 + ns * 2];
                let ah_al = seg[3 + ns * 2];
                if ss != 0 || se != 63 || ah_al != 0 {
                    return Ok(JpegHeaderResult::Fallback);
                }
                let mut qt_4 = [[0i32; 4]; 3];
                for i in 0..num_components {
                    let Some(qt) = qt_tables[comp_qt[i]] else {
                        return Ok(JpegHeaderResult::Fallback);
                    };
                    qt_4[i] = [qt[0], qt[1], qt[2], qt[4]];
                }
                return Ok(JpegHeaderResult::Baseline(Box::new(ParsedBaselineJpeg {
                    width,
                    height,
                    orientation,
                    num_components,
                    h0: comp_h[0],
                    v0: comp_v[0],
                    qt_4,
                    dc_id,
                    ac_id,
                    dc_tables,
                    ac_tables,
                    restart_interval,
                    scan_start: seg_end,
                })));
            }
            _ => {}
        }
        pos = seg_end;
    }
    Ok(JpegHeaderResult::Fallback)
}

#[inline(always)]
fn set_rgb_checked(
    buf: &mut [u8],
    stride: usize,
    out_w: usize,
    out_h: usize,
    x: usize,
    y: usize,
    rgb: [u8; 3],
) {
    if x < out_w && y < out_h {
        let off = y * stride + x * 3;
        buf[off] = rgb[0];
        buf[off + 1] = rgb[1];
        buf[off + 2] = rgb[2];
    }
}

fn decode_baseline_jpeg_scaled_rgb(
    data: &[u8],
    hdr: &ParsedBaselineJpeg,
    scale_div: u32, // 8 (1/8 DC-only) or 4 (1/4 2x2 IDCT)
) -> Option<(Vec<u8>, u32, u32)> {
    debug_assert!(scale_div == 8 || scale_div == 4);
    let out_w = hdr.width.div_ceil(scale_div) as usize;
    let out_h = hdr.height.div_ceil(scale_div) as usize;
    let mcu_w_px = (hdr.h0 * 8) as u32;
    let mcu_h_px = (hdr.v0 * 8) as u32;
    let mcu_cols = hdr.width.div_ceil(mcu_w_px) as usize;
    let mcu_rows = hdr.height.div_ceil(mcu_h_px) as usize;
    let total_mcus = mcu_cols.checked_mul(mcu_rows)?;

    let mut out = vec![0u8; out_w.checked_mul(out_h)?.checked_mul(3)?];
    let stride = out_w * 3;
    let mut br = JpegBitReader::new(data, hdr.scan_start);
    let mut dc_pred = [0i32; 3];
    let mut mcu_in_interval = 0usize;
    let mut mcu_done = 0usize;
    let mut next_rst = 0u8;

    let y_dc = &hdr.dc_tables[hdr.dc_id[0]];
    let y_ac = &hdr.ac_tables[hdr.ac_id[0]];
    let y_qt = &hdr.qt_4[0];

    if hdr.num_components == 1 {
        for my in 0..mcu_rows {
            for mx in 0..mcu_cols {
                if scale_div == 8 {
                    let yv = br
                        .decode_block_1x1(&mut dc_pred[0], y_dc, y_ac, y_qt[0])?
                        .clamp(0, 255) as u8;
                    set_rgb_checked(&mut out, stride, out_w, out_h, mx, my, [yv, yv, yv]);
                } else {
                    let q = br.decode_block_2x2(&mut dc_pred[0], y_dc, y_ac, y_qt)?;
                    let bx = mx * 2;
                    let by = my * 2;
                    let c0 = q[0].clamp(0, 255) as u8;
                    let c1 = q[1].clamp(0, 255) as u8;
                    let c2 = q[2].clamp(0, 255) as u8;
                    let c3 = q[3].clamp(0, 255) as u8;
                    set_rgb_checked(&mut out, stride, out_w, out_h, bx, by, [c0, c0, c0]);
                    set_rgb_checked(&mut out, stride, out_w, out_h, bx + 1, by, [c1, c1, c1]);
                    set_rgb_checked(&mut out, stride, out_w, out_h, bx, by + 1, [c2, c2, c2]);
                    set_rgb_checked(&mut out, stride, out_w, out_h, bx + 1, by + 1, [c3, c3, c3]);
                }
                mcu_done += 1;
                if hdr.restart_interval > 0 && mcu_done < total_mcus {
                    mcu_in_interval += 1;
                    if mcu_in_interval == hdr.restart_interval {
                        if !br.consume_restart_marker(0xD0 + (next_rst & 7)) {
                            return None;
                        }
                        next_rst = next_rst.wrapping_add(1);
                        dc_pred = [0; 3];
                        mcu_in_interval = 0;
                    }
                }
            }
        }
        return Some((out, out_w as u32, out_h as u32));
    }

    let cb_dc = &hdr.dc_tables[hdr.dc_id[1]];
    let cb_ac = &hdr.ac_tables[hdr.ac_id[1]];
    let cb_qt = &hdr.qt_4[1];
    let cr_dc = &hdr.dc_tables[hdr.dc_id[2]];
    let cr_ac = &hdr.ac_tables[hdr.ac_id[2]];
    let cr_qt = &hdr.qt_4[2];

    for my in 0..mcu_rows {
        for mx in 0..mcu_cols {
            if scale_div == 8 {
                match (hdr.h0, hdr.v0) {
                    (2, 2) => {
                        // 4:2:0: 4 Y (1x1 each) + 1 Cb (2x2) + 1 Cr (2x2) -> 2x2 pixels
                        let y00 = br.decode_block_1x1(&mut dc_pred[0], y_dc, y_ac, y_qt[0])?;
                        let y10 = br.decode_block_1x1(&mut dc_pred[0], y_dc, y_ac, y_qt[0])?;
                        let y01 = br.decode_block_1x1(&mut dc_pred[0], y_dc, y_ac, y_qt[0])?;
                        let y11 = br.decode_block_1x1(&mut dc_pred[0], y_dc, y_ac, y_qt[0])?;
                        let cb = br.decode_block_2x2(&mut dc_pred[1], cb_dc, cb_ac, cb_qt)?;
                        let cr = br.decode_block_2x2(&mut dc_pred[2], cr_dc, cr_ac, cr_qt)?;
                        let bx = mx * 2;
                        let by = my * 2;
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx,
                            by,
                            ycbcr_to_rgb(y00, cb[0], cr[0]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx + 1,
                            by,
                            ycbcr_to_rgb(y10, cb[1], cr[1]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx,
                            by + 1,
                            ycbcr_to_rgb(y01, cb[2], cr[2]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx + 1,
                            by + 1,
                            ycbcr_to_rgb(y11, cb[3], cr[3]),
                        );
                    }
                    (1, 1) => {
                        // 4:4:4: 1 Y + 1 Cb + 1 Cr -> 1 pixel
                        let y0 = br.decode_block_1x1(&mut dc_pred[0], y_dc, y_ac, y_qt[0])?;
                        let cb = br.decode_block_1x1(&mut dc_pred[1], cb_dc, cb_ac, cb_qt[0])?;
                        let cr = br.decode_block_1x1(&mut dc_pred[2], cr_dc, cr_ac, cr_qt[0])?;
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            mx,
                            my,
                            ycbcr_to_rgb(y0, cb, cr),
                        );
                    }
                    (2, 1) => {
                        // 4:2:2: 2 Y + 1 Cb (2x2 -> avg vertical) + 1 Cr -> 2x1 pixels
                        let y0 = br.decode_block_1x1(&mut dc_pred[0], y_dc, y_ac, y_qt[0])?;
                        let y1 = br.decode_block_1x1(&mut dc_pred[0], y_dc, y_ac, y_qt[0])?;
                        let cb = br.decode_block_2x2(&mut dc_pred[1], cb_dc, cb_ac, cb_qt)?;
                        let cr = br.decode_block_2x2(&mut dc_pred[2], cr_dc, cr_ac, cr_qt)?;
                        let bx = mx * 2;
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx,
                            my,
                            ycbcr_to_rgb(y0, (cb[0] + cb[2]) >> 1, (cr[0] + cr[2]) >> 1),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx + 1,
                            my,
                            ycbcr_to_rgb(y1, (cb[1] + cb[3]) >> 1, (cr[1] + cr[3]) >> 1),
                        );
                    }
                    (1, 2) => {
                        // 4:4:0: 2 Y + 1 Cb (2x2 -> avg horizontal) + 1 Cr -> 1x2 pixels
                        let y0 = br.decode_block_1x1(&mut dc_pred[0], y_dc, y_ac, y_qt[0])?;
                        let y1 = br.decode_block_1x1(&mut dc_pred[0], y_dc, y_ac, y_qt[0])?;
                        let cb = br.decode_block_2x2(&mut dc_pred[1], cb_dc, cb_ac, cb_qt)?;
                        let cr = br.decode_block_2x2(&mut dc_pred[2], cr_dc, cr_ac, cr_qt)?;
                        let by = my * 2;
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            mx,
                            by,
                            ycbcr_to_rgb(y0, (cb[0] + cb[1]) >> 1, (cr[0] + cr[1]) >> 1),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            mx,
                            by + 1,
                            ycbcr_to_rgb(y1, (cb[2] + cb[3]) >> 1, (cr[2] + cr[3]) >> 1),
                        );
                    }
                    _ => return None,
                }
            } else {
                // scale_div == 4 (2x2 pixels per 8x8 Y block)
                match (hdr.h0, hdr.v0) {
                    (2, 2) => {
                        // 4:2:0: 4 Y (2x2 each) + 1 Cb (2x2) + 1 Cr (2x2) -> 4x4 pixels
                        let y00 = br.decode_block_2x2(&mut dc_pred[0], y_dc, y_ac, y_qt)?;
                        let y10 = br.decode_block_2x2(&mut dc_pred[0], y_dc, y_ac, y_qt)?;
                        let y01 = br.decode_block_2x2(&mut dc_pred[0], y_dc, y_ac, y_qt)?;
                        let y11 = br.decode_block_2x2(&mut dc_pred[0], y_dc, y_ac, y_qt)?;
                        let cb = br.decode_block_2x2(&mut dc_pred[1], cb_dc, cb_ac, cb_qt)?;
                        let cr = br.decode_block_2x2(&mut dc_pred[2], cr_dc, cr_ac, cr_qt)?;
                        let bx = mx * 4;
                        let by = my * 4;
                        let blocks = [
                            (y00, cb[0], cr[0], bx, by),
                            (y10, cb[1], cr[1], bx + 2, by),
                            (y01, cb[2], cr[2], bx, by + 2),
                            (y11, cb[3], cr[3], bx + 2, by + 2),
                        ];
                        for (yb, cbv, crv, x0, y0) in blocks {
                            set_rgb_checked(
                                &mut out,
                                stride,
                                out_w,
                                out_h,
                                x0,
                                y0,
                                ycbcr_to_rgb(yb[0], cbv, crv),
                            );
                            set_rgb_checked(
                                &mut out,
                                stride,
                                out_w,
                                out_h,
                                x0 + 1,
                                y0,
                                ycbcr_to_rgb(yb[1], cbv, crv),
                            );
                            set_rgb_checked(
                                &mut out,
                                stride,
                                out_w,
                                out_h,
                                x0,
                                y0 + 1,
                                ycbcr_to_rgb(yb[2], cbv, crv),
                            );
                            set_rgb_checked(
                                &mut out,
                                stride,
                                out_w,
                                out_h,
                                x0 + 1,
                                y0 + 1,
                                ycbcr_to_rgb(yb[3], cbv, crv),
                            );
                        }
                    }
                    (1, 1) => {
                        // 4:4:4: 1 Y (2x2) + 1 Cb (2x2) + 1 Cr (2x2) -> 2x2 pixels
                        let yb = br.decode_block_2x2(&mut dc_pred[0], y_dc, y_ac, y_qt)?;
                        let cb = br.decode_block_2x2(&mut dc_pred[1], cb_dc, cb_ac, cb_qt)?;
                        let cr = br.decode_block_2x2(&mut dc_pred[2], cr_dc, cr_ac, cr_qt)?;
                        let bx = mx * 2;
                        let by = my * 2;
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx,
                            by,
                            ycbcr_to_rgb(yb[0], cb[0], cr[0]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx + 1,
                            by,
                            ycbcr_to_rgb(yb[1], cb[1], cr[1]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx,
                            by + 1,
                            ycbcr_to_rgb(yb[2], cb[2], cr[2]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx + 1,
                            by + 1,
                            ycbcr_to_rgb(yb[3], cb[3], cr[3]),
                        );
                    }
                    (2, 1) => {
                        // 4:2:2: 2 Y (2x2 each) + 1 Cb (2x2) + 1 Cr (2x2) -> 4x2 pixels
                        let y0 = br.decode_block_2x2(&mut dc_pred[0], y_dc, y_ac, y_qt)?;
                        let y1 = br.decode_block_2x2(&mut dc_pred[0], y_dc, y_ac, y_qt)?;
                        let cb = br.decode_block_2x2(&mut dc_pred[1], cb_dc, cb_ac, cb_qt)?;
                        let cr = br.decode_block_2x2(&mut dc_pred[2], cr_dc, cr_ac, cr_qt)?;
                        let bx = mx * 4;
                        let by = my * 2;
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx,
                            by,
                            ycbcr_to_rgb(y0[0], cb[0], cr[0]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx + 1,
                            by,
                            ycbcr_to_rgb(y0[1], cb[0], cr[0]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx,
                            by + 1,
                            ycbcr_to_rgb(y0[2], cb[2], cr[2]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx + 1,
                            by + 1,
                            ycbcr_to_rgb(y0[3], cb[2], cr[2]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx + 2,
                            by,
                            ycbcr_to_rgb(y1[0], cb[1], cr[1]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx + 3,
                            by,
                            ycbcr_to_rgb(y1[1], cb[1], cr[1]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx + 2,
                            by + 1,
                            ycbcr_to_rgb(y1[2], cb[3], cr[3]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx + 3,
                            by + 1,
                            ycbcr_to_rgb(y1[3], cb[3], cr[3]),
                        );
                    }
                    (1, 2) => {
                        // 4:4:0: 2 Y (2x2 each) + 1 Cb (2x2) + 1 Cr (2x2) -> 2x4 pixels
                        let y0 = br.decode_block_2x2(&mut dc_pred[0], y_dc, y_ac, y_qt)?;
                        let y1 = br.decode_block_2x2(&mut dc_pred[0], y_dc, y_ac, y_qt)?;
                        let cb = br.decode_block_2x2(&mut dc_pred[1], cb_dc, cb_ac, cb_qt)?;
                        let cr = br.decode_block_2x2(&mut dc_pred[2], cr_dc, cr_ac, cr_qt)?;
                        let bx = mx * 2;
                        let by = my * 4;
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx,
                            by,
                            ycbcr_to_rgb(y0[0], cb[0], cr[0]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx + 1,
                            by,
                            ycbcr_to_rgb(y0[1], cb[1], cr[1]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx,
                            by + 1,
                            ycbcr_to_rgb(y0[2], cb[0], cr[0]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx + 1,
                            by + 1,
                            ycbcr_to_rgb(y0[3], cb[1], cr[1]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx,
                            by + 2,
                            ycbcr_to_rgb(y1[0], cb[2], cr[2]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx + 1,
                            by + 2,
                            ycbcr_to_rgb(y1[1], cb[3], cr[3]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx,
                            by + 3,
                            ycbcr_to_rgb(y1[2], cb[2], cr[2]),
                        );
                        set_rgb_checked(
                            &mut out,
                            stride,
                            out_w,
                            out_h,
                            bx + 1,
                            by + 3,
                            ycbcr_to_rgb(y1[3], cb[3], cr[3]),
                        );
                    }
                    _ => return None,
                }
            }
            mcu_done += 1;
            if hdr.restart_interval > 0 && mcu_done < total_mcus {
                mcu_in_interval += 1;
                if mcu_in_interval == hdr.restart_interval {
                    if !br.consume_restart_marker(0xD0 + (next_rst & 7)) {
                        return None;
                    }
                    next_rst = next_rst.wrapping_add(1);
                    dc_pred = [0; 3];
                    mcu_in_interval = 0;
                }
            }
        }
    }
    Some((out, out_w as u32, out_h as u32))
}

/// Fast JPEG preview path:
/// 1. Parses headers + EXIF once, enforcing `MAX_SOURCE_PIXELS` before allocating pixels.
/// 2. Uses DCT 1/8 (DC-only) or 1/4 (2x2 quadrant IDCT) scaled decoding for large baseline JPEGs.
/// 3. Falls back to single-pass `zune-jpeg` direct decode (avoiding `image::JpegDecoder`'s
///    triple header parse) + fast row-major area downscaling for small/progressive/CMYK JPEGs.
fn decode_jpeg_preview_from_bytes(
    data: &[u8],
    max_edge: u32,
    source_limit: u64,
    format: PreviewFormat,
) -> Result<Option<Vec<u8>>> {
    if let JpegHeaderResult::Baseline(hdr) = parse_baseline_jpeg_headers(data, source_limit)? {
        let (dst_w, dst_h) = fit_preview_dimensions(hdr.width, hdr.height, max_edge);
        let scale_div = if hdr.width.div_ceil(8) >= dst_w && hdr.height.div_ceil(8) >= dst_h {
            Some(8)
        } else if hdr.width.div_ceil(4) >= dst_w && hdr.height.div_ceil(4) >= dst_h {
            Some(4)
        } else {
            None
        };
        if let Some((scaled_rgb, sw, sh)) =
            scale_div.and_then(|div| decode_baseline_jpeg_scaled_rgb(data, &hdr, div))
        {
            let thumb = downscale_rgb_area(&scaled_rgb, sw, sh, dst_w, dst_h);
            return encode_rgb_preview(&apply_orientation_rgb(thumb, hdr.orientation), format)
                .map(Some);
        }
    }

    let options = zune_core::options::DecoderOptions::default()
        .set_strict_mode(false)
        .set_max_width(usize::MAX)
        .set_max_height(usize::MAX)
        .jpeg_set_out_colorspace(zune_core::colorspace::ColorSpace::RGB);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(
        zune_core::bytestream::ZCursor::new(data),
        options,
    );
    if decoder.decode_headers().is_err() {
        return Ok(None);
    }
    let Some((w, h)) = decoder.dimensions() else {
        return Ok(None);
    };
    let (width, height) = (w as u32, h as u32);
    if width == 0 || height == 0 {
        anyhow::bail!("invalid image dimensions");
    }
    if source_limit > 0 && u64::from(width).saturating_mul(u64::from(height)) > source_limit {
        anyhow::bail!("image is too large for preview");
    }
    let orientation = decoder
        .exif()
        .and_then(|b| parse_exif_orientation(b))
        .unwrap_or(1);
    let Ok(pixels) = decoder.decode() else {
        return Ok(None);
    };
    let expected = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(3);
    if pixels.len() < expected {
        return Ok(None);
    }
    let (dst_w, dst_h) = fit_preview_dimensions(width, height, max_edge);
    let thumb = downscale_rgb_area(&pixels[..expected], width, height, dst_w, dst_h);
    encode_rgb_preview(&apply_orientation_rgb(thumb, orientation), format).map(Some)
}

pub fn image_preview_bytes(path: &str, max_edge: u32) -> Result<Vec<u8>> {
    image_preview_bytes_with_format(path, max_edge, PreviewFormat::Jpeg)
}

pub fn image_preview_bytes_with_format(
    path: &str,
    max_edge: u32,
    format: PreviewFormat,
) -> Result<Vec<u8>> {
    let path = Path::new(path);
    let cache = safe_canonicalize(path)
        .ok()
        .and_then(|c| preview_cache_path_for_canonical_with_format(&c, max_edge, format));
    image_preview_bytes_with_cache_and_format(path, max_edge, cache, format)
}

pub(crate) fn image_preview_bytes_from_canonical_with_format(
    canonical_path: &Path,
    max_edge: u32,
    format: PreviewFormat,
) -> Result<Vec<u8>> {
    image_preview_bytes_with_cache_and_format(
        canonical_path,
        max_edge,
        preview_cache_path_for_canonical_with_format(canonical_path, max_edge, format),
        format,
    )
}

fn source_preview_max_concurrency() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| env_parse_pos("SOURCE_PREVIEW_MAX_CONCURRENCY", 2))
}

fn acquire_source_preview_slot() -> Result<SlotGuard> {
    SOURCE_PREVIEW_GATE
        .acquire(source_preview_max_concurrency(), Duration::from_secs(30))
        .ok_or_else(|| PreviewBusyError("source preview concurrency slot busy").into())
}

fn is_source_preview_format(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "psd" | "psb" => Some("psd"),
        "clip" => Some("clip"),
        "kra" => Some("kra"),
        _ => None,
    }
}

const KRA_EMBEDDED_PREVIEW_MAX_BYTES: u64 = 64 * 1024 * 1024;
const STILL_IMAGE_FFMPEG_MAX_BYTES: u64 = 32 * 1024 * 1024;
const STILL_IMAGE_FFMPEG_TIMEOUT: Duration = Duration::from_secs(30);

fn is_isobmff_preview_extension(path: &Path) -> bool {
    has_ext_ci(path, &["avif", "heic", "heif"])
}

fn read_kra_zip_entry(
    entry: zip::result::ZipResult<zip::read::ZipFile<'_, std::fs::File>>,
) -> Option<Vec<u8>> {
    let mut e = entry.ok()?;
    read_bounded_zip_file(&mut e, KRA_EMBEDDED_PREVIEW_MAX_BYTES)
        .ok()
        .filter(|b| !b.is_empty())
}

fn extract_kra_embedded_preview_png(path: &Path) -> Result<Vec<u8>> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("open kra for preview: {}", path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|_| NoEmbeddedPreviewError("KRA file is not a valid ZIP archive"))?;

    for preferred in ["mergedimage.png", "preview.png"] {
        if let Some(buf) = read_kra_zip_entry(archive.by_name(preferred)) {
            return Ok(buf);
        }
    }
    let (mut merged_idx, mut preview_idx) = (None, None);
    for i in 0..archive.len() {
        let Ok(entry) = archive.by_index_raw(i) else {
            continue;
        };
        let norm = entry.name().replace('\\', "/");
        let trimmed = norm.trim_start_matches("./");
        if trimmed.eq_ignore_ascii_case("mergedimage.png") {
            merged_idx = Some(i);
            break;
        }
        if preview_idx.is_none() && trimmed.eq_ignore_ascii_case("preview.png") {
            preview_idx = Some(i);
        }
    }
    for idx in [merged_idx, preview_idx].into_iter().flatten() {
        if let Some(buf) = read_kra_zip_entry(archive.by_index(idx)) {
            return Ok(buf);
        }
    }
    Err(NoEmbeddedPreviewError("KRA file has no embedded mergedimage.png or preview.png").into())
}

pub(crate) fn extract_still_image_jpeg_via_ffmpeg(path: &Path) -> Result<Vec<u8>> {
    extract_still_image_jpeg_via_ffmpeg_with_bin(
        std::ffi::OsStr::new("ffmpeg"),
        path,
        STILL_IMAGE_FFMPEG_TIMEOUT,
    )
}

fn extract_still_image_jpeg_via_ffmpeg_with_bin(
    bin: &std::ffi::OsStr,
    path: &Path,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let _ffmpeg_slot = crate::media_serve::FfmpegSlotGuard::acquire_blocking()?;
    let mut cmd = std::process::Command::new(bin);
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-i"])
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "pipe:1",
        ]);
    let output = run_cmd_bounded(&mut cmd, timeout, STILL_IMAGE_FFMPEG_MAX_BYTES, 0, true)
        .map_err(|e| e.into_anyhow("ffmpeg still image decode", None))?;
    if !output.status.success() || !looks_like_jpeg(&output.stdout) {
        anyhow::bail!("ffmpeg failed to decode still image");
    }
    Ok(output.stdout)
}

enum PsdEmbeddedPreview {
    Jpeg { bytes: Vec<u8>, swap_rb: bool },
    RawRgb(image::RgbImage),
}

fn extract_psd_embedded_preview(path: &Path) -> Result<PsdEmbeddedPreview> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("open psd for preview: {}", path.display()))?;
    let Some(header) = read_arr::<26>(&mut file).filter(|h| &h[0..4] == b"8BPS") else {
        return Err(NoEmbeddedPreviewError("invalid PSD/PSB header").into());
    };
    if !matches!(u16::from_be_bytes([header[4], header[5]]), 1 | 2) {
        return Err(NoEmbeddedPreviewError("unsupported PSD/PSB version").into());
    }
    let color_len = u32::from_be_bytes(
        read_arr::<4>(&mut file)
            .ok_or(NoEmbeddedPreviewError("truncated PSD color mode section"))?,
    );
    if !seek_rel(&mut file, color_len as i64) {
        return Err(NoEmbeddedPreviewError("invalid PSD color mode length").into());
    }
    let mut remaining = u32::from_be_bytes(
        read_arr::<4>(&mut file).ok_or(NoEmbeddedPreviewError("truncated PSD image resources"))?,
    )
    .min(64 * 1024 * 1024) as u64;

    let mut fallback_1033 = None;
    while remaining >= 12 {
        let Some(res_hdr) = read_arr::<7>(&mut file)
            .filter(|h| matches!(&h[0..4], b"8BIM" | b"MeSa" | b"PHUT" | b"AgHg" | b"DCSR"))
        else {
            break;
        };
        let res_id = u16::from_be_bytes([res_hdr[4], res_hdr[5]]);
        let name_rem = ((1 + res_hdr[6] as u64 + 1) & !1) - 1;
        if name_rem > 0 && !seek_rel(&mut file, name_rem as i64) {
            break;
        }
        let Some(len_b) = read_arr::<4>(&mut file) else {
            break;
        };
        let data_len = u32::from_be_bytes(len_b) as u64;
        let padded_data_len = (data_len + 1) & !1;
        let consumed = 7 + name_rem + 4 + padded_data_len;
        if remaining < consumed {
            break;
        }
        remaining -= consumed;

        if matches!(res_id, 1036 | 1033) && data_len > 28 && data_len <= 32 * 1024 * 1024 {
            let Some(th) = read_arr::<28>(&mut file) else {
                break;
            };
            let fmt = u32::from_be_bytes(th[0..4].try_into().unwrap());
            let payload_len = (data_len - 28) as usize;
            let swap_rb = res_id == 1033;
            let parsed_and_read = if fmt == 1 && payload_len >= 4 {
                let Some(jpeg) = read_vec(&mut file, payload_len) else {
                    break;
                };
                Some((
                    PsdEmbeddedPreview::Jpeg {
                        bytes: jpeg,
                        swap_rb,
                    },
                    payload_len,
                ))
            } else if fmt == 0 {
                let width = u32::from_be_bytes(th[4..8].try_into().unwrap());
                let height = u32::from_be_bytes(th[8..12].try_into().unwrap());
                let row_stride = (u32::from_be_bytes(th[12..16].try_into().unwrap()) as usize)
                    .max((width as usize).saturating_mul(3));
                let (bpp, planes) = (
                    u16::from_be_bytes([th[24], th[25]]),
                    u16::from_be_bytes([th[26], th[27]]),
                );
                let needed = row_stride.checked_mul(height as usize);
                if (1..=4096).contains(&width)
                    && (1..=4096).contains(&height)
                    && bpp == 24
                    && planes == 1
                    && needed.is_some_and(|n| n <= payload_len && n <= 32 * 1024 * 1024)
                {
                    let read_len = needed.unwrap_or(0);
                    let Some(raw) = read_vec(&mut file, read_len) else {
                        break;
                    };
                    let rgb = image::RgbImage::from_fn(width, height, |x, y| {
                        let o = (y as usize) * row_stride + (x as usize) * 3;
                        let mut px = [raw[o], raw[o + 1], raw[o + 2]];
                        if swap_rb {
                            px.swap(0, 2);
                        }
                        image::Rgb(px)
                    });
                    Some((PsdEmbeddedPreview::RawRgb(rgb), read_len))
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((parsed, read_len)) = parsed_and_read {
                if res_id == 1036 {
                    return Ok(parsed);
                }
                fallback_1033 = Some(parsed);
                let extra = (padded_data_len as usize).saturating_sub(28 + read_len) as i64;
                if extra > 0 && !seek_rel(&mut file, extra) {
                    break;
                }
            } else if !seek_rel(&mut file, (padded_data_len - 28) as i64) {
                break;
            }
        } else if !seek_rel(&mut file, padded_data_len as i64) {
            break;
        }
    }
    fallback_1033
        .ok_or_else(|| NoEmbeddedPreviewError("PSD/PSB has no embedded thumbnail resource").into())
}

fn extract_clip_embedded_preview_png(path: &Path) -> Result<Vec<u8>> {
    use std::io::SeekFrom;

    let mut file = std::fs::File::open(path)
        .with_context(|| format!("open clip for preview: {}", path.display()))?;
    let file_len = file.metadata()?.len();
    if file_len < 40 {
        return Err(NoEmbeddedPreviewError("CLIP file too small").into());
    }

    let mut sqlite_bytes = None;
    if let Some(csf_hdr) = read_arr::<24>(&mut file).filter(|h| &h[0..8] == b"CSFCHUNK") {
        let declared = u64::from_be_bytes(csf_hdr[16..24].try_into().unwrap());
        let start_pos = if (24..file_len).contains(&declared) {
            declared
        } else {
            24
        };
        if file.seek(SeekFrom::Start(start_pos)).is_ok() {
            for _ in 0..256 {
                let Some(chnk) = read_arr::<16>(&mut file).filter(|c| &c[0..4] == b"CHNK") else {
                    break;
                };
                let chnk_len = u64::from_be_bytes(chnk[8..16].try_into().unwrap());
                if &chnk[0..8] == b"CHNKSQLi" {
                    if (100..=64 * 1024 * 1024).contains(&chnk_len) {
                        sqlite_bytes = read_vec(&mut file, chnk_len as usize);
                    }
                    break;
                }
                if chnk_len > file_len || !seek_rel(&mut file, chnk_len as i64) {
                    break;
                }
            }
        }
    }
    if sqlite_bytes.is_none() {
        let tail_window = file_len.min(16 * 1024 * 1024);
        if file.seek(SeekFrom::Start(file_len - tail_window)).is_ok() {
            if let Some(tail) = read_vec(&mut file, tail_window as usize) {
                if let Some(pos) = tail.windows(16).rposition(|w| w == b"SQLite format 3\0") {
                    let slice = &tail[pos..];
                    if slice.len() >= 100 {
                        let raw_ps = u16::from_be_bytes([slice[16], slice[17]]);
                        let page_size = if raw_ps == 1 { 65536 } else { raw_ps as usize };
                        let page_count =
                            u32::from_be_bytes(slice[28..32].try_into().unwrap()) as usize;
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

    let tmp_path = std::env::temp_dir().join(format!(
        "gallery_clip_prev_{}_{}.sqlite",
        std::process::id(),
        next_temp_seq()
    ));
    let _guard = TempPathGuard::file(tmp_path.clone());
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

fn preview_embedded_image(
    bytes: &[u8],
    max_edge: u32,
    check_source_limit: bool,
    passthrough_jpeg: bool,
    label: &str,
    format: PreviewFormat,
) -> Result<Vec<u8>> {
    let (w, h) = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .with_context(|| format!("identify {label}"))?
        .into_dimensions()
        .with_context(|| format!("read {label} dimensions"))?;
    if w == 0 || h == 0 {
        anyhow::bail!("invalid {label} dimensions");
    }
    if check_source_limit {
        let limit = max_source_pixels();
        if limit > 0 && u64::from(w).saturating_mul(u64::from(h)) > limit {
            anyhow::bail!("image is too large for preview");
        }
    }
    if format == PreviewFormat::Jpeg
        && passthrough_jpeg
        && w <= max_edge
        && h <= max_edge
        && looks_like_jpeg(bytes)
    {
        return Ok(bytes.to_vec());
    }
    let effective_edge = if passthrough_jpeg {
        max_edge
    } else {
        max_edge.min(w.max(h)).max(1)
    };
    image_preview_bytes_from_memory_with_format(bytes, effective_edge, format)
}

fn source_embedded_preview_bytes(
    path: &Path,
    kind: &str,
    max_edge: u32,
    cache: Option<&Path>,
    format: PreviewFormat,
) -> Result<Vec<u8>> {
    let _slot = acquire_source_preview_slot()?;
    if let Some(bytes) = cache.and_then(|c| read_cached_preview(c, format)) {
        return Ok(bytes);
    }

    let encode_rgb_capped = |rgb: image::RgbImage| {
        let edge = max_edge.min(rgb.width().max(rgb.height())).max(1);
        dynamic_image_to_preview_with_orientation_owned(
            DynamicImage::ImageRgb8(rgb),
            edge,
            1,
            format,
        )
    };
    let out = match kind {
        "psd" => match extract_psd_embedded_preview(path)? {
            PsdEmbeddedPreview::Jpeg {
                bytes: raw,
                swap_rb: true,
            } => {
                let mut rgb = image::load_from_memory(&raw)
                    .context("decode PSD 1033 thumbnail")?
                    .to_rgb8();
                rgb.pixels_mut().for_each(|px| px.0.swap(0, 2));
                encode_rgb_capped(rgb)?
            }
            PsdEmbeddedPreview::Jpeg {
                bytes: raw,
                swap_rb: false,
            } => preview_embedded_image(&raw, max_edge, false, true, "PSD 1036 thumbnail", format)?,
            PsdEmbeddedPreview::RawRgb(rgb) => encode_rgb_capped(rgb)?,
        },
        "clip" => preview_embedded_image(
            &extract_clip_embedded_preview_png(path)?,
            max_edge,
            false,
            false,
            "CLIP CanvasPreview",
            format,
        )?,
        "kra" => preview_embedded_image(
            &extract_kra_embedded_preview_png(path)?,
            max_edge,
            true,
            false,
            "KRA embedded preview",
            format,
        )?,
        _ => return Err(NoEmbeddedPreviewError("unsupported source format").into()),
    };
    if let Some(cache_path) = cache {
        write_preview_cache_for_format(cache_path, &out, format);
    }
    Ok(out)
}

fn read_cached_preview(cache_path: &Path, format: PreviewFormat) -> Option<Vec<u8>> {
    std::fs::read(cache_path).ok().filter(|b| match format {
        PreviewFormat::Jpeg => looks_like_jpeg(b),
        PreviewFormat::Webp => looks_like_webp(b),
    })
}

fn image_preview_bytes_with_cache_and_format(
    path: &Path,
    max_edge: u32,
    cache: Option<PathBuf>,
    format: PreviewFormat,
) -> Result<Vec<u8>> {
    if let Some(bytes) = cache
        .as_deref()
        .and_then(|c| read_cached_preview(c, format))
    {
        return Ok(bytes);
    }
    let _inflight_guard = if let Some(cache_path) = cache.as_ref() {
        loop {
            match claim_preview_flight(cache_path) {
                FlightTicket::Leader(guard) => {
                    if let Some(bytes) = read_cached_preview(cache_path, format) {
                        return Ok(bytes);
                    }
                    break Some(guard);
                }
                FlightTicket::Follower(signal) => {
                    if !wait_flight_signal(&signal, preview_decode_wait_timeout()) {
                        return Err(
                            PreviewBusyError("image preview decode concurrency slot busy").into(),
                        );
                    }
                    if let Some(bytes) = read_cached_preview(cache_path, format) {
                        return Ok(bytes);
                    }
                }
            }
        }
    } else {
        None
    };
    if let Some(source_kind) = is_source_preview_format(path) {
        return source_embedded_preview_bytes(
            path,
            source_kind,
            max_edge,
            cache.as_deref(),
            format,
        );
    }
    let _decode_slot = PreviewDecodeSlotGuard::acquire()?;
    let bytes = decode_image_preview_from_path(path, max_edge, max_source_pixels(), format)?;
    if let Some(cache) = cache.as_ref() {
        write_preview_cache_for_format(cache, &bytes, format);
    }
    Ok(bytes)
}

fn decode_jpeg_bytes_or_generic(
    raw: &[u8],
    max_edge: u32,
    source_limit: u64,
    format: PreviewFormat,
) -> Result<Vec<u8>> {
    if let Some(encoded) = decode_jpeg_preview_from_bytes(raw, max_edge, source_limit, format)? {
        return Ok(encoded);
    }
    decode_generic_preview_from_reader(Cursor::new(raw), max_edge, source_limit, format)
}

fn decode_image_preview_from_path(
    path: &Path,
    max_edge: u32,
    source_limit: u64,
    format: PreviewFormat,
) -> Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("open image for preview: {}", path.display()))?;
    let mut magic = [0u8; 12];
    let n = file.read(&mut magic).unwrap_or(0);
    if n >= 2 && magic[0] == 0xFF && magic[1] == 0xD8 {
        let cap = file.metadata().map(|m| m.len() as usize).unwrap_or(0);
        let mut raw = Vec::with_capacity(cap.max(n));
        raw.extend_from_slice(&magic[..n]);
        file.read_to_end(&mut raw)
            .with_context(|| format!("read jpeg for preview: {}", path.display()))?;
        return decode_jpeg_bytes_or_generic(&raw, max_edge, source_limit, format);
    }
    file.rewind()
        .with_context(|| format!("rewind image for preview: {}", path.display()))?;
    if n >= 8 && &magic[..8] == b"\x89PNG\r\n\x1a\n" {
        let buf_reader = BufReader::with_capacity(PREVIEW_READ_BUFFER_BYTES, file);
        if let Some(encoded) =
            try_decode_png_streaming_preview(buf_reader, max_edge, source_limit, format)?
        {
            return Ok(encoded);
        }
        let reopened = std::fs::File::open(path)
            .with_context(|| format!("reopen png for preview: {}", path.display()))?;
        return decode_generic_preview_from_reader(
            BufReader::with_capacity(PREVIEW_READ_BUFFER_BYTES, reopened),
            max_edge,
            source_limit,
            format,
        );
    }
    let is_isobmff = (n >= 12 && &magic[4..8] == b"ftyp") || is_isobmff_preview_extension(path);
    if is_isobmff && source_limit > 0 {
        if let Some((w, h)) = crate::dimensions::fast_isobmff_dimensions_from_path(path) {
            if u64::from(w).saturating_mul(u64::from(h)) > source_limit {
                anyhow::bail!("image is too large for preview");
            }
        }
    }
    match decode_generic_preview_from_reader(
        BufReader::with_capacity(PREVIEW_READ_BUFFER_BYTES, file),
        max_edge,
        source_limit,
        format,
    ) {
        Ok(encoded) => Ok(encoded),
        Err(err) if is_isobmff && !err.to_string().contains("image is too large for preview") => {
            decode_jpeg_bytes_or_generic(
                &extract_still_image_jpeg_via_ffmpeg(path)?,
                max_edge,
                source_limit,
                format,
            )
        }
        Err(err) => Err(err),
    }
}

fn decode_generic_preview_from_reader<R: BufRead + Seek>(
    reader: R,
    max_edge: u32,
    source_limit: u64,
    format: PreviewFormat,
) -> Result<Vec<u8>> {
    let mut decode_reader = image::ImageReader::new(reader)
        .with_guessed_format()
        .context("identify image format")?;
    if source_limit > 0 {
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(source_limit.saturating_mul(4));
        decode_reader.limits(limits);
    }
    let mut decoder = decode_reader
        .into_decoder()
        .context("read image dimensions")?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        anyhow::bail!("invalid image dimensions");
    }
    if source_limit > 0 && u64::from(width).saturating_mul(u64::from(height)) > source_limit {
        anyhow::bail!("image is too large for preview");
    }
    let orientation = decoder.orientation().map(|v| v.to_exif()).unwrap_or(1);
    let img = DynamicImage::from_decoder(decoder).context("decode image for preview")?;
    dynamic_image_to_preview_with_orientation_owned(img, max_edge, orientation, format)
}

#[allow(dead_code)]
pub fn dynamic_image_to_jpeg_preview(img: &DynamicImage, max_edge: u32) -> Result<Vec<u8>> {
    dynamic_image_to_preview_with_orientation_owned(img.clone(), max_edge, 1, PreviewFormat::Jpeg)
}

fn dynamic_image_to_preview_with_orientation_owned(
    img: DynamicImage,
    max_edge: u32,
    orientation: u8,
    format: PreviewFormat,
) -> Result<Vec<u8>> {
    let scaled = fast_dynamic_to_rgb_preview(img, max_edge);
    encode_rgb_preview(&apply_orientation_rgb(scaled, orientation), format)
}

// ---------------------------------------------------------------------------
// Fast 4:2:0 Baseline JPEG Encoder (integer Loeffler FDCT + reciprocal quant +
// 64-bit Huffman bit writer; ~10x faster and ~30% smaller than image::JpegEncoder).
// ---------------------------------------------------------------------------

#[rustfmt::skip]
const JPEG_ZIGZAG: [usize; 64] = [
     0,  1,  8, 16,  9,  2,  3, 10,
    17, 24, 32, 25, 18, 11,  4,  5,
    12, 19, 26, 33, 40, 48, 41, 34,
    27, 20, 13,  6,  7, 14, 21, 28,
    35, 42, 49, 56, 57, 50, 43, 36,
    29, 22, 15, 23, 30, 37, 44, 51,
    58, 59, 52, 45, 38, 31, 39, 46,
    53, 60, 61, 54, 47, 55, 62, 63,
];

#[rustfmt::skip]
const STD_LUMA_QTABLE: [u8; 64] = [
    16, 11, 10, 16,  24,  40,  51,  61,
    12, 12, 14, 19,  26,  58,  60,  55,
    14, 13, 16, 24,  40,  57,  69,  56,
    14, 17, 22, 29,  51,  87,  80,  62,
    18, 22, 37, 56,  68, 109, 103,  77,
    24, 35, 55, 64,  81, 104, 113,  92,
    49, 64, 78, 87, 103, 121, 120, 101,
    72, 92, 95, 98, 112, 100, 103,  99,
];

#[rustfmt::skip]
const STD_CHROMA_QTABLE: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99,
    18, 21, 26, 66, 99, 99, 99, 99,
    24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99,
];

const STD_LUMA_DC_LENS: [u8; 16] = [
    0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];
const STD_LUMA_DC_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

const STD_CHROMA_DC_LENS: [u8; 16] = [
    0x00, 0x03, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
];
const STD_CHROMA_DC_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

const STD_LUMA_AC_LENS: [u8; 16] = [
    0x00, 0x02, 0x01, 0x03, 0x03, 0x02, 0x04, 0x03, 0x05, 0x05, 0x04, 0x04, 0x00, 0x00, 0x01, 0x7D,
];
#[rustfmt::skip]
const STD_LUMA_AC_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7,
    0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5,
    0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2,
    0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];

const STD_CHROMA_AC_LENS: [u8; 16] = [
    0x00, 0x02, 0x01, 0x02, 0x04, 0x04, 0x03, 0x04, 0x07, 0x05, 0x04, 0x04, 0x00, 0x01, 0x02, 0x77,
];
#[rustfmt::skip]
const STD_CHROMA_AC_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xA1, 0xB1, 0xC1, 0x09, 0x23, 0x33, 0x52, 0xF0,
    0x15, 0x62, 0x72, 0xD1, 0x0A, 0x16, 0x24, 0x34, 0xE1, 0x25, 0xF1, 0x17, 0x18, 0x19, 0x1A, 0x26,
    0x27, 0x28, 0x29, 0x2A, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5,
    0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3,
    0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA,
    0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];

const fn build_enc_huff_lut(lens: &[u8; 16], vals: &[u8]) -> [(u8, u16); 256] {
    let mut lut = [(0u8, 0u16); 256];
    let mut code: u16 = 0;
    let mut idx = 0usize;
    let mut bits = 1usize;
    while bits <= 16 {
        let mut c = lens[bits - 1];
        while c > 0 {
            lut[vals[idx] as usize] = (bits as u8, code);
            code = code.wrapping_add(1);
            idx += 1;
            c -= 1;
        }
        code <<= 1;
        bits += 1;
    }
    lut
}

static ENC_LUMA_DC: [(u8, u16); 256] = build_enc_huff_lut(&STD_LUMA_DC_LENS, &STD_LUMA_DC_VALS);
static ENC_CHROMA_DC: [(u8, u16); 256] =
    build_enc_huff_lut(&STD_CHROMA_DC_LENS, &STD_CHROMA_DC_VALS);
static ENC_LUMA_AC: [(u8, u16); 256] = build_enc_huff_lut(&STD_LUMA_AC_LENS, &STD_LUMA_AC_VALS);
static ENC_CHROMA_AC: [(u8, u16); 256] =
    build_enc_huff_lut(&STD_CHROMA_AC_LENS, &STD_CHROMA_AC_VALS);

struct FastJpegBitWriter {
    out: Vec<u8>,
    buf: u64,
    bits: u32,
}

impl FastJpegBitWriter {
    fn with_capacity(cap: usize) -> Self {
        Self {
            out: Vec::with_capacity(cap),
            buf: 0,
            bits: 0,
        }
    }

    #[inline(always)]
    fn write_bits(&mut self, code: u32, len: u32) {
        self.buf = (self.buf << len) | u64::from(code);
        self.bits += len;
        if self.bits >= 32 {
            self.flush_bytes();
        }
    }

    #[inline(always)]
    fn flush_bytes(&mut self) {
        while self.bits >= 8 {
            self.bits -= 8;
            let byte = ((self.buf >> self.bits) & 0xFF) as u8;
            self.out.push(byte);
            if byte == 0xFF {
                self.out.push(0x00);
            }
        }
    }

    fn finish_entropy(&mut self) {
        self.flush_bytes();
        if self.bits > 0 {
            let pad = 8 - self.bits;
            let byte = (((self.buf << pad) | ((1u64 << pad) - 1)) & 0xFF) as u8;
            self.out.push(byte);
            if byte == 0xFF {
                self.out.push(0x00);
            }
            self.bits = 0;
            self.buf = 0;
        }
    }
}

/// Exact Loeffler 1989 integer 2D FDCT (`jpeg_fdct_islow`), outputting 8x scaled DCT
/// coefficients in-place. Zero floats, 11 multiplies per 1D transform.
fn fdct_islow(data: &mut [i32; 64]) {
    const FIX_0_298631336: i32 = 2446;
    const FIX_0_390180644: i32 = 3196;
    const FIX_0_541196100: i32 = 4433;
    const FIX_0_765366865: i32 = 6270;
    const FIX_0_899976223: i32 = 7373;
    const FIX_1_175875602: i32 = 9633;
    const FIX_1_501321110: i32 = 12299;
    const FIX_1_847759065: i32 = 15137;
    const FIX_1_961570560: i32 = 16069;
    const FIX_2_053119869: i32 = 16819;
    const FIX_2_562915447: i32 = 20995;
    const FIX_3_072711026: i32 = 25172;
    const CONST_BITS: u32 = 13;
    const PASS1_BITS: u32 = 2;

    // Pass 1: rows
    for row in 0..8 {
        let r = row * 8;
        let tmp0 = data[r] + data[r + 7];
        let tmp7 = data[r] - data[r + 7];
        let tmp1 = data[r + 1] + data[r + 6];
        let tmp6 = data[r + 1] - data[r + 6];
        let tmp2 = data[r + 2] + data[r + 5];
        let tmp5 = data[r + 2] - data[r + 5];
        let tmp3 = data[r + 3] + data[r + 4];
        let tmp4 = data[r + 3] - data[r + 4];

        let tmp10 = tmp0 + tmp3;
        let tmp13 = tmp0 - tmp3;
        let tmp11 = tmp1 + tmp2;
        let tmp12 = tmp1 - tmp2;

        data[r] = (tmp10 + tmp11) << PASS1_BITS;
        data[r + 4] = (tmp10 - tmp11) << PASS1_BITS;

        let z1 = (tmp12 + tmp13) * FIX_0_541196100;
        data[r + 2] = (z1 + tmp13 * FIX_0_765366865 + (1 << (CONST_BITS - PASS1_BITS - 1)))
            >> (CONST_BITS - PASS1_BITS);
        data[r + 6] = (z1 - tmp12 * FIX_1_847759065 + (1 << (CONST_BITS - PASS1_BITS - 1)))
            >> (CONST_BITS - PASS1_BITS);

        let z1 = tmp4 + tmp7;
        let z2 = tmp5 + tmp6;
        let z3 = tmp4 + tmp6;
        let z4 = tmp5 + tmp7;
        let z5 = (z3 + z4) * FIX_1_175875602;

        let t4 = tmp4 * FIX_0_298631336;
        let t5 = tmp5 * FIX_2_053119869;
        let t6 = tmp6 * FIX_3_072711026;
        let t7 = tmp7 * FIX_1_501321110;
        let z1 = z1 * -FIX_0_899976223;
        let z2 = z2 * -FIX_2_562915447;
        let z3 = z3 * -FIX_1_961570560 + z5;
        let z4 = z4 * -FIX_0_390180644 + z5;

        const ROUND1: i32 = 1 << (CONST_BITS - PASS1_BITS - 1);
        data[r + 7] = (t4 + z1 + z3 + ROUND1) >> (CONST_BITS - PASS1_BITS);
        data[r + 5] = (t5 + z2 + z4 + ROUND1) >> (CONST_BITS - PASS1_BITS);
        data[r + 3] = (t6 + z2 + z3 + ROUND1) >> (CONST_BITS - PASS1_BITS);
        data[r + 1] = (t7 + z1 + z4 + ROUND1) >> (CONST_BITS - PASS1_BITS);
    }

    // Pass 2: columns
    for col in 0..8 {
        let tmp0 = data[col] + data[col + 56];
        let tmp7 = data[col] - data[col + 56];
        let tmp1 = data[col + 8] + data[col + 48];
        let tmp6 = data[col + 8] - data[col + 48];
        let tmp2 = data[col + 16] + data[col + 40];
        let tmp5 = data[col + 16] - data[col + 40];
        let tmp3 = data[col + 24] + data[col + 32];
        let tmp4 = data[col + 24] - data[col + 32];

        let tmp10 = tmp0 + tmp3;
        let tmp13 = tmp0 - tmp3;
        let tmp11 = tmp1 + tmp2;
        let tmp12 = tmp1 - tmp2;

        const ROUND_DC: i32 = 1 << (PASS1_BITS - 1);
        data[col] = (tmp10 + tmp11 + ROUND_DC) >> PASS1_BITS;
        data[col + 32] = (tmp10 - tmp11 + ROUND_DC) >> PASS1_BITS;

        let z1 = (tmp12 + tmp13) * FIX_0_541196100;
        const ROUND2: i32 = 1 << (CONST_BITS + PASS1_BITS - 1);
        data[col + 16] = (z1 + tmp13 * FIX_0_765366865 + ROUND2) >> (CONST_BITS + PASS1_BITS);
        data[col + 48] = (z1 - tmp12 * FIX_1_847759065 + ROUND2) >> (CONST_BITS + PASS1_BITS);

        let z1 = tmp4 + tmp7;
        let z2 = tmp5 + tmp6;
        let z3 = tmp4 + tmp6;
        let z4 = tmp5 + tmp7;
        let z5 = (z3 + z4) * FIX_1_175875602;

        let t4 = tmp4 * FIX_0_298631336;
        let t5 = tmp5 * FIX_2_053119869;
        let t6 = tmp6 * FIX_3_072711026;
        let t7 = tmp7 * FIX_1_501321110;
        let z1 = z1 * -FIX_0_899976223;
        let z2 = z2 * -FIX_2_562915447;
        let z3 = z3 * -FIX_1_961570560 + z5;
        let z4 = z4 * -FIX_0_390180644 + z5;

        data[col + 56] = (t4 + z1 + z3 + ROUND2) >> (CONST_BITS + PASS1_BITS);
        data[col + 40] = (t5 + z2 + z4 + ROUND2) >> (CONST_BITS + PASS1_BITS);
        data[col + 24] = (t6 + z2 + z3 + ROUND2) >> (CONST_BITS + PASS1_BITS);
        data[col + 8] = (t7 + z1 + z4 + ROUND2) >> (CONST_BITS + PASS1_BITS);
    }
}

#[inline(always)]
fn encode_coeff_bits(val: i32) -> (u32, u32) {
    let abs = val.unsigned_abs();
    let nbits = 32 - abs.leading_zeros();
    let bits = if val >= 0 {
        abs
    } else {
        (val + (1i32 << nbits) - 1) as u32
    };
    (nbits, bits)
}

#[inline(always)]
fn quantize_div8_recip(c: i32, half_q8: i32, inv_q8: u64) -> i32 {
    if c >= 0 {
        (((c + half_q8) as u64 * inv_q8) >> 28) as i32
    } else {
        -(((((-c) + half_q8) as u64 * inv_q8) >> 28) as i32)
    }
}

fn encode_dct_block(
    bw: &mut FastJpegBitWriter,
    block: &mut [i32; 64],
    dc_prev: i32,
    half_q8: &[i32; 64],
    inv_q8: &[u64; 64],
    dc_lut: &[(u8, u16); 256],
    ac_lut: &[(u8, u16); 256],
) -> i32 {
    fdct_islow(block);
    let dc = quantize_div8_recip(block[0], half_q8[0], inv_q8[0]);
    let diff = dc - dc_prev;
    if diff == 0 {
        let (len, code) = dc_lut[0];
        bw.write_bits(u32::from(code), u32::from(len));
    } else {
        let (nbits, bits) = encode_coeff_bits(diff);
        let (len, code) = dc_lut[nbits as usize];
        bw.write_bits(u32::from(code), u32::from(len));
        bw.write_bits(bits, nbits);
    }

    let mut zero_run = 0u32;
    for &zz in &JPEG_ZIGZAG[1..] {
        let q = quantize_div8_recip(block[zz], half_q8[zz], inv_q8[zz]).clamp(-1023, 1023);
        if q == 0 {
            zero_run += 1;
        } else {
            while zero_run >= 16 {
                let (len, code) = ac_lut[0xF0];
                bw.write_bits(u32::from(code), u32::from(len));
                zero_run -= 16;
            }
            let (nbits, bits) = encode_coeff_bits(q);
            let sym = ((zero_run << 4) | nbits) as usize;
            let (len, code) = ac_lut[sym];
            bw.write_bits(u32::from(code), u32::from(len));
            bw.write_bits(bits, nbits);
            zero_run = 0;
        }
    }
    if zero_run > 0 {
        let (len, code) = ac_lut[0x00];
        bw.write_bits(u32::from(code), u32::from(len));
    }
    dc
}

fn build_scaled_qtable(base: &[u8; 64], q: u8) -> ([u8; 64], [i32; 64], [u64; 64]) {
    let q = u32::from(q.clamp(1, 100));
    let scale = if q < 50 { 5000 / q } else { 200 - 2 * q };
    let mut table = [0u8; 64];
    let mut half_q8 = [0i32; 64];
    let mut inv_q8 = [0u64; 64];
    for i in 0..64 {
        let v = ((u32::from(base[i]) * scale + 50) / 100).clamp(1, 255) as u8;
        table[i] = v;
        let q8 = u64::from(v) * 8;
        half_q8[i] = (q8 >> 1) as i32;
        inv_q8[i] = (1u64 << 28).div_ceil(q8);
    }
    (table, half_q8, inv_q8)
}

fn write_dqt_segment(out: &mut Vec<u8>, id: u8, table_natural: &[u8; 64]) {
    out.extend_from_slice(&[0xFF, 0xDB, 0x00, 67, id]);
    for &zz in &JPEG_ZIGZAG {
        out.push(table_natural[zz]);
    }
}

fn write_dht_segment(out: &mut Vec<u8>, class_id: u8, lens: &[u8; 16], vals: &[u8]) {
    let seg_len = (2 + 1 + 16 + vals.len()) as u16;
    out.extend_from_slice(&[0xFF, 0xC4]);
    out.extend_from_slice(&seg_len.to_be_bytes());
    out.push(class_id);
    out.extend_from_slice(lens);
    out.extend_from_slice(vals);
}

fn encode_rgb_jpeg_preview(rgb: &image::RgbImage) -> Result<Vec<u8>> {
    let (w, h) = (rgb.width(), rgb.height());
    if w == 0 || h == 0 || w > u32::from(u16::MAX) || h > u32::from(u16::MAX) {
        anyhow::bail!("invalid jpeg preview dimensions");
    }
    let q = quality();
    let (luma_qt, luma_half, luma_inv) = build_scaled_qtable(&STD_LUMA_QTABLE, q);
    let (chroma_qt, chroma_half, chroma_inv) = build_scaled_qtable(&STD_CHROMA_QTABLE, q);

    let mut bw = FastJpegBitWriter::with_capacity(48 * 1024);
    // SOI + JFIF APP0
    bw.out.extend_from_slice(&[
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00,
    ]);
    // DQT (0 = luma, 1 = chroma)
    write_dqt_segment(&mut bw.out, 0, &luma_qt);
    write_dqt_segment(&mut bw.out, 1, &chroma_qt);
    // SOF0 (8-bit, 3 components, 4:2:0: Y=2x2 qt0, Cb=1x1 qt1, Cr=1x1 qt1)
    let wb = (w as u16).to_be_bytes();
    let hb = (h as u16).to_be_bytes();
    bw.out.extend_from_slice(&[
        0xFF, 0xC0, 0x00, 17, 8, hb[0], hb[1], wb[0], wb[1], 3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1,
    ]);
    // DHT (DC0, AC0, DC1, AC1)
    write_dht_segment(&mut bw.out, 0x00, &STD_LUMA_DC_LENS, &STD_LUMA_DC_VALS);
    write_dht_segment(&mut bw.out, 0x10, &STD_LUMA_AC_LENS, &STD_LUMA_AC_VALS);
    write_dht_segment(&mut bw.out, 0x01, &STD_CHROMA_DC_LENS, &STD_CHROMA_DC_VALS);
    write_dht_segment(&mut bw.out, 0x11, &STD_CHROMA_AC_LENS, &STD_CHROMA_AC_VALS);
    // SOS
    bw.out.extend_from_slice(&[
        0xFF, 0xDA, 0x00, 12, 3, 1, 0x00, 2, 0x11, 3, 0x11, 0x00, 0x3F, 0x00,
    ]);

    let raw = rgb.as_raw();
    let w_usize = w as usize;
    let h_usize = h as usize;
    let stride = w_usize * 3;
    let mut y_dc = 0i32;
    let mut cb_dc = 0i32;
    let mut cr_dc = 0i32;

    let mut y00 = [0i32; 64];
    let mut y10 = [0i32; 64];
    let mut y01 = [0i32; 64];
    let mut y11 = [0i32; 64];
    let mut cb = [0i32; 64];
    let mut cr = [0i32; 64];

    for by in (0..h_usize).step_by(16) {
        for bx in (0..w_usize).step_by(16) {
            let full_mcu = bx + 16 <= w_usize && by + 16 <= h_usize;
            if full_mcu {
                for cy in 0..8 {
                    let row0 = &raw[(by + cy * 2) * stride + bx * 3..];
                    let row1 = &raw[(by + cy * 2 + 1) * stride + bx * 3..];
                    let y_row0 = (cy & 3) * 16;
                    let y_row1 = y_row0 + 8;
                    let y_top = cy < 4;
                    let c_row = cy * 8;
                    for cx in 0..8 {
                        let o0 = cx * 6;
                        let (r00, g00, b00) = (
                            i32::from(row0[o0]),
                            i32::from(row0[o0 + 1]),
                            i32::from(row0[o0 + 2]),
                        );
                        let (r10, g10, b10) = (
                            i32::from(row0[o0 + 3]),
                            i32::from(row0[o0 + 4]),
                            i32::from(row0[o0 + 5]),
                        );
                        let (r01, g01, b01) = (
                            i32::from(row1[o0]),
                            i32::from(row1[o0 + 1]),
                            i32::from(row1[o0 + 2]),
                        );
                        let (r11, g11, b11) = (
                            i32::from(row1[o0 + 3]),
                            i32::from(row1[o0 + 4]),
                            i32::from(row1[o0 + 5]),
                        );

                        let l00 = ((19595 * r00 + 38470 * g00 + 7471 * b00 + 32768) >> 16) - 128;
                        let l10 = ((19595 * r10 + 38470 * g10 + 7471 * b10 + 32768) >> 16) - 128;
                        let l01 = ((19595 * r01 + 38470 * g01 + 7471 * b01 + 32768) >> 16) - 128;
                        let l11 = ((19595 * r11 + 38470 * g11 + 7471 * b11 + 32768) >> 16) - 128;

                        let x_local = (cx & 3) * 2;
                        if y_top {
                            if cx < 4 {
                                y00[y_row0 + x_local] = l00;
                                y00[y_row0 + x_local + 1] = l10;
                                y00[y_row1 + x_local] = l01;
                                y00[y_row1 + x_local + 1] = l11;
                            } else {
                                y10[y_row0 + x_local] = l00;
                                y10[y_row0 + x_local + 1] = l10;
                                y10[y_row1 + x_local] = l01;
                                y10[y_row1 + x_local + 1] = l11;
                            }
                        } else if cx < 4 {
                            y01[y_row0 + x_local] = l00;
                            y01[y_row0 + x_local + 1] = l10;
                            y01[y_row1 + x_local] = l01;
                            y01[y_row1 + x_local + 1] = l11;
                        } else {
                            y11[y_row0 + x_local] = l00;
                            y11[y_row0 + x_local + 1] = l10;
                            y11[y_row1 + x_local] = l01;
                            y11[y_row1 + x_local + 1] = l11;
                        }

                        let ra = (r00 + r10 + r01 + r11 + 2) >> 2;
                        let ga = (g00 + g10 + g01 + g11 + 2) >> 2;
                        let ba = (b00 + b10 + b01 + b11 + 2) >> 2;
                        cb[c_row + cx] = (-11056 * ra - 21712 * ga + 32768 * ba + 32768) >> 16;
                        cr[c_row + cx] = (32768 * ra - 27440 * ga - 5328 * ba + 32768) >> 16;
                    }
                }
            } else {
                for cy in 0..8 {
                    let sy0 = (by + cy * 2).min(h_usize - 1);
                    let sy1 = (by + cy * 2 + 1).min(h_usize - 1);
                    let row0 = &raw[sy0 * stride..];
                    let row1 = &raw[sy1 * stride..];
                    let y_row0 = (cy & 3) * 16;
                    let y_row1 = y_row0 + 8;
                    let y_top = cy < 4;
                    let c_row = cy * 8;
                    for cx in 0..8 {
                        let sx0 = (bx + cx * 2).min(w_usize - 1) * 3;
                        let sx1 = (bx + cx * 2 + 1).min(w_usize - 1) * 3;
                        let (r00, g00, b00) = (
                            i32::from(row0[sx0]),
                            i32::from(row0[sx0 + 1]),
                            i32::from(row0[sx0 + 2]),
                        );
                        let (r10, g10, b10) = (
                            i32::from(row0[sx1]),
                            i32::from(row0[sx1 + 1]),
                            i32::from(row0[sx1 + 2]),
                        );
                        let (r01, g01, b01) = (
                            i32::from(row1[sx0]),
                            i32::from(row1[sx0 + 1]),
                            i32::from(row1[sx0 + 2]),
                        );
                        let (r11, g11, b11) = (
                            i32::from(row1[sx1]),
                            i32::from(row1[sx1 + 1]),
                            i32::from(row1[sx1 + 2]),
                        );

                        let l00 = ((19595 * r00 + 38470 * g00 + 7471 * b00 + 32768) >> 16) - 128;
                        let l10 = ((19595 * r10 + 38470 * g10 + 7471 * b10 + 32768) >> 16) - 128;
                        let l01 = ((19595 * r01 + 38470 * g01 + 7471 * b01 + 32768) >> 16) - 128;
                        let l11 = ((19595 * r11 + 38470 * g11 + 7471 * b11 + 32768) >> 16) - 128;

                        let x_local = (cx & 3) * 2;
                        if y_top {
                            if cx < 4 {
                                y00[y_row0 + x_local] = l00;
                                y00[y_row0 + x_local + 1] = l10;
                                y00[y_row1 + x_local] = l01;
                                y00[y_row1 + x_local + 1] = l11;
                            } else {
                                y10[y_row0 + x_local] = l00;
                                y10[y_row0 + x_local + 1] = l10;
                                y10[y_row1 + x_local] = l01;
                                y10[y_row1 + x_local + 1] = l11;
                            }
                        } else if cx < 4 {
                            y01[y_row0 + x_local] = l00;
                            y01[y_row0 + x_local + 1] = l10;
                            y01[y_row1 + x_local] = l01;
                            y01[y_row1 + x_local + 1] = l11;
                        } else {
                            y11[y_row0 + x_local] = l00;
                            y11[y_row0 + x_local + 1] = l10;
                            y11[y_row1 + x_local] = l01;
                            y11[y_row1 + x_local + 1] = l11;
                        }

                        let ra = (r00 + r10 + r01 + r11 + 2) >> 2;
                        let ga = (g00 + g10 + g01 + g11 + 2) >> 2;
                        let ba = (b00 + b10 + b01 + b11 + 2) >> 2;
                        cb[c_row + cx] = (-11056 * ra - 21712 * ga + 32768 * ba + 32768) >> 16;
                        cr[c_row + cx] = (32768 * ra - 27440 * ga - 5328 * ba + 32768) >> 16;
                    }
                }
            }

            y_dc = encode_dct_block(
                &mut bw,
                &mut y00,
                y_dc,
                &luma_half,
                &luma_inv,
                &ENC_LUMA_DC,
                &ENC_LUMA_AC,
            );
            y_dc = encode_dct_block(
                &mut bw,
                &mut y10,
                y_dc,
                &luma_half,
                &luma_inv,
                &ENC_LUMA_DC,
                &ENC_LUMA_AC,
            );
            y_dc = encode_dct_block(
                &mut bw,
                &mut y01,
                y_dc,
                &luma_half,
                &luma_inv,
                &ENC_LUMA_DC,
                &ENC_LUMA_AC,
            );
            y_dc = encode_dct_block(
                &mut bw,
                &mut y11,
                y_dc,
                &luma_half,
                &luma_inv,
                &ENC_LUMA_DC,
                &ENC_LUMA_AC,
            );
            cb_dc = encode_dct_block(
                &mut bw,
                &mut cb,
                cb_dc,
                &chroma_half,
                &chroma_inv,
                &ENC_CHROMA_DC,
                &ENC_CHROMA_AC,
            );
            cr_dc = encode_dct_block(
                &mut bw,
                &mut cr,
                cr_dc,
                &chroma_half,
                &chroma_inv,
                &ENC_CHROMA_DC,
                &ENC_CHROMA_AC,
            );
        }
    }

    bw.finish_entropy();
    bw.out.extend_from_slice(&[0xFF, 0xD9]);
    Ok(bw.out)
}

/// Render a JPEG preview from raw image bytes in memory (e.g. from an archive stream).
pub fn image_preview_bytes_from_memory(bytes: &[u8], max_edge: u32) -> Result<Vec<u8>> {
    image_preview_bytes_from_memory_with_format(bytes, max_edge, PreviewFormat::Jpeg)
}

fn image_preview_bytes_from_memory_with_format(
    bytes: &[u8],
    max_edge: u32,
    format: PreviewFormat,
) -> Result<Vec<u8>> {
    let _decode_slot = PreviewDecodeSlotGuard::acquire()?;
    let source_limit = max_source_pixels();
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        return decode_jpeg_bytes_or_generic(bytes, max_edge, source_limit, format);
    }
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        if let Some(encoded) =
            try_decode_png_streaming_preview(Cursor::new(bytes), max_edge, source_limit, format)?
        {
            return Ok(encoded);
        }
    }
    decode_generic_preview_from_reader(Cursor::new(bytes), max_edge, source_limit, format)
}

fn maybe_cleanup_preview_cache(root: &Path, reserve_bytes: u64) {
    {
        let now = crate::media_serve::now_unix_secs();
        let last = PREVIEW_CACHE_LAST_CLEANUP.load(Ordering::Relaxed);
        let max_bytes = preview_cache_max_bytes();
        let estimated = PREVIEW_CACHE_ESTIMATED_BYTES.load(Ordering::Relaxed);
        let target = crate::media_serve::lru_target_bytes(max_bytes, reserve_bytes);
        if max_bytes > 0
            && estimated != u64::MAX
            && estimated <= target
            && last > 0
            && now.saturating_sub(last) < PREVIEW_CACHE_PART_SWEEP_FLOOR
        {
            return;
        }
    }
    let Some(guard) = try_enter_cache_gc(
        &PREVIEW_CACHE_CLEANUP_IN_FLIGHT,
        Some((&PREVIEW_CACHE_LAST_CLEANUP, PREVIEW_CACHE_CLEANUP_INTERVAL)),
    ) else {
        return;
    };
    let max_bytes = preview_cache_max_bytes();
    let root_buf = root.to_path_buf();
    spawn_cache_gc("preview-cache-gc", guard, move || {
        let _ = cleanup_preview_cache(&root_buf, max_bytes, reserve_bytes);
    });
}

fn cleanup_preview_cache(
    root: &Path,
    max_bytes: u64,
    reserve_bytes: u64,
) -> std::io::Result<usize> {
    let (removed, remaining) =
        cleanup_lru_files_exts(root, 3, &["jpg", "webp"], max_bytes, reserve_bytes)?;
    PREVIEW_CACHE_ESTIMATED_BYTES.store(remaining, Ordering::Relaxed);
    Ok(removed)
}

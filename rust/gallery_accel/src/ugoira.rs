//! Read-only Pixiv Ugoira archive detection and O(1) single-frame streaming.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::media_roots::MediaRoots;
use crate::media_serve::{
    file_mtime_nanos_size, has_ext_ci, inline_media_headers, is_single_volume_with_ext,
    read_bounded_zip_file, resolve_allowed_path, sanitize_zip_entry_path, BoundedTtlCache,
    ZipReadErr,
};
use crate::media_type::media_type_for_file;
use crate::metadata_extract::read_open_file_bounded;
use crate::natural_sort::natural_compare;
use crate::sfw_filter::{text_matches_blocked_keywords, SfwSettings};

pub const MAX_UGOIRA_JSON_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_UGOIRA_FRAME_BYTES: u64 = 50 * 1024 * 1024;
pub const MAX_UGOIRA_FRAMES: usize = 4096;
pub const DEFAULT_FRAME_DELAY_MS: u64 = 100;
const MAX_FRAME_DELAY_MS: u64 = 60_000;
const EMBEDDED_METADATA_NAMES: [&str; 3] = ["frames.json", "animation.json", "metadata.json"];
const UGOIRA_PLAN_CACHE_MAX: usize = 64;
const UGOIRA_PLAN_CACHE_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UgoiraFrameMeta {
    pub index: usize,
    pub file: String,
    pub delay_ms: u64,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UgoiraManifest {
    pub is_ugoira: bool,
    pub item_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub frame_count: usize,
    pub total_duration_ms: u64,
    pub frames: Vec<UgoiraFrameMeta>,
}

impl UgoiraManifest {
    pub fn not_ugoira(item_id: i64) -> Self {
        Self {
            is_ugoira: false,
            item_id,
            source: None,
            frame_count: 0,
            total_duration_ms: 0,
            frames: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct UgoiraFramePayload {
    pub bytes: Vec<u8>,
    pub content_type: String,
    pub etag: String,
    pub file_name: String,
}

#[derive(Debug, Clone)]
struct ResolvedFrame {
    display_file: String,
    zip_entry_index: usize,
    zip_entry_path: String,
    crc32: u32,
    uncompressed_size: u64,
    delay_ms: u64,
}

impl ResolvedFrame {
    fn from_img(img: &ZipImageEntry, display_file: String, delay_ms: u64) -> Self {
        Self {
            display_file,
            zip_entry_index: img.index,
            zip_entry_path: img.normalized_path.clone(),
            crc32: img.crc32,
            uncompressed_size: img.size,
            delay_ms,
        }
    }
}

#[derive(Debug, Clone)]
struct UgoiraPlan {
    source: &'static str,
    archive_size: u64,
    archive_mtime_nanos: u128,
    frames: Vec<ResolvedFrame>,
    total_duration_ms: u64,
}

impl UgoiraPlan {
    fn from_frames(
        source: &'static str,
        archive_size: u64,
        archive_mtime_nanos: u128,
        frames: Vec<ResolvedFrame>,
    ) -> Self {
        let total_duration_ms = frames
            .iter()
            .fold(0u64, |acc, f| acc.saturating_add(f.delay_ms));
        Self {
            source,
            archive_size,
            archive_mtime_nanos,
            frames,
            total_duration_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PlanCacheKey {
    canonical_path: String,
    archive_size: u64,
    archive_mtime_nanos: u128,
    sidecar_stamp: Option<(String, u64, u128)>,
    sfw_enabled: bool,
    sfw_keywords_hash: [u8; 32],
}

static UGOIRA_PLAN_CACHE: BoundedTtlCache<PlanCacheKey, Option<Arc<UgoiraPlan>>> =
    BoundedTtlCache::new(UGOIRA_PLAN_CACHE_MAX, Some(UGOIRA_PLAN_CACHE_TTL));

#[derive(Debug, Clone)]
struct ZipImageEntry {
    index: usize,
    normalized_path: String,
    basename: String,
    crc32: u32,
    size: u64,
}

pub fn is_ugoira_candidate_path(path: &Path) -> bool {
    is_single_volume_with_ext(path, &["zip", "ugoira"])
}

fn sfw_keywords_hash(sfw: &SfwSettings) -> [u8; 32] {
    if !sfw.enabled {
        return [0u8; 32];
    }
    let mut hasher = blake3::Hasher::new();
    for kw in &sfw.blocked_folder_keywords {
        hasher.update(kw.as_bytes());
        hasher.update(&[0]);
    }
    *hasher.finalize().as_bytes()
}

fn find_companion_json(archive_path: &Path, roots: &MediaRoots) -> Option<PathBuf> {
    let (parent, file_name, stem) = (
        archive_path.parent()?,
        archive_path.file_name()?.to_str()?,
        archive_path.file_stem()?.to_str()?,
    );
    [
        (!stem.is_empty()).then(|| format!("{stem}.json")),
        (!file_name.is_empty()).then(|| format!("{file_name}.json")),
        (!stem.is_empty()).then(|| format!("{stem}.ugoira.json")),
    ]
    .into_iter()
    .flatten()
    .map(|name| parent.join(name))
    .find_map(|cand| {
        cand.is_file()
            .then(|| resolve_allowed_path(&cand.to_string_lossy(), roots).ok())
            .flatten()
    })
}

fn read_bounded_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    read_open_file_bounded(file, max_bytes)
        .map_err(|_| anyhow!("ugoira metadata json exceeds maximum allowed size"))
}

fn read_bounded_zip_entry(
    archive: &mut zip::ZipArchive<File>,
    entry_index: usize,
    max_bytes: u64,
) -> Result<Vec<u8>> {
    let mut entry = archive
        .by_index(entry_index)
        .context("open zip entry for ugoira")?;
    read_bounded_zip_file(&mut entry, max_bytes).map_err(|e| match e {
        ZipReadErr::IsDir => anyhow!("zip entry is a directory"),
        ZipReadErr::TooLarge => anyhow!("zip entry exceeds maximum allowed size"),
        ZipReadErr::Io => anyhow!("read zip entry bytes"),
    })
}

fn parse_delay_ms(val: Option<&Value>) -> u64 {
    let parsed = match val {
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_i64().and_then(|v| (v > 0).then_some(v as u64)))
            .or_else(|| {
                n.as_f64()
                    .and_then(|f| (f.is_finite() && f >= 1.0).then_some(f.round() as u64))
            }),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    };
    parsed
        .filter(|&ms| ms > 0)
        .map_or(DEFAULT_FRAME_DELAY_MS, |ms| ms.min(MAX_FRAME_DELAY_MS))
}

fn extract_frames_array(root: &Value) -> Option<&[Value]> {
    if let Some(arr) = root.as_array() {
        if arr
            .first()
            .and_then(Value::as_object)
            .is_some_and(|o| o.contains_key("file") || o.contains_key("filename"))
        {
            return Some(arr);
        }
    }
    let obj = root.as_object()?;
    if let Some(arr) = obj.get("frames").and_then(Value::as_array) {
        return Some(arr);
    }
    [
        "ugoira_meta",
        "ugoira_metadata",
        "ugokuIllustData",
        "body",
        "illust",
        "metadata",
        "animation",
    ]
    .into_iter()
    .find_map(|k| obj.get(k).and_then(extract_frames_array))
}

fn extract_delays_array(root: &Value) -> Option<Vec<u64>> {
    let obj = root.as_object()?;
    if let Some(arr) = obj
        .get("delays")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty() && a.len() <= MAX_UGOIRA_FRAMES)
    {
        return Some(arr.iter().map(|v| parse_delay_ms(Some(v))).collect());
    }
    ["ugoira_meta", "ugoira_metadata", "body", "animation"]
        .into_iter()
        .find_map(|k| obj.get(k).and_then(extract_delays_array))
}

fn parse_ugoira_specs(
    json_value: &Value,
    sorted_images: &[ZipImageEntry],
) -> Option<Vec<(String, u64)>> {
    if let Some(arr) =
        extract_frames_array(json_value).filter(|a| !a.is_empty() && a.len() <= MAX_UGOIRA_FRAMES)
    {
        let parsed: Option<Vec<_>> = arr
            .iter()
            .map(|entry| {
                let obj = entry.as_object()?;
                let file = ["file", "filename", "name", "path"]
                    .into_iter()
                    .find_map(|k| obj.get(k).and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())?;
                Some((
                    file.to_string(),
                    parse_delay_ms(obj.get("delay").or_else(|| obj.get("delay_ms"))),
                ))
            })
            .collect();
        if let Some(specs) = parsed.filter(|v| !v.is_empty()) {
            return Some(specs);
        }
    }
    extract_delays_array(json_value)
        .filter(|d| !d.is_empty() && d.len() == sorted_images.len())
        .map(|delays| {
            sorted_images
                .iter()
                .zip(delays)
                .map(|(img, ms)| (img.normalized_path.clone(), ms))
                .collect()
        })
}

fn resolve_frames_against_zip(
    specs: &[(String, u64)],
    images: &[ZipImageEntry],
    embedded_json_dir: Option<&str>,
) -> Option<Vec<ResolvedFrame>> {
    if specs.is_empty() || images.is_empty() {
        return None;
    }
    let mut by_exact = HashMap::with_capacity(images.len());
    let mut by_lower = HashMap::with_capacity(images.len());
    let mut by_basename: HashMap<String, Option<usize>> = HashMap::with_capacity(images.len());
    for (pos, img) in images.iter().enumerate() {
        by_exact.insert(img.normalized_path.as_str(), pos);
        by_lower.insert(img.normalized_path.to_ascii_lowercase(), pos);
        by_basename
            .entry(img.basename.to_ascii_lowercase())
            .and_modify(|slot| *slot = None)
            .or_insert(Some(pos));
    }
    let lookup = |path: &str| {
        by_exact
            .get(path)
            .copied()
            .or_else(|| by_lower.get(&path.to_ascii_lowercase()).copied())
    };
    let resolved: Option<Vec<_>> = specs
        .iter()
        .map(|(file, delay_ms)| {
            let clean = sanitize_zip_entry_path(file, false)?;
            let pos = lookup(&clean)
                .or_else(|| {
                    embedded_json_dir
                        .filter(|d| !d.is_empty())
                        .and_then(|dir| lookup(&format!("{dir}/{clean}")))
                })
                .or_else(|| {
                    let base = clean.rsplit('/').next().unwrap_or(&clean);
                    by_basename
                        .get(&base.to_ascii_lowercase())
                        .copied()
                        .flatten()
                })?;
            Some(ResolvedFrame::from_img(
                &images[pos],
                file.clone(),
                *delay_ms,
            ))
        })
        .collect();
    resolved.filter(|v| !v.is_empty())
}

fn load_or_build_ugoira_plan(
    archive_path: &Path,
    roots: &MediaRoots,
    sfw: &SfwSettings,
) -> Result<Option<Arc<UgoiraPlan>>> {
    if !is_ugoira_candidate_path(archive_path) {
        return Ok(None);
    }
    let Some((archive_mtime_nanos, archive_size)) = file_mtime_nanos_size(archive_path) else {
        return Ok(None);
    };
    let companion_path = find_companion_json(archive_path, roots);
    let sidecar_stamp = companion_path.as_ref().and_then(|p| {
        let (mt, sz) = file_mtime_nanos_size(p)?;
        Some((p.to_string_lossy().into_owned(), sz, mt))
    });
    let cache_key = PlanCacheKey {
        canonical_path: archive_path.to_string_lossy().into_owned(),
        archive_size,
        archive_mtime_nanos,
        sidecar_stamp,
        sfw_enabled: sfw.enabled,
        sfw_keywords_hash: sfw_keywords_hash(sfw),
    };
    if let Some(plan) = UGOIRA_PLAN_CACHE.get(&cache_key) {
        return Ok(plan);
    }
    let arc_plan = build_ugoira_plan(
        archive_path,
        companion_path.as_deref(),
        archive_size,
        archive_mtime_nanos,
        sfw,
    )?
    .map(Arc::new);
    UGOIRA_PLAN_CACHE.insert(cache_key, arc_plan.clone());
    Ok(arc_plan)
}

fn build_ugoira_plan(
    archive_path: &Path,
    companion_json: Option<&Path>,
    archive_size: u64,
    archive_mtime_nanos: u128,
    sfw: &SfwSettings,
) -> Result<Option<UgoiraPlan>> {
    let Ok(file) = File::open(archive_path) else {
        return Ok(None);
    };
    let Ok(mut archive) = zip::ZipArchive::new(file) else {
        return Ok(None);
    };

    let mut images = Vec::new();
    let mut embedded_candidates = Vec::new();
    for idx in 0..archive.len() {
        let Ok(raw) = archive.by_index_raw(idx) else {
            continue;
        };
        if raw.is_dir() || raw.encrypted() {
            continue;
        }
        let Some(norm_path) = sanitize_zip_entry_path(raw.name(), false) else {
            continue;
        };
        let basename = norm_path.rsplit('/').next().unwrap_or(&norm_path);
        if let Some(priority) = EMBEDDED_METADATA_NAMES
            .iter()
            .position(|expected| basename.eq_ignore_ascii_case(expected))
        {
            let dir = norm_path
                .rsplit_once('/')
                .map(|(p, _)| p.to_string())
                .unwrap_or_default();
            embedded_candidates.push((priority, idx, dir));
            continue;
        }
        if media_type_for_file(basename) == Some("image")
            && !(sfw.enabled && text_matches_blocked_keywords(&norm_path, sfw))
        {
            images.push(ZipImageEntry {
                index: idx,
                basename: basename.to_string(),
                normalized_path: norm_path,
                crc32: raw.crc32(),
                size: raw.size(),
            });
        }
    }
    if images.is_empty() {
        return Ok(None);
    }
    images.sort_by(|a, b| natural_compare(&a.normalized_path, &b.normalized_path));

    let try_json_plan = |bytes: &[u8], dir: Option<&str>, source: &'static str| {
        let json_val = serde_json::from_slice::<Value>(bytes).ok()?;
        let specs = parse_ugoira_specs(&json_val, &images)?;
        let frames = resolve_frames_against_zip(&specs, &images, dir)?;
        Some(UgoiraPlan::from_frames(
            source,
            archive_size,
            archive_mtime_nanos,
            frames,
        ))
    };

    embedded_candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.len().cmp(&b.2.len())));
    for (_, zip_idx, dir) in embedded_candidates {
        if let Ok(bytes) = read_bounded_zip_entry(&mut archive, zip_idx, MAX_UGOIRA_JSON_BYTES) {
            if let Some(plan) = try_json_plan(&bytes, Some(&dir), "embedded_json") {
                return Ok(Some(plan));
            }
        }
    }
    if let Some(sidecar) = companion_json {
        if let Ok(bytes) = read_bounded_file(sidecar, MAX_UGOIRA_JSON_BYTES) {
            if let Some(plan) = try_json_plan(&bytes, None, "companion_json") {
                return Ok(Some(plan));
            }
        }
    }
    if has_ext_ci(archive_path, &["ugoira"]) && images.len() <= MAX_UGOIRA_FRAMES {
        let frames = images
            .iter()
            .map(|img| {
                ResolvedFrame::from_img(img, img.normalized_path.clone(), DEFAULT_FRAME_DELAY_MS)
            })
            .collect();
        return Ok(Some(UgoiraPlan::from_frames(
            "ugoira_extension",
            archive_size,
            archive_mtime_nanos,
            frames,
        )));
    }
    Ok(None)
}

pub fn inspect_ugoira(
    item_id: i64,
    archive_path: &Path,
    roots: &MediaRoots,
    sfw: &SfwSettings,
) -> Result<UgoiraManifest> {
    let Some(plan) = load_or_build_ugoira_plan(archive_path, roots, sfw)? else {
        return Ok(UgoiraManifest::not_ugoira(item_id));
    };
    let frames: Vec<_> = plan
        .frames
        .iter()
        .enumerate()
        .map(|(index, f)| UgoiraFrameMeta {
            index,
            file: f.display_file.clone(),
            delay_ms: f.delay_ms,
            url: format!("/api/items/{item_id}/ugoira/frame/{index}"),
        })
        .collect();
    Ok(UgoiraManifest {
        is_ugoira: true,
        item_id,
        source: Some(plan.source.to_string()),
        frame_count: frames.len(),
        total_duration_ms: plan.total_duration_ms,
        frames,
    })
}

pub fn ugoira_frame_etag(
    archive_path: &Path,
    frame_index: usize,
    roots: &MediaRoots,
    sfw: &SfwSettings,
) -> Result<Option<String>> {
    Ok(
        load_or_build_ugoira_plan(archive_path, roots, sfw)?.and_then(|plan| {
            plan.frames
                .get(frame_index)
                .map(|frame| format_frame_etag(&plan, frame_index, frame))
        }),
    )
}

fn format_frame_etag(plan: &UgoiraPlan, frame_index: usize, frame: &ResolvedFrame) -> String {
    format!(
        "\"ugoira-{:x}-{:x}-{}-{:08x}-{:x}\"",
        plan.archive_size,
        plan.archive_mtime_nanos,
        frame_index,
        frame.crc32,
        frame.uncompressed_size
    )
}

pub fn read_ugoira_frame(
    archive_path: &Path,
    frame_index: usize,
    roots: &MediaRoots,
    sfw: &SfwSettings,
) -> Result<UgoiraFramePayload> {
    let plan = load_or_build_ugoira_plan(archive_path, roots, sfw)?
        .ok_or_else(|| anyhow!("item is not an ugoira"))?;
    let frame = plan
        .frames
        .get(frame_index)
        .ok_or_else(|| anyhow!("ugoira frame index out of range"))?;
    if sfw.enabled && text_matches_blocked_keywords(&frame.zip_entry_path, sfw) {
        bail!("item is hidden by SFW safety mode");
    }
    let file = File::open(archive_path).context("open ugoira archive")?;
    let mut archive = zip::ZipArchive::new(file).context("parse ugoira zip")?;
    let bytes =
        read_bounded_zip_entry(&mut archive, frame.zip_entry_index, MAX_UGOIRA_FRAME_BYTES)?;
    let (content_type, attachment) = inline_media_headers(Path::new(&frame.zip_entry_path));
    if attachment.is_some() || !content_type.starts_with("image/") {
        bail!("ugoira frame entry is not a supported image");
    }
    Ok(UgoiraFramePayload {
        bytes,
        content_type,
        etag: format_frame_etag(&plan, frame_index, frame),
        file_name: frame.display_file.clone(),
    })
}

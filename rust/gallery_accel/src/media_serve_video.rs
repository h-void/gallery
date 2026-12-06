// Video frame extraction and HLS transcoding for media_serve.
//
// Split out of media_serve.rs to keep each review surface bounded. Every
// name here stays reachable as `crate::media_serve::*` through the glob
// re-exports in media_serve.rs, and `use super::*` keeps the parent helpers,
// constants and imports in scope exactly as before the split.
use super::*;
use std::sync::atomic::AtomicBool;
/// Maximum JPEG payload accepted from a single ffmpeg frame extraction (32 MiB).
const MAX_VIDEO_FRAME_JPEG_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum seek timestamp accepted by `/api/file/video-frame` (24 hours).
pub const MAX_VIDEO_FRAME_TIMESTAMP_SECS: f64 = 86_400.0;

/// Validate and normalize a video frame seek timestamp (`t` seconds).
///
/// Rejects `NaN`, infinities, negative values, and timestamps beyond 24 hours,
/// and normalizes `-0.0` to `0.0` so cache keys stay canonical.
pub fn validate_video_frame_timestamp(t: f64) -> Option<f64> {
    if !t.is_finite() || !(0.0..=MAX_VIDEO_FRAME_TIMESTAMP_SECS).contains(&t) {
        return None;
    }
    Some(if t == 0.0 { 0.0 } else { t })
}
static VIDEO_FRAME_CACHE_CLEANUP_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static TRANSCODE_CACHE_CLEANUP_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct CacheGcFlightGuard(&'static AtomicBool);

impl Drop for CacheGcFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Non-blocking wrapper around `serve_file_response` that offloads synchronous
/// path canonicalization and allowlist checks off Tokio worker threads.
pub(crate) async fn serve_file_response_offloaded(
    path: &str,
    roots: &MediaRoots,
    headers: &HeaderMap,
) -> Result<Response, (StatusCode, Value)> {
    let path_owned = path.to_string();
    let roots_owned = roots.clone();
    let full = tokio::task::spawn_blocking(move || resolve_allowed_path(&path_owned, &roots_owned))
        .await
        .map_err(internal)?
        .map_err(|e| (StatusCode::NOT_FOUND, json!({"error": e.to_string()})))?;
    let opened = OpenedMedia::open(&full)
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, json!({"error": e.to_string()})))?;
    let (mime, disposition) = inline_media_headers(&full);
    file_response(opened, &mime, disposition.as_deref(), headers, true).await
}

/// Non-blocking wrapper around `serve_text` that runs path resolution, stat,
/// and bounded text reading inside a single `spawn_blocking` task.
pub(crate) async fn serve_text_offloaded(
    path: &str,
    roots: &MediaRoots,
) -> Result<Value, (StatusCode, Value)> {
    let path_owned = path.to_string();
    let roots_owned = roots.clone();
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let full = resolve_allowed_path(&path_owned, &roots_owned)
            .map_err(|e| (StatusCode::NOT_FOUND, json!({"error": e.to_string()})))?;
        let name = full
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if media_type_for_file(&name) != Some("text") {
            return Err((
                StatusCode::BAD_REQUEST,
                json!({"error": "not a text media file"}),
            ));
        }
        let file = std::fs::File::open(&full).map_err(internal)?;
        let size = file.metadata().map_err(internal)?.len();
        let mut body = Vec::with_capacity(size.min(TEXT_PREVIEW_MAX_BYTES + 1) as usize);
        file.take(TEXT_PREVIEW_MAX_BYTES + 1)
            .read_to_end(&mut body)
            .map_err(internal)?;
        let truncated = body.len() as u64 > TEXT_PREVIEW_MAX_BYTES;
        body.truncate(TEXT_PREVIEW_MAX_BYTES as usize);
        Ok(json!({
            "content": String::from_utf8_lossy(&body),
            "truncated": truncated,
            "size": size,
        }))
    })
    .await
    .map_err(internal)?
}

#[derive(Debug)]
pub(crate) enum VideoFrameExtractError {
    SlotBusy(String),
    Unavailable(String),
    StdoutMissing,
    TimedOut,
    OutputTooLarge,
    Io(String),
    Failed(String),
}

impl std::fmt::Display for VideoFrameExtractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SlotBusy(msg) => f.write_str(msg),
            Self::Unavailable(msg) => write!(f, "ffmpeg unavailable: {msg}"),
            Self::StdoutMissing => f.write_str("ffmpeg stdout missing"),
            Self::TimedOut => f.write_str("ffmpeg frame extraction timed out"),
            Self::OutputTooLarge => f.write_str("ffmpeg frame output exceeded size limit"),
            Self::Io(msg) => f.write_str(msg),
            Self::Failed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for VideoFrameExtractError {}

/// Shared controlled executor for single-frame JPEG extraction via `ffmpeg`.
///
/// Acquires `FfmpegSlotGuard`, enforces `VIDEO_FRAME_EXTRACT_TIMEOUT` and
/// `MAX_VIDEO_FRAME_JPEG_BYTES`, and kills + reaps the `ffmpeg` child process
/// on timeout, read failure, or output overflow so no orphan process lingers.
pub(crate) fn extract_video_frame_jpeg_blocking(
    full_path: &Path,
    t: f64,
) -> std::result::Result<Vec<u8>, VideoFrameExtractError> {
    let _ffmpeg_slot = FfmpegSlotGuard::acquire_blocking()
        .map_err(|e| VideoFrameExtractError::SlotBusy(e.to_string()))?;
    let mut child = std::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-ss",
            &format!("{t:.3}"),
            "-i",
            &full_path.to_string_lossy(),
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| VideoFrameExtractError::Unavailable(e.to_string()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or(VideoFrameExtractError::StdoutMissing)?;
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut limited = std::io::Read::take(stdout, MAX_VIDEO_FRAME_JPEG_BYTES + 1);
        let read_result = std::io::Read::read_to_end(&mut limited, &mut buf);
        let _ = sender.send((buf, read_result));
    });
    match receiver.recv_timeout(VIDEO_FRAME_EXTRACT_TIMEOUT) {
        Ok((buf, Ok(_))) => {
            if buf.len() as u64 > MAX_VIDEO_FRAME_JPEG_BYTES {
                let _ = child.kill();
                let _ = child.wait();
                return Err(VideoFrameExtractError::OutputTooLarge);
            }
            let status = child
                .wait()
                .map_err(|e| VideoFrameExtractError::Io(format!("wait for ffmpeg: {e}")))?;
            if !status.success() || buf.is_empty() {
                return Err(VideoFrameExtractError::Failed(
                    "ffmpeg failed to extract frame".to_string(),
                ));
            }
            Ok(buf)
        }
        Ok((_, Err(error))) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(VideoFrameExtractError::Io(format!(
                "read ffmpeg output: {error}"
            )))
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(VideoFrameExtractError::TimedOut)
        }
    }
}

/// Read a cached video frame JPEG for `(full_path, t)` when present, or extract
/// via `ffmpeg` and populate the disk cache.
pub(crate) fn cached_or_extract_video_frame_jpeg_blocking(
    full_path: &Path,
    t: f64,
) -> std::result::Result<(Vec<u8>, bool), VideoFrameExtractError> {
    let cache_path = video_frame_cache_path(full_path, t);
    if let Some(bytes) = cache_path
        .as_ref()
        .and_then(|cache| std::fs::read(cache).ok().filter(|bytes| !bytes.is_empty()))
    {
        return Ok((bytes, true));
    }
    let buf = extract_video_frame_jpeg_blocking(full_path, t)?;
    if let Some(cache) = cache_path {
        write_video_frame_cache(&cache, &buf);
    }
    Ok((buf, false))
}

pub async fn video_frame_jpeg(
    path: &str,
    roots: &MediaRoots,
    t: f64,
) -> Result<Vec<u8>, (StatusCode, Value)> {
    let Some(t) = validate_video_frame_timestamp(t) else {
        return Err((
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid t parameter; expected finite number in 0..=86400"}),
        ));
    };
    let path_owned = path.to_string();
    let roots_owned = roots.clone();
    tokio::task::spawn_blocking(move || {
        let full = resolve_allowed_path(&path_owned, &roots_owned)
            .map_err(|e| (StatusCode::NOT_FOUND, json!({"error": e.to_string()})))?;
        let cache_path = video_frame_cache_path_for_canonical(&full, t);
        if let Some(bytes) = cache_path
            .as_ref()
            .and_then(|cache| std::fs::read(cache).ok().filter(|bytes| !bytes.is_empty()))
        {
            return Ok(bytes);
        }
        let buf = extract_video_frame_jpeg_blocking(&full, t).map_err(|err| match err {
            VideoFrameExtractError::SlotBusy(msg) => {
                (StatusCode::SERVICE_UNAVAILABLE, json!({"error": msg}))
            }
            VideoFrameExtractError::Unavailable(msg) => (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error": format!("ffmpeg unavailable: {msg}")}),
            ),
            VideoFrameExtractError::StdoutMissing => (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "ffmpeg stdout missing"}),
            ),
            VideoFrameExtractError::TimedOut => (
                StatusCode::BAD_GATEWAY,
                json!({"error": "ffmpeg frame extraction timed out"}),
            ),
            VideoFrameExtractError::OutputTooLarge => (
                StatusCode::BAD_GATEWAY,
                json!({"error": "ffmpeg frame output exceeded size limit"}),
            ),
            VideoFrameExtractError::Io(msg) => internal(msg),
            VideoFrameExtractError::Failed(msg) => (StatusCode::BAD_GATEWAY, json!({"error": msg})),
        })?;
        if let Some(cache) = cache_path {
            write_video_frame_cache(&cache, &buf);
        }
        Ok(buf)
    })
    .await
    .map_err(|error| internal(error.to_string()))?
}

fn video_frame_cache_max_bytes() -> u64 {
    std::env::var("VIDEO_FRAME_CACHE_MAX_BYTES")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(DEFAULT_VIDEO_FRAME_CACHE_MAX_BYTES)
}

fn video_frame_cache_root_path() -> Option<PathBuf> {
    if video_frame_cache_max_bytes() == 0 {
        return None;
    }
    let configured = std::env::var("VIDEO_FRAME_CACHE_DIR").ok();
    let root = match configured.as_deref().map(str::trim) {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => {
            let preview = std::env::var("IMAGE_PREVIEW_CACHE_DIR").ok()?;
            let preview = preview.trim();
            if preview.is_empty() {
                return None;
            }
            PathBuf::from(preview).join("video-frames")
        }
    };
    Some(root)
}

fn video_frame_cache_root() -> Option<PathBuf> {
    let root = video_frame_cache_root_path()?;
    let _ = std::fs::create_dir_all(&root);
    Some(root)
}

pub(crate) fn video_frame_cache_path(full: &Path, t: f64) -> Option<PathBuf> {
    let canonical = safe_canonicalize(full).ok()?;
    video_frame_cache_path_for_canonical(&canonical, t)
}

fn video_frame_cache_path_for_canonical(canonical_full: &Path, t: f64) -> Option<PathBuf> {
    let root = video_frame_cache_root_path()?;
    let metadata = std::fs::metadata(canonical_full).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let mut hasher = blake3::Hasher::new();
    hasher.update(&VIDEO_FRAME_CACHE_VERSION.to_le_bytes());
    hasher.update(canonical_full.to_string_lossy().as_bytes());
    hasher.update(&metadata.len().to_le_bytes());
    hasher.update(&modified.to_le_bytes());
    hasher.update(&t.to_bits().to_le_bytes());
    let key = hasher.finalize().to_hex().to_string();
    Some(
        root.join(&key[..2])
            .join(&key[2..4])
            .join(format!("{key}.jpg")),
    )
}

fn write_video_frame_cache(cache: &Path, body: &[u8]) {
    if let Some(root) = video_frame_cache_root() {
        maybe_cleanup_video_frame_cache(&root, body.len() as u64);
    }
    crate::image_preview::write_exclusive_jpeg_cache(cache, body);
}

fn maybe_cleanup_video_frame_cache(root: &Path, reserve_bytes: u64) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let last = VIDEO_FRAME_CACHE_LAST_CLEANUP.load(Ordering::Relaxed);
    if last > 0 && now.saturating_sub(last) < VIDEO_FRAME_CACHE_CLEANUP_INTERVAL {
        return;
    }
    if VIDEO_FRAME_CACHE_CLEANUP_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let guard = CacheGcFlightGuard(&VIDEO_FRAME_CACHE_CLEANUP_IN_FLIGHT);
    let last = VIDEO_FRAME_CACHE_LAST_CLEANUP.load(Ordering::Relaxed);
    if last > 0 && now.saturating_sub(last) < VIDEO_FRAME_CACHE_CLEANUP_INTERVAL {
        return;
    }
    if VIDEO_FRAME_CACHE_LAST_CLEANUP
        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    {
        let root_buf = root.to_path_buf();
        let max_bytes = video_frame_cache_max_bytes();
        let _ = std::thread::Builder::new()
            .name("video-frame-cache-gc".into())
            .spawn(move || {
                let _guard = guard;
                let _ = cleanup_video_frame_cache(&root_buf, max_bytes, reserve_bytes);
            });
    }
}

pub(crate) fn cleanup_video_frame_cache(
    root: &Path,
    max_bytes: u64,
    reserve_bytes: u64,
) -> std::io::Result<usize> {
    let mut total = 0u64;
    let mut entries = Vec::new();
    let now = SystemTime::now();
    for entry in walkdir::WalkDir::new(root)
        .max_depth(3)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        // Crash leftovers are named `<name>.part-<pid>-<seq>`, so
        // `extension()` never yields `part` and the old test was dead: the
        // leftovers were neither reclaimed nor counted against the budget.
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
        entries.push((modified, size, entry.path().to_path_buf()));
    }
    let target = max_bytes
        .saturating_mul(9)
        .checked_div(10)
        .unwrap_or(0)
        .saturating_sub(reserve_bytes);
    if max_bytes == 0 || total <= target {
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
    Ok(removed)
}

/// HTTP choke-point for image previews: always allowlist first, then open.
///
/// Routes must call this (or `resolve_allowed_path` then a Path-based opener),
/// never pass client `path` strings straight into `image_preview_bytes`.
pub fn preview_jpeg_allowed(
    path: &str,
    roots: &MediaRoots,
    max: Option<u32>,
) -> Result<Vec<u8>, (StatusCode, Value)> {
    let full = resolve_allowed_path(path, roots)
        .map_err(|e| (StatusCode::NOT_FOUND, json!({"error": e.to_string()})))?;
    let max_edge = clamp_max_edge(max);
    crate::image_preview::image_preview_bytes_from_canonical(&full, max_edge).map_err(|e| {
        if e.downcast_ref::<crate::image_preview::NoEmbeddedPreviewError>()
            .is_some()
        {
            (StatusCode::NOT_FOUND, json!({"error": e.to_string()}))
        } else if e.to_string().contains("concurrency slot busy") {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error": e.to_string()}),
            )
        } else {
            (StatusCode::BAD_REQUEST, json!({"error": e.to_string()}))
        }
    })
}

/// HTTP choke-point for content-hash of a client-supplied path.
pub fn content_hash_allowed(path: &str, roots: &MediaRoots) -> Result<Value> {
    use crate::content_hash::{hash_file, DEFAULT_HASH_BUFFER_SIZE};
    let full = resolve_allowed_path(path, roots)?;
    let metadata = std::fs::metadata(&full)?;
    let content_hash = hash_file(&full, DEFAULT_HASH_BUFFER_SIZE)?;
    // The resolved absolute path stays server-side only; responses must not
    // leak host paths to the client.
    log_info!("media: content hash resolved {path} -> {}", full.display());
    Ok(json!({
        "path": path,
        "content_hash": content_hash,
        "file_size": metadata.len(),
    }))
}

fn transcode_cache_root() -> PathBuf {
    if let Ok(val) = std::env::var("VIDEO_TRANSCODE_CACHE_DIR") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(val) = std::env::var("IMAGE_PREVIEW_CACHE_DIR") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("transcode-cache");
        }
    }
    PathBuf::from("data/transcode-cache")
}

fn transcode_cache_max_bytes() -> u64 {
    std::env::var("VIDEO_TRANSCODE_CACHE_MAX_BYTES")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(DEFAULT_VIDEO_TRANSCODE_CACHE_MAX_BYTES)
}

fn maybe_cleanup_transcode_cache(root: &Path, max_bytes: u64, reserve_bytes: u64) {
    if TRANSCODE_CACHE_CLEANUP_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let _guard = CacheGcFlightGuard(&TRANSCODE_CACHE_CLEANUP_IN_FLIGHT);
    let _ = cleanup_transcode_cache(root, max_bytes, reserve_bytes);
}

pub(crate) fn cleanup_transcode_cache(
    root: &Path,
    max_bytes: u64,
    reserve_bytes: u64,
) -> std::io::Result<usize> {
    if max_bytes == 0 || !root.is_dir() {
        return Ok(0);
    }
    let mut total = 0u64;
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() || marker_is_fresh(&path.join(".running")) {
            continue;
        }
        let mut size = 0u64;
        let mut modified = UNIX_EPOCH;
        for child in walkdir::WalkDir::new(&path)
            .follow_links(false)
            .into_iter()
            .filter_map(|entry| entry.ok())
        {
            if !child.file_type().is_file() {
                continue;
            }
            let metadata = child.metadata()?;
            size = size.saturating_add(metadata.len());
            modified = modified.max(metadata.modified().unwrap_or(UNIX_EPOCH));
        }
        total = total.saturating_add(size);
        entries.push((modified, size, path));
    }
    let target = max_bytes
        .saturating_mul(9)
        .checked_div(10)
        .unwrap_or(0)
        .saturating_sub(reserve_bytes);
    if total <= target {
        return Ok(0);
    }
    entries.sort_by_key(|(modified, _, _)| *modified);
    let mut removed = 0usize;
    for (_, size, path) in entries {
        if total <= target {
            break;
        }
        if std::fs::remove_dir_all(path).is_ok() {
            total = total.saturating_sub(size);
            removed += 1;
        }
    }
    Ok(removed)
}

fn transcode_paths_with_source(
    path: &str,
    roots: &MediaRoots,
) -> Result<(PathBuf, String, PathBuf, PathBuf, u64)> {
    let full = resolve_allowed_path(path, roots)?;
    let metadata = std::fs::metadata(&full)?;
    if !metadata.is_file() {
        anyhow::bail!("video source is not a file");
    }
    let source_len = metadata.len();
    let modified = metadata
        .modified()?
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .to_le_bytes();
    let mut hasher = blake3::Hasher::new();
    hasher.update(full.to_string_lossy().as_bytes());
    hasher.update(&source_len.to_le_bytes());
    hasher.update(&modified);
    let key = hasher.finalize().to_hex().to_string();
    let dir = transcode_cache_root().join(&key);
    Ok((
        full,
        key,
        dir.join("index.m3u8"),
        dir.join(".running"),
        source_len,
    ))
}

pub(crate) fn transcode_paths(
    path: &str,
    roots: &MediaRoots,
) -> Result<(String, PathBuf, PathBuf)> {
    let (_full, key, playlist, marker, _len) = transcode_paths_with_source(path, roots)?;
    Ok((key, playlist, marker))
}

fn marker_is_fresh(marker: &Path) -> bool {
    let Ok(metadata) = marker.metadata() else {
        return false;
    };
    let Ok(modified) = metadata.modified() else {
        return false;
    };
    let Ok(age) = SystemTime::now().duration_since(modified) else {
        return false;
    };
    age < TRANSCODE_MARKER_STALE_AFTER
}

fn claim_transcode_marker(marker: &Path) -> Result<bool> {
    // Bounded retries: a stale marker whose removal keeps failing (read-only
    // moment on the NAS) must degrade to "not claimed" instead of spinning
    // forever on the request thread.
    for _ in 0..3 {
        match OpenOptions::new().write(true).create_new(true).open(marker) {
            Ok(_) => return Ok(true),
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists && marker_is_fresh(marker) =>
            {
                return Ok(false)
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if std::fs::remove_file(marker).is_err() {
                    return Ok(false);
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(false)
}

fn transcode_error_marker(marker: &Path) -> PathBuf {
    marker.with_file_name(".error")
}

pub(crate) fn finish_video_transcode(
    result: std::io::Result<std::process::ExitStatus>,
    playlist: &Path,
    marker: &Path,
) {
    let error = match result {
        Ok(status) if status.success() && playlist.is_file() => None,
        Ok(status) if status.success() => Some("ffmpeg produced no HLS playlist".to_string()),
        Ok(status) => Some(format!("ffmpeg exited with {status}")),
        Err(error) => Some(format!("ffmpeg wait failed: {error}")),
    };
    let error_marker = transcode_error_marker(marker);
    if let Some(message) = error {
        let _ = std::fs::remove_file(playlist);
        let _ = std::fs::write(error_marker, message);
    } else {
        let _ = std::fs::remove_file(error_marker);
    }
    let _ = std::fs::remove_file(marker);
}

/// Report whether HLS playlist exists for this source path.
///
/// Responses never include server-absolute paths; clients address the playlist
/// through its cache `key` via the segment/playlist routes.
pub fn video_transcode_status(path: &str, roots: &MediaRoots) -> Value {
    match transcode_paths(path, roots) {
        Ok((key, playlist, _)) if playlist.is_file() => json!({
            "status": "ready",
            "ready": true,
            "key": key,
            "path": path,
        }),
        Ok((key, _playlist, marker)) => {
            if marker.is_file() && marker_is_fresh(&marker) {
                json!({"status": "processing", "ready": false, "key": key, "path": path})
            } else {
                let _ = std::fs::remove_file(&marker);
                match std::fs::read_to_string(transcode_error_marker(&marker)) {
                    Ok(message) => {
                        json!({"status": "error", "ready": false, "key": key, "path": path, "message": message})
                    }
                    Err(_) => {
                        json!({"status": "pending", "ready": false, "key": key, "path": path, "message": "transcode_pending_or_not_started"})
                    }
                }
            }
        }
        Err(err) => json!({
            "status": "error",
            "ready": false,
            "message": err.to_string(),
            "path": path,
        }),
    }
}

pub fn start_video_transcode(path: &str, roots: &MediaRoots) -> Result<Value> {
    let (full, key, playlist, marker, reserve) = transcode_paths_with_source(path, roots)?;
    // Return immediately on cache hits before triggering a WalkDir GC sweep.
    if playlist.is_file() {
        return Ok(json!({
            "ok": true,
            "status": "ready",
            "ready": true,
            "key": key
        }));
    }
    maybe_cleanup_transcode_cache(
        &transcode_cache_root(),
        transcode_cache_max_bytes(),
        reserve,
    );
    if let Some(parent) = playlist.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let _ = std::fs::remove_file(transcode_error_marker(&marker));
    if !claim_transcode_marker(&marker)? {
        return Ok(json!({"ok": true, "key": key, "status": "processing", "ready": false}));
    }
    // Hold the ffmpeg slot from spawn until the waiter thread reaps the child.
    // A failed acquire has to release the marker again: leaving it behind made
    // every retry short-circuit as "processing" until it went stale an hour
    // later, with no ffmpeg ever spawned.
    let ffmpeg_slot = match FfmpegSlotGuard::acquire_blocking() {
        Ok(slot) => slot,
        Err(error) => {
            let _ = std::fs::remove_file(&marker);
            return Err(error);
        }
    };
    let spawned = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-i",
            &full.to_string_lossy(),
            "-codec:",
            "copy",
            "-start_number",
            "0",
            "-hls_time",
            "4",
            "-hls_list_size",
            "0",
            "-f",
            "hls",
            &playlist.to_string_lossy(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            drop(ffmpeg_slot);
            let _ = std::fs::remove_file(&marker);
            return Err(error.into());
        }
    };
    let waiter_marker = marker.clone();
    let waiter_playlist = playlist.clone();
    std::thread::spawn(move || {
        // Keep the slot until the transcode finishes, not just until this
        // function returns. Poll so a wedged ffmpeg hits the total limit and
        // releases the slot instead of holding it forever.
        let _slot = ffmpeg_slot;
        let deadline = std::time::Instant::now() + TRANSCODE_TOTAL_LIMIT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "ffmpeg transcode exceeded the total time limit",
                        ));
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
                Err(error) => break Err(error),
            }
        };
        finish_video_transcode(status, &waiter_playlist, &waiter_marker);
    });
    // ponytail: stale markers permit a duplicate only if a broken ffmpeg process outlives one hour; add PID tracking if observed.
    Ok(json!({
        "ok": true,
        "key": key,
        "status": "started",
        "ready": false
    }))
}

async fn serve_transcoded_playlist_file(
    key: &str,
    playlist: &Path,
) -> Result<Response, (StatusCode, Value)> {
    let raw = tokio::fs::read(playlist).await.map_err(internal)?;
    let rewritten = rewrite_transcoded_playlist(key, &raw).map_err(internal)?;
    let len = rewritten.len();
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONTENT_LENGTH, len)
        .body(Body::from(rewritten))
        .map_err(internal)
}

pub async fn serve_transcoded_hls(
    path: &str,
    roots: &MediaRoots,
    _headers: &HeaderMap,
) -> Result<Response, (StatusCode, Value)> {
    let path_owned = path.to_string();
    let roots_owned = roots.clone();
    let (key, playlist) = tokio::task::spawn_blocking(move || {
        let (key, playlist, _) = transcode_paths(&path_owned, &roots_owned)
            .map_err(|e| (StatusCode::NOT_FOUND, json!({"error": e.to_string()})))?;
        if !playlist.is_file() {
            return Err((
                StatusCode::NOT_FOUND,
                json!({"error": "transcoded playlist not ready"}),
            ));
        }
        Ok::<_, (StatusCode, Value)>((key, playlist))
    })
    .await
    .map_err(internal)??;
    serve_transcoded_playlist_file(&key, &playlist).await
}

fn rewrite_transcoded_playlist(key: &str, body: &[u8]) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(body)?;
    let mut rewritten = String::with_capacity(text.len() + 128);
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            rewritten.push_str(line);
        } else {
            if !safe_transcode_segment_name(line) {
                anyhow::bail!("unsafe HLS segment name");
            }
            rewritten.push_str("/api/file/video-transcoded-segment/");
            rewritten.push_str(key);
            rewritten.push('/');
            rewritten.push_str(line);
        }
        rewritten.push('\n');
    }
    Ok(rewritten.into_bytes())
}

fn safe_transcode_segment_name(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains(['/', '\\'])
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

pub async fn serve_transcoded_hls_segment(
    key: &str,
    segment: &str,
    headers: &HeaderMap,
) -> Result<Response, (StatusCode, Value)> {
    if key.len() != 64
        || !key.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !safe_transcode_segment_name(segment)
    {
        return Err((StatusCode::NOT_FOUND, json!({"error": "segment not found"})));
    }
    let key_owned = key.to_string();
    let segment_owned = segment.to_string();
    let full = tokio::task::spawn_blocking(move || {
        let root = transcode_cache_root();
        let key_dir = root.join(&key_owned);
        let full = key_dir.join(&segment_owned);
        let key_dir = safe_canonicalize(&key_dir)
            .map_err(|_| (StatusCode::NOT_FOUND, json!({"error": "segment not found"})))?;
        let full = safe_canonicalize(&full)
            .map_err(|_| (StatusCode::NOT_FOUND, json!({"error": "segment not found"})))?;
        if !full.starts_with(&key_dir) || !full.is_file() {
            return Err((StatusCode::NOT_FOUND, json!({"error": "segment not found"})));
        }
        Ok::<_, (StatusCode, Value)>(full)
    })
    .await
    .map_err(internal)??;
    // Same constructor as every other media route: one open, one validator,
    // one place that decides 200 / 206 / 304. This route used to carry its own
    // copy of the range logic, which is how it drifted into answering 416 for a
    // `Range` the media route would have ignored.
    let opened = OpenedMedia::open(&full).await.map_err(internal)?;
    let (mime, disposition) = inline_media_headers(&full);
    let mut response = file_response(opened, &mime, disposition.as_deref(), headers, true).await?;
    if matches!(
        response.status(),
        StatusCode::OK | StatusCode::PARTIAL_CONTENT | StatusCode::NOT_MODIFIED
    ) {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("private, max-age=31536000, immutable"),
        );
    }
    Ok(response)
}

/// Compatible progressive stream: serve original with Range (ffmpeg filter optional later).
pub async fn serve_video_compatible(
    path: &str,
    roots: &MediaRoots,
    headers: &HeaderMap,
) -> Result<Response, (StatusCode, Value)> {
    serve_file_response_offloaded(path, roots, headers).await
}

pub async fn serve_video_hls(
    path: &str,
    roots: &MediaRoots,
    _headers: &HeaderMap,
) -> Result<Response, (StatusCode, Value)> {
    // Prefer transcoded playlist when ready; compute transcode_paths once on
    // the blocking pool instead of twice via video_transcode_status + serve_transcoded_hls.
    let path_owned = path.to_string();
    let roots_owned = roots.clone();
    let ready =
        tokio::task::spawn_blocking(move || match transcode_paths(&path_owned, &roots_owned) {
            Ok((key, playlist, _)) if playlist.is_file() => Some((key, playlist)),
            _ => None,
        })
        .await
        .map_err(internal)?;
    match ready {
        Some((key, playlist)) => serve_transcoded_playlist_file(&key, &playlist).await,
        None => Err((
            StatusCode::NOT_FOUND,
            json!({"error": "hls_not_ready", "hint": "POST /api/file/video-transcode first"}),
        )),
    }
}

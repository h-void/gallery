// Video frame extraction, HLS/MP4 smart transcoding, and subtitle conversion for media_serve.
use super::*;
use crate::dimensions::{probe_video_stream_info, SubtitleTrackInfo, VideoStreamInfo};
use crate::image_preview::clamp_max_edge;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};

const MAX_VIDEO_FRAME_JPEG_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_VIDEO_FRAME_TIMESTAMP_SECS: f64 = 86_400.0;
const DEFAULT_TRANSCODE_QUOTA_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const VIDEO_PROBE_CACHE_VERSION: u32 = 1;
const VIDEO_SUBTITLE_MAX_BYTES: u64 = 16 * 1024 * 1024;
const SW_TRANSCODE_SLOT_WAIT: Duration = Duration::from_secs(30);
const PID_FILE_DEAD_GRACE_SECS: u64 = 5;

static SW_TRANSCODE_GATE: SlotGate = SlotGate::new();
static VIDEO_FRAME_CACHE_CLEANUP_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static TRANSCODE_CACHE_CLEANUP_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct SwTranscodeSlotGuard(#[allow(dead_code)] SlotGuard);

impl SwTranscodeSlotGuard {
    fn acquire_blocking() -> Result<Self> {
        let limit = env_parse_pos("VIDEO_TRANSCODE_SW_MAX_CONCURRENCY", 1usize);
        SW_TRANSCODE_GATE
            .acquire(limit, SW_TRANSCODE_SLOT_WAIT)
            .map(Self)
            .ok_or_else(|| {
                anyhow!("software video transcode concurrency slot busy for over {SW_TRANSCODE_SLOT_WAIT:?}")
            })
    }
}

pub fn validate_video_frame_timestamp(t: f64) -> Option<f64> {
    (t.is_finite() && (0.0..=MAX_VIDEO_FRAME_TIMESTAMP_SECS).contains(&t)).then_some(if t == 0.0 {
        0.0
    } else {
        t
    })
}

pub async fn serve_file_response_offloaded(
    path: &str,
    roots: &MediaRoots,
    headers: &HeaderMap,
) -> Result<Response, (StatusCode, Value)> {
    let (path_owned, roots_owned) = (path.to_string(), roots.clone());
    let full = tokio::task::spawn_blocking(move || resolve_allowed_path(&path_owned, &roots_owned))
        .await
        .map_err(internal)?
        .map_err(|e| err_json(StatusCode::NOT_FOUND, e.to_string()))?;
    open_and_serve_file(&full, headers).await
}

pub async fn serve_text_offloaded(
    path: &str,
    roots: &MediaRoots,
) -> Result<Value, (StatusCode, Value)> {
    let (path_owned, roots_owned) = (path.to_string(), roots.clone());
    tokio::task::spawn_blocking(move || serve_text_blocking(&path_owned, &roots_owned))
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
            Self::SlotBusy(msg) | Self::Io(msg) | Self::Failed(msg) => f.write_str(msg),
            Self::Unavailable(msg) => write!(f, "ffmpeg unavailable: {msg}"),
            Self::StdoutMissing => f.write_str("ffmpeg stdout missing"),
            Self::TimedOut => f.write_str("ffmpeg frame extraction timed out"),
            Self::OutputTooLarge => f.write_str("ffmpeg frame output exceeded size limit"),
        }
    }
}

impl std::error::Error for VideoFrameExtractError {}

impl VideoFrameExtractError {
    fn into_http(self) -> (StatusCode, Value) {
        let status = match &self {
            Self::SlotBusy(_) | Self::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::StdoutMissing => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Io(msg) => return internal(msg),
            Self::TimedOut | Self::OutputTooLarge | Self::Failed(_) => StatusCode::BAD_GATEWAY,
        };
        err_json(status, self.to_string())
    }
}

pub(crate) fn extract_video_frame_jpeg_blocking(
    full_path: &Path,
    t: f64,
) -> std::result::Result<Vec<u8>, VideoFrameExtractError> {
    let _ffmpeg_slot = FfmpegSlotGuard::acquire_blocking()
        .map_err(|e| VideoFrameExtractError::SlotBusy(e.to_string()))?;
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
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
    ]);
    let output = run_cmd_bounded(
        &mut cmd,
        VIDEO_FRAME_EXTRACT_TIMEOUT,
        MAX_VIDEO_FRAME_JPEG_BYTES,
        0,
        true,
    )
    .map_err(|e| match e {
        BoundedCmdError::Spawn(err) => VideoFrameExtractError::Unavailable(err.to_string()),
        BoundedCmdError::MissingPipe => VideoFrameExtractError::StdoutMissing,
        BoundedCmdError::TimedOut => VideoFrameExtractError::TimedOut,
        BoundedCmdError::OutputTooLarge => VideoFrameExtractError::OutputTooLarge,
        BoundedCmdError::Io(err) => {
            VideoFrameExtractError::Io(format!("read ffmpeg output: {err}"))
        }
    })?;
    if !output.status.success() || output.stdout.is_empty() {
        return Err(VideoFrameExtractError::Failed(
            "ffmpeg failed to extract frame".to_string(),
        ));
    }
    Ok(output.stdout)
}

fn cached_or_extract_video_frame_for_canonical(
    canonical_full: &Path,
    t: f64,
) -> std::result::Result<(Vec<u8>, bool), VideoFrameExtractError> {
    let cache_path = video_frame_cache_path_for_canonical(canonical_full, t);
    if let Some(bytes) = cache_path
        .as_ref()
        .and_then(|cache| std::fs::read(cache).ok().filter(|b| !b.is_empty()))
    {
        return Ok((bytes, true));
    }
    let buf = extract_video_frame_jpeg_blocking(canonical_full, t)?;
    if let Some(cache) = cache_path {
        write_video_frame_cache(&cache, &buf);
    }
    Ok((buf, false))
}

pub(crate) fn cached_or_extract_video_frame_jpeg_blocking(
    full_path: &Path,
    t: f64,
) -> std::result::Result<(Vec<u8>, bool), VideoFrameExtractError> {
    let canonical = safe_canonicalize(full_path).unwrap_or_else(|_| full_path.to_path_buf());
    cached_or_extract_video_frame_for_canonical(&canonical, t)
}

pub async fn video_frame_jpeg(
    path: &str,
    roots: &MediaRoots,
    t: f64,
) -> Result<Vec<u8>, (StatusCode, Value)> {
    let Some(t) = validate_video_frame_timestamp(t) else {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "invalid t parameter; expected finite number in 0..=86400",
        ));
    };
    let (path_owned, roots_owned) = (path.to_string(), roots.clone());
    tokio::task::spawn_blocking(move || {
        let full = resolve_allowed_path(&path_owned, &roots_owned)
            .map_err(|e| err_json(StatusCode::NOT_FOUND, e.to_string()))?;
        cached_or_extract_video_frame_for_canonical(&full, t)
            .map(|(buf, _)| buf)
            .map_err(VideoFrameExtractError::into_http)
    })
    .await
    .map_err(internal)?
}

fn video_frame_cache_max_bytes() -> u64 {
    env_parse(
        "VIDEO_FRAME_CACHE_MAX_BYTES",
        DEFAULT_VIDEO_FRAME_CACHE_MAX_BYTES,
    )
}

fn video_frame_cache_root_path() -> Option<PathBuf> {
    if video_frame_cache_max_bytes() == 0 {
        return None;
    }
    resolve_cache_dir("VIDEO_FRAME_CACHE_DIR", Some("video-frames"), None)
}

fn video_frame_cache_path_for_canonical(canonical_full: &Path, t: f64) -> Option<PathBuf> {
    let root = video_frame_cache_root_path()?;
    let (key, _) = blake3_file_key(
        canonical_full,
        &VIDEO_FRAME_CACHE_VERSION.to_le_bytes(),
        &t.to_bits().to_le_bytes(),
    )?;
    Some(
        root.join(&key[..2])
            .join(&key[2..4])
            .join(format!("{key}.jpg")),
    )
}

fn write_video_frame_cache(cache: &Path, body: &[u8]) {
    if let Some(root) = video_frame_cache_root_path() {
        let _ = std::fs::create_dir_all(&root);
        if let Some(guard) = try_enter_cache_gc(
            &VIDEO_FRAME_CACHE_CLEANUP_IN_FLIGHT,
            Some((
                &VIDEO_FRAME_CACHE_LAST_CLEANUP,
                VIDEO_FRAME_CACHE_CLEANUP_INTERVAL,
            )),
        ) {
            let max_bytes = video_frame_cache_max_bytes();
            let reserve = body.len() as u64;
            spawn_cache_gc("video-frame-cache-gc", guard, move || {
                let _ = cleanup_video_frame_cache(&root, max_bytes, reserve);
            });
        }
    }
    crate::image_preview::write_exclusive_jpeg_cache(cache, body);
}

pub(crate) fn cleanup_video_frame_cache(
    root: &Path,
    max_bytes: u64,
    reserve_bytes: u64,
) -> std::io::Result<usize> {
    cleanup_lru_files(root, 3, "jpg", max_bytes, reserve_bytes).map(|(removed, _)| removed)
}

fn preview_allowed_with_format(
    path: &str,
    roots: &MediaRoots,
    max: Option<u32>,
    format: crate::image_preview::PreviewFormat,
) -> Result<Vec<u8>, (StatusCode, Value)> {
    let full = resolve_allowed_path(path, roots)
        .map_err(|e| err_json(StatusCode::NOT_FOUND, e.to_string()))?;
    crate::image_preview::image_preview_bytes_from_canonical_with_format(
        &full,
        clamp_max_edge(max),
        format,
    )
    .map_err(|e| {
        let status = if e
            .downcast_ref::<crate::image_preview::NoEmbeddedPreviewError>()
            .is_some()
        {
            StatusCode::NOT_FOUND
        } else if e.to_string().contains("concurrency slot busy") {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::BAD_REQUEST
        };
        err_json(status, e.to_string())
    })
}

pub fn preview_jpeg_allowed(
    path: &str,
    roots: &MediaRoots,
    max: Option<u32>,
) -> Result<Vec<u8>, (StatusCode, Value)> {
    preview_allowed_with_format(path, roots, max, crate::image_preview::PreviewFormat::Jpeg)
}

pub fn preview_webp_allowed(
    path: &str,
    roots: &MediaRoots,
    max: Option<u32>,
) -> Result<Vec<u8>, (StatusCode, Value)> {
    preview_allowed_with_format(path, roots, max, crate::image_preview::PreviewFormat::Webp)
}

pub fn content_hash_allowed(path: &str, roots: &MediaRoots) -> Result<Value> {
    use crate::content_hash::{hash_file, DEFAULT_HASH_BUFFER_SIZE};
    let full = resolve_allowed_path(path, roots)?;
    let metadata = std::fs::metadata(&full)?;
    let content_hash = hash_file(&full, DEFAULT_HASH_BUFFER_SIZE)?;
    log_info!("media: content hash resolved {path} -> {}", full.display());
    Ok(json!({
        "path": path,
        "content_hash": content_hash,
        "file_size": metadata.len(),
    }))
}

fn transcode_cache_root() -> PathBuf {
    resolve_cache_dir(
        "VIDEO_TRANSCODE_CACHE_DIR",
        Some("transcode-cache"),
        Some(PathBuf::from("data/transcode-cache")),
    )
    .unwrap_or_else(|| PathBuf::from("data/transcode-cache"))
}

fn transcode_cache_max_bytes() -> u64 {
    env_parse(
        "VIDEO_TRANSCODE_CACHE_MAX_BYTES",
        DEFAULT_TRANSCODE_QUOTA_BYTES.max(DEFAULT_VIDEO_TRANSCODE_CACHE_MAX_BYTES),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HwAccelBackend {
    Vaapi,
    Qsv,
    Nvenc,
}

impl HwAccelBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vaapi => "vaapi",
            Self::Qsv => "qsv",
            Self::Nvenc => "nvenc",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwAccelPreference {
    Auto,
    Specific(HwAccelBackend),
    Disabled,
}

impl HwAccelPreference {
    pub fn from_env() -> Self {
        Self::parse(&std::env::var("VIDEO_TRANSCODE_HWACCEL").unwrap_or_else(|_| "auto".into()))
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Self::Auto,
            "vaapi" => Self::Specific(HwAccelBackend::Vaapi),
            "qsv" => Self::Specific(HwAccelBackend::Qsv),
            "nvenc" | "cuda" => Self::Specific(HwAccelBackend::Nvenc),
            "none" | "off" | "false" | "0" | "cpu" | "sw" | "software" => Self::Disabled,
            _ => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscodeTier {
    DirectPlay,
    Remux,
    HardwareTranscode(HwAccelBackend),
    SoftwareTranscode,
}

impl TranscodeTier {
    pub fn label(self) -> &'static str {
        match self {
            Self::DirectPlay => "direct_play",
            Self::Remux => "remux",
            Self::HardwareTranscode(_) => "hardware_transcode",
            Self::SoftwareTranscode => "software_transcode",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscodeDecision {
    pub tier: TranscodeTier,
    pub video_copy: bool,
    pub audio_copy: bool,
    pub hwaccel: Option<HwAccelBackend>,
    pub reason: &'static str,
}

impl TranscodeDecision {
    pub fn to_json(&self) -> Value {
        json!({
            "tier": self.tier.label(),
            "hwaccel": self.hwaccel.map(HwAccelBackend::as_str),
            "video_copy": self.video_copy,
            "audio_copy": self.audio_copy,
            "direct_play": self.tier == TranscodeTier::DirectPlay,
            "reason": self.reason,
        })
    }
}

fn norm_codec(v: Option<&str>) -> Option<String> {
    v.map(|s| s.trim().to_ascii_lowercase())
}

fn is_8bit_420_pix_fmt(pix_fmt: Option<&str>) -> bool {
    matches!(
        norm_codec(pix_fmt).as_deref(),
        Some("yuv420p" | "yuvj420p" | "nv12")
    )
}

fn video_codec_8bit_420_in(info: &VideoStreamInfo, allowed: &[&str]) -> bool {
    norm_codec(info.video_codec.as_deref()).is_some_and(|c| allowed.contains(&c.as_str()))
        && is_8bit_420_pix_fmt(info.pix_fmt.as_deref())
}

fn audio_codec_in(audio_codec: Option<&str>, allowed: &[&str]) -> bool {
    match norm_codec(audio_codec).as_deref() {
        None | Some("") => true,
        Some(c) => allowed.contains(&c),
    }
}

fn select_hwaccel(
    pref: HwAccelPreference,
    available_hw: &[HwAccelBackend],
) -> Option<HwAccelBackend> {
    match pref {
        HwAccelPreference::Disabled => None,
        HwAccelPreference::Specific(target) => available_hw.contains(&target).then_some(target),
        HwAccelPreference::Auto => [
            HwAccelBackend::Vaapi,
            HwAccelBackend::Qsv,
            HwAccelBackend::Nvenc,
        ]
        .into_iter()
        .find(|c| available_hw.contains(c)),
    }
}

pub(crate) fn decide_transcode_strategy(
    info: &VideoStreamInfo,
    file_ext: &str,
    hw_pref: HwAccelPreference,
    available_hw: &[HwAccelBackend],
) -> TranscodeDecision {
    let ext = file_ext.trim().trim_start_matches('.').to_ascii_lowercase();
    let h264_ok = video_codec_8bit_420_in(info, &["h264", "avc1"]);
    let audio = info.audio_codec.as_deref();
    let mp4_audio_ok = audio_codec_in(audio, &["aac", "mp3", "opus"]);
    let audio_copy = audio_codec_in(audio, &["aac", "mp3"]);

    let (tier, video_copy, hwaccel, reason) =
        if matches!(ext.as_str(), "mp4" | "m4v") && h264_ok && mp4_audio_ok {
            (TranscodeTier::DirectPlay, true, None, "browser_native_mp4")
        } else if ext == "webm"
            && video_codec_8bit_420_in(info, &["vp8", "vp9", "h264", "avc1"])
            && audio_codec_in(audio, &["opus", "vorbis", "aac", "mp3"])
        {
            (TranscodeTier::DirectPlay, true, None, "browser_native_webm")
        } else if h264_ok && mp4_audio_ok {
            (
                TranscodeTier::Remux,
                true,
                None,
                "compatible_codecs_container_remux",
            )
        } else if let Some(hw) = select_hwaccel(hw_pref, available_hw) {
            let reason = if h264_ok {
                "incompatible_audio_transcode"
            } else {
                "incompatible_video_hardware_transcode"
            };
            (
                TranscodeTier::HardwareTranscode(hw),
                h264_ok,
                Some(hw),
                reason,
            )
        } else {
            let reason = if h264_ok {
                "incompatible_audio_software_transcode"
            } else {
                "incompatible_video_software_transcode"
            };
            (TranscodeTier::SoftwareTranscode, h264_ok, None, reason)
        };
    TranscodeDecision {
        tier,
        video_copy,
        audio_copy,
        hwaccel,
        reason,
    }
}

fn parse_available_hw_encoders_from_output(
    stdout: &str,
    has_vaapi_dev: bool,
    has_nvenc_dev: bool,
) -> Vec<HwAccelBackend> {
    [
        (
            has_vaapi_dev && stdout.contains("h264_vaapi"),
            HwAccelBackend::Vaapi,
        ),
        (
            has_vaapi_dev && stdout.contains("h264_qsv"),
            HwAccelBackend::Qsv,
        ),
        (
            has_nvenc_dev && stdout.contains("h264_nvenc"),
            HwAccelBackend::Nvenc,
        ),
    ]
    .into_iter()
    .filter_map(|(ok, b)| ok.then_some(b))
    .collect()
}

fn vaapi_device_path() -> String {
    env_non_empty("VIDEO_TRANSCODE_VAAPI_DEVICE").unwrap_or_else(|| "/dev/dri/renderD128".into())
}

fn detect_available_hwaccel() -> &'static [HwAccelBackend] {
    static DETECTED: OnceLock<Vec<HwAccelBackend>> = OnceLock::new();
    DETECTED.get_or_init(|| {
        #[cfg(target_os = "linux")]
        let (has_vaapi_dev, has_nvenc_dev) = (
            Path::new(&vaapi_device_path()).exists(),
            Path::new("/dev/nvidia0").exists() || Path::new("/dev/nvidiactl").exists(),
        );
        #[cfg(not(target_os = "linux"))]
        let (has_vaapi_dev, has_nvenc_dev) = (false, false);

        if !has_vaapi_dev && !has_nvenc_dev {
            return Vec::new();
        }
        let Ok(output) = Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        parse_available_hw_encoders_from_output(
            &String::from_utf8_lossy(&output.stdout),
            has_vaapi_dev,
            has_nvenc_dev,
        )
    })
}

fn env_alnum(key: &str, default: &str) -> String {
    env_non_empty(key)
        .filter(|s| s.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or_else(|| default.into())
}

fn push_args(args: &mut Vec<String>, items: &[&str]) {
    args.extend(items.iter().map(|s| (*s).to_string()));
}

fn append_codec_args_for_decision(
    args: &mut Vec<String>,
    input: &Path,
    decision: &TranscodeDecision,
) {
    let max_w = raw_env_parse::<u32>("VIDEO_TRANSCODE_SW_MAX_WIDTH")
        .filter(|&v| v >= 320)
        .unwrap_or(1920);
    let max_h = raw_env_parse::<u32>("VIDEO_TRANSCODE_SW_MAX_HEIGHT")
        .filter(|&v| v >= 240)
        .unwrap_or(1080);
    let scale = format!(
        "scale='min({max_w},iw)':'min({max_h},ih)':force_original_aspect_ratio=decrease:force_divisible_by=2"
    );
    if !decision.video_copy
        && matches!(
            decision.tier,
            TranscodeTier::HardwareTranscode(HwAccelBackend::Vaapi)
        )
    {
        args.extend(["-vaapi_device".into(), vaapi_device_path()]);
    }
    push_args(
        args,
        &[
            "-i",
            &input.to_string_lossy(),
            "-map",
            "0:v:0",
            "-map",
            "0:a:0?",
            "-sn",
        ],
    );
    if decision.video_copy {
        push_args(args, &["-c:v", "copy"]);
    } else {
        match decision.tier {
            TranscodeTier::HardwareTranscode(HwAccelBackend::Vaapi) => push_args(
                args,
                &[
                    "-vf",
                    &format!("{scale},format=nv12,hwupload"),
                    "-c:v",
                    "h264_vaapi",
                    "-qp",
                    "23",
                ],
            ),
            TranscodeTier::HardwareTranscode(HwAccelBackend::Qsv) => push_args(
                args,
                &[
                    "-vf",
                    &format!("{scale},format=nv12"),
                    "-c:v",
                    "h264_qsv",
                    "-preset",
                    "veryfast",
                    "-global_quality",
                    "23",
                ],
            ),
            TranscodeTier::HardwareTranscode(HwAccelBackend::Nvenc) => push_args(
                args,
                &[
                    "-vf",
                    &scale,
                    "-c:v",
                    "h264_nvenc",
                    "-preset",
                    "p4",
                    "-cq",
                    "23",
                    "-pix_fmt",
                    "yuv420p",
                ],
            ),
            _ => {
                let (maxrate, bufsize) = (
                    env_alnum("VIDEO_TRANSCODE_SW_MAX_BITRATE", "6M"),
                    env_alnum("VIDEO_TRANSCODE_SW_BUFSIZE", "12M"),
                );
                push_args(
                    args,
                    &[
                        "-vf", &scale, "-c:v", "libx264", "-preset", "veryfast", "-crf", "23",
                        "-pix_fmt", "yuv420p", "-maxrate", &maxrate, "-bufsize", &bufsize,
                    ],
                );
            }
        }
    }
    if decision.audio_copy {
        push_args(args, &["-c:a", "copy"]);
    } else {
        let bitrate = if decision.tier == TranscodeTier::SoftwareTranscode {
            "160k"
        } else {
            "192k"
        };
        push_args(args, &["-c:a", "aac", "-ac", "2", "-b:a", bitrate]);
    }
}

pub(crate) fn build_hls_ffmpeg_args(
    input: &Path,
    playlist: &Path,
    decision: &TranscodeDecision,
) -> Vec<String> {
    let mut args = Vec::new();
    push_args(
        &mut args,
        &["-y", "-hide_banner", "-loglevel", "error", "-nostdin"],
    );
    append_codec_args_for_decision(&mut args, input, decision);
    push_args(
        &mut args,
        &[
            "-start_number",
            "0",
            "-hls_time",
            "4",
            "-hls_list_size",
            "0",
            "-hls_flags",
            "independent_segments",
            "-f",
            "hls",
            &playlist.to_string_lossy(),
        ],
    );
    args
}

pub(crate) fn build_compatible_mp4_ffmpeg_args(
    input: &Path,
    decision: &TranscodeDecision,
) -> Vec<String> {
    let mut args = Vec::new();
    push_args(
        &mut args,
        &["-hide_banner", "-loglevel", "error", "-nostdin"],
    );
    append_codec_args_for_decision(&mut args, input, decision);
    push_args(
        &mut args,
        &[
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
            "-f",
            "mp4",
            "pipe:1",
        ],
    );
    args
}

fn probe_cache_path_for_canonical(canonical_full: &Path) -> Option<PathBuf> {
    let (key, _) = blake3_file_key(
        canonical_full,
        &VIDEO_PROBE_CACHE_VERSION.to_le_bytes(),
        &[],
    )?;
    Some(
        transcode_cache_root()
            .join("probes")
            .join(format!("{key}.json")),
    )
}

pub(crate) fn probe_video_stream_info_cached(canonical_full: &Path) -> Result<VideoStreamInfo> {
    let cache_path = probe_cache_path_for_canonical(canonical_full);
    if let Some(parsed) = cache_path
        .as_deref()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice::<VideoStreamInfo>(&b).ok())
    {
        return Ok(parsed);
    }
    let info = probe_video_stream_info(canonical_full)?;
    if let Some(path) = cache_path.as_deref() {
        if let Ok(payload) = serde_json::to_vec(&info) {
            let _ = write_file_atomic(path, &payload, false);
        }
    }
    Ok(info)
}

fn transcode_pid_path(marker: &Path) -> PathBuf {
    marker.with_file_name(".pid")
}

fn write_transcode_pid(pid_path: &Path, pid: u32) {
    let _ = std::fs::write(pid_path, format!("{pid}\n{}\nffmpeg\n", now_unix_secs()));
}

fn is_transcode_marker_active(marker: &Path, pid_path: &Path) -> bool {
    marker_is_fresh(marker) && !pid_file_confirms_dead_process(pid_path)
}

pub(crate) fn parse_transcode_pid_file(contents: &str) -> Option<u32> {
    contents
        .lines()
        .next()
        .and_then(|l| l.trim().parse::<u32>().ok())
        .filter(|&pid| pid > 0)
}

fn is_ffmpeg_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let proc_dir = PathBuf::from(format!("/proc/{pid}"));
        if !proc_dir.is_dir() {
            return false;
        }
        std::fs::read_to_string(proc_dir.join("comm"))
            .is_ok_and(|c| c.to_ascii_lowercase().contains("ffmpeg"))
            || std::fs::read(proc_dir.join("cmdline")).is_ok_and(|b| {
                String::from_utf8_lossy(&b)
                    .to_ascii_lowercase()
                    .contains("ffmpeg")
            })
    }
    #[cfg(windows)]
    {
        Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .is_some_and(|o| {
                let s = String::from_utf8_lossy(&o.stdout).to_ascii_lowercase();
                s.contains("ffmpeg") && s.contains(&format!("\"{pid}\""))
            })
    }
    #[cfg(all(not(target_os = "linux"), not(windows)))]
    {
        let _ = pid;
        false
    }
}

fn terminate_orphan_ffmpeg_pid(pid: u32) -> bool {
    if !is_ffmpeg_pid_alive(pid) {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) == 0 }
    }
    #[cfg(windows)]
    {
        Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(all(not(target_os = "linux"), not(windows)))]
    {
        let _ = pid;
        false
    }
}

pub(crate) fn cleanup_stale_transcode_pid(pid_path: &Path) -> bool {
    let killed = std::fs::read_to_string(pid_path)
        .ok()
        .and_then(|raw| parse_transcode_pid_file(&raw))
        .is_some_and(terminate_orphan_ffmpeg_pid);
    let _ = std::fs::remove_file(pid_path);
    killed
}

fn file_age(path: &Path) -> Option<Duration> {
    let modified = path.metadata().ok()?.modified().ok()?;
    SystemTime::now().duration_since(modified).ok()
}

fn pid_file_confirms_dead_process(pid_path: &Path) -> bool {
    if !file_age(pid_path).is_some_and(|a| a >= Duration::from_secs(PID_FILE_DEAD_GRACE_SECS)) {
        return false;
    }
    let Ok(raw) = std::fs::read_to_string(pid_path) else {
        return false;
    };
    parse_transcode_pid_file(&raw).is_none_or(|pid| !is_ffmpeg_pid_alive(pid))
}

fn maybe_cleanup_transcode_cache(root: &Path, max_bytes: u64, reserve_bytes: u64) {
    if let Some(_guard) = try_enter_cache_gc(&TRANSCODE_CACHE_CLEANUP_IN_FLIGHT, None) {
        let _ = cleanup_transcode_cache(root, max_bytes, reserve_bytes);
    }
}

pub(crate) fn cleanup_transcode_cache(
    root: &Path,
    max_bytes: u64,
    reserve_bytes: u64,
) -> std::io::Result<usize> {
    cleanup_lru_dirs(root, max_bytes, reserve_bytes, |path| {
        if path.file_name().and_then(|n| n.to_str()) == Some("probes") {
            return true;
        }
        let (running, pid_file) = (path.join(".running"), path.join(".pid"));
        if running.is_file() {
            if is_transcode_marker_active(&running, &pid_file) {
                return true;
            }
            cleanup_stale_transcode_pid(&pid_file);
            let _ = std::fs::remove_file(&running);
        } else if pid_file.is_file() {
            cleanup_stale_transcode_pid(&pid_file);
        }
        false
    })
}

fn transcode_paths_with_source(
    path: &str,
    roots: &MediaRoots,
) -> Result<(PathBuf, String, PathBuf, PathBuf, u64)> {
    let full = resolve_allowed_path(path, roots)?;
    let (key, source_len) =
        blake3_file_key(&full, &[], &[]).ok_or_else(|| anyhow!("video source is not a file"))?;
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
    let (_, key, playlist, marker, _) = transcode_paths_with_source(path, roots)?;
    Ok((key, playlist, marker))
}

fn marker_is_fresh(marker: &Path) -> bool {
    file_age(marker).is_some_and(|age| age < TRANSCODE_MARKER_STALE_AFTER)
}

fn claim_transcode_marker(marker: &Path) -> Result<bool> {
    let pid_path = transcode_pid_path(marker);
    for _ in 0..3 {
        match OpenOptions::new().write(true).create_new(true).open(marker) {
            Ok(_) => return Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if is_transcode_marker_active(marker, &pid_path) {
                    return Ok(false);
                }
                cleanup_stale_transcode_pid(&pid_path);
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
    result: std::io::Result<ExitStatus>,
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
        if let Some(parent) = playlist.parent() {
            touch_atime_file(parent);
        }
    }
    let _ = std::fs::remove_file(transcode_pid_path(marker));
    let _ = std::fs::remove_file(marker);
}

pub fn video_transcode_status(path: &str, roots: &MediaRoots) -> Value {
    match transcode_paths(path, roots) {
        Ok((key, playlist, _)) if playlist.is_file() => {
            json!({"status": "ready", "ready": true, "key": key, "path": path})
        }
        Ok((key, _, marker)) => {
            let pid_path = transcode_pid_path(&marker);
            if marker.is_file() && is_transcode_marker_active(&marker, &pid_path) {
                json!({"status": "processing", "ready": false, "key": key, "path": path})
            } else {
                cleanup_stale_transcode_pid(&pid_path);
                let _ = std::fs::remove_file(&marker);
                let (status, msg) = match std::fs::read_to_string(transcode_error_marker(&marker)) {
                    Ok(m) => ("error", m),
                    Err(_) => ("pending", "transcode_pending_or_not_started".into()),
                };
                json!({"status": status, "ready": false, "key": key, "path": path, "message": msg})
            }
        }
        Err(err) => {
            json!({"status": "error", "ready": false, "message": err.to_string(), "path": path})
        }
    }
}

fn resolve_video_decision_for_path(
    canonical_full: &Path,
) -> (Option<VideoStreamInfo>, TranscodeDecision) {
    let ext = canonical_full
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    let hw_pref = HwAccelPreference::from_env();
    let available_hw = detect_available_hwaccel();
    match probe_video_stream_info_cached(canonical_full) {
        Ok(info) => {
            let decision = decide_transcode_strategy(&info, ext, hw_pref, available_hw);
            (Some(info), decision)
        }
        Err(_) => (
            None,
            TranscodeDecision {
                tier: TranscodeTier::Remux,
                video_copy: true,
                audio_copy: true,
                hwaccel: None,
                reason: "probe_unavailable_remux_fallback",
            },
        ),
    }
}

fn wait_transcode_child(
    child: &mut Child,
    deadline: Instant,
    pid_path: &Path,
) -> std::io::Result<ExitStatus> {
    match wait_child_until(child, deadline, Some(Duration::from_secs(1))) {
        Ok(Some(status)) => Ok(status),
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(pid_path);
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "ffmpeg transcode exceeded the total time limit",
            ))
        }
        Err(err) => Err(err),
    }
}

fn spawn_ffmpeg_silent(args: &[String]) -> std::io::Result<Child> {
    Command::new("ffmpeg")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

fn acquire_transcode_slots(
    decision: &TranscodeDecision,
) -> Result<(FfmpegSlotGuard, Option<SwTranscodeSlotGuard>)> {
    let sw = (decision.tier == TranscodeTier::SoftwareTranscode && !decision.video_copy)
        .then(SwTranscodeSlotGuard::acquire_blocking)
        .transpose()?;
    Ok((FfmpegSlotGuard::acquire_blocking()?, sw))
}

pub fn start_video_transcode(path: &str, roots: &MediaRoots) -> Result<Value> {
    let (full, key, playlist, marker, reserve) = transcode_paths_with_source(path, roots)?;
    if playlist.is_file() {
        if let Some(parent) = playlist.parent() {
            touch_atime_file(parent);
        }
        return Ok(json!({"ok": true, "status": "ready", "ready": true, "key": key}));
    }
    maybe_cleanup_transcode_cache(
        &transcode_cache_root(),
        transcode_cache_max_bytes(),
        reserve,
    );
    if let Some(parent) = playlist.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::remove_file(transcode_error_marker(&marker));
    if !claim_transcode_marker(&marker)? {
        return Ok(json!({"ok": true, "key": key, "status": "processing", "ready": false}));
    }

    let mut marker_guard = TempPathGuard::file(marker.clone());
    let (_, decision) = resolve_video_decision_for_path(&full);
    let (ffmpeg_slot, sw_slot) = acquire_transcode_slots(&decision)?;
    let mut child = spawn_ffmpeg_silent(&build_hls_ffmpeg_args(&full, &playlist, &decision))?;
    marker_guard.disarm();

    let pid_path = transcode_pid_path(&marker);
    write_transcode_pid(&pid_path, child.id());

    let (waiter_marker, waiter_playlist, waiter_full, waiter_decision) =
        (marker, playlist, full, decision.clone());
    std::thread::spawn(move || {
        let (_slot, _sw_slot) = (ffmpeg_slot, sw_slot);
        let deadline = Instant::now() + TRANSCODE_TOTAL_LIMIT;
        let mut status = wait_transcode_child(&mut child, deadline, &pid_path);

        let hw_failed = matches!(waiter_decision.tier, TranscodeTier::HardwareTranscode(_))
            && !waiter_decision.video_copy
            && matches!(&status, Ok(s) if !s.success());
        if hw_failed {
            if let Ok(_fallback_sw_slot) = SwTranscodeSlotGuard::acquire_blocking() {
                let sw_decision = TranscodeDecision {
                    tier: TranscodeTier::SoftwareTranscode,
                    video_copy: false,
                    audio_copy: waiter_decision.audio_copy,
                    hwaccel: None,
                    reason: "hardware_transcode_failed_software_fallback",
                };
                if let Ok(mut sw_child) = spawn_ffmpeg_silent(&build_hls_ffmpeg_args(
                    &waiter_full,
                    &waiter_playlist,
                    &sw_decision,
                )) {
                    write_transcode_pid(&pid_path, sw_child.id());
                    status = wait_transcode_child(&mut sw_child, deadline, &pid_path);
                }
            }
        }
        finish_video_transcode(status, &waiter_playlist, &waiter_marker);
    });

    Ok(json!({
        "ok": true,
        "key": key,
        "status": "started",
        "ready": false,
        "tier": decision.tier.label(),
        "hwaccel": decision.hwaccel.map(HwAccelBackend::as_str),
    }))
}

async fn serve_transcoded_playlist_file(
    key: &str,
    playlist: &Path,
) -> Result<Response, (StatusCode, Value)> {
    if let Some(parent) = playlist.parent() {
        touch_atime_file(parent);
    }
    let raw = tokio::fs::read(playlist).await.map_err(internal)?;
    let rewritten = rewrite_transcoded_playlist(key, &raw).map_err(internal)?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONTENT_LENGTH, rewritten.len())
        .body(Body::from(rewritten))
        .map_err(internal)
}

async fn serve_ready_hls_or(
    path: &str,
    roots: &MediaRoots,
    missing_body: Option<Value>,
) -> Result<Response, (StatusCode, Value)> {
    let (path_owned, roots_owned) = (path.to_string(), roots.clone());
    let res = tokio::task::spawn_blocking(move || transcode_paths(&path_owned, &roots_owned))
        .await
        .map_err(internal)?;
    match res {
        Ok((key, playlist, _)) if playlist.is_file() => {
            serve_transcoded_playlist_file(&key, &playlist).await
        }
        Ok(_) => Err((
            StatusCode::NOT_FOUND,
            missing_body.unwrap_or_else(|| json!({"error": "transcoded playlist not ready"})),
        )),
        Err(e) => Err((
            StatusCode::NOT_FOUND,
            missing_body.unwrap_or_else(|| json!({"error": e.to_string()})),
        )),
    }
}

pub async fn serve_transcoded_hls(
    path: &str,
    roots: &MediaRoots,
    _headers: &HeaderMap,
) -> Result<Response, (StatusCode, Value)> {
    serve_ready_hls_or(path, roots, None).await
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
    let not_found = || err_json(StatusCode::NOT_FOUND, "segment not found");
    if key.len() != 64
        || !key.bytes().all(|b| b.is_ascii_hexdigit())
        || !safe_transcode_segment_name(segment)
    {
        return Err(not_found());
    }
    let (key_owned, segment_owned) = (key.to_string(), segment.to_string());
    let full = tokio::task::spawn_blocking(move || {
        let key_dir = transcode_cache_root().join(&key_owned);
        let full = key_dir.join(&segment_owned);
        let key_dir = safe_canonicalize(&key_dir).map_err(|_| not_found())?;
        let full = safe_canonicalize(&full).map_err(|_| not_found())?;
        if !full.starts_with(&key_dir) || !full.is_file() {
            return Err(not_found());
        }
        Ok::<_, (StatusCode, Value)>(full)
    })
    .await
    .map_err(internal)??;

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

struct ManagedFfmpegBodyStream {
    inner: ReaderStream<tokio::process::ChildStdout>,
    _child: tokio::process::Child,
    _ffmpeg_slot: FfmpegSlotGuard,
    _sw_slot: Option<SwTranscodeSlotGuard>,
}

impl futures_util::Stream for ManagedFfmpegBodyStream {
    type Item = std::io::Result<bytes::Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        self.inner.poll_next_unpin(cx)
    }
}

pub async fn serve_video_compatible(
    path: &str,
    roots: &MediaRoots,
    headers: &HeaderMap,
) -> Result<Response, (StatusCode, Value)> {
    let (path_owned, roots_owned) = (path.to_string(), roots.clone());
    let (full, probed, decision) = tokio::task::spawn_blocking(move || {
        let full = resolve_allowed_path(&path_owned, &roots_owned)
            .map_err(|e| err_json(StatusCode::NOT_FOUND, e.to_string()))?;
        let (info, decision) = resolve_video_decision_for_path(&full);
        Ok::<_, (StatusCode, Value)>((full, info.is_some(), decision))
    })
    .await
    .map_err(internal)??;

    if !probed || decision.tier == TranscodeTier::DirectPlay {
        let mut resp = serve_file_response_offloaded(path, roots, headers).await?;
        if probed {
            if let Ok(val) = axum::http::HeaderValue::from_str(decision.tier.label()) {
                resp.headers_mut().insert("x-video-transcode-tier", val);
            }
        }
        return Ok(resp);
    }

    let dec = decision.clone();
    let (ffmpeg_slot, sw_slot) = tokio::task::spawn_blocking(move || acquire_transcode_slots(&dec))
        .await
        .map_err(internal)?
        .map_err(|e| err_json(StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;

    let mut child = match tokio::process::Command::new("ffmpeg")
        .args(build_compatible_mp4_ffmpeg_args(&full, &decision))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(_) => {
            drop((ffmpeg_slot, sw_slot));
            return serve_file_response_offloaded(path, roots, headers).await;
        }
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.start_kill();
        drop((ffmpeg_slot, sw_slot));
        return serve_file_response_offloaded(path, roots, headers).await;
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "video/mp4")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-video-transcode-tier", decision.tier.label())
        .body(Body::from_stream(ManagedFfmpegBodyStream {
            inner: ReaderStream::new(stdout),
            _child: child,
            _ffmpeg_slot: ffmpeg_slot,
            _sw_slot: sw_slot,
        }))
        .map_err(internal)
}

fn is_supported_subtitle_ext(ext: &str) -> bool {
    has_ext_ci(
        Path::new(&format!("a.{ext}")),
        &["srt", "vtt", "ass", "ssa"],
    )
}

fn discover_external_subtitles(
    video_canonical: &Path,
    roots: &MediaRoots,
    starting_index: usize,
) -> Vec<SubtitleTrackInfo> {
    let (Some(parent), Some(stem)) = (
        video_canonical.parent(),
        video_canonical
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty()),
    ) else {
        return Vec::new();
    };
    let stem_lower = stem.to_ascii_lowercase();
    let Ok(read_dir) = std::fs::read_dir(parent) else {
        return Vec::new();
    };

    let mut found = Vec::new();
    for entry in read_dir.filter_map(Result::ok) {
        let path = entry.path();
        let (Some(fname), Some(ext)) = (
            entry.file_name().to_str().map(str::to_string),
            path.extension().and_then(|e| e.to_str()),
        ) else {
            continue;
        };
        if !is_supported_subtitle_ext(ext)
            || !fname
                .to_ascii_lowercase()
                .strip_prefix(&stem_lower)
                .is_some_and(|rest| rest.starts_with('.'))
        {
            continue;
        }
        if resolve_allowed_path(&path.to_string_lossy(), roots)
            .ok()
            .and_then(|r| r.parent().map(|p| p == parent))
            != Some(true)
        {
            continue;
        }
        let suffix = &fname[stem.len()..fname.len().saturating_sub(ext.len() + 1)];
        let lang = suffix.trim_start_matches('.').trim().to_string();
        found.push((
            fname,
            ext.to_ascii_lowercase(),
            (!lang.is_empty()).then_some(lang),
        ));
    }
    found.sort_by(|a, b| {
        let rank = |ext: &str| match ext {
            "vtt" => 0,
            "srt" => 1,
            "ass" | "ssa" => 2,
            _ => 3,
        };
        rank(&a.1).cmp(&rank(&b.1)).then_with(|| a.0.cmp(&b.0))
    });
    found
        .into_iter()
        .enumerate()
        .map(|(offset, (fname, ext, lang))| SubtitleTrackInfo {
            index: starting_index + offset,
            stream_index: None,
            codec: ext,
            language: lang.clone(),
            title: Some(lang.unwrap_or_else(|| fname.clone())),
            default: offset == 0 && starting_index == 0,
            external: true,
            filename: Some(fname),
        })
        .collect()
}

pub(crate) fn decode_subtitle_text_to_utf8(raw: &[u8]) -> String {
    if let Some(s) = raw
        .strip_prefix(&[0xEF, 0xBB, 0xBF])
        .and_then(|b| std::str::from_utf8(b).ok())
    {
        return s.to_string();
    }
    for (bom, enc) in [
        (&[0xFF, 0xFE][..], encoding_rs::UTF_16LE),
        (&[0xFE, 0xFF][..], encoding_rs::UTF_16BE),
    ] {
        if let Some(stripped) = raw.strip_prefix(bom) {
            return enc.decode_without_bom_handling(stripped).0.into_owned();
        }
    }
    if let Ok(valid_utf8) = std::str::from_utf8(raw) {
        return valid_utf8.to_string();
    }
    let sjis_strict =
        encoding_rs::SHIFT_JIS.decode_without_bom_handling_and_without_replacement(raw);
    let gbk_strict = encoding_rs::GB18030.decode_without_bom_handling_and_without_replacement(raw);
    let kana = |s: &str| {
        s.chars()
            .filter(|c| ('\u{3040}'..='\u{30FF}').contains(c))
            .count()
    };
    let bad = |s: &str| {
        s.chars()
            .filter(|&c| {
                c == '\u{FFFD}'
                    || ('\u{FF61}'..='\u{FF9F}').contains(&c)
                    || (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            })
            .count()
    };
    match (sjis_strict, gbk_strict) {
        (Some(sjis), None) => sjis.into_owned(),
        (None, Some(gbk)) => gbk.into_owned(),
        (Some(sjis), Some(gbk)) => {
            let (sk, gk, sb, gb) = (kana(&sjis), kana(&gbk), bad(&sjis), bad(&gbk));
            if (sk >= 2 && sk > gk && sb <= gb + 2) || (gb >= sb && sk > gk) {
                sjis.into_owned()
            } else {
                gbk.into_owned()
            }
        }
        (None, None) => {
            let sjis = encoding_rs::SHIFT_JIS.decode_without_bom_handling(raw).0;
            let gbk = encoding_rs::GB18030.decode_without_bom_handling(raw).0;
            let reps = |s: &str| s.chars().filter(|&c| c == '\u{FFFD}').count();
            if reps(&sjis) < reps(&gbk) {
                sjis.into_owned()
            } else {
                gbk.into_owned()
            }
        }
    }
}

fn parse_subtitle_hms_ms(token: &str, allow_comma: bool) -> Option<(u64, String)> {
    let trimmed = token.trim();
    let (hms, frac) = if allow_comma {
        trimmed
            .split_once(',')
            .or_else(|| trimmed.split_once('.'))?
    } else {
        trimmed.split_once('.')?
    };
    let mut parts = hms.split(':');
    let parse_part = |p: Option<&str>| p?.trim().parse::<u64>().ok();
    let (h, m, s) = (
        parse_part(parts.next())?,
        parse_part(parts.next())?,
        parse_part(parts.next())?,
    );
    if parts.next().is_some() || m >= 60 || s >= 60 {
        return None;
    }
    let digits: String = frac.chars().take_while(|c| c.is_ascii_digit()).collect();
    let mult = match digits.len() {
        0 => return None,
        1 => 100,
        2 => 10,
        _ => 1,
    };
    let ms = digits[..digits.len().min(3)].parse::<u64>().ok()? * mult;
    Some((
        ((h * 3600 + m * 60 + s) * 1000) + ms,
        format!("{h:02}:{m:02}:{s:02}.{ms:03}"),
    ))
}

fn normalize_newlines(text: &str) -> String {
    text.trim_start_matches('\u{FEFF}')
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

fn parse_srt_timing_line(line: &str) -> Option<String> {
    let (left, right_all) = line.split_once("-->")?;
    let (_, start) = parse_subtitle_hms_ms(left, true)?;
    let right_trimmed = right_all.trim();
    let (end_tok, rest) = match right_trimmed.find(char::is_whitespace) {
        Some(idx) => (&right_trimmed[..idx], right_trimmed[idx..].trim()),
        None => (right_trimmed, ""),
    };
    let (_, end) = parse_subtitle_hms_ms(end_tok, true)?;
    Some(if rest.is_empty() {
        format!("{start} --> {end}")
    } else {
        format!("{start} --> {end} {rest}")
    })
}

fn convert_srt_to_webvtt(text: &str) -> String {
    let normalized = normalize_newlines(text);
    let mut out = String::with_capacity(normalized.len() + 32);
    out.push_str("WEBVTT\n\n");
    let lines: Vec<&str> = normalized.lines().collect();
    let (mut i, mut emitted_any) = (0usize, false);
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        let timing_idx = if trimmed.chars().all(|c| c.is_ascii_digit())
            && lines
                .get(i + 1)
                .is_some_and(|l| parse_srt_timing_line(l).is_some())
        {
            i + 1
        } else {
            i
        };
        let Some(vtt_timing) = parse_srt_timing_line(lines[timing_idx]) else {
            i += 1;
            continue;
        };
        i = timing_idx + 1;
        if emitted_any {
            out.push('\n');
        }
        out.push_str(&vtt_timing);
        out.push('\n');
        while i < lines.len() && !lines[i].trim().is_empty() {
            out.push_str(lines[i]);
            out.push('\n');
            i += 1;
        }
        emitted_any = true;
    }
    out
}

fn clean_ass_dialogue_text(raw: &str) -> Option<String> {
    let mut stripped = String::with_capacity(raw.len());
    let (mut in_tag, mut tag_buf) = (false, String::new());
    for ch in raw.chars() {
        if ch == '{' {
            in_tag = true;
            tag_buf.clear();
        } else if ch == '}' && in_tag {
            in_tag = false;
            if tag_buf.contains("\\p1") || tag_buf.contains("\\p2") || tag_buf.contains("\\p4") {
                return None;
            }
        } else if in_tag {
            tag_buf.push(ch);
        } else {
            stripped.push(ch);
        }
    }
    let replaced = stripped
        .replace("\\N", "\n")
        .replace("\\n", "\n")
        .replace("\\h", "\u{00A0}");
    let trimmed = replaced.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn convert_ass_to_webvtt(text: &str) -> String {
    let normalized = normalize_newlines(text);
    let (mut in_events, mut start_idx, mut end_idx, mut text_idx) = (false, 1usize, 2usize, 9usize);
    let mut cues = Vec::new();
    for line in normalized.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_events = trimmed.eq_ignore_ascii_case("[events]");
            continue;
        }
        if !in_events {
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("Format:")
            .or_else(|| trimmed.strip_prefix("format:"))
        {
            for (idx, field) in rest.split(',').enumerate() {
                match field.trim().to_ascii_lowercase().as_str() {
                    "start" => start_idx = idx,
                    "end" => end_idx = idx,
                    "text" => text_idx = idx,
                    _ => {}
                }
            }
            continue;
        }
        let Some(rest) = trimmed
            .strip_prefix("Dialogue:")
            .or_else(|| trimmed.strip_prefix("dialogue:"))
        else {
            continue;
        };
        let fields: Vec<&str> = rest.trim_start().splitn(text_idx + 1, ',').collect();
        if fields.len() <= text_idx {
            continue;
        }
        let (Some((start_ms, start_vtt)), Some((_, end_vtt))) = (
            fields
                .get(start_idx)
                .and_then(|s| parse_subtitle_hms_ms(s, false)),
            fields
                .get(end_idx)
                .and_then(|s| parse_subtitle_hms_ms(s, false)),
        ) else {
            continue;
        };
        if let Some(body) = fields
            .get(text_idx)
            .and_then(|s| clean_ass_dialogue_text(s))
        {
            cues.push((start_ms, start_vtt, end_vtt, body));
        }
    }
    cues.sort_by_key(|(start_ms, _, _, _)| *start_ms);
    let mut out = String::with_capacity(normalized.len() + 32);
    out.push_str("WEBVTT\n\n");
    for (idx, (_, start, end, body)) in cues.into_iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&format!("{start} --> {end}\n{body}\n"));
    }
    out
}

pub(crate) fn convert_subtitle_to_webvtt(text: &str, ext: &str) -> String {
    if ext.eq_ignore_ascii_case("vtt") {
        let normalized = normalize_newlines(text);
        if normalized.trim_start().starts_with("WEBVTT") {
            normalized
        } else {
            format!("WEBVTT\n\n{normalized}")
        }
    } else if ext.eq_ignore_ascii_case("ass") || ext.eq_ignore_ascii_case("ssa") {
        convert_ass_to_webvtt(text)
    } else {
        convert_srt_to_webvtt(text)
    }
}

#[allow(dead_code)]
pub async fn get_video_stream_info(
    path: &str,
    roots: &MediaRoots,
) -> Result<Value, (StatusCode, Value)> {
    let (path_owned, roots_owned) = (path.to_string(), roots.clone());
    tokio::task::spawn_blocking(move || {
        let full = resolve_allowed_path(&path_owned, &roots_owned)
            .map_err(|e| err_json(StatusCode::NOT_FOUND, e.to_string()))?;
        let mut info = probe_video_stream_info_cached(&full).map_err(|e| {
            let msg = e.to_string();
            let status = if msg.contains("concurrency slot busy") {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::BAD_GATEWAY
            };
            err_json(status, msg)
        })?;
        let ext = full
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default();
        let decision = decide_transcode_strategy(
            &info,
            ext,
            HwAccelPreference::from_env(),
            detect_available_hwaccel(),
        );
        let external_subs =
            discover_external_subtitles(&full, &roots_owned, info.subtitle_tracks.len());
        info.subtitle_tracks.extend(external_subs);
        Ok(json!({
            "ok": true,
            "path": path_owned,
            "duration_ms": info.duration_ms,
            "video_codec": info.video_codec,
            "audio_codec": info.audio_codec,
            "width": info.width,
            "height": info.height,
            "fps": info.fps,
            "pix_fmt": info.pix_fmt,
            "container_format": info.container_format,
            "bit_rate": info.bit_rate,
            "audio_tracks": info.audio_tracks,
            "subtitle_tracks": info.subtitle_tracks,
            "decision": decision.to_json(),
        }))
    })
    .await
    .map_err(internal)?
}

#[allow(dead_code)]
pub async fn serve_video_subtitle(
    path: &str,
    roots: &MediaRoots,
    file: Option<&str>,
) -> Result<Response, (StatusCode, Value)> {
    let (path_owned, roots_owned) = (path.to_string(), roots.clone());
    let requested_file = file
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let vtt_body = tokio::task::spawn_blocking(move || {
        let video_full = resolve_allowed_path(&path_owned, &roots_owned)
            .map_err(|e| err_json(StatusCode::NOT_FOUND, e.to_string()))?;
        let parent_dir = video_full
            .parent()
            .ok_or_else(|| err_json(StatusCode::NOT_FOUND, "video has no parent directory"))?;

        let fname = if let Some(fname) = requested_file {
            if fname.contains(['/', '\\', '\0'])
                || fname == "."
                || fname == ".."
                || fname.contains("..")
            {
                return Err(err_json(
                    StatusCode::BAD_REQUEST,
                    "invalid subtitle filename",
                ));
            }
            let ext = Path::new(&fname)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default();
            if !is_supported_subtitle_ext(ext) {
                return Err(err_json(
                    StatusCode::BAD_REQUEST,
                    "unsupported subtitle format; expected .srt, .vtt, or .ass",
                ));
            }
            fname
        } else {
            discover_external_subtitles(&video_full, &roots_owned, 0)
                .into_iter()
                .find_map(|t| t.filename)
                .ok_or_else(|| err_json(StatusCode::NOT_FOUND, "no external subtitle found"))?
        };
        let sub_canonical =
            resolve_allowed_path(&parent_dir.join(&fname).to_string_lossy(), &roots_owned)
                .map_err(|_| err_json(StatusCode::NOT_FOUND, "subtitle not found"))?;
        if sub_canonical.parent() != Some(parent_dir) {
            return Err(err_json(
                StatusCode::FORBIDDEN,
                "subtitle path outside video directory",
            ));
        }

        let f = std::fs::File::open(&sub_canonical)
            .map_err(|_| err_json(StatusCode::NOT_FOUND, "subtitle not found"))?;
        let raw = crate::metadata_extract::read_open_file_bounded(f, VIDEO_SUBTITLE_MAX_BYTES)
            .map_err(|e| {
                if e.to_string().contains("exceeds maximum read limit") {
                    err_json(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "subtitle file exceeds 16MB limit",
                    )
                } else {
                    internal(e)
                }
            })?;
        let ext = sub_canonical
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("srt");
        Ok::<_, (StatusCode, Value)>(convert_subtitle_to_webvtt(
            &decode_subtitle_text_to_utf8(&raw),
            ext,
        ))
    })
    .await
    .map_err(internal)??;

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/vtt; charset=utf-8")
        .header(header::CACHE_CONTROL, "private, max-age=3600")
        .header(header::CONTENT_LENGTH, vtt_body.len())
        .body(Body::from(vtt_body))
        .map_err(internal)
}

pub async fn serve_video_hls(
    path: &str,
    roots: &MediaRoots,
    _headers: &HeaderMap,
) -> Result<Response, (StatusCode, Value)> {
    serve_ready_hls_or(
        path,
        roots,
        Some(json!({"error": "hls_not_ready", "hint": "POST /api/file/video-transcode first"})),
    )
    .await
}

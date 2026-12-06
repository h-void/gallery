//! Character CCIP embedding + recognition (pure Rust, official ONNX Runtime).
//!
//! Preprocess matches Python `embedding.py`:
//! RGB → resize 384×384 bilinear (Triangle) → NCHW float32 /255 → session → L2 normalize (dim 768).
//! Prefer existing `IMAGE_PREVIEW_CACHE_DIR` thumbs (512) over decoding the full original.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use image::imageops::FilterType;
use ort::ep::{self, ExecutionProvider};
use ort::inputs;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::media_roots::{authorized_media_path, env_media_roots, MediaRoots};

const IMAGE_SIZE: u32 = 384;
const EMBEDDING_DIM: usize = 768;
/// Default cosine-similarity acceptance threshold aligned with official
/// `ccip-caformer_b36-24` DBSCAN eps 0.14132 (`cos = 1 - 2 * diff = 0.7174`)
/// and validated on the live library distribution (`tools/scan_ccip_distribution_api.py`).
/// `needs_review` uses `thr * 0.8` (`0.5739`), matching the official pairwise
/// F1-optimal threshold (`diff = 0.21323 → cos = 0.5735`).
const DEFAULT_THRESHOLD: f32 = 0.7174;
const DEFAULT_MIN_GAP: f32 = 0.04;
pub(crate) const CCIP_MEDIUM_THRESHOLD: f32 = 0.5739;
const DEFAULT_MODEL_IDLE_TIMEOUT_SECONDS: u64 = 600;

/// ONNX Runtime core the process is locked to. A process can only initialize
/// one ORT core; CUDA and bundled-OpenVINO cores cannot be hot-swapped.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OrtCoreType {
    Cpu,
    OpenVino,
    Cuda,
}

impl OrtCoreType {
    fn label(self) -> &'static str {
        match self {
            OrtCoreType::Cpu => "cpu",
            OrtCoreType::OpenVino => "openvino",
            OrtCoreType::Cuda => "cuda",
        }
    }
}

const CORE_NONE: u8 = 0;
const CORE_CPU: u8 = 1;
const CORE_OPENVINO: u8 = 2;
const CORE_CUDA: u8 = 3;

/// Atomic core type so runtime status can read it without taking a lock (the
/// runtime state lock is held by the caller; lock ordering is never inverted).
static ORT_CORE: AtomicU8 = AtomicU8::new(CORE_NONE);

/// Serializes the one-time ORT environment initialization across threads.
static ORT_INIT_LOCK: Mutex<()> = Mutex::new(());

static ACTIVE_PROVIDER: OnceLock<String> = OnceLock::new();
static ACTIVE_DEVICE: OnceLock<String> = OnceLock::new();

/// True while a thread is building the ORT session (possibly waiting minutes
/// for a model/CUDA download). Read without the session-slot lock so status
/// endpoints can report `preparing` instead of blocking behind the builder.
static SESSION_BUILDING: AtomicBool = AtomicBool::new(false);

/// RAII: always clear `SESSION_BUILDING` on scope exit, including panics, so
/// a failed build can never leave every later recognition request spinning
/// forever while `/api/ml-runtime/status` reports `preparing`.
struct SessionBuildingGuard;

impl Drop for SessionBuildingGuard {
    fn drop(&mut self) {
        SESSION_BUILDING.store(false, Ordering::SeqCst);
    }
}

/// Upper bound for waiting on another thread's session build. Legitimate
/// builds (model/CUDA download rounds) finish well inside this; a builder
/// that exceeds it is stuck, and waiting callers must observe a
/// "session not initialized" failure instead of spinning forever.
const SESSION_BUILD_WAIT: Duration = Duration::from_secs(15 * 60);

fn env_bool(key: &str, default: bool) -> bool {
    std::env::var(key)
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(default)
}

fn env_f32(key: &str, default: f32) -> f32 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

fn model_variant() -> String {
    crate::model_config::character_model_variant()
}

fn model_file() -> String {
    crate::model_config::character_model_file()
}

fn model_repo_id() -> String {
    crate::model_config::character_model_repo_id()
}

pub fn character_model_path() -> PathBuf {
    crate::model_config::character_model_path()
}

fn threshold() -> f32 {
    env_f32("CHARACTER_RECOGNITION_THRESHOLD", DEFAULT_THRESHOLD)
}

fn min_gap() -> f32 {
    env_f32("CHARACTER_RECOGNITION_MIN_GAP", DEFAULT_MIN_GAP)
}

struct CcipSession {
    session: Session,
    input_name: String,
    provider: String,
    active_device: String,
    fallback_reason: Option<String>,
}

#[derive(Default)]
struct CcipSessionSlot {
    session: Option<Result<CcipSession, String>>,
    last_used: Option<Instant>,
}

impl CcipSessionSlot {
    fn unload_if_idle(&mut self, now: Instant, timeout: Duration) -> bool {
        let idle = self
            .last_used
            .is_some_and(|last_used| now.saturating_duration_since(last_used) >= timeout);
        if !timeout.is_zero() && self.session.is_some() && idle {
            self.session = None;
            self.last_used = None;
            return true;
        }
        false
    }
}

fn session_slot() -> &'static Mutex<CcipSessionSlot> {
    static SLOT: OnceLock<Mutex<CcipSessionSlot>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(CcipSessionSlot::default()))
}

fn model_idle_timeout() -> Duration {
    Duration::from_secs(
        std::env::var("CHARACTER_MODEL_IDLE_TIMEOUT_SECONDS")
            .ok()
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(DEFAULT_MODEL_IDLE_TIMEOUT_SECONDS),
    )
}

fn start_session_idle_unloader() {
    static STARTED: OnceLock<()> = OnceLock::new();
    let timeout = model_idle_timeout();
    if timeout.is_zero() {
        return;
    }
    STARTED.get_or_init(|| {
        let check_interval = timeout.min(Duration::from_secs(60));
        if let Err(error) = std::thread::Builder::new()
            .name("gallery-ccip-idle-unloader".into())
            .spawn(move || loop {
                std::thread::sleep(check_interval);
                let mut slot = session_slot().lock().unwrap_or_else(|e| e.into_inner());
                if slot.unload_if_idle(Instant::now(), timeout) {
                    log_info!(
                        "gallery-accel: unloaded character model after {} idle seconds",
                        timeout.as_secs()
                    );
                }
            })
        {
            log_error!("gallery-accel: failed to start character model idle unloader: {error}");
        }
    });
}

fn requested_provider_raw() -> String {
    crate::model_config::requested_provider_raw()
}

fn provider_lower() -> String {
    crate::model_config::requested_provider()
}

fn want_cuda() -> bool {
    crate::model_config::want_cuda()
}

fn want_openvino() -> bool {
    crate::model_config::want_openvino()
}

fn force_cpu_only() -> bool {
    crate::model_config::force_cpu_only()
}

fn openvino_device_type() -> String {
    crate::model_config::openvino_device_type()
}

fn openvino_cache_dir() -> Option<String> {
    crate::model_config::openvino_cache_dir()
}

pub fn allow_cpu_fallback() -> bool {
    crate::model_config::allow_cpu_fallback()
}

/// Resolve libonnxruntime.so for load-dynamic (next to binary, env, or system).
fn ort_dylib_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(p) = std::env::var("ORT_DYLIB_PATH") {
        if !p.trim().is_empty() {
            out.push(PathBuf::from(p));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in [
                "libonnxruntime.so",
                "libonnxruntime.so.1",
                "libonnxruntime.so.1.24.1",
                "libonnxruntime.so.1.24.0",
            ] {
                out.push(dir.join(name));
            }
        }
    }
    out.push(PathBuf::from("libonnxruntime.so"));
    out
}

/// The ORT core this process is locked to, if already initialized.
pub fn ort_core_type() -> Option<&'static str> {
    match ORT_CORE.load(Ordering::SeqCst) {
        CORE_CPU => Some(OrtCoreType::Cpu.label()),
        CORE_OPENVINO => Some(OrtCoreType::OpenVino.label()),
        CORE_CUDA => Some(OrtCoreType::Cuda.label()),
        _ => None,
    }
}

/// One-time ONNX Runtime initialization. All CUDA/OpenVINO/CPU sessions go
/// through this single entry point so the process locks exactly one ORT core.
///
/// - CUDA: only when the prepared CUDA runtime is ready and the user wants
///   CUDA; the verified `libonnxruntime.so.1.24.1` from the cache is used.
/// - OpenVINO/CPU: the bundled/system ORT_DYLIB_PATH candidates are used.
/// - Once committed to a core it cannot be swapped; a later CUDA-ready state
///   is reported as `restart_required` by the runtime status instead.
fn ensure_ort_loaded() -> Result<(OrtCoreType, Option<String>)> {
    if let Some(core) = ort_core_type() {
        return Ok((core_label_to_type(core), None));
    }
    let _guard = ORT_INIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(core) = ort_core_type() {
        return Ok((core_label_to_type(core), None));
    }
    let mut last_err = None;
    let want = provider_lower();
    let wants_cuda = matches!(
        want.as_str(),
        "auto" | "cuda" | "nvidia" | "cudaexecutionprovider"
    );
    // CUDA: only after the runtime preparation round marked the cached CUDA
    // runtime ready. This explicit init_from selection leaves the bundled
    // OpenVINO ORT_DYLIB_PATH untouched until this point.
    if wants_cuda {
        if let Some(path) = crate::runtime_prepare::cuda_ort_path_if_ready() {
            if path.is_file() {
                match ort::init_from(&path) {
                    Ok(builder) => {
                        if builder.commit() {
                            ORT_CORE.store(CORE_CUDA, Ordering::SeqCst);
                            return Ok((OrtCoreType::Cuda, last_err));
                        }
                        last_err = Some(format!("{}: commit returned false", path.display()));
                    }
                    Err(e) => {
                        last_err = Some(format!("{}: {e}", path.display()));
                    }
                }
            }
        }
    }
    // Bundled OpenVINO/system core.
    for cand in ort_dylib_candidates() {
        if !cand.is_file() {
            continue;
        }
        match ort::init_from(&cand) {
            Ok(builder) => {
                if builder.commit() {
                    ORT_CORE.store(CORE_OPENVINO, Ordering::SeqCst);
                    return Ok((OrtCoreType::OpenVino, last_err));
                }
                last_err = Some(format!("{}: commit returned false", cand.display()));
            }
            Err(e) => {
                last_err = Some(format!("{}: {e}", cand.display()));
            }
        }
    }
    // Fall back to the default loader (CPU-capable).
    if !ort::init().commit() {
        return Err(anyhow!(
            "ONNX Runtime initialization failed after all shared-library candidates"
        ));
    }
    ORT_CORE.store(CORE_CPU, Ordering::SeqCst);
    if last_err.is_some() {
        log_error!(
            "gallery-accel: init_from candidates failed ({:?}); using ort::init()",
            last_err
        );
    }
    Ok((OrtCoreType::Cpu, last_err))
}

fn core_label_to_type(label: &str) -> OrtCoreType {
    match label {
        "cuda" => OrtCoreType::Cuda,
        "openvino" => OrtCoreType::OpenVino,
        _ => OrtCoreType::Cpu,
    }
}

/// Probe whether this process can open Intel render nodes for OpenVINO GPU.
pub fn gpu_access_probe() -> Value {
    let mut dri_nodes = Vec::new();
    let dri_dir = Path::new("/dev/dri");
    if dri_dir.is_dir() {
        if let Ok(rd) = std::fs::read_dir(dri_dir) {
            for ent in rd.flatten() {
                let name = ent.file_name().to_string_lossy().into_owned();
                let path = ent.path();
                let open_ok = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .is_ok()
                    || std::fs::File::open(&path).is_ok();
                dri_nodes.push(json!({
                    "name": name,
                    "path": path.display().to_string(),
                    "open_ok": open_ok,
                }));
            }
        }
    }
    let render_open_ok = dri_nodes.iter().any(|n| {
        n.get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.starts_with("renderD") || s.starts_with("card"))
            .unwrap_or(false)
            && n.get("open_ok").and_then(|v| v.as_bool()).unwrap_or(false)
    });
    // /proc/self/status: Groups: list of gids
    let mut groups_line = String::new();
    let mut uid_line = String::new();
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if line.starts_with("Groups:") {
                groups_line = line.to_string();
            }
            if line.starts_with("Uid:") {
                uid_line = line.to_string();
            }
        }
    }
    let gid_names = {
        let mut names = Vec::new();
        if let Ok(txt) = std::fs::read_to_string("/etc/group") {
            let gids: Vec<u32> = groups_line
                .split_whitespace()
                .skip(1)
                .filter_map(|s| s.parse().ok())
                .collect();
            for line in txt.lines() {
                let mut parts = line.split(':');
                let name = parts.next().unwrap_or("");
                let _pw = parts.next();
                let gid: u32 = parts
                    .next()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(u32::MAX);
                if gids.contains(&gid) {
                    names.push(name.to_string());
                }
            }
        }
        names
    };
    let has_render_group = gid_names.iter().any(|n| n == "render");
    let has_video_group = gid_names.iter().any(|n| n == "video");
    let ready = render_open_ok && !dri_nodes.is_empty();
    let message = if dri_nodes.is_empty() {
        "no /dev/dri nodes (no Intel GPU device nodes visible)"
    } else if !render_open_ok {
        "cannot open /dev/dri (missing render/video group or sg render at start)"
    } else if !has_render_group {
        "/dev/dri open ok but process not in render group (may still work if root)"
    } else {
        "render device open ok"
    };
    json!({
        "ready": ready,
        "message": message,
        "dri_nodes": dri_nodes,
        "process_groups": gid_names,
        "has_render_group": has_render_group,
        "has_video_group": has_video_group,
        "uid_status": uid_line,
        "groups_status": groups_line,
        "hint": "sudo usermod -aG render,video gallery; ensure cmd/main starts with `sg render`; restart Gallery",
    })
}

fn build_openvino_session(model_path: &Path) -> Result<CcipSession> {
    let device = openvino_device_type();
    let want_gpu = device.to_ascii_uppercase().contains("GPU");
    let access = gpu_access_probe();
    if want_gpu && access.get("ready").and_then(|v| v.as_bool()) != Some(true) {
        let msg = access
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("gpu access denied");
        return Err(anyhow!(
            "OpenVINO device_type={device} blocked: {msg}. access={}",
            access
        ));
    }
    let ov_ep = ep::OpenVINO::default();
    match ov_ep.is_available() {
        Ok(true) => {}
        Ok(false) => {
            return Err(anyhow!(
                "OpenVINOExecutionProvider not compiled into this libonnxruntime (need onnxruntime-openvino dylibs)"
            ));
        }
        Err(e) => {
            return Err(anyhow!("OpenVINO is_available check failed: {e}"));
        }
    }
    let mut ov = ov_ep.with_device_type(&device);
    if let Some(cache) = openvino_cache_dir() {
        ov = ov.with_cache_dir(cache);
    }
    // Match Python: disable ORT graph opts when using OpenVINO EP.
    // error_on_failure: if OpenVINO EP fails to register, do not silently use CPU.
    let mut builder = Session::builder()
        .map_err(|e| anyhow!("ort session builder: {e}"))?
        .with_optimization_level(GraphOptimizationLevel::Disable)
        .map_err(|e| anyhow!("ort opt level: {e}"))?
        .with_execution_providers([ov.build().error_on_failure()])
        .map_err(|e| anyhow!("register OpenVINO EP: {e}"))?;
    let session = builder
        .commit_from_file(model_path)
        .map_err(|e| anyhow!(
            "load onnx with OpenVINO ({device}): {e}. On fnOS: `sudo usermod -aG render,video gallery` and restart under `sg render`."
        ))?;
    let input_name = session
        .inputs()
        .first()
        .map(|i| i.name().to_string())
        .unwrap_or_else(|| "input".into());
    let active = if want_gpu {
        format!("gpu:0:openvino:{device}")
    } else {
        format!("openvino:{device}")
    };
    Ok(CcipSession {
        session,
        input_name,
        provider: "OpenVINOExecutionProvider".into(),
        active_device: active,
        fallback_reason: None,
    })
}

fn build_cpu_session(model_path: &Path) -> Result<CcipSession> {
    let mut builder = Session::builder()
        .map_err(|e| anyhow!("ort session builder: {e}"))?
        .with_optimization_level(GraphOptimizationLevel::Level1)
        .map_err(|e| anyhow!("ort opt level: {e}"))?
        .with_execution_providers([ep::CPU::default().build()])
        .map_err(|e| anyhow!("register CPU EP: {e}"))?;
    let session = builder
        .commit_from_file(model_path)
        .map_err(|e| anyhow!("load onnx with CPU: {e}"))?;
    let input_name = session
        .inputs()
        .first()
        .map(|i| i.name().to_string())
        .unwrap_or_else(|| "input".into());
    Ok(CcipSession {
        session,
        input_name,
        provider: "CPUExecutionProvider".into(),
        active_device: "cpu".into(),
        fallback_reason: None,
    })
}

fn build_cuda_session(model_path: &Path) -> Result<CcipSession> {
    let cuda_ep = ep::CUDA::default().with_device_id(0);
    if !cuda_ep.is_available()? {
        return Err(anyhow!(
            "CUDA EP not available (CUDA libs missing or no GPU)"
        ));
    }
    let mut builder = Session::builder()
        .map_err(|e| anyhow!("ort session builder: {e}"))?
        .with_optimization_level(GraphOptimizationLevel::Level1)
        .map_err(|e| anyhow!("ort opt level: {e}"))?
        .with_execution_providers([cuda_ep.build().error_on_failure()])
        .map_err(|e| anyhow!("register CUDA EP: {e}"))?;
    let session = builder
        .commit_from_file(model_path)
        .map_err(|e| anyhow!("load onnx with CUDA: {e}"))?;
    let input_name = session
        .inputs()
        .first()
        .map(|i| i.name().to_string())
        .unwrap_or_else(|| "input".into());
    Ok(CcipSession {
        session,
        input_name,
        provider: "CUDAExecutionProvider".into(),
        active_device: "cuda:0".into(),
        fallback_reason: None,
    })
}

fn append_fallback_reason(slot: &mut Option<String>, reason: String) {
    match slot {
        Some(existing) => {
            existing.push_str("; ");
            existing.push_str(&reason);
        }
        None => *slot = Some(reason),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProviderStep {
    TryCuda,
    TryOpenVino,
    CpuOnly,
}

/// Decide which execution provider to initialize given the requested mode,
/// locked ORT core, detected GPUs, and CPU fallback policy.
///
/// Enforces `CHARACTER_ALLOW_CPU_FALLBACK=0` when CUDA is explicitly requested
/// (or preferred in `auto` on an NVIDIA-only host) and the CUDA ORT core is
/// unavailable, and records `fallback_reason` whenever CPU fallback is allowed.
fn resolve_provider_plan(
    provider: &str,
    core: OrtCoreType,
    has_nvidia_gpu: bool,
    has_intel_gpu: bool,
    allow_cpu_fallback: bool,
    fallback_reason: &mut Option<String>,
) -> Result<ProviderStep> {
    if provider == "cpu" {
        return Ok(ProviderStep::CpuOnly);
    }
    if matches!(provider, "auto" | "cuda") {
        if core == OrtCoreType::Cuda {
            return Ok(ProviderStep::TryCuda);
        }
        if provider == "cuda" {
            let reason = format!(
                "CUDAExecutionProvider unavailable: CUDA ORT runtime is not ready (ort_core={})",
                core.label()
            );
            if !allow_cpu_fallback {
                return Err(anyhow!("{reason}"));
            }
            append_fallback_reason(fallback_reason, reason);
            return Ok(ProviderStep::CpuOnly);
        }
        // provider == "auto" and core != Cuda
        if has_nvidia_gpu {
            let reason = format!(
                "CUDAExecutionProvider unavailable: CUDA ORT runtime is not ready (ort_core={})",
                core.label()
            );
            if has_intel_gpu {
                append_fallback_reason(fallback_reason, reason);
                return Ok(ProviderStep::TryOpenVino);
            }
            if !allow_cpu_fallback {
                return Err(anyhow!("{reason}"));
            }
            append_fallback_reason(fallback_reason, reason);
            return Ok(ProviderStep::CpuOnly);
        }
        if has_intel_gpu {
            return Ok(ProviderStep::TryOpenVino);
        }
        return Ok(ProviderStep::CpuOnly);
    }
    if provider == "openvino" {
        if core != OrtCoreType::Cuda {
            return Ok(ProviderStep::TryOpenVino);
        }
        let reason = format!(
            "OpenVINOExecutionProvider unavailable: process is locked to ORT core {}",
            core.label()
        );
        if !allow_cpu_fallback {
            return Err(anyhow!("{reason}"));
        }
        append_fallback_reason(fallback_reason, reason);
        return Ok(ProviderStep::CpuOnly);
    }
    Ok(ProviderStep::CpuOnly)
}

fn load_session() -> Result<&'static Mutex<CcipSessionSlot>> {
    let slot = session_slot();
    // Fast path: a session (or cached failure) is already recorded.
    {
        let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        if guard.session.is_some() {
            if matches!(guard.session, Some(Ok(_))) {
                guard.last_used = Some(Instant::now());
            }
            drop(guard);
            start_session_idle_unloader();
            return Ok(slot);
        }
    }
    // Slow path: build OUTSIDE the slot lock. Model/CUDA waits can run for
    // minutes; holding the lock here would stall /api/ml-runtime/status,
    // recognition reads, and the idle unloader for the whole wait.
    if SESSION_BUILDING.swap(true, Ordering::SeqCst) {
        // Another thread is already building; fall through once it finishes
        // and its result is visible in the slot. Wait with a deadline: a
        // stuck builder must never keep callers spinning for the process
        // lifetime.
        let deadline = Instant::now() + SESSION_BUILD_WAIT;
        while SESSION_BUILDING.load(Ordering::SeqCst) {
            if Instant::now() >= deadline {
                log_error!(
                    "gallery-accel: character session build exceeded {SESSION_BUILD_WAIT:?}; giving up waiting"
                );
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        start_session_idle_unloader();
        return Ok(slot);
    }
    let _building_guard = SessionBuildingGuard;
    let loaded =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<CcipSession> {
            // Give the background preparation round a chance to conclude
            // before deciding the provider (never blocks a running service).
            let path = character_model_path();
            if !path.is_file() {
                crate::runtime_prepare::wait_for_character_model();
            }
            if want_cuda() {
                crate::runtime_prepare::wait_for_cuda_runtime();
            }
            if !path.is_file() {
                return Err(anyhow!("model file missing: {}", path.display()));
            }
            // Always initialize ORT through `ensure_ort_loaded()` (including
            // explicit `cpu` mode) so `ORT_CORE` is populated and co-located
            // `libonnxruntime.so*` discovery runs consistently.
            let (core, mut fallback_reason) = ensure_ort_loaded()?;
            if force_cpu_only() {
                let mut session = build_cpu_session(&path)?;
                session.fallback_reason = fallback_reason;
                return Ok(session);
            }
            let nvidia_gpu = if want_cuda() && core != OrtCoreType::Cuda {
                crate::runtime_prepare::has_nvidia_gpu()
            } else {
                false
            };
            let intel_gpu = if want_openvino() && core != OrtCoreType::Cuda {
                crate::runtime_prepare::has_intel_gpu()
            } else {
                false
            };
            let plan = resolve_provider_plan(
                &provider_lower(),
                core,
                nvidia_gpu,
                intel_gpu,
                allow_cpu_fallback(),
                &mut fallback_reason,
            )?;
            match plan {
                ProviderStep::TryCuda => match build_cuda_session(&path) {
                    Ok(mut sess) => {
                        sess.fallback_reason = fallback_reason;
                        return Ok(sess);
                    }
                    Err(e) if allow_cpu_fallback() => {
                        append_fallback_reason(
                            &mut fallback_reason,
                            format!("CUDAExecutionProvider failed: {e}"),
                        );
                        log_error!("gallery-accel: CUDA EP failed ({e}); falling back to CPU EP");
                    }
                    Err(e) => return Err(e),
                },
                ProviderStep::TryOpenVino => match build_openvino_session(&path) {
                    Ok(mut sess) => {
                        sess.fallback_reason = fallback_reason;
                        return Ok(sess);
                    }
                    Err(e) if allow_cpu_fallback() => {
                        append_fallback_reason(
                            &mut fallback_reason,
                            format!("OpenVINOExecutionProvider failed: {e}"),
                        );
                        log_error!(
                            "gallery-accel: OpenVINO GPU failed ({e}); falling back to CPU EP"
                        );
                    }
                    Err(e) => return Err(e),
                },
                ProviderStep::CpuOnly => {
                    if let Some(ref reason) = fallback_reason {
                        log_error!("gallery-accel: {reason}; falling back to CPU EP");
                    }
                }
            }
            let mut session = build_cpu_session(&path)?;
            session.fallback_reason = fallback_reason;
            Ok(session)
        }))
        .map(|built| built.map_err(|e| e.to_string()))
        .unwrap_or_else(|panic| {
            // A panicking builder becomes an observable failed-session state
            // instead of a permanently stuck `preparing` flag (the Drop guard
            // already released the flag).
            let message = if let Some(s) = panic.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = panic.downcast_ref::<String>() {
                s.clone()
            } else {
                "unknown panic".to_string()
            };
            Err(format!("character session build panicked: {message}"))
        });
    if let Ok(ref sess) = loaded {
        let _ = ACTIVE_PROVIDER.set(sess.provider.clone());
        let _ = ACTIVE_DEVICE.set(sess.active_device.clone());
    }
    {
        let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        if guard.session.is_none() {
            guard.session = Some(loaded);
            guard.last_used = Some(Instant::now());
        }
    }
    start_session_idle_unloader();
    Ok(slot)
}

/// Drop any cached failed-session result so a successful preparation round
/// (or a user retry) can build a fresh session immediately instead of waiting
/// for the idle unload timeout. Successful sessions are kept untouched.
pub fn clear_failed_session_cache() {
    let mut guard = session_slot().lock().unwrap_or_else(|e| e.into_inner());
    if matches!(guard.session, Some(Err(_))) {
        guard.session = None;
        guard.last_used = None;
        log_info!("gallery-accel: cleared cached failed character session");
    }
}

pub fn active_provider() -> &'static str {
    ACTIVE_PROVIDER
        .get()
        .map(|s| s.as_str())
        .unwrap_or("unknown")
}

pub fn active_device() -> &'static str {
    ACTIVE_DEVICE.get().map(|s| s.as_str()).unwrap_or("unknown")
}

fn with_session<F, T>(f: F) -> Result<T>
where
    F: FnOnce(&mut CcipSession) -> Result<T>,
{
    let slot = load_session()?;
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    match guard.session.as_mut() {
        Some(Ok(sess)) => {
            let res = f(sess);
            guard.last_used = Some(Instant::now());
            res
        }
        Some(Err(msg)) => Err(anyhow!("{msg}")),
        None => Err(anyhow!("session not initialized")),
    }
}

pub fn session_status() -> Value {
    if !env_bool("CHARACTER_RECOGNITION_ENABLED", true) {
        return json!({
            "session_loaded": false,
            "reason": "disabled",
            "actual_provider": "not_initialized",
        });
    }
    let path = character_model_path();
    if !path.is_file() {
        return json!({
            "session_loaded": false,
            "reason": "ccip_model_not_found",
            "actual_provider": "not_initialized",
            "model_path": path.display().to_string(),
            "requested_provider": requested_provider_raw(),
            "allow_cpu_fallback": allow_cpu_fallback(),
            "openvino_device": openvino_device_type(),
        });
    }
    let timeout = model_idle_timeout();
    let guard = session_slot().lock().unwrap_or_else(|e| e.into_inner());
    let idle_seconds = guard
        .last_used
        .map(|last_used| last_used.elapsed().as_secs());
    match guard.session.as_ref() {
        Some(Ok(session)) => json!({
            "session_loaded": true,
            "reason": "ready",
            "model_path": path.display().to_string(),
            "backend": "onnxruntime",
            "provider": session.provider,
            "actual_provider": session.provider,
            "active_device": session.active_device,
            "fallback_reason": session.fallback_reason,
            "requested_provider": requested_provider_raw(),
            "allow_cpu_fallback": allow_cpu_fallback(),
            "openvino_device": openvino_device_type(),
            "idle_seconds": idle_seconds,
            "idle_timeout_seconds": timeout.as_secs(),
        }),
        Some(Err(error)) => json!({
            "session_loaded": false,
            "reason": "session_load_failed",
            "actual_provider": "none",
            "error": error,
            "model_path": path.display().to_string(),
            "backend": "onnxruntime",
            "requested_provider": requested_provider_raw(),
            "allow_cpu_fallback": allow_cpu_fallback(),
            "openvino_device": openvino_device_type(),
            "idle_seconds": idle_seconds,
            "idle_timeout_seconds": timeout.as_secs(),
        }),
        None => {
            let preparing = SESSION_BUILDING.load(Ordering::SeqCst);
            json!({
                "session_loaded": false,
                "reason": if preparing { "preparing" } else { "idle_unloaded" },
                "actual_provider": "not_initialized",
                "model_path": path.display().to_string(),
                "backend": "onnxruntime",
                "requested_provider": requested_provider_raw(),
                "allow_cpu_fallback": allow_cpu_fallback(),
                "openvino_device": openvino_device_type(),
                "idle_timeout_seconds": timeout.as_secs(),
            })
        }
    }
}

fn l2_normalize(mut v: Vec<f32>) -> Result<Vec<f32>> {
    let mut norm = 0.0f32;
    for x in &v {
        norm += x * x;
    }
    norm = norm.sqrt();
    if !norm.is_finite() || norm <= 1e-12 {
        return Err(anyhow!("embedding has invalid or zero norm"));
    }
    for x in &mut v {
        *x /= norm;
    }
    Ok(v)
}

const RECOGNITION_DEFAULT_MAX_SOURCE_PIXELS: u64 = 89_478_485;

fn recognition_max_source_pixels() -> u64 {
    std::env::var("IMAGE_PREVIEW_MAX_SOURCE_PIXELS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(RECOGNITION_DEFAULT_MAX_SOURCE_PIXELS)
}

fn decode_rgb_with_limits(path: &Path, max_pixels: u64) -> Result<image::RgbImage> {
    use image::ImageDecoder;
    let mut reader = image::ImageReader::open(path)
        .with_context(|| format!("open image {}", path.display()))?
        .with_guessed_format()
        .with_context(|| format!("identify image format {}", path.display()))?;
    let mut limits = image::Limits::default();
    if max_pixels > 0 {
        limits.max_alloc = Some(max_pixels.saturating_mul(4));
    }
    reader.limits(limits);
    let decoder = reader
        .into_decoder()
        .with_context(|| format!("read image dimensions {}", path.display()))?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        return Err(anyhow!("invalid image dimensions"));
    }
    if max_pixels > 0 && (width as u64).saturating_mul(height as u64) > max_pixels {
        return Err(anyhow!(
            "image dimensions {width}x{height} exceed recognition pixel limit ({max_pixels})"
        ));
    }
    let img = image::DynamicImage::from_decoder(decoder)
        .with_context(|| format!("decode image {}", path.display()))?;
    Ok(img.to_rgb8())
}

/// Prefer disk preview thumb when present; return (rgb path source label).
fn open_rgb_for_recognition(path: &Path) -> Result<(image::RgbImage, &'static str)> {
    let max_pixels = recognition_max_source_pixels();
    if let Some(cache) = crate::image_preview::existing_preview_cache_file(path) {
        if let Ok(rgb) = decode_rgb_with_limits(&cache, max_pixels) {
            return Ok((rgb, "preview_cache"));
        }
    }
    let img = decode_rgb_with_limits(path, max_pixels)
        .with_context(|| format!("decode original image {}", path.display()))?;
    Ok((img, "original"))
}

/// NCHW float32 /255 plane, shape (1, 3, 384, 384).
// Uses bilinear interpolation (standard for deep learning vision models and 4x
// faster than CatmullRom cubic) and contiguous plane-slice unpacking for auto-vectorization.
fn preprocess_rgb(img: &image::RgbImage) -> Vec<f32> {
    let resized_owned;
    let resized = if img.dimensions() == (IMAGE_SIZE, IMAGE_SIZE) {
        img
    } else {
        resized_owned = image::imageops::resize(img, IMAGE_SIZE, IMAGE_SIZE, FilterType::Triangle);
        &resized_owned
    };
    let h = IMAGE_SIZE as usize;
    let w = IMAGE_SIZE as usize;
    let plane = h * w;
    let mut data = vec![0.0f32; 3 * plane];
    let (r_plane, rest) = data.split_at_mut(plane);
    let (g_plane, b_plane) = rest.split_at_mut(plane);
    let raw = resized.as_raw();
    for (i, rgb) in raw.as_chunks::<3>().0.iter().enumerate() {
        r_plane[i] = rgb[0] as f32 / 255.0;
        g_plane[i] = rgb[1] as f32 / 255.0;
        b_plane[i] = rgb[2] as f32 / 255.0;
    }
    data
}

fn run_embedding(data: Vec<f32>) -> Result<Vec<f32>> {
    with_session(|sess| {
        let tensor = Tensor::from_array((
            [1usize, 3, IMAGE_SIZE as usize, IMAGE_SIZE as usize],
            data.into_boxed_slice(),
        ))
        .map_err(|e| anyhow!("tensor from array: {e}"))?;
        let outputs = sess
            .session
            .run(inputs![sess.input_name.as_str() => tensor])
            .map_err(|e| anyhow!("ccip session.run: {e}"))?;
        let Some((_, first_output)) = outputs.iter().next() else {
            return Err(anyhow!("ccip session.run returned no outputs"));
        };
        let extracted = first_output
            .try_extract_array::<f32>()
            .map_err(|e| anyhow!("extract embedding: {e}"))?;
        let flat: Vec<f32> = extracted.iter().copied().collect();
        if flat.len() < EMBEDDING_DIM {
            return Err(anyhow!(
                "unexpected embedding size {} (want {EMBEDDING_DIM})",
                flat.len()
            ));
        }
        let vec = if flat.len() == EMBEDDING_DIM {
            flat
        } else {
            flat[flat.len() - EMBEDDING_DIM..].to_vec()
        };
        l2_normalize(vec)
    })
}

/// Bounded in-memory item/path embedding cache (~3 MiB cap at 1024 × 768 f32)
/// so `discover` → `commit` rounds, repeated UI recognitions, and import retries
/// reuse extracted feature vectors without re-decoding or re-running ONNX.
const EMBEDDING_CACHE_MAX_ENTRIES: usize = 1024;

#[derive(Clone)]
struct CachedMediaEmbedding {
    key: String,
    vector: Vec<f32>,
    source: &'static str,
}

fn media_embedding_cache_slot() -> &'static Mutex<VecDeque<CachedMediaEmbedding>> {
    static CACHE: OnceLock<Mutex<VecDeque<CachedMediaEmbedding>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::with_capacity(EMBEDDING_CACHE_MAX_ENTRIES)))
}

fn media_embedding_cache_key(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let (repo, variant, file) = embedding_model_meta();
    Some(format!(
        "{}|{}|{}|{}|{}|{}",
        path.to_string_lossy(),
        meta.len(),
        modified,
        repo,
        variant,
        file
    ))
}

fn lookup_cached_media_embedding(key: &str) -> Option<(Vec<f32>, &'static str)> {
    let mut guard = media_embedding_cache_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let pos = guard.iter().position(|entry| entry.key == key)?;
    let entry = guard.remove(pos)?;
    let out = (entry.vector.clone(), entry.source);
    guard.push_back(entry);
    Some(out)
}

fn store_cached_media_embedding(key: String, vector: &[f32], source: &'static str) {
    let mut guard = media_embedding_cache_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = guard.iter().position(|entry| entry.key == key) {
        guard.remove(pos);
    } else if guard.len() >= EMBEDDING_CACHE_MAX_ENTRIES {
        guard.pop_front();
    }
    guard.push_back(CachedMediaEmbedding {
        key,
        vector: vector.to_vec(),
        source,
    });
}

/// Sample pixel luminance variance on a stride to detect solid black/white
/// video fade-in frames at `0.1s`.
fn rgb_luminance_variance(img: &image::RgbImage) -> f32 {
    let raw = img.as_raw();
    let pixels = raw.len() / 3;
    if pixels <= 1 {
        return 0.0;
    }
    let step = (pixels / 1024).max(1);
    let mut count = 0usize;
    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;
    let mut idx = 0usize;
    while idx < pixels {
        let base = idx * 3;
        let y = 0.299 * (raw[base] as f64)
            + 0.587 * (raw[base + 1] as f64)
            + 0.114 * (raw[base + 2] as f64);
        sum += y;
        sum_sq += y * y;
        count += 1;
        idx += step;
    }
    if count <= 1 {
        return 0.0;
    }
    let mean = sum / (count as f64);
    ((sum_sq / (count as f64)) - mean * mean).max(0.0) as f32
}

/// Extract a representative video frame (reusing the shared disk frame cache),
/// probing `1.0s` when `0.1s` lands on a near-uniform black/white fade-in frame.
fn open_video_rgb_for_recognition(
    path: &Path,
    item_id: i64,
) -> Result<(image::RgbImage, &'static str)> {
    let (jpeg, _) = crate::media_serve::cached_or_extract_video_frame_jpeg_blocking(path, 0.1)
        .map_err(|e| anyhow!(e.to_string()))?;
    let img = image::load_from_memory(&jpeg)
        .with_context(|| format!("decode video frame for item {item_id}"))?
        .to_rgb8();
    let var_early = rgb_luminance_variance(&img);
    if var_early < 16.0 {
        if let Ok((later_jpeg, _)) =
            crate::media_serve::cached_or_extract_video_frame_jpeg_blocking(path, 1.0)
        {
            if let Ok(later_img) = image::load_from_memory(&later_jpeg).map(|d| d.to_rgb8()) {
                if rgb_luminance_variance(&later_img) > var_early {
                    return Ok((later_img, "video_frame"));
                }
            }
        }
    }
    Ok((img, "video_frame"))
}

/// Embed a local image file path via CCIP.
pub fn embed_image_path(path: &Path) -> Result<Vec<f32>> {
    let (emb, _src) = embed_image_path_with_source(path)?;
    Ok(emb)
}

/// Embed + report whether preview cache was used.
pub fn embed_image_path_with_source(path: &Path) -> Result<(Vec<f32>, &'static str)> {
    let cache_key = media_embedding_cache_key(path);
    if let Some(ref key) = cache_key {
        if let Some(hit) = lookup_cached_media_embedding(key) {
            return Ok(hit);
        }
    }
    let (rgb, src) = open_rgb_for_recognition(path)?;
    let emb = run_embedding(preprocess_rgb(&rgb))?;
    if let Some(key) = cache_key {
        store_cached_media_embedding(key, &emb, src);
    }
    Ok((emb, src))
}

fn embed_video_path_with_source(path: &Path, item_id: i64) -> Result<(Vec<f32>, &'static str)> {
    let cache_key = media_embedding_cache_key(path);
    if let Some(ref key) = cache_key {
        if let Some(hit) = lookup_cached_media_embedding(key) {
            return Ok(hit);
        }
    }
    let (img, src) = open_video_rgb_for_recognition(path, item_id)?;
    let emb = run_embedding(preprocess_rgb(&img))?;
    if let Some(key) = cache_key {
        store_cached_media_embedding(key, &emb, src);
    }
    Ok((emb, src))
}

/// Embed a gallery item (image via preview path, video via ffmpeg frame),
/// consulting `ccip_item_embeddings` by `(content_hash, model_key)` when hashed.
pub(crate) fn embed_item_with_roots(
    conn: &Connection,
    roots: &MediaRoots,
    item_id: i64,
) -> Result<(Vec<f32>, String, String, &'static str)> {
    let row = conn
        .query_row(
            "SELECT file_path, file_name, media_type, COALESCE(is_archive,0),
                    CASE WHEN hash_status='done' THEN COALESCE(content_hash,'') ELSE '' END
             FROM items WHERE id=?",
            params![item_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2).unwrap_or_default(),
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4).unwrap_or_default(),
                ))
            },
        )
        .optional()?
        .ok_or_else(|| anyhow!("item not found"))?;
    let (file_path, file_name, media_type, is_archive, content_hash) = row;
    let media = if media_type.is_empty() {
        if is_archive != 0 {
            "archive".into()
        } else {
            "image".into()
        }
    } else {
        media_type
    };
    if is_archive != 0 || (media != "image" && media != "video") {
        return Err(anyhow!(
            "Item media type is not supported for character recognition"
        ));
    }
    if !content_hash.is_empty() {
        if let Some(cached) = lookup_db_item_embedding(conn, &content_hash) {
            return Ok((cached, file_path, file_name, "sqlite_cache"));
        }
    }
    let path = authorized_media_path(roots, &file_path)
        .map_err(|_| anyhow!("item media path is not allowed"))?;
    let (emb, src) = if media == "image" {
        embed_image_path_with_source(&path)?
    } else {
        embed_video_path_with_source(&path, item_id)?
    };
    if !content_hash.is_empty() {
        store_cached_item_embeddings_batch(conn, &[(&content_hash, &emb)]);
    }
    Ok((emb, file_path, file_name, src))
}

pub(crate) fn embedding_model_cache_key() -> String {
    let (repo, variant, file) = embedding_model_meta();
    format!("{repo}|{variant}|{file}")
}

pub(crate) fn lookup_db_item_embedding(conn: &Connection, content_hash: &str) -> Option<Vec<f32>> {
    if content_hash.is_empty() {
        return None;
    }
    let model_key = embedding_model_cache_key();
    let blob: Vec<u8> = conn
        .query_row(
            "SELECT embedding FROM ccip_item_embeddings WHERE content_hash = ?1 AND model_key = ?2",
            params![content_hash, model_key],
            |r| r.get(0),
        )
        .optional()
        .ok()??;
    parse_embedding_blob(&blob, EMBEDDING_DIM as i64)
}

pub(crate) fn load_cached_item_embeddings_batch(
    conn: &Connection,
    hashes: &[&str],
) -> HashMap<String, Vec<f32>> {
    let mut out = HashMap::new();
    let unique: Vec<&str> = {
        let mut seen = std::collections::HashSet::new();
        hashes
            .iter()
            .copied()
            .filter(|h| !h.is_empty() && seen.insert(*h))
            .collect()
    };
    if unique.is_empty() {
        return out;
    }
    let model_key = embedding_model_cache_key();
    for chunk in unique.chunks(200) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT content_hash, embedding FROM ccip_item_embeddings
             WHERE model_key = ? AND content_hash IN ({placeholders})"
        );
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return out;
        };
        let mut bind: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
        bind.push(&model_key);
        for h in chunk {
            bind.push(h);
        }
        let Ok(rows) = stmt.query_map(bind.as_slice(), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        }) else {
            return out;
        };
        for row in rows.flatten() {
            if let Some(vec) = parse_embedding_blob(&row.1, EMBEDDING_DIM as i64) {
                out.insert(row.0, vec);
            }
        }
    }
    out
}

pub(crate) fn store_cached_item_embeddings_batch(conn: &Connection, pairs: &[(&str, &[f32])]) {
    if pairs.is_empty() || conn.is_readonly(rusqlite::MAIN_DB).unwrap_or(true) {
        return;
    }
    let model_key = embedding_model_cache_key();
    let Ok(tx) = conn.unchecked_transaction() else {
        return;
    };
    {
        let Ok(mut stmt) = tx.prepare(
            "INSERT INTO ccip_item_embeddings (content_hash, model_key, embedding, updated_at)
             VALUES (?1, ?2, ?3, strftime('%s','now'))
             ON CONFLICT(content_hash, model_key) DO UPDATE SET
               embedding = excluded.embedding,
               updated_at = excluded.updated_at",
        ) else {
            return;
        };
        for &(hash, vec) in pairs {
            if hash.is_empty() {
                continue;
            }
            if let Ok(blob) = pack_embedding_blob(vec) {
                let _ = stmt.execute(params![hash, model_key, blob]);
            }
        }
    }
    let _ = tx.commit();
}

/// Embed a candidate item whose path and media_type are already known, avoiding
/// an extra SQLite roundtrip query per candidate.
pub(crate) fn embed_candidate_with_roots(
    roots: &MediaRoots,
    item_id: i64,
    file_path: &str,
    media_type: &str,
) -> Result<Vec<f32>> {
    let path = authorized_media_path(roots, file_path)
        .map_err(|_| anyhow!("item media path is not allowed"))?;
    if media_type != "video" {
        let (emb, _src) = embed_image_path_with_source(&path)?;
        return Ok(emb);
    }
    let (emb, _src) = embed_video_path_with_source(&path, item_id)?;
    Ok(emb)
}

/// Validate a 768-d non-zero embedding and pack little-endian blob.
pub(crate) fn pack_embedding_blob(vec: &[f32]) -> Result<Vec<u8>> {
    if vec.len() != EMBEDDING_DIM {
        return Err(anyhow!("embedding dim {} != {EMBEDDING_DIM}", vec.len()));
    }
    let mut sum_sq = 0.0f32;
    let mut out = Vec::with_capacity(EMBEDDING_DIM * 4);
    for &v in vec {
        if !v.is_finite() {
            return Err(anyhow!("embedding contains non-finite value"));
        }
        sum_sq += v * v;
        out.extend_from_slice(&v.to_le_bytes());
    }
    if sum_sq < 1e-12 {
        return Err(anyhow!("embedding is zero vector"));
    }
    Ok(out)
}

pub(crate) fn embedding_model_meta() -> (String, String, String) {
    (model_repo_id(), model_variant(), model_file())
}

pub(crate) const CCIP_EMBEDDING_DIM: usize = EMBEDDING_DIM;

fn parse_embedding_blob(blob: &[u8], dim: i64) -> Option<Vec<f32>> {
    if dim as usize != EMBEDDING_DIM {
        return None;
    }
    let need = EMBEDDING_DIM * 4;
    if blob.len() < need {
        return None;
    }
    let mut out = Vec::with_capacity(EMBEDDING_DIM);
    let mut sum_sq = 0.0f32;
    for i in 0..EMBEDDING_DIM {
        let start = i * 4;
        let bytes: [u8; 4] = blob[start..start + 4].try_into().ok()?;
        let v = f32::from_le_bytes(bytes);
        if !v.is_finite() {
            return None;
        }
        sum_sq += v * v;
        out.push(v);
    }
    if sum_sq < 1e-12 {
        return None;
    }
    // re-normalize for safety
    l2_normalize(out).ok()
}

#[derive(Clone)]
pub(crate) struct RefMeta {
    character_id: i64,
    character_name: String,
    reference_id: i64,
    item_id: Option<i64>,
    vector: Vec<f32>,
}

/// Parsed-reference cache: recognition used to re-read and re-parse every
/// embedded blob on each request. Keyed by a table fingerprint so imports,
/// cleanups, and restores self-invalidate without explicit hooks.
type ReferenceIndexCache = Mutex<Option<(String, Arc<[RefMeta]>)>>;

static REFERENCE_INDEX_CACHE: OnceLock<ReferenceIndexCache> = OnceLock::new();

fn reference_index_cache_slot() -> &'static ReferenceIndexCache {
    REFERENCE_INDEX_CACHE.get_or_init(|| Mutex::new(None))
}

/// Fingerprint covering reference inserts (`MAX(id)`), deletes (`COUNT`),
/// `item_id` remaps, `verified` promotion/demotion, character renames
/// (`characters.name`), and active model selection (`repo|variant|file|legacy`).
fn reference_table_signature(conn: &Connection) -> Result<String> {
    let ref_sig = {
        let mut stmt = conn.prepare_cached(
            "SELECT COUNT(*), COALESCE(MAX(id), 0),
                    COALESCE(MAX(COALESCE(item_id, 0)), 0),
                    COALESCE(SUM(COALESCE(item_id, 0)), 0),
                    COALESCE(SUM(CASE WHEN COALESCE(verified, 1) = 1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN COALESCE(verified, 1) = 1 THEN id ELSE 0 END), 0)
             FROM character_references",
        )?;
        stmt.query_row([], |row| {
            Ok(format!(
                "{}:{}:{}:{}:{}:{}",
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?
    };

    let mut char_hasher = blake3::Hasher::new();
    {
        let mut stmt = conn.prepare_cached("SELECT id, name FROM characters ORDER BY id")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let name: String = row.get(1)?;
            char_hasher.update(&id.to_le_bytes());
            char_hasher.update(&(name.len() as u64).to_le_bytes());
            char_hasher.update(name.as_bytes());
        }
    }
    let chars_digest = char_hasher.finalize().to_hex();
    let (repo, variant, file) = embedding_model_meta();
    let legacy = env_bool("CHARACTER_EMBEDDING_LEGACY_FALLBACK", false);
    Ok(format!(
        "{ref_sig}|{chars_digest}|{repo}|{variant}|{file}|{}",
        u8::from(legacy)
    ))
}

fn cached_reference_index(conn: &Connection, signature: &str) -> Option<Arc<[RefMeta]>> {
    // Only file-backed databases are cached: tests share the process-wide
    // slot across distinct in-memory databases.
    let path = conn.path()?;
    let key = format!("{}|{}", path.replace('\\', "/"), signature);
    let guard = reference_index_cache_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .filter(|(cached_key, _)| *cached_key == key)
        .map(|(_, vectors)| Arc::clone(vectors))
}

fn store_reference_index(conn: &Connection, signature: &str, vectors: &Arc<[RefMeta]>) {
    let Some(path) = conn.path() else {
        return;
    };
    let key = format!("{}|{}", path.replace('\\', "/"), signature);
    let mut guard = reference_index_cache_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard = Some((key, Arc::clone(vectors)));
}

pub(crate) fn load_index_vectors(conn: &Connection) -> Result<Arc<[RefMeta]>> {
    let signature = reference_table_signature(conn)?;
    if let Some(cached) = cached_reference_index(conn, &signature) {
        return Ok(cached);
    }
    let repo = model_repo_id();
    let variant = model_variant();
    let file = model_file();
    // Only verified rows join the retrieval library; the autonomous
    // organization pipeline enrolls unconfirmed candidates as verified=0
    // (RFC-2026-AUTONOMOUS-ORGANIZE chapter 7), which must never answer
    // recognition queries. Legacy databases gain the column with DEFAULT 1
    // through ensure_character_reference_columns.
    let mut stmt = conn.prepare(
        "SELECT cr.id, cr.character_id, c.name, cr.item_id, cr.embedding, cr.embedding_dim,
                cr.embedding_model_repo_id, cr.embedding_model_variant, cr.embedding_model_file
         FROM character_references cr
         JOIN characters c ON c.id = cr.character_id
         WHERE cr.embedding IS NOT NULL
           AND cr.embedding_dim = ?
           AND COALESCE(cr.verified, 1) = 1
           AND (
             (cr.embedding_model_variant = ? AND cr.embedding_model_file = ?)
             OR (cr.embedding_model_variant = ? AND (cr.embedding_model_file = '' OR cr.embedding_model_file IS NULL))
             OR (cr.embedding_model_repo_id = ? AND cr.embedding_model_variant = ?)
           )",
    )?;
    // Accept historical rows with matching variant (+ optional repo_id).
    let rows = stmt.query_map(
        params![EMBEDDING_DIM as i64, variant, file, variant, repo, variant],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Vec<u8>>(4)?,
                r.get::<_, i64>(5)?,
            ))
        },
    )?;
    let mut out = Vec::new();
    for row in rows {
        let (ref_id, char_id, name, item_id, blob, dim) = row?;
        if let Some(vector) = parse_embedding_blob(&blob, dim) {
            out.push(RefMeta {
                character_id: char_id,
                character_name: name,
                reference_id: ref_id,
                item_id,
                vector,
            });
        }
    }
    // Fallback: when the signature filter is empty, loading arbitrary 768-dim
    // rows would mix incompatible model spaces — a cross-model cosine can pass
    // the threshold and persist as accepted. Return an empty index instead
    // (matching character_cleanup's strict signature matching); an explicit
    // env switch restores the legacy permissive load.
    if out.is_empty() {
        if !env_bool("CHARACTER_EMBEDDING_LEGACY_FALLBACK", false) {
            return Ok(Arc::from(out));
        }
        let mut stmt = conn.prepare(
            "SELECT cr.id, cr.character_id, c.name, cr.item_id, cr.embedding, cr.embedding_dim
             FROM character_references cr
             JOIN characters c ON c.id = cr.character_id
             WHERE cr.embedding IS NOT NULL AND cr.embedding_dim = ? AND COALESCE(cr.verified, 1) = 1",
        )?;
        let rows = stmt.query_map(params![EMBEDDING_DIM as i64], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Vec<u8>>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })?;
        for row in rows {
            let (ref_id, char_id, name, item_id, blob, dim) = row?;
            if let Some(vector) = parse_embedding_blob(&blob, dim) {
                out.push(RefMeta {
                    character_id: char_id,
                    character_name: name,
                    reference_id: ref_id,
                    item_id,
                    vector,
                });
            }
        }
    }
    out.sort_unstable_by_key(|r| (r.character_id, r.reference_id));
    let out: Arc<[RefMeta]> = Arc::from(out);
    store_reference_index(conn, &signature, &out);
    Ok(out)
}

#[inline]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    crate::character_clusters::dot(a, b)
}

#[inline]
fn refs_grouped_by_character(refs: &[RefMeta]) -> bool {
    refs.windows(2)
        .all(|w| w[0].character_id <= w[1].character_id)
}

pub(crate) fn rank_characters_top2<'a>(
    query: &[f32],
    refs: &'a [RefMeta],
) -> (Option<(f32, &'a str)>, Option<f32>) {
    if refs.is_empty() {
        return (None, None);
    }
    let mut top1: Option<(f32, &'a RefMeta)> = None;
    let mut top2: Option<f32> = None;
    let mut record = |score: f32, r: &'a RefMeta| match top1 {
        None => top1 = Some((score, r)),
        Some((best_score, _)) if score > best_score => {
            top2 = Some(best_score);
            top1 = Some((score, r));
        }
        _ => {
            if top2.is_none_or(|second| score > second) {
                top2 = Some(score);
            }
        }
    };

    if refs_grouped_by_character(refs) {
        let mut cur_id = refs[0].character_id;
        let mut cur_best = dot(query, &refs[0].vector);
        let mut cur_ref = &refs[0];
        for r in &refs[1..] {
            let score = dot(query, &r.vector);
            if r.character_id == cur_id {
                if score > cur_best {
                    cur_best = score;
                    cur_ref = r;
                }
            } else {
                record(cur_best, cur_ref);
                cur_id = r.character_id;
                cur_best = score;
                cur_ref = r;
            }
        }
        record(cur_best, cur_ref);
    } else {
        let mut best: HashMap<i64, (f32, &'a RefMeta)> =
            HashMap::with_capacity(refs.len().min(256));
        for r in refs {
            let score = dot(query, &r.vector);
            match best.get_mut(&r.character_id) {
                Some((prev, prev_ref)) => {
                    if score > *prev {
                        *prev = score;
                        *prev_ref = r;
                    }
                }
                None => {
                    best.insert(r.character_id, (score, r));
                }
            }
        }
        for (score, r) in best.into_values() {
            record(score, r);
        }
    }
    (
        top1.map(|(score, r)| (score, r.character_name.as_str())),
        top2,
    )
}

pub(crate) fn rank_characters(query: &[f32], refs: &[RefMeta], top_k: usize) -> Vec<Value> {
    if refs.is_empty() || top_k == 0 {
        return Vec::new();
    }
    let mut ranked: Vec<(f32, &RefMeta)> = if refs_grouped_by_character(refs) {
        let mut out = Vec::with_capacity(refs.len().min(128));
        let mut cur_id = refs[0].character_id;
        let mut cur_best = dot(query, &refs[0].vector);
        let mut cur_ref = &refs[0];
        for r in &refs[1..] {
            let score = dot(query, &r.vector);
            if r.character_id == cur_id {
                if score > cur_best {
                    cur_best = score;
                    cur_ref = r;
                }
            } else {
                out.push((cur_best, cur_ref));
                cur_id = r.character_id;
                cur_best = score;
                cur_ref = r;
            }
        }
        out.push((cur_best, cur_ref));
        out
    } else {
        let mut best: HashMap<i64, (f32, &RefMeta)> = HashMap::with_capacity(refs.len().min(128));
        for r in refs {
            let score = dot(query, &r.vector);
            match best.get_mut(&r.character_id) {
                Some((prev, prev_ref)) => {
                    if score > *prev {
                        *prev = score;
                        *prev_ref = r;
                    }
                }
                None => {
                    best.insert(r.character_id, (score, r));
                }
            }
        }
        best.into_values().collect()
    };
    ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    ranked.truncate(top_k);
    ranked
        .into_iter()
        .map(|(score, r)| {
            json!({
                "character_id": r.character_id,
                "character_name": r.character_name,
                "score": score,
                "matched_ref_id": r.reference_id,
                "matched_ref_item_id": r.item_id,
            })
        })
        .collect()
}

fn get_character(conn: &Connection, id: i64) -> Result<Option<Value>> {
    conn.query_row(
        "SELECT id, name, created_at FROM characters WHERE id=?",
        params![id],
        |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "name": r.get::<_, String>(1)?,
                "created_at": r.get::<_, Option<f64>>(2)?,
            }))
        },
    )
    .optional()
    .map_err(Into::into)
}

/// Full character recognition for one gallery item (Python `recognize_item` shape).
pub fn recognize_character_native(conn: &Connection, item_id: i64, top_k: i64) -> Result<Value> {
    recognize_character_native_with_roots(conn, &env_media_roots(), item_id, top_k)
}

pub fn recognize_character_native_with_roots(
    conn: &Connection,
    roots: &MediaRoots,
    item_id: i64,
    top_k: i64,
) -> Result<Value> {
    if !env_bool("CHARACTER_RECOGNITION_ENABLED", true) {
        return Ok(json!({
            "item_id": item_id,
            "status": "unavailable",
            "reason": "disabled",
            "character": null,
            "predictions": [],
            "backend": "rust-primary",
        }));
    }
    let top_k = top_k.clamp(1, 20) as usize;
    let started = Instant::now();
    let (query, _path, _name, image_source) = embed_item_with_roots(conn, roots, item_id)?;
    let refs = load_index_vectors(conn)?;
    let ref_count = refs.len();
    let decision = rank_characters(&query, &refs, top_k.max(2));
    let ranked: Vec<Value> = decision.iter().take(top_k).cloned().collect();
    let duration_ms = started.elapsed().as_millis() as u64;

    if decision.is_empty() {
        return Ok(json!({
            "item_id": item_id,
            "status": "unknown",
            "reason": "no_references",
            "character": null,
            "predictions": [],
            "runtime": {
                "backend": "onnxruntime",
                "provider": active_provider(),
                "active_device": active_device(),
                "duration_ms": duration_ms,
                "indexed_references": ref_count,
                "model_path": character_model_path().display().to_string(),
                "image_source": image_source,
            },
            "backend": "rust-primary",
        }));
    }

    let top_score = decision[0]["score"].as_f64().unwrap_or(0.0) as f32;
    let second_score = decision
        .get(1)
        .and_then(|v| v["score"].as_f64())
        .unwrap_or(0.0) as f32;
    let gap = top_score - second_score;
    let thr = threshold();
    let mg = min_gap();

    let (status, character_id, reason) = if top_score >= thr && gap >= mg {
        (
            "accepted",
            decision[0]["character_id"].as_i64(),
            String::new(),
        )
    } else if top_score >= thr * 0.8 {
        (
            "needs_review",
            decision[0]["character_id"].as_i64(),
            if gap < mg {
                "low_gap".into()
            } else {
                "low_score".into()
            },
        )
    } else {
        ("unknown", None, "below_threshold".into())
    };

    let character = if status == "accepted" {
        character_id
            .map(|id| get_character(conn, id))
            .transpose()?
            .flatten()
    } else if status == "needs_review" {
        character_id
            .map(|id| get_character(conn, id))
            .transpose()?
            .flatten()
    } else {
        None
    };

    // Best-effort persist result for UI/history (`ensure_product_schema` owns
    // the table at startup; keep a lazy fallback only for isolated test DBs).
    let persist_sql = "INSERT INTO character_recognition_results
         (item_id, character_id, status, top_score, second_score, gap, threshold, reference_count, checked_at, error)
         VALUES (?,?,?,?,?,?,?,?,strftime('%s','now'),?)
         ON CONFLICT(item_id) DO UPDATE SET
           character_id=excluded.character_id,
           status=excluded.status,
           top_score=excluded.top_score,
           second_score=excluded.second_score,
           gap=excluded.gap,
           threshold=excluded.threshold,
           reference_count=excluded.reference_count,
           checked_at=excluded.checked_at,
           error=excluded.error";
    let persisted_char_id = if status == "accepted" {
        character_id
    } else {
        None
    };
    if let Err(err) = conn.execute(
        persist_sql,
        params![
            item_id,
            persisted_char_id,
            status,
            top_score as f64,
            second_score as f64,
            gap as f64,
            thr as f64,
            ref_count as i64,
            reason,
        ],
    ) {
        if err.to_string().contains("no such table") {
            let _ = conn.execute(
                "CREATE TABLE IF NOT EXISTS character_recognition_results (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    item_id INTEGER NOT NULL UNIQUE,
                    character_id INTEGER,
                    status TEXT NOT NULL,
                    top_score REAL,
                    second_score REAL,
                    gap REAL,
                    threshold REAL,
                    reference_count INTEGER NOT NULL DEFAULT 0,
                    checked_at REAL NOT NULL DEFAULT (strftime('%s','now')),
                    error TEXT NOT NULL DEFAULT ''
                )",
                [],
            );
            let _ = conn.execute(
                persist_sql,
                params![
                    item_id,
                    persisted_char_id,
                    status,
                    top_score as f64,
                    second_score as f64,
                    gap as f64,
                    thr as f64,
                    ref_count as i64,
                    reason,
                ],
            );
        }
    }

    Ok(json!({
        "item_id": item_id,
        "status": status,
        "reason": reason,
        "character": character,
        "predictions": ranked,
        "runtime": {
            "backend": "onnxruntime",
            "duration_ms": duration_ms,
            "indexed_references": ref_count,
            "model_path": character_model_path().display().to_string(),
            "provider": active_provider(),
            "active_device": active_device(),
            "threshold": thr,
            "min_gap": mg,
            "image_source": image_source,
        },
        "backend": "rust-primary",
    }))
}

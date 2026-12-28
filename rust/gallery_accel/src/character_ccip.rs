//! Character CCIP embedding + recognition (pure Rust, official ONNX Runtime).
//! Preprocess: RGB -> 384x384 bilinear -> NCHW f32 /255 -> session -> L2 normalize (768-dim).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use image::imageops::FilterType;
use ort::ep::{self, ExecutionProvider, ExecutionProviderDispatch};
use ort::inputs;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::character_clusters::dot;
use crate::media_roots::{authorized_media_path, env_media_roots, MediaRoots};
use crate::media_serve::{file_mtime_nanos_size, AtomicFlagGuard, BoundedTtlCache};
use crate::ml_embeddings_store::{MlEmbeddingsStore, MlModelSlot};
use crate::model_config::{
    acquire_registered_slot, character_model_file, character_model_repo_id,
    character_model_variant, decode_image_with_limits, env_bool, env_f32, extend_json_object,
    force_cpu_only, items_mtime_size_exprs, lock_unpoison, max_source_pixels,
    model_idle_timeout_seconds, non_empty_env, openvino_cache_dir, openvino_device_type, query_all,
    query_opt, query_opt_val, requested_provider, requested_provider_raw,
    spawn_session_idle_unloader, sql_placeholders, unload_model_session, want_cuda, want_openvino,
    ModelSessionSlot,
};
pub use crate::model_config::{allow_cpu_fallback, character_model_path};

const IMAGE_SIZE: u32 = 384;
const EMBEDDING_DIM: usize = 768;
/// Default CCIP acceptance threshold (DBSCAN eps 0.14132 -> cos 0.7174);
/// `needs_review` uses `thr * 0.8` (0.5739, matching official F1 pair threshold 0.5735).
const DEFAULT_THRESHOLD: f32 = 0.7174;
const DEFAULT_MIN_GAP: f32 = 0.04;
const CSLS_NEIGHBOR_K: usize = 10;
const DEFAULT_DUP_MIN_SIMILARITY: f32 = 0.90;
const DEFAULT_DUP_LIMIT: usize = 50;
const MAX_DUP_LIMIT: usize = 500;
pub(crate) const CCIP_MEDIUM_THRESHOLD: f32 = 0.5739;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ScoringMode {
    #[default]
    Raw,
    Csls,
}

impl ScoringMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Csls => "csls",
        }
    }

    pub fn parse_opt(raw: Option<&str>) -> Result<Self> {
        let env_val = non_empty_env("CHARACTER_RECOGNITION_SCORING_MODE");
        let chosen = raw
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(env_val.as_deref());
        match chosen.map(|s| s.to_ascii_lowercase()).as_deref() {
            None | Some("raw") => Ok(Self::Raw),
            Some("csls") => Ok(Self::Csls),
            Some(other) => Err(anyhow!(
                "invalid scoring_mode '{other}': expected 'raw' or 'csls'"
            )),
        }
    }
}
pub const CCIP_EMBEDDING_DIM: usize = EMBEDDING_DIM;
pub(crate) const CREATE_RECOGNITION_RESULTS_SQL: &str =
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
    )";

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OrtCoreType {
    Cpu = 1,
    OpenVino = 2,
    Cuda = 3,
}

impl OrtCoreType {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Cpu),
            2 => Some(Self::OpenVino),
            3 => Some(Self::Cuda),
            _ => None,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::OpenVino => "openvino",
            Self::Cuda => "cuda",
        }
    }
}

static ORT_CORE: AtomicU8 = AtomicU8::new(0);
static ORT_INIT_LOCK: Mutex<()> = Mutex::new(());
static ACTIVE_PROVIDER: OnceLock<String> = OnceLock::new();
static ACTIVE_DEVICE: OnceLock<String> = OnceLock::new();
static SESSION_BUILDING: AtomicBool = AtomicBool::new(false);

const SESSION_BUILD_WAIT: Duration = Duration::from_secs(15 * 60);

fn threshold() -> f32 {
    env_f32("CHARACTER_RECOGNITION_THRESHOLD", DEFAULT_THRESHOLD)
}
fn min_gap() -> f32 {
    env_f32("CHARACTER_RECOGNITION_MIN_GAP", DEFAULT_MIN_GAP)
}

pub(crate) struct OrtSession {
    pub(crate) session: Session,
    pub(crate) input_name: String,
    pub(crate) provider: String,
    pub(crate) active_device: String,
    pub(crate) fallback_reason: Option<String>,
    pub(crate) supports_dynamic_batch: bool,
    pub(crate) dynamic_batch_failed: bool,
}

impl OrtSession {
    pub(crate) fn run_f32(
        &mut self,
        shape: [usize; 4],
        data: Vec<f32>,
        label: &str,
    ) -> Result<Vec<f32>> {
        let tensor = Tensor::from_array((shape, data.into_boxed_slice()))
            .map_err(|e| anyhow!("{label} tensor: {e}"))?;
        let outputs = self
            .session
            .run(inputs![self.input_name.as_str() => tensor])
            .map_err(|e| anyhow!("{label} session.run: {e}"))?;
        let (_, first) = outputs
            .iter()
            .next()
            .ok_or_else(|| anyhow!("{label} session.run returned no outputs"))?;
        Ok(first
            .try_extract_array::<f32>()
            .map_err(|e| anyhow!("extract {label} output: {e}"))?
            .iter()
            .copied()
            .collect())
    }

    pub(crate) fn run_f32_batch(
        &mut self,
        batch: usize,
        per_item_shape: [usize; 3],
        per_item_data: Vec<Vec<f32>>,
        per_item_out_len: usize,
        label: &str,
    ) -> Result<Vec<Vec<f32>>> {
        if batch == 0 {
            return Ok(Vec::new());
        }
        if per_item_data.len() != batch {
            return Err(anyhow!(
                "{label} batch input count {} != expected {batch}",
                per_item_data.len()
            ));
        }
        let [d1, d2, d3] = per_item_shape;
        let expected_item_len = d1
            .checked_mul(d2)
            .and_then(|v| v.checked_mul(d3))
            .ok_or_else(|| anyhow!("{label} tensor shape overflow"))?;
        for (idx, item) in per_item_data.iter().enumerate() {
            if item.len() != expected_item_len {
                return Err(anyhow!(
                    "{label} batch item {idx} len {} != expected {expected_item_len}",
                    item.len()
                ));
            }
        }
        if batch > 1 && self.supports_dynamic_batch && !self.dynamic_batch_failed {
            let mut flat_in = Vec::with_capacity(
                batch
                    .checked_mul(expected_item_len)
                    .ok_or_else(|| anyhow!("{label} batch buffer overflow"))?,
            );
            for item in &per_item_data {
                flat_in.extend_from_slice(item);
            }
            match self.run_f32([batch, d1, d2, d3], flat_in, label) {
                Ok(flat_out) => {
                    match split_batch_outputs(&flat_out, batch, per_item_out_len, label) {
                        Ok(rows) => return Ok(rows),
                        Err(err) => {
                            self.dynamic_batch_failed = true;
                            log_error!(
                            "gallery-accel: {label} dynamic batch={batch} output incompatible ({err}); falling back to batch=1"
                        );
                        }
                    }
                }
                Err(err) => {
                    self.dynamic_batch_failed = true;
                    log_error!(
                        "gallery-accel: {label} dynamic batch={batch} failed ({err}); falling back to batch=1"
                    );
                }
            }
        }
        let mut results = Vec::with_capacity(batch);
        for item in per_item_data {
            let flat_out = self.run_f32([1, d1, d2, d3], item, label)?;
            let mut rows = split_batch_outputs(&flat_out, 1, per_item_out_len, label)?;
            results.push(rows.pop().expect("batch=1 split yields 1 item"));
        }
        Ok(results)
    }
}

pub(crate) const DEFAULT_ML_INFERENCE_BATCH_SIZE: usize = 8;

pub(crate) fn ml_inference_batch_size() -> usize {
    crate::media_serve::env_parse_pos("ML_INFERENCE_BATCH_SIZE", DEFAULT_ML_INFERENCE_BATCH_SIZE)
        .clamp(1, 32)
}

pub(crate) fn ml_decode_threads(batch_len: usize) -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .min(4)
        .min(batch_len)
        .max(1)
}

pub(crate) fn split_batch_outputs(
    flat: &[f32],
    batch: usize,
    per_item_out_len: usize,
    label: &str,
) -> Result<Vec<Vec<f32>>> {
    if batch == 0 {
        return Ok(Vec::new());
    }
    if per_item_out_len == 0 || !flat.len().is_multiple_of(batch) {
        return Err(anyhow!(
            "unexpected {label} batched output size {} for batch {batch} (want stride >= {per_item_out_len})",
            flat.len()
        ));
    }
    let stride = flat.len() / batch;
    if stride < per_item_out_len {
        return Err(anyhow!(
            "unexpected {label} output size {stride} (want {per_item_out_len})"
        ));
    }
    let offset = stride - per_item_out_len;
    Ok(flat
        .chunks_exact(stride)
        .map(|chunk| chunk[offset..].to_vec())
        .collect())
}

pub(crate) fn parallel_map_bounded<T: Sync, R: Send>(
    items: &[T],
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let threads = ml_decode_threads(items.len());
    if threads <= 1 || items.len() <= 1 {
        return items.iter().map(f).collect();
    }
    let next_idx = AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<R>>> = (0..items.len()).map(|_| Mutex::new(None)).collect();
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                let i = next_idx.fetch_add(1, Ordering::Relaxed);
                if i >= items.len() {
                    break;
                }
                let val = f(&items[i]);
                *lock_unpoison(&slots[i]) = Some(val);
            });
        }
    });
    slots
        .into_iter()
        .map(|cell| {
            cell.into_inner()
                .unwrap_or_else(|p| p.into_inner())
                .expect("parallel_map_bounded worker populated slot")
        })
        .collect()
}

type CcipSessionSlot = ModelSessionSlot<OrtSession>;

fn session_slot() -> &'static Mutex<CcipSessionSlot> {
    static SLOT: OnceLock<Mutex<CcipSessionSlot>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(CcipSessionSlot::default()))
}

pub fn unload_ccip_session() {
    unload_model_session(session_slot(), MlModelSlot::Ccip, "character CCIP");
}

fn start_session_idle_unloader() {
    static STARTED: OnceLock<()> = OnceLock::new();
    spawn_session_idle_unloader(
        &STARTED,
        session_slot(),
        MlModelSlot::Ccip,
        "gallery-ccip-idle-unloader",
        "character model",
    );
}

fn ort_dylib_candidates() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = non_empty_env("ORT_DYLIB_PATH")
        .map(PathBuf::from)
        .into_iter()
        .collect();
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf))
    {
        out.extend(
            [
                "libonnxruntime.so",
                "libonnxruntime.so.1",
                "libonnxruntime.so.1.24.1",
                "libonnxruntime.so.1.24.0",
            ]
            .into_iter()
            .map(|n| dir.join(n)),
        );
    }
    out.push(PathBuf::from("libonnxruntime.so"));
    out
}

pub fn ort_core_type() -> Option<&'static str> {
    OrtCoreType::from_u8(ORT_CORE.load(Ordering::SeqCst)).map(OrtCoreType::label)
}

fn try_init_ort_from(path: &Path, core: OrtCoreType, last_err: &mut Option<String>) -> bool {
    if !path.is_file() {
        return false;
    }
    match ort::init_from(path) {
        Ok(b) => {
            if b.commit() {
                ORT_CORE.store(core as u8, Ordering::SeqCst);
                return true;
            }
            *last_err = Some(format!("{}: commit returned false", path.display()));
        }
        Err(e) => *last_err = Some(format!("{}: {e}", path.display())),
    }
    false
}

/// One-time ONNX Runtime initialization locking the process to one ORT core.
fn ensure_ort_loaded() -> Result<(OrtCoreType, Option<String>)> {
    if let Some(core) = OrtCoreType::from_u8(ORT_CORE.load(Ordering::SeqCst)) {
        return Ok((core, None));
    }
    let _guard = lock_unpoison(&ORT_INIT_LOCK);
    if let Some(core) = OrtCoreType::from_u8(ORT_CORE.load(Ordering::SeqCst)) {
        return Ok((core, None));
    }
    let mut last_err = None;
    if want_cuda() {
        if let Some(path) = crate::runtime_prepare::cuda_ort_path_if_ready() {
            if try_init_ort_from(&path, OrtCoreType::Cuda, &mut last_err) {
                return Ok((OrtCoreType::Cuda, last_err));
            }
        }
    }
    for cand in ort_dylib_candidates() {
        if try_init_ort_from(&cand, OrtCoreType::OpenVino, &mut last_err) {
            return Ok((OrtCoreType::OpenVino, last_err));
        }
    }
    if !ort::init().commit() {
        return Err(anyhow!(
            "ONNX Runtime initialization failed after all shared-library candidates"
        ));
    }
    ORT_CORE.store(OrtCoreType::Cpu as u8, Ordering::SeqCst);
    if last_err.is_some() {
        log_error!("gallery-accel: init_from candidates failed ({last_err:?}); using ort::init()");
    }
    Ok((OrtCoreType::Cpu, last_err))
}

/// Probe whether this process can open Intel render nodes for OpenVINO GPU.
pub fn gpu_access_probe() -> Value {
    let dri_nodes: Vec<Value> = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .map(|ent| {
            let p = ent.path();
            let ok = std::fs::OpenOptions::new().read(true).write(true).open(&p).is_ok()
                || std::fs::File::open(&p).is_ok();
            json!({ "name": ent.file_name().to_string_lossy(), "path": p.display().to_string(), "open_ok": ok })
        })
        .collect();
    let render_open_ok = dri_nodes.iter().any(|n| {
        n["open_ok"].as_bool().unwrap_or(false)
            && n["name"]
                .as_str()
                .is_some_and(|s| s.starts_with("renderD") || s.starts_with("card"))
    });
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = |pfx| status.lines().find(|l| l.starts_with(pfx)).unwrap_or("");
    let (groups_line, uid_line) = (line("Groups:"), line("Uid:"));
    let gids: Vec<u32> = groups_line
        .split_whitespace()
        .skip(1)
        .filter_map(|s| s.parse().ok())
        .collect();
    let gid_names: Vec<String> = std::fs::read_to_string("/etc/group")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut p = l.split(':');
            let (name, _, gid) = (p.next()?, p.next()?, p.next()?.parse::<u32>().ok()?);
            gids.contains(&gid).then(|| name.into())
        })
        .collect();
    let (has_render, has_video) = (
        gid_names.iter().any(|n| n == "render"),
        gid_names.iter().any(|n| n == "video"),
    );
    let message = match (dri_nodes.is_empty(), render_open_ok, has_render) {
        (true, _, _) => "no /dev/dri nodes (no Intel GPU device nodes visible)",
        (_, false, _) => "cannot open /dev/dri (missing render/video group or sg render at start)",
        (_, _, false) => {
            "/dev/dri open ok but process not in render group (may still work if root)"
        }
        _ => "render device open ok",
    };
    json!({
        "ready": render_open_ok && !dri_nodes.is_empty(), "message": message,
        "dri_nodes": dri_nodes, "process_groups": gid_names,
        "has_render_group": has_render, "has_video_group": has_video,
        "uid_status": uid_line, "groups_status": groups_line,
        "hint": "sudo usermod -aG render,video gallery; ensure cmd/main starts with `sg render`; restart Gallery",
    })
}

fn commit_ort_session(
    model_path: &Path,
    opt_level: GraphOptimizationLevel,
    ep_dispatch: ExecutionProviderDispatch,
    provider: &str,
    active_device: String,
    ep_label: &str,
    load_hint: &str,
) -> Result<OrtSession> {
    let mut builder = Session::builder()
        .map_err(|e| anyhow!("ort session builder: {e}"))?
        .with_optimization_level(opt_level)
        .map_err(|e| anyhow!("ort opt level: {e}"))?
        .with_execution_providers([ep_dispatch])
        .map_err(|e| anyhow!("register {ep_label} EP: {e}"))?;
    let session = builder
        .commit_from_file(model_path)
        .map_err(|e| anyhow!("load onnx with {ep_label}: {e}{load_hint}"))?;
    let input_name = session
        .inputs()
        .first()
        .map_or_else(|| "input".into(), |i| i.name().to_string());
    let supports_dynamic_batch = session
        .inputs()
        .first()
        .and_then(|i| i.dtype().tensor_shape())
        .is_some_and(|s| s.len() == 4 && s[0] < 0);
    Ok(OrtSession {
        session,
        input_name,
        provider: provider.into(),
        active_device,
        fallback_reason: None,
        supports_dynamic_batch,
        dynamic_batch_failed: false,
    })
}

fn build_openvino_session(model_path: &Path) -> Result<OrtSession> {
    let device = openvino_device_type();
    let want_gpu = device.to_ascii_uppercase().contains("GPU");
    let access = gpu_access_probe();
    if want_gpu && access["ready"].as_bool() != Some(true) {
        let msg = access["message"].as_str().unwrap_or("gpu access denied");
        return Err(anyhow!(
            "OpenVINO device_type={device} blocked: {msg}. access={access}"
        ));
    }
    let ov_ep = ep::OpenVINO::default();
    if !ov_ep
        .is_available()
        .map_err(|e| anyhow!("OpenVINO is_available check failed: {e}"))?
    {
        return Err(anyhow!(
            "OpenVINOExecutionProvider not compiled into this libonnxruntime (need onnxruntime-openvino dylibs)"
        ));
    }
    let mut ov = ov_ep.with_device_type(&device);
    if let Some(cache) = openvino_cache_dir() {
        ov = ov.with_cache_dir(cache);
    }
    let active = if want_gpu {
        format!("gpu:0:openvino:{device}")
    } else {
        format!("openvino:{device}")
    };
    commit_ort_session(
        model_path,
        GraphOptimizationLevel::Disable,
        ov.build().error_on_failure(),
        "OpenVINOExecutionProvider",
        active,
        &format!("OpenVINO ({device})"),
        ". On fnOS: `sudo usermod -aG render,video gallery` and restart under `sg render`.",
    )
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

fn resolve_provider_plan(
    provider: &str,
    core: OrtCoreType,
    has_nvidia_gpu: bool,
    has_intel_gpu: bool,
    allow_fallback: bool,
    fallback_reason: &mut Option<String>,
) -> Result<ProviderStep> {
    let fallback_or_err = |reason: String, slot: &mut Option<String>| -> Result<ProviderStep> {
        if !allow_fallback {
            return Err(anyhow!("{reason}"));
        }
        append_fallback_reason(slot, reason);
        Ok(ProviderStep::CpuOnly)
    };
    let cuda_unavail = || {
        format!(
            "CUDAExecutionProvider unavailable: CUDA ORT runtime is not ready (ort_core={})",
            core.label()
        )
    };
    match provider {
        "cpu" => Ok(ProviderStep::CpuOnly),
        "auto" | "cuda" if core == OrtCoreType::Cuda => Ok(ProviderStep::TryCuda),
        "cuda" => fallback_or_err(cuda_unavail(), fallback_reason),
        "auto" if has_nvidia_gpu && has_intel_gpu => {
            append_fallback_reason(fallback_reason, cuda_unavail());
            Ok(ProviderStep::TryOpenVino)
        }
        "auto" if has_nvidia_gpu => fallback_or_err(cuda_unavail(), fallback_reason),
        "auto" if has_intel_gpu => Ok(ProviderStep::TryOpenVino),
        "openvino" if core != OrtCoreType::Cuda => Ok(ProviderStep::TryOpenVino),
        "openvino" => fallback_or_err(
            format!(
                "OpenVINOExecutionProvider unavailable: process is locked to ORT core {}",
                core.label()
            ),
            fallback_reason,
        ),
        _ => Ok(ProviderStep::CpuOnly),
    }
}

pub(crate) fn build_ort_session_for_model(model_path: &Path) -> Result<OrtSession> {
    if !model_path.is_file() {
        return Err(anyhow!("model file missing: {}", model_path.display()));
    }
    let (core, mut fallback_reason) = ensure_ort_loaded()?;
    if !force_cpu_only() {
        let nvidia =
            want_cuda() && core != OrtCoreType::Cuda && crate::runtime_prepare::has_nvidia_gpu();
        let intel =
            want_openvino() && core != OrtCoreType::Cuda && crate::runtime_prepare::has_intel_gpu();
        let plan = resolve_provider_plan(
            &requested_provider(),
            core,
            nvidia,
            intel,
            allow_cpu_fallback(),
            &mut fallback_reason,
        )?;
        let accel = match plan {
            ProviderStep::TryCuda => {
                let cuda_ep = ep::CUDA::default().with_device_id(0);
                let res = if !cuda_ep.is_available()? {
                    Err(anyhow!(
                        "CUDA EP not available (CUDA libs missing or no GPU)"
                    ))
                } else {
                    commit_ort_session(
                        model_path,
                        GraphOptimizationLevel::Level1,
                        cuda_ep.build().error_on_failure(),
                        "CUDAExecutionProvider",
                        "cuda:0".into(),
                        "CUDA",
                        "",
                    )
                };
                Some(("CUDAExecutionProvider", "CUDA EP", res))
            }
            ProviderStep::TryOpenVino => Some((
                "OpenVINOExecutionProvider",
                "OpenVINO GPU",
                build_openvino_session(model_path),
            )),
            ProviderStep::CpuOnly => {
                if let Some(ref reason) = fallback_reason {
                    log_error!("gallery-accel: {reason}; falling back to CPU EP");
                }
                None
            }
        };
        if let Some((ep_name, log_name, res)) = accel {
            match res {
                Ok(mut sess) => {
                    sess.fallback_reason = fallback_reason;
                    return Ok(sess);
                }
                Err(e) if allow_cpu_fallback() => {
                    append_fallback_reason(&mut fallback_reason, format!("{ep_name} failed: {e}"));
                    log_error!("gallery-accel: {log_name} failed ({e}); falling back to CPU EP");
                }
                Err(e) => return Err(e),
            }
        }
    }
    let mut session = commit_ort_session(
        model_path,
        GraphOptimizationLevel::Level1,
        ep::CPU::default().build(),
        "CPUExecutionProvider",
        "cpu".into(),
        "CPU",
        "",
    )?;
    session.fallback_reason = fallback_reason;
    Ok(session)
}

fn load_session() -> Result<&'static Mutex<CcipSessionSlot>> {
    let slot = session_slot();
    {
        let mut guard = lock_unpoison(slot);
        if guard.session.is_some() {
            if matches!(guard.session, Some(Ok(_))) {
                guard.last_used = Some(Instant::now());
            }
            drop(guard);
            start_session_idle_unloader();
            return Ok(slot);
        }
    }
    if SESSION_BUILDING.swap(true, Ordering::SeqCst) {
        let deadline = Instant::now() + SESSION_BUILD_WAIT;
        while SESSION_BUILDING.load(Ordering::SeqCst) {
            if Instant::now() >= deadline {
                log_error!("gallery-accel: character session build exceeded {SESSION_BUILD_WAIT:?}; giving up waiting");
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        start_session_idle_unloader();
        return Ok(slot);
    }
    let _building_guard = AtomicFlagGuard(&SESSION_BUILDING);
    let loaded =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<OrtSession> {
            let path = character_model_path();
            if !path.is_file() {
                crate::runtime_prepare::wait_for_character_model();
            }
            if want_cuda() {
                crate::runtime_prepare::wait_for_cuda_runtime();
            }
            build_ort_session_for_model(&path)
        }))
        .map(|r| r.map_err(|e| e.to_string()))
        .unwrap_or_else(|p| {
            let msg = p
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| p.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            Err(format!("character session build panicked: {msg}"))
        });
    if let Ok(ref s) = loaded {
        let _ = ACTIVE_PROVIDER.set(s.provider.clone());
        let _ = ACTIVE_DEVICE.set(s.active_device.clone());
    }
    let mut guard = lock_unpoison(slot);
    if guard.session.is_none() {
        guard.session = Some(loaded);
        guard.last_used = Some(Instant::now());
    }
    drop(guard);
    start_session_idle_unloader();
    Ok(slot)
}

pub fn clear_failed_session_cache() {
    let mut guard = lock_unpoison(session_slot());
    if matches!(guard.session, Some(Err(_))) && guard.clear() {
        log_info!("gallery-accel: cleared cached failed character session");
    }
}

pub fn active_provider() -> &'static str {
    ACTIVE_PROVIDER.get().map_or("unknown", String::as_str)
}
pub fn active_device() -> &'static str {
    ACTIVE_DEVICE.get().map_or("unknown", String::as_str)
}

fn with_session<T>(f: impl FnOnce(&mut OrtSession) -> Result<T>) -> Result<T> {
    static REG: OnceLock<()> = OnceLock::new();
    let _lease = acquire_registered_slot(&REG, MlModelSlot::Ccip, unload_ccip_session);
    lock_unpoison(load_session()?).run_with(f, "session not initialized")
}

pub fn session_status() -> Value {
    if !env_bool("CHARACTER_RECOGNITION_ENABLED", true) {
        return json!({ "session_loaded": false, "reason": "disabled", "actual_provider": "not_initialized" });
    }
    let path = character_model_path();
    let mut out = json!({
        "model_path": path.display().to_string(),
        "requested_provider": requested_provider_raw(),
        "allow_cpu_fallback": allow_cpu_fallback(),
        "openvino_device": openvino_device_type(),
    });
    if !path.is_file() {
        extend_json_object(
            &mut out,
            json!({ "session_loaded": false, "reason": "ccip_model_not_found", "actual_provider": "not_initialized" }),
        );
        return out;
    }
    extend_json_object(
        &mut out,
        json!({ "backend": "onnxruntime", "idle_timeout_seconds": model_idle_timeout_seconds() }),
    );
    let guard = lock_unpoison(session_slot());
    let idle_seconds = guard.last_used.map(|t| t.elapsed().as_secs());
    let extra = match guard.session.as_ref() {
        Some(Ok(s)) => json!({
            "session_loaded": true, "reason": "ready", "provider": s.provider,
            "actual_provider": s.provider, "active_device": s.active_device,
            "fallback_reason": s.fallback_reason, "idle_seconds": idle_seconds,
        }),
        Some(Err(err)) => json!({
            "session_loaded": false, "reason": "session_load_failed",
            "actual_provider": "none", "error": err, "idle_seconds": idle_seconds,
        }),
        None => json!({
            "session_loaded": false,
            "reason": if SESSION_BUILDING.load(Ordering::SeqCst) { "preparing" } else { "idle_unloaded" },
            "actual_provider": "not_initialized",
        }),
    };
    extend_json_object(&mut out, extra);
    out
}

fn l2_normalize(mut v: Vec<f32>) -> Result<Vec<f32>> {
    let norm = dot(&v, &v).sqrt();
    if !norm.is_finite() || norm <= 1e-12 {
        return Err(anyhow!("embedding has invalid or zero norm"));
    }
    for x in &mut v {
        *x /= norm;
    }
    Ok(v)
}

fn open_rgb_for_recognition(path: &Path) -> Result<(image::RgbImage, &'static str)> {
    let max_pixels = max_source_pixels();
    if let Some(cache) = crate::image_preview::existing_preview_cache_file(path) {
        if let Ok(img) = decode_image_with_limits(&cache, max_pixels) {
            return Ok((img.to_rgb8(), "preview_cache"));
        }
    }
    let img = decode_image_with_limits(path, max_pixels)
        .with_context(|| format!("decode original image {}", path.display()))?;
    Ok((img.to_rgb8(), "original"))
}

fn preprocess_rgb(img: &image::RgbImage) -> Vec<f32> {
    let resized_owned;
    let resized = if img.dimensions() == (IMAGE_SIZE, IMAGE_SIZE) {
        img
    } else {
        resized_owned = crate::image_preview::simd_resize_rgb8(
            img.as_raw(),
            img.width(),
            img.height(),
            IMAGE_SIZE,
            IMAGE_SIZE,
            fast_image_resize::ResizeAlg::Convolution(fast_image_resize::FilterType::Bilinear),
        )
        .unwrap_or_else(|| {
            image::imageops::resize(img, IMAGE_SIZE, IMAGE_SIZE, FilterType::Triangle)
        });
        &resized_owned
    };
    let plane = (IMAGE_SIZE * IMAGE_SIZE) as usize;
    let mut data = vec![0.0f32; 3 * plane];
    let (r_plane, rest) = data.split_at_mut(plane);
    let (g_plane, b_plane) = rest.split_at_mut(plane);
    for (i, rgb) in resized.as_raw().as_chunks::<3>().0.iter().enumerate() {
        r_plane[i] = rgb[0] as f32 / 255.0;
        g_plane[i] = rgb[1] as f32 / 255.0;
        b_plane[i] = rgb[2] as f32 / 255.0;
    }
    data
}

fn run_embedding(data: Vec<f32>) -> Result<Vec<f32>> {
    with_session(|sess| {
        let sz = IMAGE_SIZE as usize;
        let flat = sess.run_f32([1, 3, sz, sz], data, "ccip")?;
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

const EMBEDDING_CACHE_MAX_ENTRIES: usize = 1024;

static MEDIA_EMBEDDING_CACHE: BoundedTtlCache<String, (Vec<f32>, &'static str)> =
    BoundedTtlCache::new(EMBEDDING_CACHE_MAX_ENTRIES, None);

fn media_embedding_cache_key(path: &Path) -> Option<String> {
    let (modified, size) = file_mtime_nanos_size(path)?;
    Some(format!(
        "{}|{size}|{modified}|{}",
        path.to_string_lossy(),
        embedding_model_cache_key()
    ))
}

fn embed_path_cached<F: FnOnce(&Path) -> Result<(image::RgbImage, &'static str)>>(
    path: &Path,
    decode: F,
) -> Result<(Vec<f32>, &'static str)> {
    let cache_key = media_embedding_cache_key(path);
    if let Some(hit) = cache_key
        .as_deref()
        .and_then(|k| MEDIA_EMBEDDING_CACHE.get(k))
    {
        return Ok(hit);
    }
    let (rgb, src) = decode(path)?;
    let emb = run_embedding(preprocess_rgb(&rgb))?;
    if let Some(key) = cache_key {
        MEDIA_EMBEDDING_CACHE.insert(key, (emb.clone(), src));
    }
    Ok((emb, src))
}

fn rgb_luminance_variance(img: &image::RgbImage) -> f32 {
    let raw = img.as_raw();
    let pixels = raw.len() / 3;
    if pixels <= 1 {
        return 0.0;
    }
    let step = (pixels / 1024).max(1);
    let (mut count, mut sum, mut sum_sq) = (0usize, 0.0f64, 0.0f64);
    for idx in (0..pixels).step_by(step) {
        let b = idx * 3;
        let y = 0.299 * raw[b] as f64 + 0.587 * raw[b + 1] as f64 + 0.114 * raw[b + 2] as f64;
        sum += y;
        sum_sq += y * y;
        count += 1;
    }
    if count <= 1 {
        return 0.0;
    }
    let mean = sum / count as f64;
    ((sum_sq / count as f64) - mean * mean).max(0.0) as f32
}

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
            if let Ok(later) = image::load_from_memory(&later_jpeg).map(|d| d.to_rgb8()) {
                if rgb_luminance_variance(&later) > var_early {
                    return Ok((later, "video_frame"));
                }
            }
        }
    }
    Ok((img, "video_frame"))
}

pub fn embed_image_path(path: &Path) -> Result<Vec<f32>> {
    Ok(embed_image_path_with_source(path)?.0)
}
pub fn embed_image_path_with_source(path: &Path) -> Result<(Vec<f32>, &'static str)> {
    embed_path_cached(path, open_rgb_for_recognition)
}
fn embed_video_path_with_source(path: &Path, item_id: i64) -> Result<(Vec<f32>, &'static str)> {
    embed_path_cached(path, |p| open_video_rgb_for_recognition(p, item_id))
}

/// Embed a gallery item, consulting `ml_embeddings.db` first and writing new vectors strictly there.
pub(crate) fn embed_item_with_roots(
    conn: &Connection,
    roots: &MediaRoots,
    item_id: i64,
) -> Result<(Vec<f32>, String, String, &'static str)> {
    let (mtime_expr, size_expr) = items_mtime_size_exprs(conn, "");
    let sql = format!(
        "SELECT file_path, file_name, media_type, COALESCE(is_archive, 0),
                CASE WHEN hash_status = 'done' THEN COALESCE(content_hash, '') ELSE '' END,
                {mtime_expr}, {size_expr}
         FROM items WHERE id = ?1"
    );
    let (file_path, file_name, media_type, is_archive, content_hash, file_mtime, file_size) =
        query_opt(conn, &sql, params![item_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2).unwrap_or_default(),
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4).unwrap_or_default(),
                r.get::<_, i64>(5).unwrap_or(0),
                r.get::<_, i64>(6).unwrap_or(0),
            ))
        })?
        .ok_or_else(|| anyhow!("item not found"))?;
    let media = if media_type.is_empty() {
        "image"
    } else {
        media_type.as_str()
    };
    if is_archive != 0 || !matches!(media, "image" | "video") {
        return Err(anyhow!(
            "Item media type is not supported for character recognition"
        ));
    }
    let model_key = embedding_model_cache_key();
    let mut store = MlEmbeddingsStore::open_default().ok();
    if let Some(cached) = store.as_ref().and_then(|s| {
        s.get_item_embedding(item_id, &model_key, Some(file_mtime), Some(file_size))
            .ok()
            .flatten()
    }) {
        return Ok((cached, file_path, file_name, "ml_embeddings_cache"));
    }
    let hash_hit = store
        .as_ref()
        .and_then(|s| {
            s.get_hash_embedding(&content_hash, &model_key)
                .ok()
                .flatten()
        })
        .or_else(|| lookup_legacy_ccip_embedding(conn, &content_hash, &model_key));
    if let Some(cached) = hash_hit {
        if let Some(ref s) = store {
            let _ = s.upsert_item_embedding(item_id, &model_key, &cached, file_mtime, file_size);
        }
        return Ok((cached, file_path, file_name, "sqlite_cache"));
    }
    let path = authorized_media_path(roots, &file_path)
        .map_err(|_| anyhow!("item media path is not allowed"))?;
    let (emb, src) = if media == "image" {
        embed_image_path_with_source(&path)?
    } else {
        embed_video_path_with_source(&path, item_id)?
    };
    if let Some(ref mut s) = store {
        let _ = s.upsert_item_embedding(item_id, &model_key, &emb, file_mtime, file_size);
        if !content_hash.is_empty() {
            let _ = s.upsert_hash_embeddings_batch(&model_key, &[(&content_hash, &emb)]);
        }
    }
    Ok((emb, file_path, file_name, src))
}

pub(crate) fn embedding_model_cache_key() -> String {
    let (repo, variant, file) = embedding_model_meta();
    format!("{repo}|{variant}|{file}")
}

pub(crate) fn lookup_legacy_ccip_embedding(
    conn: &Connection,
    hash: &str,
    model_key: &str,
) -> Option<Vec<f32>> {
    if hash.is_empty() {
        return None;
    }
    let blob: Vec<u8> = query_opt_val(
        conn,
        "SELECT embedding FROM ccip_item_embeddings WHERE content_hash = ?1 AND model_key = ?2",
        params![hash, model_key],
    )
    .ok()??;
    parse_embedding_blob(&blob, EMBEDDING_DIM as i64)
}

pub(crate) fn query_hash_embeddings_chunked(
    conn: &Connection,
    table: &str,
    model_col: &str,
    dim_expr: &str,
    hashes: &[&str],
    model_key: &str,
) -> Result<HashMap<String, Vec<f32>>> {
    let (mut out, mut seen) = (HashMap::new(), HashSet::new());
    let unique: Vec<&str> = hashes
        .iter()
        .copied()
        .filter(|h| !h.is_empty() && seen.insert(*h))
        .collect();
    for chunk in unique.chunks(200) {
        let sql = format!(
            "SELECT content_hash, {dim_expr}, embedding FROM {table} WHERE {model_col} = ? AND content_hash IN ({})",
            sql_placeholders(chunk.len())
        );
        let p = rusqlite::params_from_iter(std::iter::once(model_key).chain(chunk.iter().copied()));
        for (hash, dim, blob) in query_all(conn, &sql, p, |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Vec<u8>>(2)?,
            ))
        })? {
            if let Some(vec) = parse_embedding_blob(&blob, dim) {
                out.insert(hash, vec);
            }
        }
    }
    Ok(out)
}

pub(crate) fn load_cached_item_embeddings_batch(
    conn: &Connection,
    hashes: &[&str],
) -> HashMap<String, Vec<f32>> {
    let model_key = embedding_model_cache_key();
    let mut out = MlEmbeddingsStore::open_default()
        .ok()
        .and_then(|s| s.get_hash_embeddings_batch(hashes, &model_key).ok())
        .unwrap_or_default();
    let missing: Vec<&str> = hashes
        .iter()
        .copied()
        .filter(|h| !h.is_empty() && !out.contains_key(*h))
        .collect();
    if !missing.is_empty() {
        let dim = EMBEDDING_DIM.to_string();
        if let Ok(legacy) = query_hash_embeddings_chunked(
            conn,
            "ccip_item_embeddings",
            "model_key",
            &dim,
            &missing,
            &model_key,
        ) {
            out.extend(legacy);
        }
    }
    out
}

/// Write newly computed CCIP embeddings strictly to `ml_embeddings.db`.
pub(crate) fn store_cached_item_embeddings_batch(conn: &Connection, pairs: &[(&str, &[f32])]) {
    if pairs.is_empty() || conn.is_readonly(rusqlite::MAIN_DB).unwrap_or(false) {
        return;
    }
    if let Ok(mut store) = MlEmbeddingsStore::open_default() {
        let _ = store.upsert_hash_embeddings_batch(&embedding_model_cache_key(), pairs);
    }
}

pub(crate) fn embed_candidate_with_roots(
    roots: &MediaRoots,
    item_id: i64,
    file_path: &str,
    media_type: &str,
) -> Result<Vec<f32>> {
    let path = authorized_media_path(roots, file_path)
        .map_err(|_| anyhow!("item media path is not allowed"))?;
    if media_type != "video" {
        Ok(embed_image_path_with_source(&path)?.0)
    } else {
        Ok(embed_video_path_with_source(&path, item_id)?.0)
    }
}

fn decode_and_preprocess_ccip(
    path: &Path,
    item_id: i64,
    is_video: bool,
) -> Result<(Vec<f32>, &'static str)> {
    let (rgb, src) = if is_video {
        open_video_rgb_for_recognition(path, item_id)?
    } else {
        open_rgb_for_recognition(path)?
    };
    Ok((preprocess_rgb(&rgb), src))
}

pub(crate) fn embed_candidates_batch_with_roots(
    roots: &MediaRoots,
    items: &[(i64, &str, &str)],
) -> Vec<Result<Vec<f32>>> {
    if items.is_empty() {
        return Vec::new();
    }
    let mut results: Vec<Option<Result<Vec<f32>>>> = (0..items.len()).map(|_| None).collect();
    let mut pending: Vec<(usize, i64, PathBuf, bool, Option<String>)> = Vec::new();
    let mut key_to_leader: HashMap<String, usize> = HashMap::new();
    let mut dup_targets: HashMap<usize, Vec<usize>> = HashMap::new();

    for (idx, &(item_id, file_path, media_type)) in items.iter().enumerate() {
        let path = match authorized_media_path(roots, file_path) {
            Ok(p) => p,
            Err(_) => {
                results[idx] = Some(Err(anyhow!("item media path is not allowed")));
                continue;
            }
        };
        let cache_key = media_embedding_cache_key(&path);
        if let Some((vec, _src)) = cache_key
            .as_deref()
            .and_then(|k| MEDIA_EMBEDDING_CACHE.get(k))
        {
            results[idx] = Some(Ok(vec));
            continue;
        }
        if let Some(ref k) = cache_key {
            if let Some(&leader_idx) = key_to_leader.get(k) {
                dup_targets.entry(leader_idx).or_default().push(idx);
                continue;
            }
            key_to_leader.insert(k.clone(), idx);
        }
        pending.push((idx, item_id, path, media_type == "video", cache_key));
    }

    let batch_size = ml_inference_batch_size();
    let sz = IMAGE_SIZE as usize;
    for chunk in pending.chunks(batch_size) {
        let decoded = parallel_map_bounded(chunk, |&(_, item_id, ref path, is_video, _)| {
            decode_and_preprocess_ccip(path, item_id, is_video)
        });
        let mut valid_meta: Vec<(usize, &'static str, Option<&str>)> =
            Vec::with_capacity(chunk.len());
        let mut valid_tensors: Vec<Vec<f32>> = Vec::with_capacity(chunk.len());
        for ((orig_idx, _, _, _, cache_key), res) in chunk.iter().zip(decoded) {
            match res {
                Ok((tensor, src)) => {
                    valid_meta.push((*orig_idx, src, cache_key.as_deref()));
                    valid_tensors.push(tensor);
                }
                Err(err) => {
                    results[*orig_idx] = Some(Err(err));
                }
            }
        }
        if valid_tensors.is_empty() {
            continue;
        }
        let batch_res = with_session(|sess| {
            sess.run_f32_batch(
                valid_tensors.len(),
                [3, sz, sz],
                valid_tensors,
                EMBEDDING_DIM,
                "ccip",
            )
        });
        match batch_res {
            Ok(raw_vecs) if raw_vecs.len() == valid_meta.len() => {
                for ((orig_idx, src, cache_key), raw) in valid_meta.into_iter().zip(raw_vecs) {
                    match l2_normalize(raw) {
                        Ok(emb) => {
                            if let Some(key) = cache_key {
                                MEDIA_EMBEDDING_CACHE.insert(key.to_string(), (emb.clone(), src));
                            }
                            results[orig_idx] = Some(Ok(emb));
                        }
                        Err(err) => {
                            results[orig_idx] = Some(Err(err));
                        }
                    }
                }
            }
            Ok(raw_vecs) => {
                let msg = format!(
                    "ccip batch returned {} outputs for {} inputs",
                    raw_vecs.len(),
                    valid_meta.len()
                );
                for (orig_idx, _, _) in valid_meta {
                    results[orig_idx] = Some(Err(anyhow!("{msg}")));
                }
            }
            Err(err) => {
                let msg = format!("{err:#}");
                for (orig_idx, _, _) in valid_meta {
                    results[orig_idx] = Some(Err(anyhow!("{msg}")));
                }
            }
        }
    }

    for (leader_idx, followers) in dup_targets {
        for follower_idx in followers {
            let cloned = match results[leader_idx].as_ref() {
                Some(Ok(vec)) => Ok(vec.clone()),
                Some(Err(err)) => Err(anyhow!("{err:#}")),
                None => Err(anyhow!("duplicate embedding target missing")),
            };
            results[follower_idx] = Some(cloned);
        }
    }

    results
        .into_iter()
        .map(|r| r.unwrap_or_else(|| Err(anyhow!("embedding slot missing"))))
        .collect()
}

pub(crate) fn pack_embedding_blob(vec: &[f32]) -> Result<Vec<u8>> {
    if vec.len() != EMBEDDING_DIM {
        return Err(anyhow!("embedding dim {} != {EMBEDDING_DIM}", vec.len()));
    }
    let (mut sum_sq, mut out) = (0.0f32, Vec::with_capacity(EMBEDDING_DIM * 4));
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
    (
        character_model_repo_id(),
        character_model_variant(),
        character_model_file(),
    )
}

pub(crate) fn decode_f32_embedding(
    blob: &[u8],
    dim: i64,
    exact_len: bool,
    normalize: bool,
) -> Option<Vec<f32>> {
    let need = usize::try_from(dim)
        .ok()
        .filter(|&d| d > 0)?
        .checked_mul(4)?;
    if (exact_len && blob.len() != need) || (!exact_len && blob.len() < need) {
        return None;
    }
    let (mut out, mut sum_sq) = (Vec::with_capacity(dim as usize), 0.0f32);
    for chunk in blob[..need].as_chunks::<4>().0 {
        let v = f32::from_le_bytes(*chunk);
        if !v.is_finite() {
            return None;
        }
        sum_sq += v * v;
        out.push(v);
    }
    (sum_sq >= 1e-12)
        .then(|| {
            if normalize {
                l2_normalize(out).ok()
            } else {
                Some(out)
            }
        })
        .flatten()
}

pub(crate) fn parse_embedding_blob(blob: &[u8], dim: i64) -> Option<Vec<f32>> {
    (dim as usize == EMBEDDING_DIM)
        .then(|| decode_f32_embedding(blob, dim, false, true))
        .flatten()
}

#[derive(Clone)]
pub(crate) struct RefMeta {
    character_id: i64,
    character_name: String,
    reference_id: i64,
    item_id: Option<i64>,
    vector: Vec<f32>,
}

struct CachedRefIndex {
    refs: Arc<[RefMeta]>,
    csls_rt: OnceLock<Arc<[f32]>>,
}

impl CachedRefIndex {
    fn new(refs: Arc<[RefMeta]>) -> Self {
        Self {
            refs,
            csls_rt: OnceLock::new(),
        }
    }

    fn csls_hubness(&self) -> Arc<[f32]> {
        Arc::clone(
            self.csls_rt
                .get_or_init(|| Arc::from(compute_csls_rt(&self.refs, CSLS_NEIGHBOR_K))),
        )
    }
}

type ReferenceIndexCache = Mutex<Option<(String, Arc<CachedRefIndex>)>>;
static REFERENCE_INDEX_CACHE: OnceLock<ReferenceIndexCache> = OnceLock::new();

fn reference_index_cache_slot() -> &'static ReferenceIndexCache {
    REFERENCE_INDEX_CACHE.get_or_init(|| Mutex::new(None))
}

/// Compute per-reference cross-character local neighborhood mean similarity `r_T(y)`
/// over the top-`k` nearest verified references belonging to other characters.
fn compute_csls_rt(refs: &[RefMeta], k: usize) -> Vec<f32> {
    let n = refs.len();
    if n == 0 || k == 0 {
        return vec![0.0; n];
    }
    let mut rt = vec![0.0f32; n];
    let mut sims = Vec::with_capacity(n.saturating_sub(1));
    for (i, ri) in refs.iter().enumerate() {
        sims.clear();
        for (j, rj) in refs.iter().enumerate() {
            if i != j && ri.character_id != rj.character_id {
                sims.push(dot(&ri.vector, &rj.vector));
            }
        }
        if sims.is_empty() {
            continue;
        }
        let take = k.min(sims.len());
        if take < sims.len() {
            sims.select_nth_unstable_by(take - 1, |a, b| b.total_cmp(a));
        }
        let sum: f32 = sims[..take].iter().copied().sum();
        rt[i] = sum / take as f32;
    }
    rt
}

fn reference_table_signature(conn: &Connection) -> Result<String> {
    let ref_sig: String = conn.prepare_cached(
        "SELECT COUNT(*) || ':' || COALESCE(MAX(id), 0) || ':' || COALESCE(MAX(COALESCE(item_id, 0)), 0)
             || ':' || COALESCE(SUM(COALESCE(item_id, 0)), 0)
             || ':' || COALESCE(SUM(CASE WHEN COALESCE(verified, 1) = 1 THEN 1 ELSE 0 END), 0)
             || ':' || COALESCE(SUM(CASE WHEN COALESCE(verified, 1) = 1 THEN id ELSE 0 END), 0)
         FROM character_references",
    )?.query_row([], |r| r.get(0))?;
    let mut hasher = blake3::Hasher::new();
    for (id, name) in query_all(
        conn,
        "SELECT id, name FROM characters ORDER BY id",
        [],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
    )? {
        hasher.update(&id.to_le_bytes());
        hasher.update(&(name.len() as u64).to_le_bytes());
        hasher.update(name.as_bytes());
    }
    let (repo, variant, file) = embedding_model_meta();
    let legacy = u8::from(env_bool("CHARACTER_EMBEDDING_LEGACY_FALLBACK", false));
    Ok(format!(
        "{ref_sig}|{}|{repo}|{variant}|{file}|{legacy}",
        hasher.finalize().to_hex()
    ))
}

fn query_ref_metas<P: rusqlite::Params>(
    conn: &Connection,
    filter: &str,
    p: P,
) -> Result<Vec<RefMeta>> {
    let sql = format!(
        "SELECT cr.id, cr.character_id, c.name, cr.item_id, cr.embedding, cr.embedding_dim
         FROM character_references cr JOIN characters c ON c.id = cr.character_id
         WHERE cr.embedding IS NOT NULL AND cr.embedding_dim = ?1 AND COALESCE(cr.verified, 1) = 1 {filter}"
    );
    Ok(query_all(conn, &sql, p, |r| {
        let (blob, dim): (Vec<u8>, i64) = (r.get(4)?, r.get(5)?);
        Ok(parse_embedding_blob(&blob, dim).map(|vector| RefMeta {
            reference_id: r.get(0).unwrap_or(0),
            character_id: r.get(1).unwrap_or(0),
            character_name: r.get(2).unwrap_or_default(),
            item_id: r.get(3).unwrap_or(None),
            vector,
        }))
    })?
    .into_iter()
    .flatten()
    .collect())
}

fn load_cached_ref_index(conn: &Connection) -> Result<Arc<CachedRefIndex>> {
    let signature = reference_table_signature(conn)?;
    let cache_key = conn
        .path()
        .map(|p| format!("{}|{signature}", p.replace('\\', "/")));
    if let Some(ref key) = cache_key {
        if let Some((k, cached)) = lock_unpoison(reference_index_cache_slot()).as_ref() {
            if k == key {
                return Ok(Arc::clone(cached));
            }
        }
    }
    let (repo, variant, file) = embedding_model_meta();
    let mut out = query_ref_metas(
        conn,
        "AND cr.embedding_model_variant = ?3
         AND (cr.embedding_model_file = ?4 OR cr.embedding_model_file = '' OR cr.embedding_model_file IS NULL OR cr.embedding_model_repo_id = ?2)",
        params![EMBEDDING_DIM as i64, repo, variant, file],
    )?;
    if out.is_empty() {
        if !env_bool("CHARACTER_EMBEDDING_LEGACY_FALLBACK", false) {
            return Ok(Arc::new(CachedRefIndex::new(Arc::from(out))));
        }
        out = query_ref_metas(conn, "", params![EMBEDDING_DIM as i64])?;
    }
    out.sort_unstable_by_key(|r| (r.character_id, r.reference_id));
    let cached = Arc::new(CachedRefIndex::new(Arc::from(out)));
    if let Some(key) = cache_key {
        *lock_unpoison(reference_index_cache_slot()) = Some((key, Arc::clone(&cached)));
    }
    Ok(cached)
}

pub(crate) fn load_index_vectors(conn: &Connection) -> Result<Arc<[RefMeta]>> {
    Ok(Arc::clone(&load_cached_ref_index(conn)?.refs))
}

fn for_each_character_best_scored<'a>(
    query: &[f32],
    refs: &'a [RefMeta],
    csls_rt: Option<&[f32]>,
    mut visit: impl FnMut(f32, f32, Option<f32>, &'a RefMeta),
) {
    if refs.is_empty() {
        return;
    }
    let score_at = |idx: usize, r: &RefMeta| -> (f32, f32, Option<f32>) {
        let raw = dot(query, &r.vector);
        match csls_rt.and_then(|arr| arr.get(idx).copied()) {
            Some(rt) => (2.0 * raw - rt, raw, Some(rt)),
            None => (raw, raw, None),
        }
    };
    if refs
        .windows(2)
        .all(|w| w[0].character_id <= w[1].character_id)
    {
        let (s0, raw0, rt0) = score_at(0, &refs[0]);
        let mut best = (s0, raw0, rt0, &refs[0]);
        for (idx, r) in refs.iter().enumerate().skip(1) {
            let (score, raw, rt) = score_at(idx, r);
            if r.character_id != best.3.character_id {
                visit(best.0, best.1, best.2, best.3);
                best = (score, raw, rt, r);
            } else if score > best.0 {
                best = (score, raw, rt, r);
            }
        }
        visit(best.0, best.1, best.2, best.3);
    } else {
        let mut best: HashMap<i64, (f32, f32, Option<f32>, &'a RefMeta)> =
            HashMap::with_capacity(refs.len().min(256));
        for (idx, r) in refs.iter().enumerate() {
            let (score, raw, rt) = score_at(idx, r);
            best.entry(r.character_id)
                .and_modify(|e| {
                    if score > e.0 {
                        *e = (score, raw, rt, r);
                    }
                })
                .or_insert((score, raw, rt, r));
        }
        for (score, raw, rt, r) in best.into_values() {
            visit(score, raw, rt, r);
        }
    }
}

pub(crate) fn rank_characters_top2<'a>(
    query: &[f32],
    refs: &'a [RefMeta],
) -> (Option<(f32, &'a str)>, Option<f32>) {
    let (mut top1, mut top2): (Option<(f32, &'a RefMeta)>, Option<f32>) = (None, None);
    for_each_character_best_scored(query, refs, None, |score, _raw, _rt, r| match top1 {
        None => top1 = Some((score, r)),
        Some((best, _)) if score > best => {
            top2 = Some(best);
            top1 = Some((score, r));
        }
        _ if top2.is_none_or(|second| score > second) => top2 = Some(score),
        _ => {}
    });
    (top1.map(|(s, r)| (s, r.character_name.as_str())), top2)
}

fn rank_characters_with_csls(
    query: &[f32],
    refs: &[RefMeta],
    top_k: usize,
    csls_rt: Option<&[f32]>,
) -> Vec<Value> {
    if refs.is_empty() || top_k == 0 {
        return Vec::new();
    }
    let mut ranked = Vec::with_capacity(refs.len().min(128));
    for_each_character_best_scored(query, refs, csls_rt, |score, raw, rt, r| {
        ranked.push((score, raw, rt, r))
    });
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
    ranked.truncate(top_k);
    ranked
        .into_iter()
        .map(|(score, raw, rt, r)| {
            let mut obj = json!({
                "character_id": r.character_id, "character_name": r.character_name,
                "score": score, "raw_score": raw,
                "matched_ref_id": r.reference_id, "matched_ref_item_id": r.item_id,
            });
            if let Some(hub) = rt {
                obj["csls_rt"] = json!(hub);
            }
            obj
        })
        .collect()
}

/// Strictly read-only diagnostic returning cross-character verified reference pairs
/// whose cosine similarity meets or exceeds `min_similarity`, sorted descending.
pub fn find_duplicate_character_references(
    conn: &Connection,
    min_similarity: Option<f32>,
    limit: Option<usize>,
) -> Result<Value> {
    let min_sim = min_similarity
        .unwrap_or(DEFAULT_DUP_MIN_SIMILARITY)
        .clamp(0.0, 1.0);
    let max_pairs = limit.unwrap_or(DEFAULT_DUP_LIMIT).clamp(1, MAX_DUP_LIMIT);
    let refs = load_index_vectors(conn)?;
    let mut pairs: Vec<(f32, &RefMeta, &RefMeta)> = Vec::new();
    for i in 0..refs.len() {
        for j in (i + 1)..refs.len() {
            if refs[i].character_id == refs[j].character_id {
                continue;
            }
            let sim = dot(&refs[i].vector, &refs[j].vector);
            if sim.is_finite() && sim >= min_sim {
                pairs.push((sim, &refs[i], &refs[j]));
            }
        }
    }
    pairs.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.reference_id.cmp(&b.1.reference_id))
            .then_with(|| a.2.reference_id.cmp(&b.2.reference_id))
    });
    let total_pairs = pairs.len();
    let round4 = |v: f32| ((v as f64) * 10000.0).round() / 10000.0;
    let serialized: Vec<Value> = pairs
        .into_iter()
        .take(max_pairs)
        .map(|(sim, a, b)| {
            json!({
                "similarity": round4(sim),
                "ref_a": {
                    "reference_id": a.reference_id,
                    "character_id": a.character_id,
                    "character_name": a.character_name,
                    "item_id": a.item_id,
                },
                "ref_b": {
                    "reference_id": b.reference_id,
                    "character_id": b.character_id,
                    "character_name": b.character_name,
                    "item_id": b.item_id,
                },
            })
        })
        .collect();
    Ok(json!({
        "min_similarity": round4(min_sim),
        "indexed_references": refs.len(),
        "total_pairs_found": total_pairs,
        "limit": max_pairs,
        "pairs": serialized,
    }))
}

pub fn recognize_character_native(conn: &Connection, item_id: i64, top_k: i64) -> Result<Value> {
    recognize_character_native_with_roots_and_scoring(
        conn,
        &env_media_roots(),
        item_id,
        top_k,
        None,
    )
}

pub fn recognize_character_native_with_roots(
    conn: &Connection,
    roots: &MediaRoots,
    item_id: i64,
    top_k: i64,
) -> Result<Value> {
    recognize_character_native_with_roots_and_scoring(conn, roots, item_id, top_k, None)
}

pub fn recognize_character_native_with_roots_and_scoring(
    conn: &Connection,
    roots: &MediaRoots,
    item_id: i64,
    top_k: i64,
    scoring_mode: Option<&str>,
) -> Result<Value> {
    if !env_bool("CHARACTER_RECOGNITION_ENABLED", true) {
        return Ok(json!({
            "item_id": item_id, "status": "unavailable", "reason": "disabled",
            "character": null, "predictions": [], "backend": "rust-primary",
        }));
    }
    let mode = ScoringMode::parse_opt(scoring_mode)?;
    let top_k = top_k.clamp(1, 20) as usize;
    let started = Instant::now();
    let (query, _path, _name, image_source) = embed_item_with_roots(conn, roots, item_id)?;
    let index = load_cached_ref_index(conn)?;
    let ref_count = index.refs.len();
    let csls_rt = match mode {
        ScoringMode::Raw => None,
        ScoringMode::Csls => Some(index.csls_hubness()),
    };
    let decision = rank_characters_with_csls(&query, &index.refs, top_k.max(2), csls_rt.as_deref());
    let mut runtime = json!({
        "backend": "onnxruntime", "provider": active_provider(),
        "active_device": active_device(), "duration_ms": started.elapsed().as_millis() as u64,
        "indexed_references": ref_count,
        "model_path": character_model_path().display().to_string(),
        "image_source": image_source,
        "scoring_mode": mode.as_str(),
    });
    if decision.is_empty() {
        return Ok(json!({
            "item_id": item_id, "status": "unknown", "reason": "no_references",
            "character": null, "predictions": [], "backend": "rust-primary", "runtime": runtime,
        }));
    }

    let top_score = decision[0]["score"].as_f64().unwrap_or(0.0) as f32;
    let second_score = decision
        .get(1)
        .and_then(|v| v["score"].as_f64())
        .unwrap_or(0.0) as f32;
    let gap = top_score - second_score;
    let (thr, mg) = (threshold(), min_gap());
    let (status, character_id, reason) = if top_score >= thr && gap >= mg {
        ("accepted", decision[0]["character_id"].as_i64(), "")
    } else if top_score >= thr * 0.8 {
        (
            "needs_review",
            decision[0]["character_id"].as_i64(),
            if gap < mg { "low_gap" } else { "low_score" },
        )
    } else {
        ("unknown", None, "below_threshold")
    };
    let effective_cid = character_id.filter(|_| status != "unknown");
    let character = match effective_cid {
        Some(id) => query_opt(
            conn,
            "SELECT id, name, created_at FROM characters WHERE id=?",
            params![id],
            |r| {
                Ok(
                    json!({ "id": r.get::<_, i64>(0)?, "name": r.get::<_, String>(1)?, "created_at": r.get::<_, Option<f64>>(2)? }),
                )
            },
        )?,
        None => None,
    };

    let persist = || {
        conn.execute(
            "INSERT INTO character_recognition_results
             (item_id, character_id, status, top_score, second_score, gap, threshold, reference_count, checked_at, error)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,strftime('%s','now'),?9)
             ON CONFLICT(item_id) DO UPDATE SET
               character_id=excluded.character_id, status=excluded.status,
               top_score=excluded.top_score, second_score=excluded.second_score,
               gap=excluded.gap, threshold=excluded.threshold,
               reference_count=excluded.reference_count, checked_at=excluded.checked_at, error=excluded.error",
            params![item_id, effective_cid, status, top_score as f64, second_score as f64, gap as f64, thr as f64, ref_count as i64, reason],
        )
    };
    if let Err(err) = persist() {
        if err.to_string().contains("no such table") {
            let _ = conn.execute(CREATE_RECOGNITION_RESULTS_SQL, []);
            let _ = persist();
        }
    }

    extend_json_object(&mut runtime, json!({ "threshold": thr, "min_gap": mg }));
    Ok(json!({
        "item_id": item_id, "status": status, "reason": reason, "character": character,
        "predictions": decision.into_iter().take(top_k).collect::<Vec<_>>(),
        "runtime": runtime, "backend": "rust-primary",
    }))
}

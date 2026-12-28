//! Unified model, inference runtime configuration, and shared ML/SQLite helpers.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use image::ImageDecoder;
use rusqlite::types::FromSql;
use rusqlite::{Connection, OptionalExtension, Params, Row};
use serde_json::Value;

use crate::ml_embeddings_store::{global_ml_slot_coordinator, MlModelSlot, MlSlotLease};

pub const CCIP_REPO_ID: &str = "deepghs/ccip_onnx";
pub const CCIP_VARIANT: &str = "ccip-caformer_b36-24";
pub const CCIP_FILE: &str = "model_feat.onnx";

pub const WD14_DEFAULT_MODEL_ID: &str = "wd14-onnx";
pub const WD14_DEFAULT_MODEL_FILE: &str = "model.onnx";
pub const WD14_DEFAULT_TAGS_FILE: &str = "selected_tags.csv";
pub const WD14_DEFAULT_GENERAL_THRESHOLD: f32 = 0.35;
pub const WD14_DEFAULT_CHARACTER_THRESHOLD: f32 = 0.85;
pub const DEFAULT_ML_MODEL_IDLE_TIMEOUT_SECONDS: u64 = 600;
pub(crate) const DEFAULT_MAX_SOURCE_PIXELS: u64 = 89_478_485;

pub(crate) fn trim_non_empty(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

pub(crate) fn non_empty_env(key: &str) -> Option<String> {
    trim_non_empty(std::env::var(key).ok().as_deref())
}

fn env_or(key: &str, default: &str) -> String {
    non_empty_env(key).unwrap_or_else(|| default.to_string())
}

pub(crate) fn env_parse<T: FromStr>(key: &str) -> Option<T> {
    std::env::var(key).ok().and_then(|v| v.trim().parse().ok())
}

pub(crate) fn env_bool(key: &str, default: bool) -> bool {
    std::env::var(key)
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(default)
}

pub(crate) fn env_f32(key: &str, default: f32) -> f32 {
    env_parse(key).unwrap_or(default)
}

pub(crate) fn env_i64_nonneg(key: &str, default: i64) -> i64 {
    env_parse::<i64>(key).filter(|&v| v >= 0).unwrap_or(default)
}

fn env_f32_clamped(key: &str, default: f32) -> f32 {
    env_parse::<f32>(key)
        .filter(|v| v.is_finite())
        .unwrap_or(default)
        .clamp(0.01, 1.0)
}

fn model_subdir(override_key: &str, subdir: &str, default_dir: &str) -> PathBuf {
    non_empty_env(override_key)
        .or_else(|| non_empty_env("MODEL_CACHE_ROOT").map(|r| format!("{r}/{subdir}")))
        .map_or_else(|| PathBuf::from(default_dir), PathBuf::from)
}

macro_rules! env_fns {
    ($($name:ident => $ret:ty : $body:expr),* $(,)?) => {
        $(pub fn $name() -> $ret { $body })*
    };
}

env_fns! {
    requested_provider_raw => String : env_or("CHARACTER_RECOGNITION_PROVIDER", "auto"),
    character_model_repo_id => String : env_or("CHARACTER_MODEL_REPO_ID", CCIP_REPO_ID),
    character_model_variant => String : env_or("CHARACTER_MODEL_VARIANT", CCIP_VARIANT),
    character_model_file => String : env_or("CHARACTER_MODEL_FILE", CCIP_FILE),
    openvino_device_type => String : env_or("CHARACTER_OPENVINO_DEVICE", "GPU"),
    openvino_cache_dir => Option<String> : non_empty_env("CHARACTER_OPENVINO_CACHE_DIR"),
    want_cuda => bool : matches!(requested_provider().as_str(), "auto" | "cuda"),
    want_openvino => bool : matches!(requested_provider().as_str(), "auto" | "openvino"),
    force_cpu_only => bool : requested_provider() == "cpu",
    is_default_model_config => bool : character_model_repo_id() == CCIP_REPO_ID && character_model_variant() == CCIP_VARIANT && character_model_file() == CCIP_FILE,
    character_model_dir => PathBuf : model_subdir("CHARACTER_MODEL_DIR", "character", "data/models/character"),
    character_model_path => PathBuf : character_model_dir().join(character_model_variant()).join(character_model_file()),
    model_idle_timeout_seconds => u64 : env_parse("CHARACTER_MODEL_IDLE_TIMEOUT_SECONDS").unwrap_or(DEFAULT_ML_MODEL_IDLE_TIMEOUT_SECONDS),
    wd14_tagging_enabled => bool : env_bool("WD14_TAGGING_ENABLED", false),
    wd14_model_dir => PathBuf : model_subdir("WD14_MODEL_DIR", "wd14", "models/wd14"),
    wd14_model_file => String : env_or("WD14_MODEL_FILE", WD14_DEFAULT_MODEL_FILE),
    wd14_tags_file => String : env_or("WD14_TAGS_FILE", WD14_DEFAULT_TAGS_FILE),
    wd14_model_id => String : env_or("WD14_MODEL_ID", WD14_DEFAULT_MODEL_ID),
    wd14_model_path => PathBuf : wd14_model_dir().join(wd14_model_file()),
    wd14_tags_path => PathBuf : wd14_model_dir().join(wd14_tags_file()),
    wd14_general_threshold => f32 : env_f32_clamped("WD14_GENERAL_THRESHOLD", WD14_DEFAULT_GENERAL_THRESHOLD),
    wd14_character_threshold => f32 : env_f32_clamped("WD14_CHARACTER_THRESHOLD", WD14_DEFAULT_CHARACTER_THRESHOLD),
}

/// Normalized requested provider: `auto | cuda | openvino | cpu | <custom>`
pub fn requested_provider() -> String {
    match requested_provider_raw().to_ascii_lowercase().as_str() {
        "" | "auto" => "auto".into(),
        "cuda" | "nvidia" | "cudaexecutionprovider" => "cuda".into(),
        // `gpu` is the historical alias for OpenVINO GPU (never CUDA).
        "openvino" | "intel" | "gpu" | "openvinoexecutionprovider" => "openvino".into(),
        "cpu" | "cpuexecutionprovider" => "cpu".into(),
        other => other.into(),
    }
}

pub fn allow_cpu_fallback() -> bool {
    [
        "CHARACTER_ALLOW_CPU_FALLBACK",
        "CHARACTER_OPENVINO_ALLOW_CPU_FALLBACK",
    ]
    .into_iter()
    .find(|k| std::env::var(k).is_ok())
    .is_none_or(|k| env_bool(k, false))
}

pub fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn utc_now_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub(crate) fn sql_placeholders(n: usize) -> String {
    std::iter::repeat_n("?", n).collect::<Vec<_>>().join(",")
}

pub(crate) fn escape_like_literal(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

pub(crate) fn query_all<T, P: Params>(
    conn: &Connection,
    sql: &str,
    params: P,
    map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    conn.prepare(sql)?.query_map(params, map)?.collect()
}

pub(crate) fn query_all_cached<T, P: Params>(
    conn: &Connection,
    sql: &str,
    params: P,
    map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    conn.prepare_cached(sql)?.query_map(params, map)?.collect()
}

pub(crate) fn query_opt<T, P: Params>(
    conn: &Connection,
    sql: &str,
    params: P,
    map: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Option<T>> {
    conn.query_row(sql, params, map).optional()
}

pub(crate) fn query_opt_val<T: FromSql, P: Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> rusqlite::Result<Option<T>> {
    conn.query_row(sql, params, |r| r.get(0)).optional()
}

pub(crate) fn query_i64<P: Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> rusqlite::Result<i64> {
    conn.query_row(sql, params, |r| r.get(0))
}

pub(crate) use crate::db::in_immediate_tx;

pub(crate) fn json_i64_vec(v: &Value, key: &str) -> Vec<i64> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

pub fn extend_json_object(dst: &mut Value, extra: Value) {
    if let (Some(d), Some(e)) = (dst.as_object_mut(), extra.as_object()) {
        d.extend(e.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
}

pub(crate) fn table_has_column(conn: &Connection, table: &str, col: &str) -> Result<bool> {
    let cols = query_all(conn, &format!("PRAGMA table_info({table})"), [], |r| {
        r.get::<_, String>(1)
    })
    .with_context(|| format!("inspect {table} schema"))?;
    Ok(cols.iter().any(|c| c.eq_ignore_ascii_case(col)))
}

pub(crate) fn table_has_column_or_false(conn: &Connection, table: &str, col: &str) -> bool {
    table_has_column(conn, table, col).unwrap_or(false)
}

pub(crate) fn items_mtime_size_exprs(conn: &Connection, pfx: &str) -> (String, String) {
    let expr = |col, sql| {
        if table_has_column_or_false(conn, "items", col) {
            sql
        } else {
            "0".into()
        }
    };
    (
        expr(
            "file_mtime",
            format!("CAST(COALESCE({pfx}file_mtime, 0) AS INTEGER)"),
        ),
        expr("file_size", format!("COALESCE({pfx}file_size, 0)")),
    )
}

#[derive(Default)]
pub(crate) struct SqlWhere {
    pub(crate) parts: Vec<String>,
    pub(crate) bind: Vec<rusqlite::types::Value>,
}

impl SqlWhere {
    pub(crate) fn push(&mut self, clause: impl Into<String>) {
        self.parts.push(clause.into());
    }
    pub(crate) fn push_bind(&mut self, clause: &str, v: impl Into<rusqlite::types::Value>) {
        self.parts.push(clause.into());
        self.bind.push(v.into());
    }
    pub(crate) fn push_opt(&mut self, clause: &str, v: Option<impl Into<rusqlite::types::Value>>) {
        if let Some(val) = v {
            self.push_bind(clause, val);
        }
    }
    pub(crate) fn clause(&self) -> String {
        if self.parts.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", self.parts.join(" AND "))
        }
    }
    pub(crate) fn params(
        &self,
    ) -> rusqlite::ParamsFromIter<std::slice::Iter<'_, rusqlite::types::Value>> {
        rusqlite::params_from_iter(self.bind.iter())
    }
}

pub(crate) fn max_source_pixels() -> u64 {
    env_parse("IMAGE_PREVIEW_MAX_SOURCE_PIXELS").unwrap_or(DEFAULT_MAX_SOURCE_PIXELS)
}

pub(crate) fn decode_image_with_limits(
    path: &Path,
    max_pixels: u64,
) -> Result<image::DynamicImage> {
    let mut reader = image::ImageReader::open(path)
        .with_context(|| format!("open image {}", path.display()))?
        .with_guessed_format()
        .with_context(|| format!("identify image format {}", path.display()))?;
    if max_pixels > 0 {
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(max_pixels.saturating_mul(4));
        reader.limits(limits);
    }
    let decoder = reader
        .into_decoder()
        .with_context(|| format!("decode dimensions {}", path.display()))?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 {
        return Err(anyhow!("invalid image dimensions"));
    }
    if max_pixels > 0 && (w as u64).saturating_mul(h as u64) > max_pixels {
        return Err(anyhow!(
            "image dimensions {w}x{h} exceed pixel limit ({max_pixels})"
        ));
    }
    image::DynamicImage::from_decoder(decoder)
        .with_context(|| format!("decode image {}", path.display()))
}

pub(crate) struct ModelSessionSlot<T> {
    pub(crate) session: Option<Result<T, String>>,
    pub(crate) last_used: Option<Instant>,
}

impl<T> Default for ModelSessionSlot<T> {
    fn default() -> Self {
        Self {
            session: None,
            last_used: None,
        }
    }
}

impl<T> ModelSessionSlot<T> {
    pub(crate) fn clear(&mut self) -> bool {
        let had = self.session.is_some();
        self.session = None;
        self.last_used = None;
        had
    }

    pub(crate) fn unload_if_idle(&mut self, now: Instant, timeout: Duration) -> bool {
        let idle = self
            .last_used
            .is_some_and(|t| now.saturating_duration_since(t) >= timeout);
        !timeout.is_zero() && self.session.is_some() && idle && self.clear()
    }

    pub(crate) fn run_with<R>(
        &mut self,
        f: impl FnOnce(&mut T) -> Result<R>,
        uninit_err: &str,
    ) -> Result<R> {
        match self.session.as_mut() {
            Some(Ok(sess)) => {
                let res = f(sess);
                self.last_used = Some(Instant::now());
                res
            }
            Some(Err(err)) => Err(anyhow!("{err}")),
            None => Err(anyhow!("{uninit_err}")),
        }
    }
}

pub(crate) fn acquire_registered_slot(
    registered: &'static OnceLock<()>,
    slot: MlModelSlot,
    unloader: fn(),
) -> MlSlotLease<'static> {
    registered.get_or_init(|| global_ml_slot_coordinator().register_unloader(slot, unloader));
    global_ml_slot_coordinator().acquire(slot)
}

pub(crate) fn unload_model_session<T>(
    slot: &Mutex<ModelSessionSlot<T>>,
    ml_slot: MlModelSlot,
    label: &str,
) {
    if lock_unpoison(slot).clear() {
        log_info!("gallery-accel: unloaded {label} session");
    }
    global_ml_slot_coordinator().mark_idle_if(ml_slot);
}

pub(crate) fn spawn_session_idle_unloader<T: Send + 'static>(
    started: &'static OnceLock<()>,
    slot: &'static Mutex<ModelSessionSlot<T>>,
    ml_slot: MlModelSlot,
    thread_name: &'static str,
    model_label: &'static str,
) {
    let timeout = Duration::from_secs(model_idle_timeout_seconds());
    if timeout.is_zero() {
        return;
    }
    started.get_or_init(|| {
        let interval = timeout.min(Duration::from_secs(60));
        if let Err(err) = std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || loop {
                std::thread::sleep(interval);
                if lock_unpoison(slot).unload_if_idle(Instant::now(), timeout) {
                    global_ml_slot_coordinator().mark_idle_if(ml_slot);
                    log_info!(
                        "gallery-accel: unloaded {model_label} after {} idle seconds",
                        timeout.as_secs()
                    );
                }
            })
        {
            log_error!("gallery-accel: failed to start {model_label} idle unloader: {err}");
        }
    });
}

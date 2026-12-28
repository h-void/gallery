//! Optional single-slot WD14 ONNX general image tagger & content rater.
//!
//! Hard invariants:
//! - Disabled by default; shares the single ONNX slot with CCIP via `MlSlotCoordinator`.
//! - Writes strictly to `item_auto_tags` and `item_content_ratings`, never `tags`/`item_tags`.
//! - Never overwrites `item_content_ratings` when `manual_override = 1`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, Rgb, RgbImage};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::character_ccip::{
    build_ort_session_for_model, ml_inference_batch_size, parallel_map_bounded, OrtSession,
};
use crate::media_roots::{authorized_media_path, MediaRoots};
use crate::ml_embeddings_store::{global_ml_slot_coordinator, MlModelSlot};
use crate::model_config::{
    acquire_registered_slot, decode_image_with_limits, extend_json_object, in_immediate_tx,
    lock_unpoison, max_source_pixels, model_idle_timeout_seconds, query_all, query_all_cached,
    query_i64, query_opt, query_opt_val, spawn_session_idle_unloader, sql_placeholders,
    unload_model_session, utc_now_iso, wd14_character_threshold, wd14_general_threshold,
    wd14_model_dir, wd14_model_file, wd14_model_id, wd14_model_path, wd14_tagging_enabled,
    wd14_tags_file, wd14_tags_path, ModelSessionSlot, SqlWhere,
};
use crate::sfw_filter::{ensure_ai_sfw_tables, normalize_rating, table_exists};

pub const KEY_WD14_SETTINGS: &str = "wd14_settings_v1";
pub const WD14_IMAGE_SIZE: u32 = 448;
pub const WD14_INPUT_SHAPE_NHWC: [usize; 4] = [1, 448, 448, 3];
pub const WD14_INPUT_LEN: usize = 448 * 448 * 3;
pub const DEFAULT_WD14_MAX_TAGS: usize = 64;
pub const MAX_WD14_BATCH_LIMIT: usize = 200;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Wd14Settings {
    pub enabled: bool,
    pub general_threshold: f32,
    pub character_threshold: f32,
    pub max_tags_per_item: usize,
}

impl Default for Wd14Settings {
    fn default() -> Self {
        Self {
            enabled: wd14_tagging_enabled(),
            general_threshold: wd14_general_threshold(),
            character_threshold: wd14_character_threshold(),
            max_tags_per_item: DEFAULT_WD14_MAX_TAGS,
        }
    }
}

impl Wd14Settings {
    pub fn sanitize(mut self) -> Self {
        let clamp =
            |v: f32, def: fn() -> f32| if v.is_finite() { v } else { def() }.clamp(0.01, 1.0);
        self.general_threshold = clamp(self.general_threshold, wd14_general_threshold);
        self.character_threshold = clamp(self.character_threshold, wd14_character_threshold);
        self.max_tags_per_item = self.max_tags_per_item.clamp(1, 500);
        self
    }
}

pub fn load_wd14_settings(conn: &Connection) -> Result<Wd14Settings> {
    let raw: Option<String> = match query_opt_val(
        conn,
        "SELECT value FROM app_settings WHERE key = ?1",
        params![KEY_WD14_SETTINGS],
    ) {
        Ok(val) => val,
        Err(rusqlite::Error::SqliteFailure(_, Some(ref m))) if m.contains("no such table") => {
            return Ok(Wd14Settings::default())
        }
        Err(err) => return Err(err.into()),
    };
    Ok(raw
        .and_then(|s| serde_json::from_str::<Wd14Settings>(&s).ok())
        .unwrap_or_default()
        .sanitize())
}

pub fn save_wd14_settings(conn: &Connection, settings: &Wd14Settings) -> Result<Wd14Settings> {
    ensure_ai_sfw_tables(conn)?;
    let clean = settings.clone().sanitize();
    conn.execute(
        "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, strftime('%s','now'))
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![KEY_WD14_SETTINGS, serde_json::to_string(&clean)?],
    )?;
    if !clean.enabled {
        unload_wd14_session();
    }
    Ok(clean)
}

pub fn merge_wd14_settings_update(
    existing: &Wd14Settings,
    patch: &Value,
) -> std::result::Result<Wd14Settings, String> {
    let obj = patch
        .as_object()
        .ok_or("WD14 settings payload must be a JSON object")?;
    let mut next = existing.clone();
    if let Some(val) = obj.get("enabled") {
        next.enabled = val.as_bool().ok_or("enabled must be a boolean")?;
    }
    for (k, dst) in [
        ("general_threshold", &mut next.general_threshold),
        ("character_threshold", &mut next.character_threshold),
    ] {
        if let Some(val) = obj.get(k) {
            let f = val
                .as_f64()
                .ok_or_else(|| format!("{k} must be a number"))?;
            if !f.is_finite() || !(0.01..=1.0).contains(&f) {
                return Err(format!("{k} must be within 0.01..=1.0"));
            }
            *dst = f as f32;
        }
    }
    if let Some(val) = obj.get("max_tags_per_item") {
        let n = val
            .as_u64()
            .ok_or("max_tags_per_item must be a positive integer")?;
        if !(1..=500).contains(&n) {
            return Err("max_tags_per_item must be within 1..=500".into());
        }
        next.max_tags_per_item = n as usize;
    }
    Ok(next.sanitize())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wd14TagCategory {
    Rating,
    General,
    Character,
    Other(u8),
}

impl Wd14TagCategory {
    pub fn from_code(code: u8) -> Self {
        match code {
            9 => Self::Rating,
            0 => Self::General,
            4 => Self::Character,
            other => Self::Other(other),
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rating => "rating",
            Self::General => "general",
            Self::Character => "character",
            Self::Other(_) => "other",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wd14TagEntry {
    pub index: usize,
    pub tag_id: i64,
    pub name: String,
    pub category: Wd14TagCategory,
    pub count: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Wd14PredictedTag {
    pub tag: String,
    pub category: String,
    pub confidence: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Wd14Prediction {
    pub rating: String,
    pub rating_score: f32,
    pub tags: Vec<Wd14PredictedTag>,
}

fn parse_csv_line(line: &str) -> Vec<String> {
    let (mut fields, mut cur, mut in_quotes) = (Vec::new(), String::new(), false);
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if in_quotes && chars.peek() == Some(&'"') => {
                chars.next();
                cur.push('"');
            }
            '"' if in_quotes => in_quotes = false,
            '"' if cur.is_empty() => in_quotes = true,
            ',' if !in_quotes => fields.push(std::mem::take(&mut cur)),
            _ => cur.push(ch),
        }
    }
    fields.push(cur);
    fields
}

pub fn parse_selected_tags_csv(csv_text: &str) -> Result<Vec<Wd14TagEntry>> {
    let mut entries = Vec::new();
    let mut saw_any = false;
    for raw_line in csv_text.trim_start_matches('\u{FEFF}').lines() {
        let line = raw_line.trim_end_matches('\r').trim();
        let cols = parse_csv_line(line);
        if line.is_empty() || cols.len() < 3 {
            continue;
        }
        if !std::mem::replace(&mut saw_any, true)
            && cols[0].trim().eq_ignore_ascii_case("tag_id")
            && cols[1].trim().eq_ignore_ascii_case("name")
        {
            continue;
        }
        let tag_id: i64 = cols[0]
            .trim()
            .parse()
            .with_context(|| format!("invalid tag_id in selected_tags.csv: '{}'", cols[0]))?;
        let cat_code: u8 = cols[2]
            .trim()
            .parse()
            .with_context(|| format!("invalid category in selected_tags.csv: '{}'", cols[2]))?;
        entries.push(Wd14TagEntry {
            index: entries.len(),
            tag_id,
            name: cols[1].trim().to_string(),
            category: Wd14TagCategory::from_code(cat_code),
            count: cols.get(3).and_then(|s| s.trim().parse().ok()).unwrap_or(0),
        });
    }
    if entries.is_empty() {
        bail!("selected_tags.csv contains no tag definitions");
    }
    Ok(entries)
}

pub fn load_selected_tags_csv(path: &Path) -> Result<Vec<Wd14TagEntry>> {
    parse_selected_tags_csv(
        &std::fs::read_to_string(path)
            .with_context(|| format!("read WD14 tags csv {}", path.display()))?,
    )
}

/// Composite onto white, pad to centered square, resize 448×448 bicubic, emit NHWC BGR [0..255].
pub fn preprocess_image_for_wd14(img: &DynamicImage) -> Vec<f32> {
    let (w, h) = img.dimensions();
    let side = w.max(h).max(1);
    let mut canvas = RgbImage::from_pixel(side, side, Rgb([255, 255, 255]));
    let (ox, oy) = ((side - w) / 2, (side - h) / 2);
    for (x, y, px) in img.to_rgba8().enumerate_pixels() {
        let [r0, g0, b0, a0] = px.0;
        let (a, inv) = (a0 as u32, 255 - a0 as u32);
        let blend = |c: u8| ((c as u32 * a + 255 * inv + 127) / 255) as u8;
        canvas.put_pixel(ox + x, oy + y, Rgb([blend(r0), blend(g0), blend(b0)]));
    }
    let resized = if side == WD14_IMAGE_SIZE {
        canvas
    } else {
        crate::image_preview::simd_resize_rgb8(
            canvas.as_raw(),
            side,
            side,
            WD14_IMAGE_SIZE,
            WD14_IMAGE_SIZE,
            fast_image_resize::ResizeAlg::Convolution(fast_image_resize::FilterType::CatmullRom),
        )
        .unwrap_or_else(|| {
            image::imageops::resize(
                &canvas,
                WD14_IMAGE_SIZE,
                WD14_IMAGE_SIZE,
                FilterType::CatmullRom,
            )
        })
    };
    let mut tensor = Vec::with_capacity(WD14_INPUT_LEN);
    for rgb in resized.as_raw().as_chunks::<3>().0 {
        tensor.extend_from_slice(&[rgb[2] as f32, rgb[1] as f32, rgb[0] as f32]);
    }
    tensor
}

fn nhwc_to_nchw(nhwc: &[f32], size: usize) -> Vec<f32> {
    let plane = size * size;
    let mut nchw = vec![0.0f32; 3 * plane];
    let (c0, rest) = nchw.split_at_mut(plane);
    let (c1, c2) = rest.split_at_mut(plane);
    for (i, bgr) in nhwc.as_chunks::<3>().0.iter().enumerate() {
        c0[i] = bgr[0];
        c1[i] = bgr[1];
        c2[i] = bgr[2];
    }
    nchw
}

pub fn decode_wd14_predictions(
    probs: &[f32],
    tags: &[Wd14TagEntry],
    general_threshold: f32,
    character_threshold: f32,
    max_tags: usize,
) -> Wd14Prediction {
    let mut best_rating: Option<(&'static str, f32)> = None;
    let mut predicted_tags = Vec::new();
    for entry in tags {
        let Some(p) = probs
            .get(entry.index)
            .filter(|p| p.is_finite())
            .map(|p| p.clamp(0.0, 1.0))
        else {
            continue;
        };
        match entry.category {
            Wd14TagCategory::Rating => {
                if let Some(norm) = normalize_rating(&entry.name) {
                    if best_rating.is_none_or(|(_, best)| p > best) {
                        best_rating = Some((norm, p));
                    }
                }
            }
            Wd14TagCategory::General | Wd14TagCategory::Character => {
                let (thr, cat) = if entry.category == Wd14TagCategory::Character {
                    (character_threshold, "character")
                } else {
                    (general_threshold, "general")
                };
                if p >= thr && !entry.name.is_empty() {
                    predicted_tags.push(Wd14PredictedTag {
                        tag: entry.name.clone(),
                        category: cat.into(),
                        confidence: p,
                    });
                }
            }
            Wd14TagCategory::Other(_) => {}
        }
    }
    predicted_tags.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| a.tag.cmp(&b.tag))
    });
    predicted_tags.truncate(max_tags.clamp(1, 500));
    let (rating, rating_score) = best_rating.unwrap_or(("general", 0.0));
    Wd14Prediction {
        rating: rating.into(),
        rating_score,
        tags: predicted_tags,
    }
}

struct Wd14Session {
    ort: OrtSession,
    is_nchw: bool,
    tags: Vec<Wd14TagEntry>,
}

fn wd14_session_slot() -> &'static Mutex<ModelSessionSlot<Wd14Session>> {
    static SLOT: OnceLock<Mutex<ModelSessionSlot<Wd14Session>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(ModelSessionSlot::default()))
}

pub fn unload_wd14_session() {
    unload_model_session(wd14_session_slot(), MlModelSlot::Wd14, "WD14 tagger");
}

fn build_wd14_session() -> Result<Wd14Session> {
    let (model_path, tags_path) = (wd14_model_path(), wd14_tags_path());
    if !model_path.is_file() || !tags_path.is_file() {
        bail!(
            "WD14 model files missing (model={}, tags={})",
            model_path.display(),
            tags_path.display()
        );
    }
    let tags = load_selected_tags_csv(&tags_path)?;
    let ort = build_ort_session_for_model(&model_path)?;
    let is_nchw = ort
        .session
        .inputs()
        .first()
        .and_then(|i| i.dtype().tensor_shape())
        .is_some_and(|s| s.len() == 4 && s[1] == 3 && s[3] == WD14_IMAGE_SIZE as i64);
    Ok(Wd14Session { ort, is_nchw, tags })
}

fn with_wd14_session<T>(f: impl FnOnce(&mut Wd14Session) -> Result<T>) -> Result<T> {
    static REG: OnceLock<()> = OnceLock::new();
    static IDLE: OnceLock<()> = OnceLock::new();
    let _lease = acquire_registered_slot(&REG, MlModelSlot::Wd14, unload_wd14_session);
    let mut guard = lock_unpoison(wd14_session_slot());
    if guard.session.is_none() || matches!(guard.session, Some(Err(_))) {
        guard.session = Some(build_wd14_session().map_err(|e| e.to_string()));
    }
    guard.last_used = Some(Instant::now());
    spawn_session_idle_unloader(
        &IDLE,
        wd14_session_slot(),
        MlModelSlot::Wd14,
        "gallery-wd14-idle-unloader",
        "WD14 tagger model",
    );
    guard.run_with(f, "WD14 session not initialized")
}

fn resolve_wd14_source_and_preprocess(path: &Path) -> Result<Vec<f32>> {
    let source = crate::image_preview::existing_preview_cache_file(path)
        .filter(|p| p.is_file())
        .unwrap_or_else(|| path.to_path_buf());
    Ok(preprocess_image_for_wd14(&decode_image_with_limits(
        &source,
        max_source_pixels(),
    )?))
}

pub fn tag_image_path(path: &Path, settings: &Wd14Settings) -> Result<Wd14Prediction> {
    let nhwc = resolve_wd14_source_and_preprocess(path)?;
    with_wd14_session(|sess| {
        let (shape, data) = if sess.is_nchw {
            let sz = WD14_IMAGE_SIZE as usize;
            ([1, 3, sz, sz], nhwc_to_nchw(&nhwc, sz))
        } else {
            (WD14_INPUT_SHAPE_NHWC, nhwc)
        };
        let probs = sess.ort.run_f32(shape, data, "wd14")?;
        Ok(decode_wd14_predictions(
            &probs,
            &sess.tags,
            settings.general_threshold,
            settings.character_threshold,
            settings.max_tags_per_item,
        ))
    })
}

pub fn tag_image_paths_batch(
    paths: &[PathBuf],
    settings: &Wd14Settings,
) -> Vec<Result<Wd14Prediction>> {
    if paths.is_empty() {
        return Vec::new();
    }
    let mut results: Vec<Option<Result<Wd14Prediction>>> = (0..paths.len()).map(|_| None).collect();
    let batch_size = ml_inference_batch_size();
    let sz = WD14_IMAGE_SIZE as usize;
    for (chunk_idx, chunk) in paths.chunks(batch_size).enumerate() {
        let base = chunk_idx * batch_size;
        let decoded = parallel_map_bounded(chunk, |p| resolve_wd14_source_and_preprocess(p));
        let mut valid_indices: Vec<usize> = Vec::with_capacity(chunk.len());
        let mut valid_nhwc: Vec<Vec<f32>> = Vec::with_capacity(chunk.len());
        for (offset, res) in decoded.into_iter().enumerate() {
            match res {
                Ok(nhwc) => {
                    valid_indices.push(base + offset);
                    valid_nhwc.push(nhwc);
                }
                Err(err) => {
                    results[base + offset] = Some(Err(err));
                }
            }
        }
        if valid_nhwc.is_empty() {
            continue;
        }
        let batch_res = with_wd14_session(|sess| {
            let (per_item_shape, tensors) = if sess.is_nchw {
                let converted = valid_nhwc
                    .iter()
                    .map(|nhwc| nhwc_to_nchw(nhwc, sz))
                    .collect();
                ([3, sz, sz], converted)
            } else {
                ([sz, sz, 3], valid_nhwc)
            };
            let probs_batch = sess.ort.run_f32_batch(
                tensors.len(),
                per_item_shape,
                tensors,
                sess.tags.len(),
                "wd14",
            )?;
            Ok(probs_batch
                .into_iter()
                .map(|probs| {
                    decode_wd14_predictions(
                        &probs,
                        &sess.tags,
                        settings.general_threshold,
                        settings.character_threshold,
                        settings.max_tags_per_item,
                    )
                })
                .collect::<Vec<_>>())
        });
        match batch_res {
            Ok(preds) if preds.len() == valid_indices.len() => {
                for (idx, pred) in valid_indices.into_iter().zip(preds) {
                    results[idx] = Some(Ok(pred));
                }
            }
            Ok(preds) => {
                let msg = format!(
                    "wd14 batch returned {} predictions for {} inputs",
                    preds.len(),
                    valid_indices.len()
                );
                for idx in valid_indices {
                    results[idx] = Some(Err(anyhow!("{msg}")));
                }
            }
            Err(err) => {
                let msg = format!("{err:#}");
                for idx in valid_indices {
                    results[idx] = Some(Err(anyhow!("{msg}")));
                }
            }
        }
    }
    results
        .into_iter()
        .map(|r| r.unwrap_or_else(|| Err(anyhow!("wd14 prediction slot missing"))))
        .collect()
}

fn ensure_item_exists(conn: &Connection, item_id: i64) -> Result<()> {
    if query_i64(
        conn,
        "SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1)",
        params![item_id],
    )? == 0
    {
        bail!("item not found");
    }
    Ok(())
}

fn wd14_install_hint(model_dir: &Path, action: &str) -> String {
    format!(
        "Place WD14 ONNX '{}' and '{}' into '{}'{action}",
        wd14_model_file(),
        wd14_tags_file(),
        model_dir.display()
    )
}

pub fn save_wd14_prediction_in_tx(
    tx: &rusqlite::Transaction<'_>,
    item_id: i64,
    model_id: &str,
    prediction: &Wd14Prediction,
) -> Result<(usize, bool)> {
    let now = utc_now_iso();
    tx.execute(
        "DELETE FROM item_auto_tags WHERE item_id = ?1",
        params![item_id],
    )?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO item_auto_tags (item_id, tag, category, confidence, model_id, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(item_id, tag) DO UPDATE SET
               category = excluded.category, confidence = excluded.confidence,
               model_id = excluded.model_id, updated_at = excluded.updated_at",
        )?;
        for t in &prediction.tags {
            stmt.execute(params![
                item_id,
                t.tag,
                t.category,
                t.confidence as f64,
                model_id,
                now
            ])?;
        }
    }
    let rating = normalize_rating(&prediction.rating).unwrap_or("general");
    let rating_rows = tx.execute(
        "INSERT INTO item_content_ratings (item_id, rating, source, score, manual_override, updated_at)
         VALUES (?1, ?2, 'wd14', ?3, 0, ?4)
         ON CONFLICT(item_id) DO UPDATE SET
           rating = excluded.rating, source = excluded.source,
           score = excluded.score, updated_at = excluded.updated_at
         WHERE item_content_ratings.manual_override = 0",
        params![item_id, rating, prediction.rating_score as f64, now],
    )?;
    Ok((prediction.tags.len(), rating_rows > 0))
}

pub fn set_item_manual_rating(
    conn: &Connection,
    item_id: i64,
    raw_rating: &str,
    manual_override: bool,
) -> Result<Value> {
    let Some(rating) = normalize_rating(raw_rating) else {
        bail!("invalid rating '{raw_rating}'; expected one of general, sensitive, questionable, explicit");
    };
    ensure_item_exists(conn, item_id)?;
    ensure_ai_sfw_tables(conn)?;
    let now = utc_now_iso();
    let source = if manual_override { "manual" } else { "auto" };
    conn.execute(
        "INSERT INTO item_content_ratings (item_id, rating, source, score, manual_override, updated_at)
         VALUES (?1, ?2, ?3, 1.0, ?4, ?5)
         ON CONFLICT(item_id) DO UPDATE SET
           rating = excluded.rating, source = excluded.source, score = excluded.score,
           manual_override = excluded.manual_override, updated_at = excluded.updated_at",
        params![item_id, rating, source, i64::from(manual_override), now],
    )?;
    crate::db::bump_db_write_generation();
    Ok(json!({
        "ok": true, "item_id": item_id, "rating": rating, "source": source,
        "score": 1.0, "manual_override": manual_override, "updated_at": now,
    }))
}

pub fn get_item_auto_tags_and_rating(conn: &Connection, item_id: i64) -> Result<Value> {
    ensure_item_exists(conn, item_id)?;
    let rating = if table_exists(conn, "item_content_ratings") {
        query_opt(
            conn,
            "SELECT rating, source, score, manual_override, updated_at FROM item_content_ratings WHERE item_id = ?1",
            params![item_id],
            |r| {
                Ok(json!({
                    "rating": r.get::<_, String>(0)?, "source": r.get::<_, String>(1)?,
                    "score": r.get::<_, f64>(2)?, "manual_override": r.get::<_, i64>(3)? != 0,
                    "updated_at": r.get::<_, String>(4)?,
                }))
            },
        )?
    } else {
        None
    };
    let (mut auto_tags, mut general_tags, mut character_tags) =
        (Vec::new(), Vec::new(), Vec::new());
    if table_exists(conn, "item_auto_tags") {
        let rows = query_all_cached(
            conn,
            "SELECT tag, category, confidence, model_id, updated_at FROM item_auto_tags
             WHERE item_id = ?1 ORDER BY confidence DESC, tag ASC",
            params![item_id],
            |r| {
                let category: String = r.get(1)?;
                let entry = json!({
                    "tag": r.get::<_, String>(0)?, "category": category,
                    "confidence": (r.get::<_, f64>(2)? * 10000.0).round() / 10000.0,
                    "model_id": r.get::<_, String>(3)?, "updated_at": r.get::<_, String>(4)?,
                });
                Ok((category == "character", entry))
            },
        )?;
        for (is_char, entry) in rows {
            if is_char {
                character_tags.push(entry.clone());
            } else {
                general_tags.push(entry.clone());
            }
            auto_tags.push(entry);
        }
    }
    Ok(json!({
        "ok": true, "item_id": item_id, "rating": rating,
        "auto_tags": auto_tags, "general_tags": general_tags, "character_tags": character_tags,
    }))
}

pub fn wd14_status(conn: &Connection) -> Result<Value> {
    let settings = load_wd14_settings(conn)?;
    let (model_dir, model_path, tags_path) =
        (wd14_model_dir(), wd14_model_path(), wd14_tags_path());
    let (model_present, tags_present) = (model_path.is_file(), tags_path.is_file());
    let missing_files: Vec<String> = [
        (!model_present, wd14_model_file()),
        (!tags_present, wd14_tags_file()),
    ]
    .into_iter()
    .filter_map(|(m, n)| m.then_some(n))
    .collect();
    let (has_err, session_json) = {
        let guard = lock_unpoison(wd14_session_slot());
        let idle = guard.last_used.map(|t| t.elapsed().as_secs());
        match guard.session.as_ref() {
            Some(Ok(s)) => (
                false,
                json!({
                    "session_loaded": true, "provider": s.ort.provider,
                    "active_device": s.ort.active_device, "fallback_reason": s.ort.fallback_reason,
                    "error": null, "idle_seconds": idle,
                }),
            ),
            Some(Err(e)) => (
                true,
                json!({
                    "session_loaded": false, "provider": "none", "active_device": "none",
                    "fallback_reason": null, "error": e, "idle_seconds": idle,
                }),
            ),
            None => (
                false,
                json!({
                    "session_loaded": false, "provider": "not_initialized", "active_device": "idle",
                    "fallback_reason": null, "error": null, "idle_seconds": idle,
                }),
            ),
        }
    };
    let tagged_items = table_exists(conn, "item_auto_tags")
        .then(|| {
            query_i64(
                conn,
                "SELECT COUNT(DISTINCT item_id) FROM item_auto_tags",
                [],
            )
            .ok()
        })
        .flatten()
        .unwrap_or(0);
    let (rated_items, manual_override_items): (i64, i64) = table_exists(conn, "item_content_ratings")
        .then(|| {
            conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(CASE WHEN manual_override != 0 THEN 1 ELSE 0 END), 0) FROM item_content_ratings",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()
        })
        .flatten()
        .unwrap_or((0, 0));
    let (available, status) = if !model_present || !tags_present {
        (false, "model_missing")
    } else if !settings.enabled {
        (false, "disabled")
    } else if has_err {
        (false, "session_load_failed")
    } else {
        (true, "ready")
    };
    let mut out = json!({
        "ok": true, "enabled": settings.enabled, "available": available,
        "status": status, "reason": status,
        "model_id": wd14_model_id(), "model_dir": model_dir.display().to_string(),
        "model_path": model_path.display().to_string(), "tags_path": tags_path.display().to_string(),
        "model_present": model_present, "tags_present": tags_present,
        "missing_files": missing_files,
        "install_hint": wd14_install_hint(&model_dir, ", then enable WD14 tagging."),
        "settings": settings, "idle_timeout_seconds": model_idle_timeout_seconds(),
        "ml_slot": global_ml_slot_coordinator().status_json(),
        "stats": { "tagged_items": tagged_items, "rated_items": rated_items, "manual_override_items": manual_override_items },
    });
    extend_json_object(&mut out, session_json);
    Ok(out)
}

pub fn run_wd14_tag_batch(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: Option<i64>,
    item_ids: Option<&[i64]>,
    limit: usize,
    force_retag: bool,
) -> Result<Value> {
    let settings = load_wd14_settings(conn)?;
    let (model_path, tags_path) = (wd14_model_path(), wd14_tags_path());
    if !model_path.is_file() || !tags_path.is_file() {
        let model_dir = wd14_model_dir();
        return Ok(json!({
            "ok": false, "status": "model_missing", "reason": "model_missing",
            "model_dir": model_dir.display().to_string(),
            "model_present": model_path.is_file(), "tags_present": tags_path.is_file(),
            "processed": 0, "tagged": 0, "failed": 0,
            "install_hint": wd14_install_hint(&model_dir, " before running WD14 batch tagging."),
        }));
    }
    if !settings.enabled && !force_retag {
        return Ok(json!({
            "ok": false, "status": "disabled", "reason": "wd14_disabled",
            "processed": 0, "tagged": 0, "failed": 0,
            "message": "WD14 tagging is disabled; enable it via PUT /api/wd14/settings or pass force=true.",
        }));
    }
    run_wd14_tag_batch_with_batch_predictor(
        conn,
        artist_id,
        item_ids,
        limit,
        force_retag,
        &wd14_model_id(),
        |candidates| {
            let mut out: Vec<Option<Result<Wd14Prediction>>> =
                (0..candidates.len()).map(|_| None).collect();
            let mut valid_indices = Vec::with_capacity(candidates.len());
            let mut valid_paths = Vec::with_capacity(candidates.len());
            for (idx, (_item_id, file_path)) in candidates.iter().enumerate() {
                match authorized_media_path(roots, file_path) {
                    Ok(path) => {
                        valid_indices.push(idx);
                        valid_paths.push(path);
                    }
                    Err(_) => {
                        out[idx] = Some(Err(anyhow!("item media path is not allowed")));
                    }
                }
            }
            if !valid_paths.is_empty() {
                for (idx, res) in valid_indices
                    .into_iter()
                    .zip(tag_image_paths_batch(&valid_paths, &settings))
                {
                    out[idx] = Some(res);
                }
            }
            out.into_iter()
                .map(|r| r.unwrap_or_else(|| Err(anyhow!("wd14 prediction slot missing"))))
                .collect()
        },
    )
}

pub fn run_wd14_tag_batch_with_predictor<F>(
    conn: &Connection,
    artist_id: Option<i64>,
    item_ids: Option<&[i64]>,
    limit: usize,
    force_retag: bool,
    model_id: &str,
    mut predict: F,
) -> Result<Value>
where
    F: FnMut(i64, &str) -> Result<Wd14Prediction>,
{
    run_wd14_tag_batch_with_batch_predictor(
        conn,
        artist_id,
        item_ids,
        limit,
        force_retag,
        model_id,
        |candidates| {
            candidates
                .iter()
                .map(|(item_id, file_path)| predict(*item_id, file_path))
                .collect()
        },
    )
}

pub(crate) fn run_wd14_tag_batch_with_batch_predictor<F>(
    conn: &Connection,
    artist_id: Option<i64>,
    item_ids: Option<&[i64]>,
    limit: usize,
    force_retag: bool,
    model_id: &str,
    mut predict_batch: F,
) -> Result<Value>
where
    F: FnMut(&[(i64, String)]) -> Vec<Result<Wd14Prediction>>,
{
    ensure_ai_sfw_tables(conn)?;
    let limit = limit.clamp(1, MAX_WD14_BATCH_LIMIT);
    let mut w = SqlWhere::default();
    w.push("i.missing = 0 AND COALESCE(i.is_archive, 0) = 0 AND (i.media_type = 'image' OR i.media_type = '')");
    let (limit_sql, empty_ids) = if let Some(ids) = item_ids {
        let mut seen = HashSet::new();
        let unique: Vec<i64> = ids
            .iter()
            .copied()
            .filter(|id| seen.insert(*id))
            .take(limit)
            .collect();
        if !unique.is_empty() {
            w.push(format!("i.id IN ({})", sql_placeholders(unique.len())));
            w.bind.extend(unique.into_iter().map(Into::into));
        }
        ("", w.bind.is_empty())
    } else {
        w.push_opt("i.artist_id = ?", artist_id);
        if !force_retag {
            w.push("NOT EXISTS (SELECT 1 FROM item_auto_tags at WHERE at.item_id = i.id)");
        }
        w.bind.push((limit as i64).into());
        (" LIMIT ?", false)
    };
    let candidates: Vec<(i64, String)> = if empty_ids {
        Vec::new()
    } else {
        let sql = format!(
            "SELECT i.id, i.file_path FROM items i {} ORDER BY i.id ASC{limit_sql}",
            w.clause()
        );
        query_all(conn, &sql, w.params(), |r| Ok((r.get(0)?, r.get(1)?)))?
    };

    if candidates.is_empty() {
        return Ok(json!({
            "ok": true, "status": "idle", "model_id": model_id, "processed": 0, "tagged": 0,
            "ratings_updated": 0, "ratings_preserved_manual": 0, "tags_written": 0, "failed": 0,
        }));
    }

    let (mut predictions, mut failed, mut errors) =
        (Vec::with_capacity(candidates.len()), 0usize, Vec::new());
    let mut results_iter = predict_batch(&candidates).into_iter();
    for (item_id, _file_path) in &candidates {
        let outcome = results_iter
            .next()
            .unwrap_or_else(|| Err(anyhow!("wd14 batch predictor returned missing result")));
        match outcome {
            Ok(pred) => predictions.push((*item_id, pred)),
            Err(err) => {
                failed += 1;
                if errors.len() < 16 {
                    errors.push(json!({"item_id": item_id, "error": err.to_string()}));
                }
            }
        }
    }

    let (mut tagged, mut tags_written_total, mut ratings_updated, mut ratings_preserved_manual) =
        (0, 0, 0, 0);
    if !predictions.is_empty() {
        in_immediate_tx(conn, |tx| {
            for (item_id, pred) in &predictions {
                let (tag_cnt, changed) = save_wd14_prediction_in_tx(tx, *item_id, model_id, pred)?;
                tagged += 1;
                tags_written_total += tag_cnt;
                if changed {
                    ratings_updated += 1;
                } else {
                    ratings_preserved_manual += 1;
                }
            }
            Ok(())
        })?;
        crate::db::bump_db_write_generation();
    }

    Ok(json!({
        "ok": true, "status": "ok", "model_id": model_id,
        "processed": candidates.len(), "tagged": tagged, "ratings_updated": ratings_updated,
        "ratings_preserved_manual": ratings_preserved_manual, "tags_written": tags_written_total,
        "failed": failed, "errors": errors,
    }))
}

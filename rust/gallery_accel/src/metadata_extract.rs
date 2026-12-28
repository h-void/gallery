//! Zero-invasion, read-only metadata extractor for PNG AI prompts (A1111/Forge/reForge,
//! ComfyUI, NovelAI), JPEG/WebP EXIF & `UserComment`, and `gallery-dl`/`PixivUtil2` `.json` sidecars.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::media_roots::MediaRoots;
use crate::media_serve::{env_non_empty, next_temp_seq, resolve_allowed_path, TempPathGuard};

pub const WORKFLOW_INLINE_MAX_BYTES: usize = 8 * 1024;
pub const MAX_PNG_TEXT_CHUNK_RAW_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_PNG_DECOMPRESSED_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_SIDECAR_JSON_BYTES: u64 = 2 * 1024 * 1024;

const MAX_PNG_TOTAL_TEXT_BYTES: usize = 8 * 1024 * 1024;
const MAX_PNG_CHUNKS: usize = 4096;
const MAX_EXIF_BYTES: usize = 256 * 1024;
const MAX_JPEG_COM_BYTES: usize = 64 * 1024;
const MAX_JPEG_SEGMENTS: usize = 256;
const MAX_WEBP_CHUNKS: usize = 256;
const MAX_WORKFLOW_CACHE_READ_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SIDECAR_TAGS: usize = 256;
const MAX_TIFF_IFD_ENTRIES: usize = 256;

const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
const SYNTHETIC_IHDR: [u8; 25] = [
    0, 0, 0, 13, b'I', b'H', b'D', b'R', 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0, 0x90, 0x77, 0x53,
    0xDE,
];

/// Structured metadata extracted from an image header and optional read-only sidecar.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ExtractedMetadata {
    pub source_kind: String,
    pub prompt: String,
    pub negative_prompt: String,
    pub model_name: String,
    pub model_hash: String,
    pub seed: String,
    pub sampler: String,
    pub steps: Option<i64>,
    pub cfg_scale: Option<f64>,
    pub size: String,
    pub software: String,
    pub camera_make: String,
    pub camera_model: String,
    pub date_taken: String,
    pub candidate_date: Option<String>,
    pub source_url: String,
    pub post_id: String,
    pub sidecar_site: String,
    pub sidecar_title: String,
    pub sidecar_author: String,
    pub sidecar_tags: Vec<String>,
    pub workflow_cache_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_workflow_json: Option<String>,
    pub raw_summary: Value,
}

impl ExtractedMetadata {
    pub fn has_any_metadata(&self) -> bool {
        !self.source_kind.is_empty()
            || !self.prompt.is_empty()
            || !self.negative_prompt.is_empty()
            || !self.model_name.is_empty()
            || !self.software.is_empty()
            || !self.camera_make.is_empty()
            || !self.camera_model.is_empty()
            || !self.date_taken.is_empty()
            || !self.source_url.is_empty()
            || !self.post_id.is_empty()
            || !self.sidecar_title.is_empty()
            || !self.sidecar_tags.is_empty()
            || self.workflow_cache_key.is_some()
    }
}

// Shared `pub(crate)` helpers reused across extract, store, and migrate.

pub(crate) fn trimmed_non_empty(s: &str) -> Option<&str> {
    let t = s.trim();
    (!t.is_empty()).then_some(t)
}

pub(crate) fn trim_owned(s: &str) -> Option<String> {
    trimmed_non_empty(s).map(str::to_string)
}

pub(crate) fn json_str(val: &Value) -> Option<&str> {
    val.as_str().and_then(trimmed_non_empty)
}

pub(crate) fn map_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(json_str)
}

pub(crate) fn map_arr<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a [Value]> {
    obj.get(key)?.as_array().map(Vec::as_slice)
}

pub(crate) fn map_first_str<'a>(obj: &'a Map<String, Value>, keys: &str) -> Option<&'a str> {
    keys.split_ascii_whitespace().find_map(|k| map_str(obj, k))
}

pub(crate) fn map_str_owned(obj: &Map<String, Value>, keys: &str) -> Option<String> {
    map_first_str(obj, keys).map(str::to_string)
}

pub(crate) fn map_first_i64(obj: &Map<String, Value>, keys: &str) -> Option<i64> {
    keys.split_ascii_whitespace()
        .find_map(|k| obj.get(k).and_then(Value::as_i64))
}

pub(crate) fn map_first_id(obj: &Map<String, Value>, keys: &str) -> Option<String> {
    keys.split_ascii_whitespace()
        .find_map(|k| match obj.get(k)? {
            Value::String(s) => trim_owned(s),
            Value::Number(n) => n
                .as_i64()
                .map(|v| v.to_string())
                .or_else(|| n.as_u64().map(|v| v.to_string())),
            _ => None,
        })
}

pub(crate) fn path_file_name(path: &Path) -> Option<&str> {
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
}

pub(crate) fn path_file_stem(path: &Path) -> Option<&str> {
    path.file_stem()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
}

pub(crate) fn is_http_url(s: &str) -> bool {
    let t = s.trim();
    strip_ci(t, "https://").is_some() || strip_ci(t, "http://").is_some()
}

pub(crate) fn read_open_file_bounded(file: File, max_bytes: u64) -> Result<Vec<u8>> {
    let too_big = || anyhow!("file exceeds maximum read limit ({max_bytes} bytes)");
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return Err(too_big());
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(too_big());
    }
    Ok(buf)
}

fn fill_str(slot: &mut String, val: impl Into<String>) -> bool {
    if slot.is_empty() {
        let v = val.into();
        if !v.is_empty() {
            *slot = v;
            return true;
        }
    }
    false
}

fn fill_some(slot: &mut String, val: Option<impl Into<String>>) -> bool {
    val.is_some_and(|v| fill_str(slot, v))
}

fn fill_opt<T>(slot: &mut Option<T>, val: Option<T>) -> bool {
    if slot.is_none() && val.is_some() {
        *slot = val;
        true
    } else {
        false
    }
}

fn obj_str<'a>(m: &'a Map<String, Value>, k: &str) -> &'a str {
    m.get(k).and_then(Value::as_str).unwrap_or_default()
}

fn obj_map<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a Map<String, Value>> {
    m.get(k)?.as_object()
}

fn map_i64(m: &Map<String, Value>, k: &str) -> Option<i64> {
    m.get(k).and_then(json_to_i64)
}

fn map_f64(m: &Map<String, Value>, k: &str) -> Option<f64> {
    m.get(k).and_then(json_to_f64)
}

fn map_dims(m: &Map<String, Value>) -> Option<String> {
    match (map_i64(m, "width"), map_i64(m, "height")) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some(format!("{w}x{h}")),
        _ => None,
    }
}

fn contains_any(s: &str, words: &str) -> bool {
    words.split(' ').any(|w| s.contains(w))
}

fn after_nul(b: &[u8]) -> Option<&[u8]> {
    Some(&b[b.iter().position(|&c| c == 0)? + 1..])
}

pub(crate) fn read_arr<const N: usize>(r: &mut impl Read) -> Option<[u8; N]> {
    let mut buf = [0u8; N];
    r.read_exact(&mut buf).ok().map(|()| buf)
}

pub(crate) fn read_vec(r: &mut impl Read, len: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).ok().map(|()| buf)
}

pub(crate) fn seek_rel(r: &mut impl Seek, delta: i64) -> bool {
    r.seek(SeekFrom::Current(delta)).is_ok()
}

fn is_digits(b: &[u8]) -> bool {
    b.iter().all(u8::is_ascii_digit)
}

fn strip_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len())?
        .eq_ignore_ascii_case(prefix)
        .then_some(&s[prefix.len()..])
}

pub(crate) fn atomic_write_via_tmp<T>(
    dir: &Path,
    target: &Path,
    tmp_name: &str,
    allow_existing_target: bool,
    write_fn: impl FnOnce(&Path) -> Result<T>,
) -> Result<T> {
    std::fs::create_dir_all(dir).with_context(|| format!("create dir {}", dir.display()))?;
    let tmp = dir.join(tmp_name);
    let mut guard = TempPathGuard::file(tmp.clone());
    let out = write_fn(&tmp)?;
    if let Err(err) = std::fs::rename(&tmp, target) {
        if allow_existing_target && target.is_file() {
            return Ok(out);
        }
        return Err(err).with_context(|| format!("publish {}", target.display()));
    }
    guard.disarm();
    Ok(out)
}

// Workflow cache & top-level extraction entry point.

pub fn resolve_metadata_cache_dir(fallback_data_dir: Option<&Path>) -> Option<PathBuf> {
    env_non_empty("IMAGE_PREVIEW_CACHE_DIR")
        .map(PathBuf::from)
        .or_else(|| fallback_data_dir.map(|d| d.join("cache")))
}

pub fn workflow_cache_subdir(cache_dir: &Path) -> PathBuf {
    cache_dir.join("metadata-workflows")
}

pub fn is_valid_workflow_cache_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn write_workflow_cache(cache_dir: &Path, workflow_json: &str) -> Result<String> {
    let key = blake3::hash(workflow_json.as_bytes()).to_hex().to_string();
    let dir = workflow_cache_subdir(cache_dir);
    let target = dir.join(format!("{key}.json"));
    if target.is_file() {
        return Ok(key);
    }
    let tmp_name = format!(".{key}.{}.{}.part", std::process::id(), next_temp_seq());
    atomic_write_via_tmp(&dir, &target, &tmp_name, true, |tmp| {
        let mut f = OpenOptions::new().write(true).create_new(true).open(tmp)?;
        f.write_all(workflow_json.as_bytes())?;
        Ok(f.flush()?)
    })?;
    Ok(key)
}

pub fn read_cached_workflow(cache_dir: &Path, cache_key: &str) -> Result<Option<String>> {
    if !is_valid_workflow_cache_key(cache_key) {
        return Err(anyhow!("invalid workflow cache key"));
    }
    let path = workflow_cache_subdir(cache_dir).join(format!("{cache_key}.json"));
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let buf = read_open_file_bounded(file, MAX_WORKFLOW_CACHE_READ_BYTES)
        .map_err(|_| anyhow!("cached workflow exceeds maximum read limit"))?;
    Ok(Some(
        String::from_utf8(buf).context("cached workflow is not valid UTF-8")?,
    ))
}

pub fn extract_file_metadata(
    full_path: &Path,
    roots: &MediaRoots,
    cache_dir: Option<&Path>,
) -> Result<ExtractedMetadata> {
    let (mut meta, mut summary, mut sources) =
        (ExtractedMetadata::default(), Map::new(), Vec::new());
    {
        let mut ctx = ExtractCtx {
            meta: &mut meta,
            summary: &mut summary,
            cache_dir,
        };
        if let Ok(mut file) = File::open(full_path) {
            let mut magic = [0u8; 12];
            let n = file.read(&mut magic).unwrap_or(0);
            let _ = file.seek(SeekFrom::Start(0));
            if n >= 8 && magic[..8] == PNG_SIG {
                ctx.extract_png(&mut file)?;
            } else if n >= 2 && magic[..2] == [0xFF, 0xD8] {
                ctx.extract_jpeg(&mut file)?;
            } else if n >= 12 && &magic[..4] == b"RIFF" && &magic[8..12] == b"WEBP" {
                ctx.extract_webp(&mut file)?;
            }
            if !ctx.meta.source_kind.is_empty() {
                let k = ctx.meta.source_kind.as_str();
                sources.push(
                    if matches!(k, "a1111" | "comfyui" | "novelai" | "exif" | "sidecar") {
                        k.to_string()
                    } else {
                        "other".into()
                    },
                );
            }
        }
        if ctx.apply_sidecar(full_path, roots)? {
            sources.push("sidecar".into());
        }
    }
    if !sources.is_empty() {
        sources.dedup();
        summary.insert("sources".into(), json!(sources));
    }
    let mut insert_str = |k: &str, v: &str| {
        if !v.is_empty() {
            summary.insert(k.into(), json!(v));
        }
    };
    insert_str("model_hash", &meta.model_hash);
    insert_str("size", &meta.size);
    insert_str("sidecar_site", &meta.sidecar_site);
    insert_str("sidecar_author", &meta.sidecar_author);
    if let Some(ref c) = meta.candidate_date {
        summary.insert("candidate_date".into(), json!(c));
    }
    meta.raw_summary = Value::Object(summary);
    Ok(meta)
}

struct ExtractCtx<'a> {
    meta: &'a mut ExtractedMetadata,
    summary: &'a mut Map<String, Value>,
    cache_dir: Option<&'a Path>,
}

impl ExtractCtx<'_> {
    fn put(&mut self, k: &str, v: Value) {
        self.summary.insert(k.into(), v);
    }

    fn upgrade_source_kind(&mut self, k: &str) {
        if self.meta.source_kind.is_empty() || self.meta.source_kind == "exif" {
            self.meta.source_kind = k.into();
        }
    }

    fn extract_png(&mut self, reader: &mut (impl Read + Seek)) -> Result<()> {
        let (chunks, exif, truncated) = read_png_chunks(reader)?;
        if truncated > 0 {
            self.put("png_truncated_chunks", json!(truncated));
        }
        if let Some(exif_bytes) = exif {
            self.apply_tiff_exif(&exif_bytes);
        }
        if chunks.is_empty() {
            return Ok(());
        }
        let kws: Vec<&str> = chunks.iter().map(|e| e.keyword.as_str()).take(32).collect();
        self.put("png_text_keywords", json!(kws));

        let find = |k: &str| {
            chunks
                .iter()
                .find(|e| e.keyword.eq_ignore_ascii_case(k))
                .map(|e| e.text.as_str())
        };
        let (software, comment) = (find("Software").unwrap_or(""), find("Comment"));
        if find("parameters").is_some_and(|p| parse_a1111_parameters(p, self.meta, self.summary)) {
            self.meta.source_kind = "a1111".into();
        }
        let (p_chunk, wf_chunk) = (find("prompt"), find("workflow"));
        if (p_chunk.is_some() || wf_chunk.is_some()) && self.parse_comfyui(p_chunk, wf_chunk) {
            fill_str(&mut self.meta.source_kind, "comfyui");
        }
        let is_nai = software.to_ascii_lowercase().contains("novelai")
            || comment.is_some_and(looks_like_novelai_comment);
        if is_nai && self.parse_novelai(software, find("Description"), find("Source"), comment) {
            fill_str(&mut self.meta.source_kind, "novelai");
        }
        fill_some(
            &mut self.meta.software,
            trimmed_non_empty(software).map(|s| truncate_chars(s, 200)),
        );
        if self.meta.prompt.is_empty()
            && comment.is_some_and(|c| parse_a1111_parameters(c, self.meta, self.summary))
        {
            fill_str(&mut self.meta.source_kind, "a1111");
        }
        Ok(())
    }

    fn parse_comfyui(&mut self, prompt_raw: Option<&str>, workflow_raw: Option<&str>) -> bool {
        let p_val = prompt_raw.and_then(|s| serde_json::from_str::<Value>(s).ok());
        let wf_val = workflow_raw.and_then(|s| serde_json::from_str::<Value>(s).ok());
        let p_obj = p_val.as_ref().and_then(Value::as_object).filter(|o| {
            o.values().any(|n| {
                n.get("class_type").and_then(Value::as_str).is_some()
                    && n.get("inputs").and_then(Value::as_object).is_some()
            })
        });
        let wf_obj = wf_val.as_ref().and_then(Value::as_object).filter(|o| {
            map_arr(o, "nodes").is_some_and(|ns| {
                ns.iter()
                    .any(|n| n.get("type").and_then(Value::as_str).is_some())
            })
        });
        if p_obj.is_none() && wf_obj.is_none() {
            return false;
        }

        if let Some(g) = p_obj {
            self.extract_comfyui_prompt(g);
        }
        if let Some(wf) = wf_obj {
            self.extract_comfyui_workflow(wf);
        }
        if let Some(raw_wf) = workflow_raw.or(prompt_raw) {
            self.put("workflow_bytes", json!(raw_wf.len()));
            if raw_wf.len() > WORKFLOW_INLINE_MAX_BYTES {
                self.put("workflow_offloaded", json!(true));
                match self.cache_dir.map(|d| write_workflow_cache(d, raw_wf)) {
                    Some(Ok(key)) => {
                        self.put("workflow_cache_key", json!(&key));
                        self.meta.workflow_cache_key = Some(key);
                    }
                    Some(Err(e)) => self.put(
                        "workflow_cache_error",
                        json!(truncate_chars(&e.to_string(), 160)),
                    ),
                    None => self.put("workflow_cache_skipped_readonly", json!(true)),
                }
            } else {
                self.meta.inline_workflow_json = Some(raw_wf.to_string());
                self.put("workflow_offloaded", json!(false));
                self.put("inline_workflow", json!(raw_wf));
            }
        }
        fill_str(&mut self.meta.software, "ComfyUI");
        true
    }

    fn extract_comfyui_prompt(&mut self, graph: &Map<String, Value>) {
        let mut node_ids: Vec<&String> = graph.keys().collect();
        node_ids.sort_by(|a, b| match (a.parse::<u64>(), b.parse::<u64>()) {
            (Ok(na), Ok(nb)) => na.cmp(&nb),
            (Ok(_), Err(_)) => std::cmp::Ordering::Less,
            (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
            (Err(_), Err(_)) => a.cmp(b),
        });
        self.put("comfyui_node_count", json!(node_ids.len()));

        let (mut pos_refs, mut neg_refs, mut model_refs) = (Vec::new(), Vec::new(), Vec::new());
        let (mut fb_pos, mut fb_neg, mut direct_model) = (Vec::new(), Vec::new(), None);
        let (mut sampler_name, mut scheduler_name) = (String::new(), String::new());

        for id in &node_ids {
            let Some(node) = obj_map(graph, id) else {
                continue;
            };
            let Some(inputs) = obj_map(node, "inputs") else {
                continue;
            };
            let ct = obj_str(node, "class_type").to_ascii_lowercase();

            if direct_model.is_none() {
                direct_model = direct_comfy_model_name(node);
            }
            let is_sampler =
                contains_any(&ct, "ksampler samplercustom sharksampler clownsharksampler")
                    || matches!(
                        ct.as_str(),
                        "cfgguider" | "basicguider" | "basicscheduler" | "randomnoise"
                    );
            if is_sampler {
                let scalar = |ks: &str| {
                    ks.split(' ')
                        .find_map(|k| resolve_scalar_or_link(graph, inputs.get(k)?, 0))
                };
                let link = |ks: &str| {
                    ks.split(' ')
                        .find_map(|k| extract_link_node_id(inputs.get(k)?))
                };
                fill_opt(&mut self.meta.steps, map_i64(inputs, "steps"));
                fill_opt(
                    &mut self.meta.cfg_scale,
                    map_f64(inputs, "cfg").or_else(|| map_f64(inputs, "guidance")),
                );
                fill_some(&mut self.meta.seed, scalar("seed noise_seed"));
                fill_some(&mut sampler_name, scalar("sampler_name"));
                fill_some(&mut scheduler_name, scalar("scheduler"));
                pos_refs.extend(link("positive conditioning"));
                neg_refs.extend(link("negative"));
                model_refs.extend(link("model"));
            }
            if contains_any(&ct, "efficient loader") {
                fill_some(&mut self.meta.prompt, map_str(inputs, "positive"));
                fill_some(&mut self.meta.negative_prompt, map_str(inputs, "negative"));
            }
            if ct == "fluxguidance" {
                fill_opt(&mut self.meta.cfg_scale, map_f64(inputs, "guidance"));
            }
            if contains_any(&ct, "emptylatent emptysd3latent emptyflux") {
                fill_some(&mut self.meta.size, map_dims(inputs));
            }
            if ct.contains("cliptextencode") {
                let text = extract_text_from_inputs(graph, inputs, 0);
                if !text.is_empty() {
                    let neg = obj_map(node, "_meta")
                        .is_some_and(|m| obj_str(m, "title").to_ascii_lowercase().contains("neg"));
                    (if neg { &mut fb_neg } else { &mut fb_pos }).push(text);
                }
            }
        }

        if !sampler_name.is_empty() {
            let full = if !scheduler_name.is_empty() && scheduler_name != "normal" {
                format!("{sampler_name} ({scheduler_name})")
            } else {
                sampler_name
            };
            fill_str(&mut self.meta.sampler, full);
        }
        let collect = |refs: &[String]| {
            let (mut texts, mut vis) = (Vec::new(), HashSet::new());
            refs.iter()
                .for_each(|r| collect_comfy_prompt_texts(graph, r, &mut vis, 0, &mut texts));
            texts.join("\n")
        };
        if self.meta.prompt.is_empty() {
            fill_str(&mut self.meta.prompt, collect(&pos_refs));
        }
        if self.meta.negative_prompt.is_empty() {
            fill_str(&mut self.meta.negative_prompt, collect(&neg_refs));
        }
        if self.meta.prompt.is_empty() {
            fill_str(&mut self.meta.prompt, fb_pos.join("\n"));
            fill_str(&mut self.meta.negative_prompt, fb_neg.join("\n"));
        }
        if self.meta.model_name.is_empty() {
            let mut vis = HashSet::new();
            fill_some(
                &mut self.meta.model_name,
                model_refs
                    .iter()
                    .find_map(|r| trace_comfy_model_name(graph, r, &mut vis, 0))
                    .or(direct_model),
            );
        }
    }

    fn extract_comfyui_workflow(&mut self, wf: &Map<String, Value>) {
        let Some(nodes) = map_arr(wf, "nodes") else {
            return;
        };
        self.put("comfyui_workflow_nodes", json!(nodes.len()));
        let links: HashMap<i64, i64> = map_arr(wf, "links")
            .into_iter()
            .flatten()
            .filter_map(|l| {
                let a = l.as_array()?;
                Some((a.first()?.as_i64()?, a.get(1)?.as_i64()?))
            })
            .collect();
        let (mut pos_ids, mut neg_ids, mut clips) = (HashSet::new(), HashSet::new(), Vec::new());

        for obj in nodes.iter().filter_map(Value::as_object) {
            let nid = obj.get("id").and_then(Value::as_i64).unwrap_or(-1);
            let nt = obj_str(obj, "type").to_ascii_lowercase();
            let w = map_arr(obj, "widgets_values");
            if contains_any(&nt, "checkpointloader unetloader") {
                fill_some(
                    &mut self.meta.model_name,
                    w.and_then(|v| json_str(v.first()?)),
                );
            } else if nt == "ksampler" {
                if let Some(v) = w {
                    fill_some(
                        &mut self.meta.seed,
                        v.first().and_then(json_to_i64).map(|n| n.to_string()),
                    );
                    fill_opt(&mut self.meta.steps, v.get(2).and_then(json_to_i64));
                    fill_opt(&mut self.meta.cfg_scale, v.get(3).and_then(json_to_f64));
                    fill_some(&mut self.meta.sampler, v.get(4).and_then(json_str));
                }
                for io in map_arr(obj, "inputs")
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_object)
                {
                    if let Some(&orig) = io
                        .get("link")
                        .and_then(Value::as_i64)
                        .and_then(|id| links.get(&id))
                    {
                        match obj_str(io, "name").to_ascii_lowercase().as_str() {
                            "positive" => {
                                pos_ids.insert(orig);
                            }
                            "negative" => {
                                neg_ids.insert(orig);
                            }
                            _ => {}
                        }
                    }
                }
            } else if nt.contains("cliptextencode") {
                if let Some(text) = w.and_then(|v| json_str(v.first()?)) {
                    clips.push((
                        nid,
                        obj_str(obj, "title").to_ascii_lowercase(),
                        text.to_string(),
                    ));
                }
            }
        }
        if self.meta.prompt.is_empty() || self.meta.negative_prompt.is_empty() {
            for (nid, title, text) in &clips {
                if pos_ids.contains(nid) {
                    fill_str(&mut self.meta.prompt, text.as_str());
                } else if neg_ids.contains(nid) || title.contains("neg") {
                    fill_str(&mut self.meta.negative_prompt, text.as_str());
                } else if self.meta.prompt.is_empty() {
                    self.meta.prompt = text.clone();
                } else if self.meta.negative_prompt.is_empty() && self.meta.prompt != *text {
                    self.meta.negative_prompt = text.clone();
                }
            }
        }
    }

    fn parse_novelai(
        &mut self,
        software: &str,
        desc: Option<&str>,
        src: Option<&str>,
        comment: Option<&str>,
    ) -> bool {
        let mut parsed_any = false;
        if let Some(Ok(Value::Object(map))) =
            comment.map(|c| serde_json::from_str::<Value>(c.trim()))
        {
            let cap = |k, v4| {
                map_str(&map, k)
                    .map(str::to_string)
                    .or_else(|| extract_novelai_v4_caption(map.get(v4)))
            };
            if let Some(p) = cap("prompt", "v4_prompt") {
                fill_str(&mut self.meta.prompt, p);
                parsed_any = true;
            }
            if let Some(n) = cap("uc", "v4_negative_prompt") {
                fill_str(&mut self.meta.negative_prompt, n);
                parsed_any = true;
            }
            parsed_any |= fill_opt(&mut self.meta.steps, map_i64(&map, "steps"));
            parsed_any |= fill_opt(&mut self.meta.cfg_scale, map_f64(&map, "scale"));
            parsed_any |= fill_some(&mut self.meta.seed, map_first_id(&map, "seed"));
            parsed_any |= fill_some(&mut self.meta.sampler, map_str(&map, "sampler"));
            fill_some(&mut self.meta.size, map_dims(&map));
            if let Some(s) = map.get("noise_schedule").and_then(Value::as_str) {
                self.put("noise_schedule", json!(s));
            }
            for (sk, dk) in [("sm", "smea"), ("sm_dyn", "smea_dyn")] {
                if let Some(b) = map.get(sk).and_then(Value::as_bool) {
                    self.put(dk, json!(b));
                }
            }
        }
        parsed_any |= fill_some(&mut self.meta.prompt, desc.and_then(trimmed_non_empty));
        parsed_any |= fill_some(&mut self.meta.model_name, src.and_then(trimmed_non_empty));
        if parsed_any || software.to_ascii_lowercase().contains("novelai") {
            let sw = trimmed_non_empty(software)
                .map_or_else(|| "NovelAI".into(), |s| truncate_chars(s, 120));
            fill_str(&mut self.meta.software, sw);
            return true;
        }
        false
    }

    fn extract_jpeg(&mut self, reader: &mut (impl Read + Seek)) -> Result<()> {
        let mut buf = BufReader::new(reader);
        if read_arr::<2>(&mut buf) != Some([0xFF, 0xD8]) {
            return Ok(());
        }
        let (mut exif_bytes, mut comment_text) = (None, None);
        for _ in 0..MAX_JPEG_SEGMENTS {
            while read_arr::<1>(&mut buf).is_some_and(|[b]| b != 0xFF) {}
            let mut m = 0xFFu8;
            while m == 0xFF {
                m = read_arr::<1>(&mut buf).map_or(0xD9, |[b]| b);
            }
            if matches!(m, 0xDA | 0xD9 | 0x00) {
                break;
            }
            if (0xD0..=0xD8).contains(&m) || m == 0x01 {
                continue;
            }
            let Some(plen) = read_arr::<2>(&mut buf)
                .and_then(|lb| (u16::from_be_bytes(lb) as usize).checked_sub(2))
            else {
                break;
            };
            if m == 0xE1 && exif_bytes.is_none() && (6..=MAX_EXIF_BYTES).contains(&plen) {
                let Some(p) = read_vec(&mut buf, plen) else {
                    break;
                };
                if let Some(tiff) = p.strip_prefix(b"Exif\0\0") {
                    exif_bytes = Some(tiff.to_vec());
                }
            } else if m == 0xFE
                && comment_text.is_none()
                && (1..=MAX_JPEG_COM_BYTES).contains(&plen)
            {
                let Some(p) = read_vec(&mut buf, plen) else {
                    break;
                };
                comment_text = Some(decode_utf8_or_latin1(&p));
            } else if !seek_rel(&mut buf, plen as i64) {
                break;
            }
        }
        if let Some(tiff) = exif_bytes {
            self.apply_tiff_exif(&tiff);
        }
        if let Some(t) = comment_text
            .as_deref()
            .and_then(trimmed_non_empty)
            .filter(|_| self.meta.prompt.is_empty())
        {
            self.apply_embedded_comment(t);
        }
        Ok(())
    }

    fn extract_webp(&mut self, reader: &mut (impl Read + Seek)) -> Result<()> {
        let mut buf = BufReader::new(reader);
        if read_arr::<12>(&mut buf).is_none_or(|h| &h[..4] != b"RIFF" || &h[8..12] != b"WEBP") {
            return Ok(());
        }
        for _ in 0..MAX_WEBP_CHUNKS {
            let Some(ch) = read_arr::<8>(&mut buf) else {
                break;
            };
            let clen = u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]);
            if &ch[..4] == b"EXIF" && (1..=MAX_EXIF_BYTES).contains(&(clen as usize)) {
                if let Some(data) = read_vec(&mut buf, clen as usize) {
                    self.apply_tiff_exif(data.strip_prefix(b"Exif\0\0").unwrap_or(&data));
                }
                break;
            }
            if !seek_rel(&mut buf, i64::from(clen) + i64::from(clen & 1)) {
                break;
            }
        }
        Ok(())
    }

    fn apply_tiff_exif(&mut self, tiff: &[u8]) {
        let Some((be, ifd0)) = parse_tiff_header(tiff, true) else {
            return;
        };
        let (mut make, mut model, mut software) = (String::new(), String::new(), String::new());
        let (mut img_desc, mut user_comment) = (String::new(), String::new());
        let (mut dates, mut sub_ifd) = ([String::new(), String::new(), String::new()], None);

        read_tiff_ifd(tiff, ifd0, be, |tag, ftype, data| match tag {
            0x010E => img_desc = decode_exif_ascii(data),
            0x010F => make = decode_exif_ascii(data),
            0x0110 => model = decode_exif_ascii(data),
            0x0131 => software = decode_exif_ascii(data),
            0x0132 => dates[2] = decode_exif_ascii(data),
            0x8769 if matches!(ftype, 4 | 13) && data.len() >= 4 => {
                sub_ifd = Some(rd_u32(&data[..4], be) as usize)
            }
            _ => {}
        });
        if let Some(sub) = sub_ifd.filter(|&off| off != ifd0 && off < tiff.len()) {
            read_tiff_ifd(tiff, sub, be, |tag, _, data| match tag {
                0x9003 => dates[0] = decode_exif_ascii(data),
                0x9004 => dates[1] = decode_exif_ascii(data),
                0x9286 => user_comment = decode_exif_user_comment(data, be),
                _ => {}
            });
        }

        let mut has_exif = false;
        let mut set_exif = |val: &str, dst: &mut String, max: usize| {
            if !val.is_empty() {
                fill_str(dst, truncate_chars(val, max));
                has_exif = true;
            }
        };
        set_exif(&make, &mut self.meta.camera_make, 160);
        set_exif(&model, &mut self.meta.camera_model, 160);
        set_exif(&software, &mut self.meta.software, 200);
        if let Some(raw) = dates.iter().find(|s| !s.is_empty()) {
            if let Some(norm) = normalize_candidate_date(raw) {
                fill_opt(&mut self.meta.candidate_date, Some(norm.clone()));
                fill_str(
                    &mut self.meta.date_taken,
                    normalize_exif_timestamp(raw, &norm),
                );
                has_exif = true;
            } else {
                has_exif |= fill_str(&mut self.meta.date_taken, truncate_chars(raw, 64));
            }
        }
        if !user_comment.is_empty() {
            has_exif = true;
            if !self.apply_embedded_comment(&user_comment) {
                self.put("user_comment", json!(truncate_chars(&user_comment, 1024)));
            }
        }
        if !img_desc.is_empty() {
            has_exif = true;
            if self.meta.prompt.is_empty() {
                let d = img_desc.trim();
                self.apply_embedded_comment(strip_ci(d, "prompt:").map_or(d, str::trim));
            }
            self.put("image_description", json!(truncate_chars(&img_desc, 512)));
        }
        if has_exif {
            fill_str(&mut self.meta.source_kind, "exif");
        }
    }

    fn apply_embedded_comment(&mut self, text: &str) -> bool {
        let Some(t) = trimmed_non_empty(text) else {
            return false;
        };
        if parse_a1111_parameters(t, self.meta, self.summary) {
            self.upgrade_source_kind("a1111");
            return true;
        }
        if t.starts_with('{') {
            if looks_like_novelai_comment(t) && self.parse_novelai("", None, None, Some(t)) {
                self.upgrade_source_kind("novelai");
                return true;
            }
            if self.parse_comfyui(Some(t), None) {
                self.upgrade_source_kind("comfyui");
                return true;
            }
        }
        false
    }

    fn apply_sidecar(&mut self, full_path: &Path, roots: &MediaRoots) -> Result<bool> {
        let (Some(parent), Some(fname)) = (full_path.parent(), path_file_name(full_path)) else {
            return Ok(false);
        };
        if fname.to_ascii_lowercase().ends_with(".json") {
            return Ok(false);
        }

        let mut cands = vec![parent.join(format!("{fname}.json"))];
        if let Some(stem) = path_file_stem(full_path) {
            let sc = parent.join(format!("{stem}.json"));
            if cands[0] != sc {
                cands.push(sc);
            }
        }
        for cand in cands {
            let Some((verified, obj)) = load_sidecar_json(&cand, roots) else {
                continue;
            };
            let site = map_str_owned(&obj, "category site extractor service subcategory")
                .unwrap_or_default();
            let post_id = map_first_id(
                &obj,
                "post_id tweet_id illust_id id submission_id work_id pid",
            )
            .unwrap_or_default();
            let title = map_first_str(&obj, "title subject")
                .map(|s| truncate_chars(s, 300))
                .unwrap_or_default();
            let author = "author artist user creator uploader"
                .split(' ')
                .find_map(|k| match obj.get(k)? {
                    Value::String(s) => trim_owned(s),
                    Value::Object(sub) => map_str_owned(sub, "name nick username account handle"),
                    Value::Array(arr) => arr.iter().find_map(json_str).map(str::to_string),
                    _ => None,
                })
                .map(|s| truncate_chars(&s, 160))
                .unwrap_or_default();
            let source_url = "post_url webpage_url source_url source url"
                .split(' ')
                .find_map(|k| {
                    let safe = map_str(&obj, k).filter(|u| u.len() <= 2048 && is_http_url(u))?;
                    if k == "url" {
                        canonical_page_url(&site, &post_id, &author)
                            .or_else(|| Some(safe.to_string()))
                    } else {
                        Some(safe.to_string())
                    }
                })
                .or_else(|| canonical_page_url(&site, &post_id, &author))
                .unwrap_or_default();
            let tags = extract_sidecar_tags(&obj);
            let date =
                "date create_date created_at published published_at upload_date timestamp added"
                    .split(' ')
                    .find_map(|k| normalize_json_date(obj.get(k)?));
            if source_url.is_empty()
                && post_id.is_empty()
                && site.is_empty()
                && title.is_empty()
                && author.is_empty()
                && tags.is_empty()
                && date.is_none()
            {
                continue;
            }
            let set_if = |val: String, dst: &mut String| {
                if !val.is_empty() {
                    *dst = val;
                }
            };
            set_if(source_url, &mut self.meta.source_url);
            set_if(post_id, &mut self.meta.post_id);
            set_if(site, &mut self.meta.sidecar_site);
            set_if(title, &mut self.meta.sidecar_title);
            set_if(author, &mut self.meta.sidecar_author);
            if !tags.is_empty() {
                self.meta.sidecar_tags = tags;
            }
            if let Some(d) = date {
                fill_opt(&mut self.meta.candidate_date, Some(d.clone()));
                fill_str(&mut self.meta.date_taken, d);
            }
            if let Some(name) = path_file_name(&verified) {
                self.put("sidecar_file", json!(name));
            }
            fill_str(&mut self.meta.source_kind, "sidecar");
            return Ok(true);
        }
        Ok(false)
    }
}

// PNG chunk helpers.

#[derive(Debug, Clone)]
struct PngTextEntry {
    keyword: String,
    text: String,
}

fn read_png_chunks(
    reader: &mut (impl Read + Seek),
) -> Result<(Vec<PngTextEntry>, Option<Vec<u8>>, usize)> {
    let mut buf = BufReader::new(reader);
    if read_arr::<8>(&mut buf) != Some(PNG_SIG) {
        return Ok((Vec::new(), None, 0));
    }

    let (mut entries, mut exif, mut total_text, mut truncated) = (Vec::new(), None, 0usize, 0usize);
    for _ in 0..MAX_PNG_CHUNKS {
        let Some(hdr) = read_arr::<8>(&mut buf) else {
            break;
        };
        let len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
        if &kind == b"IEND" {
            break;
        }
        let n = len as usize;
        match &kind {
            b"tEXt" | b"iTXt" | b"zTXt" => {
                if n > MAX_PNG_TEXT_CHUNK_RAW_BYTES
                    || total_text.saturating_add(n) > MAX_PNG_TOTAL_TEXT_BYTES
                {
                    truncated += 1;
                    if !seek_rel(&mut buf, i64::from(len) + 4) {
                        break;
                    }
                    continue;
                }
                let (Some(data), Some(crc)) = (read_vec(&mut buf, n), read_arr::<4>(&mut buf))
                else {
                    break;
                };
                let parsed = match &kind {
                    b"tEXt" => split_png_keyword(&data).map(|(kw, r)| PngTextEntry {
                        keyword: decode_utf8_or_latin1(kw),
                        text: decode_utf8_or_latin1(r),
                    }),
                    b"iTXt" => split_png_keyword(&data).and_then(|(kw, r)| {
                        match r.split_at_checked(2)? {
                            ([0, _], rest) => Some(PngTextEntry {
                                keyword: decode_utf8_or_latin1(kw),
                                text: String::from_utf8_lossy(after_nul(after_nul(rest)?)?)
                                    .into_owned(),
                            }),
                            ([1, 0], _) => {
                                decompress_png_text(b"iTXt", &data, crc, MAX_PNG_DECOMPRESSED_BYTES)
                            }
                            _ => None,
                        }
                    }),
                    b"zTXt" => parse_png_ztxt_chunk(&data, crc, MAX_PNG_DECOMPRESSED_BYTES),
                    _ => None,
                };
                match parsed {
                    Some(e)
                        if total_text.saturating_add(e.text.len()) <= MAX_PNG_TOTAL_TEXT_BYTES =>
                    {
                        total_text += e.text.len();
                        entries.push(e);
                    }
                    Some(_) => truncated += 1,
                    None if matches!(&kind, b"zTXt" | b"iTXt") => truncated += 1,
                    None => {}
                }
            }
            b"eXIf" if exif.is_none() && (1..=MAX_EXIF_BYTES).contains(&n) => {
                let Some(data) = read_vec(&mut buf, n) else {
                    break;
                };
                if !seek_rel(&mut buf, 4) {
                    break;
                }
                exif = Some(data);
            }
            _ => {
                if !seek_rel(&mut buf, i64::from(len) + 4) {
                    break;
                }
            }
        }
    }
    Ok((entries, exif, truncated))
}

fn decode_utf8_or_latin1(bytes: &[u8]) -> String {
    std::str::from_utf8(bytes)
        .map(str::to_string)
        .unwrap_or_else(|_| bytes.iter().map(|&b| b as char).collect())
}

fn split_png_keyword(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let nul = data.iter().position(|&b| b == 0)?;
    (1..=79)
        .contains(&nul)
        .then(|| (&data[..nul], &data[nul + 1..]))
}

fn parse_png_ztxt_chunk(
    data: &[u8],
    crc: [u8; 4],
    max_decompressed: usize,
) -> Option<PngTextEntry> {
    (*split_png_keyword(data)?.1.first()? == 0)
        .then(|| decompress_png_text(b"zTXt", data, crc, max_decompressed))
        .flatten()
}

fn decompress_png_text(
    chunk_type: &[u8; 4],
    data: &[u8],
    crc: [u8; 4],
    max_bytes: usize,
) -> Option<PngTextEntry> {
    let len_be = (data.len() as u32).to_be_bytes();
    let mut syn = Vec::with_capacity(PNG_SIG.len() + SYNTHETIC_IHDR.len() + 12 + data.len());
    syn.extend_from_slice(&PNG_SIG);
    syn.extend_from_slice(&SYNTHETIC_IHDR);
    syn.extend_from_slice(&len_be);
    syn.extend_from_slice(chunk_type);
    syn.extend_from_slice(data);
    syn.extend_from_slice(&crc);
    let mut opts = png::DecodeOptions::default();
    opts.set_ignore_checksums(true);
    opts.set_ignore_text_chunk(false);
    let (mut dec, mut off) = (png::StreamingDecoder::new_with_options(opts), 0usize);
    while off < syn.len() {
        let (consumed, _) = dec.update(&syn[off..], None).ok()?;
        if consumed == 0 {
            break;
        }
        off += consumed;
    }
    let info = dec.info()?;
    match chunk_type {
        b"zTXt" => {
            let mut c = info.compressed_latin1_text.last()?.clone();
            c.decompress_text_with_limit(max_bytes).ok()?;
            let l1 = c.get_text().ok()?;
            let raw: Vec<u8> = l1.chars().map(|ch| ch as u8).collect();
            Some(PngTextEntry {
                keyword: c.keyword,
                text: String::from_utf8(raw).unwrap_or(l1),
            })
        }
        b"iTXt" => {
            let mut c = info.utf8_text.last()?.clone();
            c.decompress_text_with_limit(max_bytes).ok()?;
            let text = c.get_text().ok()?;
            Some(PngTextEntry {
                keyword: c.keyword,
                text,
            })
        }
        _ => None,
    }
}

// A1111 parser.

pub fn parse_a1111_parameters(
    raw: &str,
    meta: &mut ExtractedMetadata,
    summary: &mut Map<String, Value>,
) -> bool {
    let norm = raw.replace("\r\n", "\n").replace('\r', "\n");
    let Some(trimmed) = trimmed_non_empty(&norm) else {
        return false;
    };
    let lines: Vec<&str> = trimmed.split('\n').collect();
    let Some(idx) = lines.iter().rposition(|line| {
        let l = line.trim();
        l.starts_with("Steps:")
            || (l.contains("Steps:") && (l.contains("Sampler:") || l.contains("Seed:")))
            || (l.contains("CFG scale:") && l.contains("Seed:"))
    }) else {
        return false;
    };

    let pairs = split_a1111_kv_pairs(&lines[idx..].join(", "));
    if pairs.is_empty() {
        return false;
    }

    let (mut p, mut recognized, mut version, mut extra) = (
        ExtractedMetadata::default(),
        0usize,
        String::new(),
        Map::new(),
    );
    for (k, v) in pairs {
        let key = k.trim().to_ascii_lowercase();
        let Some(val) = trimmed_non_empty(&v) else {
            continue;
        };
        match key.as_str() {
            "steps" => {
                if let Ok(n) = val.parse::<i64>() {
                    p.steps = Some(n);
                    recognized += 1;
                }
            }
            "cfg scale" | "cfg" => {
                if let Some(n) = val.parse::<f64>().ok().filter(|n| n.is_finite()) {
                    p.cfg_scale = Some(n);
                    recognized += 1;
                }
            }
            "schedule type" | "clip skip" | "denoising strength" | "hires upscale"
            | "hires steps" | "hires upscaler" | "vae" => {
                extra.insert(key, json!(truncate_chars(val, 160)));
            }
            other => {
                let slot = match other {
                    "sampler" => Some(&mut p.sampler),
                    "seed" => Some(&mut p.seed),
                    "model" | "model name" => Some(&mut p.model_name),
                    "model hash" => Some(&mut p.model_hash),
                    "size" => Some(&mut p.size),
                    "version" => Some(&mut version),
                    _ => None,
                };
                if let Some(s) = slot {
                    *s = val.into();
                    recognized += 1;
                }
            }
        }
    }

    let prompt_sec = lines[..idx].join("\n");
    let (pos, neg) = match trimmed_non_empty(&prompt_sec) {
        None => (String::new(), String::new()),
        Some(t) => {
            if let Some(rest) = strip_ci(t, "negative prompt:") {
                (String::new(), rest.trim().into())
            } else if let Some(i) = t.to_ascii_lowercase().find("\nnegative prompt:") {
                (t[..i].trim().into(), t[i + 17..].trim().into())
            } else {
                (t.into(), String::new())
            }
        }
    };
    if recognized < 2 && neg.is_empty() {
        return false;
    }

    let sw = match trimmed_non_empty(&version) {
        None => "Automatic1111".into(),
        Some(t) => {
            let low = t.to_ascii_lowercase();
            if low.contains("reforge") {
                format!("reForge {t}")
            } else if low.contains("forge")
                || ["f0.", "f1.", "f2."].iter().any(|p| low.starts_with(p))
            {
                format!("Forge {t}")
            } else {
                format!("Automatic1111 {t}")
            }
        }
    };
    fill_str(&mut meta.prompt, pos);
    fill_str(&mut meta.negative_prompt, neg);
    fill_str(&mut meta.model_name, p.model_name);
    fill_str(&mut meta.model_hash, p.model_hash);
    fill_str(&mut meta.seed, p.seed);
    fill_str(&mut meta.sampler, p.sampler);
    fill_str(&mut meta.size, p.size);
    fill_str(&mut meta.software, sw);
    fill_opt(&mut meta.steps, p.steps);
    fill_opt(&mut meta.cfg_scale, p.cfg_scale);
    if !version.is_empty() {
        summary.insert("a1111_version".into(), json!(truncate_chars(&version, 120)));
    }
    if !extra.is_empty() {
        summary.insert("a1111_extra".into(), Value::Object(extra));
    }
    true
}

fn split_a1111_kv_pairs(line: &str) -> Vec<(String, String)> {
    let (mut pairs, mut start, mut in_q, mut esc, mut brace, mut brack) =
        (Vec::new(), 0usize, false, false, 0i32, 0i32);
    let mut push = |seg: &str| {
        if let Some((k, v)) = seg.trim().split_once(':') {
            if let Some(key) = trimmed_non_empty(k) {
                pairs.push((key.to_string(), v.trim().trim_matches('"').to_string()));
            }
        }
    };
    for (idx, ch) in line.char_indices() {
        if esc {
            esc = false;
        } else if ch == '\\' && in_q {
            esc = true;
        } else if ch == '"' {
            in_q = !in_q;
        } else if !in_q {
            match ch {
                '{' => brace += 1,
                '}' => brace = (brace - 1).max(0),
                '[' => brack += 1,
                ']' => brack = (brack - 1).max(0),
                ',' if brace == 0 && brack == 0 => {
                    push(&line[start..idx]);
                    start = idx + 1;
                }
                _ => {}
            }
        }
    }
    if start <= line.len() {
        push(&line[start..]);
    }
    pairs
}

// ComfyUI & NovelAI helpers.

fn extract_link_node_id(val: &Value) -> Option<String> {
    let f = val.as_array()?.first()?;
    f.as_str()
        .map(str::to_string)
        .or_else(|| f.as_i64().map(|n| n.to_string()))
}

fn resolve_scalar_or_link(graph: &Map<String, Value>, val: &Value, depth: usize) -> Option<String> {
    if depth > 8 {
        return None;
    }
    match val {
        Value::String(s) => trimmed_non_empty(s).map(str::to_string),
        Value::Number(n) => Some(n.to_string()),
        Value::Array(_) => {
            let inputs = graph
                .get(&extract_link_node_id(val)?)?
                .get("inputs")?
                .as_object()?;
            "value seed noise_seed sampler_name scheduler text string"
                .split(' ')
                .find_map(|k| resolve_scalar_or_link(graph, inputs.get(k)?, depth + 1))
        }
        _ => None,
    }
}

fn collect_comfy_prompt_texts(
    graph: &Map<String, Value>,
    id: &str,
    vis: &mut HashSet<String>,
    depth: usize,
    out: &mut Vec<String>,
) {
    if depth > 16 || !vis.insert(id.to_string()) {
        return;
    }
    let Some(inputs) = obj_map(graph, id).and_then(|n| obj_map(n, "inputs")) else {
        return;
    };
    let text = extract_text_from_inputs(graph, inputs, depth);
    if !text.is_empty() && !out.contains(&text) {
        out.push(text);
    }
    for k in "conditioning conditioning_1 conditioning_2 conditioning_to conditioning_from positive negative text prompt string_a string_b".split(' ') {
        if let Some(next) = inputs.get(k).and_then(extract_link_node_id) {
            collect_comfy_prompt_texts(graph, &next, vis, depth + 1, out);
        }
    }
}

fn extract_text_from_inputs(
    graph: &Map<String, Value>,
    inputs: &Map<String, Value>,
    depth: usize,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    for k in "text text_g text_l clip_l t5xxl prompt string value".split(' ') {
        let Some(v) = inputs.get(k) else { continue };
        let res = json_str(v).map(str::to_string).or_else(|| {
            (v.is_array() && depth < 12)
                .then(|| resolve_scalar_or_link(graph, v, depth + 1))
                .flatten()
        });
        if let Some(s) = res.filter(|s| !s.is_empty() && !parts.contains(s)) {
            parts.push(s);
        }
    }
    parts.join(", ")
}

fn direct_comfy_model_name(node: &Map<String, Value>) -> Option<String> {
    let inputs = obj_map(node, "inputs")?;
    map_str_owned(inputs, "ckpt_name unet_name checkpoint diffusion_model").or_else(|| {
        let ct = obj_str(node, "class_type").to_ascii_lowercase();
        contains_any(&ct, "checkpoint unet diffusionmodel loader")
            .then(|| map_str_owned(inputs, "model_name"))
            .flatten()
    })
}

fn trace_comfy_model_name(
    graph: &Map<String, Value>,
    id: &str,
    vis: &mut HashSet<String>,
    depth: usize,
) -> Option<String> {
    if depth > 16 || !vis.insert(id.to_string()) {
        return None;
    }
    let node = obj_map(graph, id)?;
    direct_comfy_model_name(node).or_else(|| {
        let inputs = obj_map(node, "inputs")?;
        "model pipe base_model".split(' ').find_map(|k| {
            trace_comfy_model_name(
                graph,
                &inputs.get(k).and_then(extract_link_node_id)?,
                vis,
                depth + 1,
            )
        })
    })
}

fn looks_like_novelai_comment(comment: &str) -> bool {
    let t = comment.trim();
    t.starts_with('{')
        && matches!(serde_json::from_str::<Value>(t), Ok(Value::Object(m))
        if (m.contains_key("prompt") || m.contains_key("v4_prompt"))
            && "uc v4_negative_prompt sampler scale".split(' ').any(|k| m.contains_key(k)))
}

fn extract_novelai_v4_caption(val: Option<&Value>) -> Option<String> {
    let cap = val?.get("caption")?.as_object()?;
    let mut parts: Vec<String> = map_str_owned(cap, "base_caption").into_iter().collect();
    if let Some(chars) = map_arr(cap, "char_captions") {
        parts.extend(
            chars
                .iter()
                .filter_map(|i| i.get("char_caption").and_then(json_str).map(str::to_string)),
        );
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

// TIFF / EXIF helpers.

pub(crate) fn rd_u16(b: &[u8], be: bool) -> u16 {
    (if be {
        u16::from_be_bytes
    } else {
        u16::from_le_bytes
    })([b[0], b[1]])
}
fn rd_u32(b: &[u8], be: bool) -> u32 {
    (if be {
        u32::from_be_bytes
    } else {
        u32::from_le_bytes
    })([b[0], b[1], b[2], b[3]])
}

pub(crate) fn parse_tiff_header(tiff: &[u8], check_magic: bool) -> Option<(bool, usize)> {
    if tiff.len() < 8 {
        return None;
    }
    let be = match &tiff[..2] {
        b"II" => false,
        b"MM" => true,
        _ => return None,
    };
    if check_magic && rd_u16(&tiff[2..4], be) != 0x002A {
        return None;
    }
    Some((be, rd_u32(&tiff[4..8], be) as usize))
}

pub(crate) fn read_tiff_ifd(
    tiff: &[u8],
    offset: usize,
    be: bool,
    mut visit: impl FnMut(u16, u16, &[u8]),
) {
    if offset.checked_add(2).is_none_or(|e| e > tiff.len()) {
        return;
    }
    let count = (rd_u16(&tiff[offset..offset + 2], be) as usize).min(MAX_TIFF_IFD_ENTRIES);
    for idx in 0..count {
        let Some(pos) = offset
            .checked_add(2 + idx * 12)
            .filter(|&p| p + 12 <= tiff.len())
        else {
            break;
        };
        let e = &tiff[pos..pos + 12];
        let (tag, ftype) = (rd_u16(&e[0..2], be), rd_u16(&e[2..4], be));
        let elem = match ftype {
            1 | 2 | 6 | 7 => 1usize,
            3 | 8 => 2,
            4 | 9 | 11 | 13 => 4,
            5 | 10 | 12 => 8,
            _ => continue,
        };
        let Some(n) = (rd_u32(&e[4..8], be) as usize)
            .checked_mul(elem)
            .filter(|&n| (1..=MAX_EXIF_BYTES).contains(&n))
        else {
            continue;
        };
        let slice = if n <= 4 {
            &e[8..8 + n]
        } else {
            let off = rd_u32(&e[8..12], be) as usize;
            let Some(end) = off.checked_add(n).filter(|&end| end <= tiff.len()) else {
                continue;
            };
            &tiff[off..end]
        };
        visit(tag, ftype, slice);
    }
}

fn decode_exif_ascii(bytes: &[u8]) -> String {
    decode_utf8_or_latin1(bytes.split(|&b| b == 0).next().unwrap_or(bytes))
        .trim()
        .to_string()
}

fn trim_nuls(mut bytes: &[u8]) -> &[u8] {
    while let Some(r) = bytes.strip_suffix(&[0]) {
        bytes = r;
    }
    bytes
}

fn decode_exif_user_comment(bytes: &[u8], be: bool) -> String {
    if let Some((prefix, payload)) = bytes.split_at_checked(8) {
        match prefix {
            b"ASCII\0\0\0" => return decode_utf8_or_latin1(trim_nuls(payload)).trim().into(),
            b"JIS\0\0\0\0\0" => {
                return encoding_rs::SHIFT_JIS
                    .decode(trim_nuls(payload))
                    .0
                    .trim()
                    .into()
            }
            b"UNICODE\0" | b"\0\0\0\0\0\0\0\0" => {
                if prefix == b"\0\0\0\0\0\0\0\0" {
                    if let Some(s) = std::str::from_utf8(trim_nuls(payload))
                        .ok()
                        .filter(|s| !s.contains('\0'))
                    {
                        return s.trim().into();
                    }
                }
                return decode_utf16_smart(payload, be)
                    .trim_matches('\0')
                    .trim()
                    .into();
            }
            _ => {}
        }
    }
    decode_utf8_or_latin1(trim_nuls(bytes)).trim().into()
}

fn decode_utf16_smart(bytes: &[u8], be: bool) -> String {
    if bytes.len() < 2 {
        return String::new();
    }
    if let Some(r) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return encoding_rs::UTF_16BE.decode(r).0.into_owned();
    }
    if let Some(r) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return encoding_rs::UTF_16LE.decode(r).0.into_owned();
    }
    // Pillow/A1111 often writes UTF-16BE inside LE TIFFs; infer byte order from zero-byte positions.
    let (mut even_z, mut odd_z) = (0usize, 0usize);
    for &[hi, lo] in bytes.as_chunks::<2>().0.iter().take(128) {
        if hi == 0 && lo != 0 {
            even_z += 1;
        } else if lo == 0 && hi != 0 {
            odd_z += 1;
        }
    }
    let enc = if (even_z != odd_z && even_z > odd_z) || (even_z == odd_z && be) {
        encoding_rs::UTF_16BE
    } else {
        encoding_rs::UTF_16LE
    };
    enc.decode(&bytes[..bytes.len() & !1]).0.into_owned()
}

// Sidecar & date helpers.

fn load_sidecar_json(
    candidate: &Path,
    roots: &MediaRoots,
) -> Option<(PathBuf, Map<String, Value>)> {
    let verified = resolve_allowed_path(&candidate.to_string_lossy(), roots).ok()?;
    let buf = read_open_file_bounded(File::open(&verified).ok()?, MAX_SIDECAR_JSON_BYTES).ok()?;
    if buf.is_empty() {
        return None;
    }
    match serde_json::from_slice::<Value>(&buf).ok()? {
        Value::Object(obj) => Some((verified, obj)),
        _ => None,
    }
}

fn canonical_page_url(site: &str, post_id: &str, author: &str) -> Option<String> {
    if post_id.is_empty() || !is_digits(post_id.as_bytes()) {
        return None;
    }
    let lower = site.to_ascii_lowercase();
    if lower.contains("pixiv") {
        return Some(format!("https://www.pixiv.net/artworks/{post_id}"));
    }
    if matches!(lower.as_str(), "twitter" | "x") {
        let ok = !author.is_empty()
            && author
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_');
        return Some(if ok {
            format!("https://x.com/{author}/status/{post_id}")
        } else {
            format!("https://x.com/i/web/status/{post_id}")
        });
    }
    None
}

fn extract_sidecar_tags(obj: &Map<String, Value>) -> Vec<String> {
    let (mut tags, mut seen) = (Vec::new(), HashSet::new());
    let mut push = |raw: &str| {
        if tags.len() < MAX_SIDECAR_TAGS {
            if let Some(t) = trimmed_non_empty(raw) {
                let cleaned = truncate_chars(t, 128);
                if seen.insert(cleaned.to_ascii_lowercase()) {
                    tags.push(cleaned);
                }
            }
        }
    };
    match obj.get("tags") {
        Some(Value::Array(arr)) => {
            for item in arr {
                match item {
                    Value::String(s) => push(s),
                    Value::Object(m) => {
                        for k in ["name", "translated_name"] {
                            if let Some(s) = m.get(k).and_then(Value::as_str) {
                                push(s);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Some(Value::String(s)) => s
            .split(if s.contains(',') { ',' } else { ' ' })
            .for_each(&mut push),
        _ => {}
    }
    for k in
        "tag_string_character tag_string_artist tag_string_general tag_string_copyright".split(' ')
    {
        if let Some(s) = obj.get(k).and_then(Value::as_str) {
            s.split_whitespace().for_each(&mut push);
        }
    }
    tags
}

fn normalize_json_date(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => normalize_candidate_date(s),
        Value::Number(n) => {
            let ts = n.as_i64().or_else(|| n.as_f64().map(|f| f as i64))?;
            let secs = if ts.abs() >= 100_000_000_000 {
                ts / 1000
            } else {
                ts
            };
            normalize_candidate_date(
                &DateTime::<Utc>::from_timestamp(secs, 0)?
                    .format("%Y-%m-%d")
                    .to_string(),
            )
        }
        _ => None,
    }
}

pub fn normalize_candidate_date(raw: &str) -> Option<String> {
    let t = raw.trim();
    let b = t.as_bytes();
    let (ys, ms, ds) = if b.len() >= 10
        && is_digits(&b[..4])
        && matches!(b[4], b'-' | b':' | b'/')
        && is_digits(&b[5..7])
        && matches!(b[7], b'-' | b':' | b'/')
        && is_digits(&b[8..10])
    {
        (&t[..4], &t[5..7], &t[8..10])
    } else if b.len() >= 8 && is_digits(&b[..8]) && (b.len() == 8 || !b[8].is_ascii_digit()) {
        (&t[..4], &t[4..6], &t[6..8])
    } else {
        return None;
    };
    let (y, m, d) = (ys.parse().ok()?, ms.parse().ok()?, ds.parse().ok()?);
    (1970..=2100)
        .contains(&y)
        .then(|| NaiveDate::from_ymd_opt(y, m, d))
        .flatten()
        .map(|date| date.format("%Y-%m-%d").to_string())
}

fn normalize_exif_timestamp(raw: &str, norm_date: &str) -> String {
    let t = raw.trim();
    let b = t.as_bytes();
    if b.len() >= 19
        && matches!(b[10], b' ' | b'T')
        && is_digits(&b[11..13])
        && b[13] == b':'
        && is_digits(&b[14..16])
        && b[16] == b':'
        && is_digits(&b[17..19])
    {
        return format!("{norm_date} {}", &t[11..19]);
    }
    norm_date.to_string()
}

fn json_to_i64(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
        .or_else(|| v.as_f64().map(|f| f.round() as i64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

fn json_to_f64(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_i64().map(|i| i as f64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        .filter(|n| n.is_finite())
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

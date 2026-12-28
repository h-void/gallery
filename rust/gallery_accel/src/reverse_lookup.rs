//! On-demand reverse image lookup provenance (SauceNAO, IQDB, manual helper links).

use std::fs;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use regex::Regex;
use reqwest::header::CONTENT_TYPE;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use url::Url;

use crate::db::{load_json_setting, save_json_setting, table_exists_bool, utc_now_iso, DbPool};
use crate::image_preview::image_preview_bytes_from_memory;
use crate::ingest_clipper::{
    ensure_bridge_tables, parse_source_hints, validate_http_source_url, BridgeClientError,
};
use crate::item_dates::canonical_of_raw;
use crate::media_roots::MediaRoots;
use crate::media_serve::resolve_allowed_path;
use crate::media_type::parse_manual_date_input;
use crate::multi_source_bridge::{
    allow_private_bridges_from_env, build_ssrf_http_client, validate_outbound_url,
};
use crate::notifications::is_masked_secret_placeholder;
use crate::remote_backup::redact_secrets_from_text;
use crate::sfw_filter::check_item_allowed_in_sfw;

pub const KEY_REVERSE_LOOKUP_SETTINGS: &str = "reverse_lookup_settings_v1";
pub const DEFAULT_MIN_SIMILARITY: f64 = 65.0;
pub const REVERSE_LOOKUP_MAX_EDGE: u32 = 512;
pub const SAUCENAO_API_ENDPOINT: &str = "https://saucenao.com/search.php";
pub const IQDB_API_ENDPOINT: &str = "https://iqdb.org/";

const MASKED_PLACEHOLDER: &str = "********";
const MAX_SOURCE_IMAGE_READ_BYTES: u64 = 50 * 1024 * 1024;
const MAX_UPSTREAM_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(25);

fn default_min_similarity() -> f64 {
    DEFAULT_MIN_SIMILARITY
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReverseLookupSettings {
    pub saucenao_api_key: String,
    #[serde(default = "default_min_similarity")]
    pub min_similarity: f64,
}

impl Default for ReverseLookupSettings {
    fn default() -> Self {
        Self {
            saucenao_api_key: String::new(),
            min_similarity: DEFAULT_MIN_SIMILARITY,
        }
    }
}

fn clamp_similarity(v: f64) -> f64 {
    if v.is_finite() {
        v.clamp(0.0, 100.0)
    } else {
        DEFAULT_MIN_SIMILARITY
    }
}

pub fn redacted_reverse_lookup_settings_value(settings: &ReverseLookupSettings) -> Value {
    let configured = !settings.saucenao_api_key.trim().is_empty();
    json!({
        "ok": true,
        "saucenao_api_key": if configured { MASKED_PLACEHOLDER } else { "" },
        "saucenao_api_key_configured": configured,
        "min_similarity": settings.min_similarity.clamp(0.0, 100.0),
    })
}

pub fn load_reverse_lookup_settings(conn: &Connection) -> Result<ReverseLookupSettings> {
    let mut parsed: ReverseLookupSettings = load_json_setting(conn, KEY_REVERSE_LOOKUP_SETTINGS)?;
    parsed.min_similarity = clamp_similarity(parsed.min_similarity);
    Ok(parsed)
}

pub fn save_reverse_lookup_settings(
    conn: &Connection,
    settings: &ReverseLookupSettings,
) -> Result<ReverseLookupSettings> {
    ensure_bridge_tables(conn)?;
    let clean = ReverseLookupSettings {
        saucenao_api_key: settings.saucenao_api_key.trim().to_string(),
        min_similarity: clamp_similarity(settings.min_similarity),
    };
    save_json_setting(conn, KEY_REVERSE_LOOKUP_SETTINGS, &clean)?;
    Ok(clean)
}

pub fn merge_reverse_lookup_settings_update(
    existing: &ReverseLookupSettings,
    patch: &Value,
) -> std::result::Result<ReverseLookupSettings, String> {
    let obj = patch
        .as_object()
        .ok_or_else(|| "reverse lookup settings payload must be a JSON object".to_string())?;
    let mut next = existing.clone();
    if let Some(v) = obj.get("saucenao_api_key") {
        let raw = v.as_str().ok_or("saucenao_api_key must be a string")?;
        if !is_masked_secret_placeholder(raw) {
            if raw.len() > 256 || raw.chars().any(char::is_control) {
                return Err("saucenao_api_key is invalid".to_string());
            }
            next.saucenao_api_key = raw.trim().to_string();
        }
    }
    if let Some(v) = obj.get("min_similarity") {
        let num = v
            .as_f64()
            .ok_or("min_similarity must be a number between 0 and 100")?;
        if !num.is_finite() || !(0.0..=100.0).contains(&num) {
            return Err("min_similarity must be between 0 and 100".to_string());
        }
        next.min_similarity = num;
    }
    Ok(next)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReverseLookupProvider {
    SauceNao,
    Iqdb,
    Links,
}

impl ReverseLookupProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SauceNao => "saucenao",
            Self::Iqdb => "iqdb",
            Self::Links => "links",
        }
    }

    pub fn parse(raw: &str) -> std::result::Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "saucenao" => Ok(Self::SauceNao),
            "iqdb" => Ok(Self::Iqdb),
            "links" => Ok(Self::Links),
            other => Err(format!(
                "unsupported reverse lookup provider '{other}'; expected saucenao, iqdb, or links"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReverseLookupMatch {
    pub similarity: f64,
    pub title: String,
    pub artist: String,
    pub source_url: String,
    pub pixiv_id: Option<String>,
    pub danbooru_id: Option<String>,
    pub date_hint: Option<String>,
    pub index_name: String,
    pub thumbnail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReverseLookupHelperLink {
    pub provider: String,
    pub label: String,
    pub url: String,
    pub mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReverseLookupResponse {
    pub ok: bool,
    pub item_id: i64,
    pub requested_provider: String,
    pub executed_provider: String,
    pub api_key_configured: bool,
    pub min_similarity: f64,
    pub preview_max_edge: u32,
    pub preview_bytes_len: usize,
    pub matches: Vec<ReverseLookupMatch>,
    pub helper_links: Vec<ReverseLookupHelperLink>,
    pub existing_source: Option<Value>,
    pub note: Option<String>,
}

pub fn build_helper_links() -> Vec<ReverseLookupHelperLink> {
    [
        ("saucenao", "SauceNAO", "https://saucenao.com/"),
        ("iqdb", "IQDB", "https://iqdb.org/"),
        ("ascii2d", "ASCII2D", "https://ascii2d.net/"),
    ]
    .into_iter()
    .map(|(provider, label, url)| ReverseLookupHelperLink {
        provider: provider.to_string(),
        label: label.to_string(),
        url: url.to_string(),
        mode: "manual_upload".to_string(),
    })
    .collect()
}

fn load_existing_item_source(conn: &Connection, item_id: i64) -> Option<Value> {
    if table_exists_bool(conn, "item_sources") {
        if let Ok(Some(row)) = conn
            .query_row(
                "SELECT source_url, post_id, site, author_handle, captured_at FROM item_sources WHERE item_id = ?1",
                params![item_id],
                |r| {
                    Ok(json!({
                        "origin": "item_sources",
                        "source_url": r.get::<_, String>(0)?,
                        "post_id": r.get::<_, String>(1)?,
                        "site": r.get::<_, String>(2)?,
                        "author_handle": r.get::<_, String>(3)?,
                        "captured_at": r.get::<_, String>(4)?,
                    }))
                },
            )
            .optional()
        {
            return Some(row);
        }
    }
    if table_exists_bool(conn, "item_metadata") {
        return conn
            .query_row(
                "SELECT source_url, post_id FROM item_metadata WHERE item_id = ?1 AND source_url != ''",
                params![item_id],
                |r| {
                    Ok(json!({
                        "origin": "item_metadata",
                        "source_url": r.get::<_, String>(0)?,
                        "post_id": r.get::<_, String>(1)?,
                    }))
                },
            )
            .optional()
            .ok()
            .flatten();
    }
    None
}

struct PreparedItemLookup {
    file_path: String,
    media_type: String,
    existing_source: Option<Value>,
    settings: ReverseLookupSettings,
}

fn prepare_item_lookup_from_db(conn: &Connection, item_id: i64) -> Result<PreparedItemLookup> {
    let row: Option<(String, String, i64)> = conn
        .query_row(
            "SELECT file_path, media_type, missing FROM items WHERE id = ?1",
            params![item_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((file_path, media_type, 0)) = row else {
        return Err(anyhow!(BridgeClientError::not_found("item not found")));
    };
    if !check_item_allowed_in_sfw(conn, item_id)? {
        return Err(anyhow!(BridgeClientError::forbidden(
            "item is hidden by SFW mode"
        )));
    }
    Ok(PreparedItemLookup {
        file_path,
        media_type,
        existing_source: load_existing_item_source(conn, item_id),
        settings: load_reverse_lookup_settings(conn)?,
    })
}

pub fn generate_lookup_jpeg_in_memory(
    file_path: &str,
    media_type: &str,
    roots: &MediaRoots,
) -> Result<Vec<u8>> {
    if media_type != "image" {
        return Err(anyhow!(BridgeClientError::bad_request(
            "reverse lookup only supports image items"
        )));
    }
    let resolved = resolve_allowed_path(file_path, roots)
        .map_err(|_| BridgeClientError::not_found("item file not found or not allowed"))?;
    if fs::metadata(&resolved)
        .context("stat image file for reverse lookup")?
        .len()
        > MAX_SOURCE_IMAGE_READ_BYTES
    {
        return Err(anyhow!(BridgeClientError::payload_too_large(
            "source image exceeds maximum size for in-memory preview generation"
        )));
    }
    let raw = fs::read(&resolved).context("read image file for reverse lookup")?;
    image_preview_bytes_from_memory(&raw, REVERSE_LOOKUP_MAX_EDGE)
        .context("generate <=512px in-memory JPEG preview for reverse lookup")
}

pub fn build_multipart_form_bytes(
    fields: &[(&str, &str)],
    file_field: (&str, &str, &str, &[u8]),
) -> (String, Vec<u8>) {
    let boundary = format!("----GalleryLookup{}", uuid::Uuid::new_v4().simple());
    let mut body = Vec::with_capacity(file_field.3.len() + 1024);
    for (name, val) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{val}\r\n"
            )
            .as_bytes(),
        );
    }
    let (field_name, filename, content_type, data) = file_field;
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{field_name}\"; filename=\"{filename}\"\r\n\
             Content-Type: {content_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

fn safe_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed
        .strip_prefix("//")
        .map(|rest| format!("https://{rest}"))
        .unwrap_or_else(|| trimmed.to_string());
    Url::parse(&normalized)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .map(|u| u.to_string())
}

fn scalar_string_opt(val: Option<&Value>) -> Option<String> {
    match val {
        Some(Value::String(s)) => (!s.trim().is_empty()).then(|| s.trim().to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::Array(arr)) => {
            let joined: Vec<String> = arr
                .iter()
                .filter_map(|v| match v {
                    Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                })
                .collect();
            (!joined.is_empty()).then(|| joined.join(", "))
        }
        _ => None,
    }
}

fn extract_date_hint(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    static YMD_RE: OnceLock<Regex> = OnceLock::new();
    let caps = YMD_RE
        .get_or_init(|| Regex::new(r"(\d{4})[-/](\d{2})(?:[-/](\d{2}))?").unwrap())
        .captures(trimmed)?;
    let candidate = match caps.get(3) {
        Some(day) => format!("{}-{}-{}", &caps[1], &caps[2], day.as_str()),
        None => format!("{}-{}", &caps[1], &caps[2]),
    };
    parse_manual_date_input(&candidate)
}

fn sort_matches_desc(matches: &mut [ReverseLookupMatch]) {
    matches.sort_by(|a, b| {
        b.similarity
            .partial_cmp(&a.similarity)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
}

pub fn parse_saucenao_json(raw: &Value, min_similarity: f64) -> Result<Vec<ReverseLookupMatch>> {
    if let Some(status) = raw.pointer("/header/status").and_then(Value::as_i64) {
        if status < 0 {
            let msg = raw
                .pointer("/header/message")
                .and_then(Value::as_str)
                .unwrap_or("SauceNAO returned an error status");
            return Err(anyhow!(BridgeClientError::bad_gateway(format!(
                "SauceNAO error ({status}): {msg}"
            ))));
        }
    }
    let Some(results) = raw.get("results").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut matches = Vec::new();
    for entry in results {
        let (Some(header), Some(data)) = (
            entry.get("header").and_then(Value::as_object),
            entry.get("data").and_then(Value::as_object),
        ) else {
            continue;
        };
        let similarity = match header.get("similarity") {
            Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
            Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
            _ => 0.0,
        };
        if !similarity.is_finite() || similarity < min_similarity {
            continue;
        }
        let pixiv_id = scalar_string_opt(data.get("pixiv_id"));
        let danbooru_id = scalar_string_opt(data.get("danbooru_id"));
        let mut source_url = data
            .get("ext_urls")
            .and_then(Value::as_array)
            .and_then(|arr| arr.iter().filter_map(Value::as_str).find_map(safe_http_url))
            .or_else(|| {
                data.get("source")
                    .and_then(Value::as_str)
                    .and_then(safe_http_url)
            })
            .unwrap_or_default();
        if source_url.is_empty() {
            if let Some(pid) = &pixiv_id {
                source_url = format!("https://www.pixiv.net/artworks/{pid}");
            } else if let Some(did) = &danbooru_id {
                source_url = format!("https://danbooru.donmai.us/posts/{did}");
            }
        }
        let first_field = |keys: &[&str]| keys.iter().find_map(|k| scalar_string_opt(data.get(*k)));
        matches.push(ReverseLookupMatch {
            similarity,
            title: first_field(&["title", "eng_name", "jp_name", "source"]).unwrap_or_default(),
            artist: first_field(&[
                "member_name",
                "author_name",
                "creator",
                "twitter_user_handle",
                "pawoo_user_display_name",
            ])
            .unwrap_or_default(),
            source_url,
            pixiv_id,
            danbooru_id,
            date_hint: first_field(&["created_at", "date", "published"])
                .and_then(|raw_date| extract_date_hint(&raw_date)),
            index_name: scalar_string_opt(header.get("index_name")).unwrap_or_default(),
            thumbnail: header
                .get("thumbnail")
                .and_then(Value::as_str)
                .and_then(safe_http_url)
                .unwrap_or_default(),
        });
    }
    sort_matches_desc(&mut matches);
    Ok(matches)
}

pub fn parse_iqdb_html(html: &str, min_similarity: f64) -> Vec<ReverseLookupMatch> {
    static TABLE_RE: OnceLock<Regex> = OnceLock::new();
    static SIM_RE: OnceLock<Regex> = OnceLock::new();
    static LINK_RE: OnceLock<Regex> = OnceLock::new();
    let table_re =
        TABLE_RE.get_or_init(|| Regex::new(r"(?is)<table\b[^>]*>(.*?)</table>").unwrap());
    let sim_re = SIM_RE.get_or_init(|| Regex::new(r"(\d+(?:\.\d+)?)%\s*similarity").unwrap());
    let link_re = LINK_RE.get_or_init(|| Regex::new(r#"(?i)href\s*=\s*["']([^"']+)["']"#).unwrap());

    let mut matches = Vec::new();
    for caps in table_re.captures_iter(html) {
        let block = &caps[1];
        if !block.contains("Best match") && !block.contains("Additional match") {
            continue;
        }
        let Some(sim_caps) = sim_re.captures(block) else {
            continue;
        };
        let similarity = sim_caps[1].parse::<f64>().unwrap_or(0.0);
        if !similarity.is_finite() || similarity < min_similarity {
            continue;
        }
        let Some(source_url) = link_re
            .captures_iter(block)
            .filter_map(|c| safe_http_url(&c[1]))
            .find(|u| !u.contains("iqdb.org"))
        else {
            continue;
        };
        let hints = parse_source_hints(&source_url);
        let non_empty_id = |site: &str| {
            (hints.site == site && !hints.post_id.is_empty()).then(|| hints.post_id.clone())
        };
        matches.push(ReverseLookupMatch {
            similarity,
            title: String::new(),
            artist: hints.author_handle,
            source_url,
            pixiv_id: non_empty_id("pixiv"),
            danbooru_id: non_empty_id("danbooru"),
            date_hint: None,
            index_name: "IQDB".to_string(),
            thumbnail: String::new(),
        });
    }
    sort_matches_desc(&mut matches);
    matches
}

async fn post_lookup_multipart(
    label: &str,
    endpoint: &str,
    allow_private: bool,
    fields: &[(&str, &str)],
    jpeg_bytes: &[u8],
    secrets: &[&str],
) -> Result<Vec<u8>> {
    let parsed_url = validate_outbound_url(endpoint, allow_private)
        .map_err(|e| BridgeClientError::bad_request(format!("{label} endpoint refused: {e}")))?;
    let client = build_ssrf_http_client(&parsed_url, allow_private, LOOKUP_TIMEOUT)?;
    let (content_type, body) =
        build_multipart_form_bytes(fields, ("file", "lookup.jpg", "image/jpeg", jpeg_bytes));
    let mut resp = client
        .post(parsed_url)
        .header(CONTENT_TYPE, content_type)
        .body(body)
        .send()
        .await
        .map_err(|e| {
            let scrubbed = redact_secrets_from_text(&e.to_string(), secrets);
            anyhow!(BridgeClientError::bad_gateway(format!(
                "{label} request failed: {scrubbed}"
            )))
        })?;
    let status = resp.status();
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > MAX_UPSTREAM_RESPONSE_BYTES {
            return Err(anyhow!(BridgeClientError::bad_gateway(
                "reverse lookup upstream response exceeded size limit"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        return Err(anyhow!(BridgeClientError::bad_gateway(format!(
            "{label} returned HTTP {}",
            status.as_u16()
        ))));
    }
    Ok(buf)
}

pub async fn run_reverse_lookup(
    pool: &Arc<DbPool>,
    roots: &MediaRoots,
    item_id: i64,
    provider_raw: &str,
    min_similarity_override: Option<f64>,
) -> Result<ReverseLookupResponse> {
    run_reverse_lookup_with_endpoints(
        pool,
        roots,
        item_id,
        provider_raw,
        min_similarity_override,
        SAUCENAO_API_ENDPOINT,
        IQDB_API_ENDPOINT,
        allow_private_bridges_from_env(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_reverse_lookup_with_endpoints(
    pool: &Arc<DbPool>,
    roots: &MediaRoots,
    item_id: i64,
    provider_raw: &str,
    min_similarity_override: Option<f64>,
    saucenao_endpoint: &str,
    iqdb_endpoint: &str,
    allow_private: bool,
) -> Result<ReverseLookupResponse> {
    let provider =
        ReverseLookupProvider::parse(provider_raw).map_err(BridgeClientError::bad_request)?;
    let pool_clone = Arc::clone(pool);
    let prepared = tokio::task::spawn_blocking(move || {
        let conn = pool_clone.get()?;
        prepare_item_lookup_from_db(&conn, item_id)
    })
    .await
    .map_err(|e| anyhow!("reverse lookup DB task failed: {e}"))??;

    let min_similarity = min_similarity_override
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.0, 100.0))
        .unwrap_or(prepared.settings.min_similarity);
    let api_key = prepared.settings.saucenao_api_key.trim().to_string();
    let api_key_configured = !api_key.is_empty();
    let helper_links = build_helper_links();

    let build_resp = |executed: &str,
                      preview_bytes_len: usize,
                      matches: Vec<ReverseLookupMatch>,
                      note: Option<String>| {
        ReverseLookupResponse {
            ok: true,
            item_id,
            requested_provider: provider.as_str().to_string(),
            executed_provider: executed.to_string(),
            api_key_configured,
            min_similarity,
            preview_max_edge: REVERSE_LOOKUP_MAX_EDGE,
            preview_bytes_len,
            matches,
            helper_links,
            existing_source: prepared.existing_source,
            note,
        }
    };

    if provider == ReverseLookupProvider::Links {
        return Ok(build_resp("links", 0, Vec::new(), None));
    }
    if provider == ReverseLookupProvider::SauceNao && !api_key_configured {
        return Ok(build_resp(
            "links",
            0,
            Vec::new(),
            Some(
                "SauceNAO API key is not configured; use the manual helper links or configure saucenao_api_key."
                    .to_string(),
            ),
        ));
    }

    let (file_path, media_type, roots_clone) = (
        prepared.file_path.clone(),
        prepared.media_type.clone(),
        roots.clone(),
    );
    let jpeg_bytes = tokio::task::spawn_blocking(move || {
        generate_lookup_jpeg_in_memory(&file_path, &media_type, &roots_clone)
    })
    .await
    .map_err(|e| anyhow!("reverse lookup preview task failed: {e}"))??;
    let preview_bytes_len = jpeg_bytes.len();

    let matches = match provider {
        ReverseLookupProvider::SauceNao => {
            let raw_bytes = post_lookup_multipart(
                "SauceNAO",
                saucenao_endpoint,
                allow_private,
                &[
                    ("output_type", "2"),
                    ("api_key", api_key.as_str()),
                    ("db", "999"),
                    ("numres", "8"),
                ],
                &jpeg_bytes,
                &[&api_key],
            )
            .await?;
            let payload: Value = serde_json::from_slice(&raw_bytes).map_err(|e| {
                let scrubbed = redact_secrets_from_text(&e.to_string(), &[&api_key]);
                anyhow!(BridgeClientError::bad_gateway(format!(
                    "SauceNAO returned invalid JSON: {scrubbed}"
                )))
            })?;
            parse_saucenao_json(&payload, min_similarity)?
        }
        ReverseLookupProvider::Iqdb => {
            let raw_bytes =
                post_lookup_multipart("IQDB", iqdb_endpoint, allow_private, &[], &jpeg_bytes, &[])
                    .await?;
            parse_iqdb_html(&String::from_utf8_lossy(&raw_bytes), min_similarity)
        }
        ReverseLookupProvider::Links => unreachable!(),
    };
    Ok(build_resp(
        provider.as_str(),
        preview_bytes_len,
        matches,
        None,
    ))
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct ApplySourceRequest {
    pub source_url: Option<String>,
    pub post_id: Option<String>,
    pub site: Option<String>,
    pub author_handle: Option<String>,
    pub manual_date: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplySourceResult {
    pub ok: bool,
    pub item_id: i64,
    pub source_url: Option<String>,
    pub post_id: Option<String>,
    pub site: Option<String>,
    pub author_handle: Option<String>,
    pub manual_date: Option<String>,
    pub date: String,
}

pub fn apply_item_source(
    conn: &Connection,
    item_id: i64,
    req: &ApplySourceRequest,
) -> Result<ApplySourceResult> {
    ensure_bridge_tables(conn)?;
    fn trim_opt(opt: &Option<String>) -> Option<&str> {
        opt.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }
    let clean_url = trim_opt(&req.source_url)
        .map(|raw| validate_http_source_url(raw).map_err(BridgeClientError::bad_request))
        .transpose()?;
    let parsed_date = trim_opt(&req.manual_date)
        .map(|raw| {
            let normalized = parse_manual_date_input(raw).ok_or_else(|| {
                BridgeClientError::bad_request(format!("invalid manual_date: {raw}"))
            })?;
            Ok::<_, BridgeClientError>((normalized.clone(), canonical_of_raw(&normalized)))
        })
        .transpose()?;
    if clean_url.is_none() && parsed_date.is_none() {
        return Err(anyhow!(BridgeClientError::bad_request(
            "source_url or manual_date is required"
        )));
    }
    let exists_row: Option<(i64, String, Option<String>, i64)> = conn
        .query_row(
            "SELECT artist_id, date, manual_date, missing FROM items WHERE id = ?1",
            params![item_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((_, existing_date, existing_manual_date, 0)) = exists_row else {
        return Err(anyhow!(BridgeClientError::not_found("item not found")));
    };
    if !check_item_allowed_in_sfw(conn, item_id)? {
        return Err(anyhow!(BridgeClientError::forbidden(
            "item is hidden by SFW mode"
        )));
    }

    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("begin apply_item_source transaction")?;
    let (saved_site, saved_post_id, saved_author) = if let Some(ref url) = clean_url {
        let hints = parse_source_hints(url);
        let site = trim_opt(&req.site)
            .map(str::to_string)
            .unwrap_or(hints.site);
        let post_id = trim_opt(&req.post_id)
            .map(str::to_string)
            .unwrap_or(hints.post_id);
        let author_handle = trim_opt(&req.author_handle)
            .map(str::to_string)
            .unwrap_or(hints.author_handle);
        tx.execute(
            "INSERT INTO item_sources (item_id, source_url, post_id, site, author_handle, captured_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(item_id) DO UPDATE SET
               source_url = excluded.source_url, post_id = excluded.post_id,
               site = excluded.site, author_handle = excluded.author_handle,
               captured_at = excluded.captured_at",
            params![item_id, url, post_id, site, author_handle, utc_now_iso()],
        )?;
        (Some(site), Some(post_id), Some(author_handle))
    } else {
        (None, None, None)
    };
    let (final_manual_date, final_date) = if let Some((raw_date, canonical)) = parsed_date {
        tx.execute(
            "UPDATE items SET manual_date = ?1, date = ?2 WHERE id = ?3",
            params![raw_date, canonical, item_id],
        )?;
        (Some(raw_date), canonical)
    } else {
        (existing_manual_date, existing_date)
    };
    tx.commit().context("commit apply_item_source")?;
    crate::db::bump_db_write_generation();

    Ok(ApplySourceResult {
        ok: true,
        item_id,
        source_url: clean_url,
        post_id: saved_post_id,
        site: saved_site,
        author_handle: saved_author,
        manual_date: final_manual_date,
        date: final_date,
    })
}

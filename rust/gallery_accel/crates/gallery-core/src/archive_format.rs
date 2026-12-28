//! Validated, versioned folder archive naming profiles.
//!
//! Profiles live in `app_settings` as JSON. This module deliberately keeps
//! rendering separate from database and filesystem work so previews and
//! generated plans use the same validation.

use anyhow::{anyhow, bail, ensure, Context, Result};
use chrono::{Datelike, NaiveDate};
use serde_json::{json, Value};

pub const ARCHIVE_FORMAT_SETTINGS_KEY: &str = "folder_rename_format_profiles_v1";
const SETTINGS_VERSION: i64 = 1;
const DEFAULT_PROFILE_ID: &str = "default";
const MAX_TEMPLATE_LEN: usize = 512;
const MAX_TOKEN_VALUE_LEN: usize = 160;
const TOKENS_LIST: &str =
    "artist date year month tags title folder index user userID user_id id name ext site service task_date";

#[derive(Debug, Clone, Default)]
pub struct RenderContext {
    pub artist: String,
    pub date: String,
    pub tags: Vec<String>,
    pub title: String,
    pub folder: String,
    pub index: usize,
    pub user_id: Option<String>,
    pub id: Option<String>,
    pub ext: Option<String>,
    pub site: Option<String>,
    pub service: Option<String>,
    pub task_date: Option<String>,
}

impl RenderContext {
    pub fn for_archive(
        artist: &str,
        date: &str,
        tags: Vec<String>,
        title: &str,
        folder: &str,
        index: usize,
    ) -> Self {
        Self {
            artist: artist.into(),
            date: date.into(),
            tags,
            title: title.into(),
            folder: folder.into(),
            index,
            ..Default::default()
        }
    }

    pub fn with_ids(mut self, artist_id: i64, id: i64) -> Self {
        self.user_id = Some(artist_id.to_string());
        self.id = Some(id.to_string());
        self
    }

    pub fn with_ext(mut self, ext: Option<&str>) -> Self {
        self.ext = ext.map(str::to_string);
        self
    }
}

#[derive(Debug, Clone)]
pub struct RenderedTarget {
    pub target_folder: String,
    pub tokens: Value,
}

#[derive(Debug, Clone)]
enum TemplatePart {
    Text(String),
    Token(String),
}

pub fn default_settings() -> Value {
    settings_doc(default_profile())
}

fn settings_doc(profile: Value) -> Value {
    json!({
        "version": SETTINGS_VERSION,
        "active_profile_id": DEFAULT_PROFILE_ID,
        "default_profile_id": DEFAULT_PROFILE_ID,
        "profiles": [profile],
        "artist_profile_ids": {},
    })
}

fn default_profile() -> Value {
    json!({
        "id": DEFAULT_PROFILE_ID, "name": "Default", "template": "{year}/{date} {tags}",
        "empty_value": "untitled", "tag_separator": "&", "date_format": "iso",
        "collision_strategy": "suffix",
    })
}

/// Normalize and validate a settings JSON document before it is persisted.
pub fn normalize_settings(input: &Value) -> Result<Value> {
    let obj = input
        .as_object()
        .ok_or_else(|| anyhow!("archive format settings must be an object"))?;
    let version = match obj.get("version") {
        Some(v) => v
            .as_i64()
            .ok_or_else(|| anyhow!("archive format settings version must be an integer"))?,
        None => SETTINGS_VERSION,
    };
    ensure!(
        version == SETTINGS_VERSION,
        "unsupported archive format settings version: {version}"
    );
    let fallback = json!([default_profile()]);
    let profiles = obj
        .get("profiles")
        .unwrap_or(&fallback)
        .as_array()
        .ok_or_else(|| anyhow!("profiles must be an array"))?;
    ensure!(
        !profiles.is_empty(),
        "at least one archive format profile is required"
    );
    let active_id = obj
        .get("active_profile_id")
        .or_else(|| obj.get("default_profile_id"))
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_PROFILE_ID)
        .trim();
    let selected = profiles
        .iter()
        .find(|p| p["id"].as_str() == Some(active_id))
        .or_else(|| {
            profiles
                .iter()
                .find(|p| p["id"].as_str() == Some(DEFAULT_PROFILE_ID))
        })
        .unwrap_or(&profiles[0]);
    let mut profile = normalize_profile(selected)?;
    profile["id"] = Value::String(DEFAULT_PROFILE_ID.into());
    profile["name"] = Value::String("Default".into());
    Ok(settings_doc(profile))
}

pub fn normalize_profile(input: &Value) -> Result<Value> {
    let obj = input
        .as_object()
        .ok_or_else(|| anyhow!("archive format profile must be an object"))?;
    let req = |k: &str, max: usize| parse_str(obj.get(k), k, None, max);
    let opt = |k: &str, def: &str, max: usize| parse_str(obj.get(k), k, Some(def), max);
    let check = |ok: bool, msg: &str| if ok { Ok(()) } else { bail!("{msg}") };
    let id = req("id", 64)?;
    check(
        id.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
        "profile id must use ASCII letters, numbers, underscore, or hyphen",
    )?;
    let name = req("name", 80)?;
    let template = req("template", MAX_TEMPLATE_LEN)?;
    validate_template(&template)?;
    let empty_value = sanitize_token_value(&opt("empty_value", "untitled", 80)?, "untitled");
    check(
        !empty_value.is_empty() && !matches!(empty_value.as_str(), "." | ".."),
        "empty_value cannot be empty or a traversal segment",
    )?;
    let tag_separator = opt("tag_separator", "&", 32)?;
    check(
        !tag_separator.chars().any(is_unsafe_token_char),
        "tag_separator contains unsafe filename characters",
    )?;
    let date_format = opt("date_format", "iso", 32)?;
    check(
        matches!(date_format.as_str(), "iso" | "compact" | "year_month"),
        "date_format must be iso, compact, or year_month",
    )?;
    let raw_col = obj
        .get("collision_strategy")
        .or_else(|| obj.get("conflict_strategy"))
        .or_else(|| obj.get("collision"));
    let collision_strategy = parse_str(raw_col, "collision_strategy", Some("suffix"), 32)?;
    check(
        matches!(collision_strategy.as_str(), "reject" | "suffix" | "merge"),
        "collision_strategy must be reject, suffix, or merge",
    )?;
    Ok(json!({
        "id": id, "name": name, "template": template, "empty_value": empty_value,
        "tag_separator": tag_separator, "date_format": date_format,
        "collision_strategy": collision_strategy,
    }))
}

pub fn validate_profiles_render(settings: &Value) -> Result<()> {
    let mut ctx = RenderContext::for_archive(
        "Artist",
        "2026-01-01",
        vec!["标签".into()],
        "标题",
        "文件夹",
        1,
    )
    .with_ids(1, 1)
    .with_ext(Some("jpg"));
    ctx.site = Some("site".into());
    ctx.service = Some("fanbox".into());
    ctx.task_date = Some("2026-01-01".into());
    for profile in settings["profiles"].as_array().into_iter().flatten() {
        let id = profile["id"].as_str().unwrap_or("unknown");
        render_profile(profile, &ctx).with_context(|| {
            format!("profile {id} failed a sample render; it would fail at runtime")
        })?;
    }
    Ok(())
}

fn parse_str(
    raw: Option<&Value>,
    key: &str,
    default: Option<&str>,
    max_len: usize,
) -> Result<String> {
    let Some(value) = raw else {
        return default
            .map(str::to_string)
            .ok_or_else(|| anyhow!("{key} must be a string"));
    };
    let s = value
        .as_str()
        .ok_or_else(|| anyhow!("{key} must be a string"))?
        .trim()
        .to_string();
    ensure!(default.is_some() || !s.is_empty(), "{key} cannot be empty");
    ensure!(s.chars().count() <= max_len, "{key} is too long");
    ensure!(
        !s.chars().any(char::is_control),
        "{key} cannot contain control characters"
    );
    Ok(s)
}

fn is_unsafe_path_char(ch: char) -> bool {
    ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*')
}

fn is_unsafe_token_char(ch: char) -> bool {
    is_unsafe_path_char(ch) || matches!(ch, '/' | '\\')
}

pub fn profile_for_artist(settings: &Value, _artist_id: i64) -> Result<(Value, String)> {
    Ok((
        profile_by_id(settings, DEFAULT_PROFILE_ID)?,
        DEFAULT_PROFILE_ID.into(),
    ))
}

pub fn profile_by_id(settings: &Value, _profile_id: &str) -> Result<Value> {
    normalize_settings(settings)?["profiles"]
        .as_array()
        .and_then(|p| p.first())
        .cloned()
        .ok_or_else(|| anyhow!("Default archive format profile is not configured"))
}

pub fn settings_response(settings: &Value, artist_id: Option<i64>) -> Result<Value> {
    let settings = normalize_settings(settings)?;
    let eff = profile_by_id(&settings, DEFAULT_PROFILE_ID)?;
    let tokens: Vec<&str> = TOKENS_LIST.split(' ').collect();
    Ok(json!({
        "ok": true, "settings": settings, "artist_id": artist_id,
        "effective_profile_id": eff["id"], "effective_profile": eff,
        "profile_source": DEFAULT_PROFILE_ID, "tokens": tokens,
    }))
}

pub fn validate_template(template: &str) -> Result<()> {
    let sample: String = parse_template(template)?
        .iter()
        .map(|p| match p {
            TemplatePart::Text(v) => v.as_str(),
            TemplatePart::Token(_) => "sample",
        })
        .collect();
    validate_rendered_target(&sample).context("unsafe archive format template")?;
    Ok(())
}

fn parse_template(template: &str) -> Result<Vec<TemplatePart>> {
    ensure!(!template.trim().is_empty(), "template cannot be empty");
    ensure!(
        template.chars().count() <= MAX_TEMPLATE_LEN,
        "template is too long"
    );
    ensure!(
        !template.chars().any(char::is_control),
        "template cannot contain control characters"
    );
    let (mut parts, mut rest) = (Vec::new(), template);
    while let Some(idx) = rest.find(['{', '}']) {
        ensure!(
            rest.as_bytes()[idx] != b'}',
            "unmatched '}}' in archive format template"
        );
        if idx > 0 {
            parts.push(TemplatePart::Text(rest[..idx].into()));
        }
        let after = &rest[idx + 1..];
        let close = after
            .find('}')
            .ok_or_else(|| anyhow!("unmatched '{{' in archive format template"))?;
        let token = &after[..close];
        ensure!(
            !token.is_empty() && !token.contains('{') && TOKENS_LIST.split(' ').any(|t| t == token),
            "unknown archive format token: {{{token}}}"
        );
        parts.push(TemplatePart::Token(token.into()));
        rest = &after[close + 1..];
    }
    if !rest.is_empty() {
        parts.push(TemplatePart::Text(rest.into()));
    }
    Ok(parts)
}

pub fn render_profile(profile: &Value, context: &RenderContext) -> Result<RenderedTarget> {
    let profile = normalize_profile(profile)?;
    let parts = parse_template(
        profile["template"]
            .as_str()
            .ok_or_else(|| anyhow!("profile template is missing"))?,
    )?;
    let empty = profile["empty_value"].as_str().unwrap_or("untitled");
    let tag_sep = profile["tag_separator"].as_str().unwrap_or("&");
    let date_fmt = profile["date_format"].as_str().unwrap_or("iso");
    let (date, year, month) = formatted_date(&context.date, date_fmt, empty);
    let san = |v: &str| sanitize_token_value(v, empty);
    let (artist, title, folder) = (
        san(&context.artist),
        san(&context.title),
        san(&context.folder),
    );
    let rendered_tags: Vec<String> = context
        .tags
        .iter()
        .map(|t| sanitize_token_value(t, ""))
        .filter(|t| !t.is_empty())
        .collect();
    let tags = if rendered_tags.is_empty() {
        empty.into()
    } else {
        san(&rendered_tags.join(tag_sep))
    };
    let index = context.index.max(1).to_string();
    let opt = |val: Option<&str>, fb: &str| {
        val.map(|v| sanitize_token_value(v, fb))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| fb.into())
    };
    let user_id = opt(context.user_id.as_deref(), empty);
    let id_val = opt(context.id.as_deref(), &index);
    let ext = opt(
        context.ext.as_deref().map(|v| v.trim_start_matches('.')),
        empty,
    );
    let (site, service) = (
        opt(context.site.as_deref(), empty),
        opt(context.service.as_deref(), empty),
    );
    let task_date = context
        .task_date
        .as_deref()
        .map(|v| formatted_date(v, date_fmt, empty).0)
        .unwrap_or_else(|| date.clone());

    let tokens = json!({
        "artist": artist, "user": artist, "userID": user_id, "user_id": user_id,
        "date": date, "year": year, "month": month, "tags": tags, "tag_values": rendered_tags,
        "title": title, "folder": folder, "name": folder, "index": index, "id": id_val,
        "ext": ext, "site": site, "service": service, "task_date": task_date,
    });
    let rendered: String = parts
        .iter()
        .map(|p| match p {
            TemplatePart::Text(v) => v.as_str(),
            TemplatePart::Token(k) => tokens[k].as_str().unwrap_or(""),
        })
        .collect();
    Ok(RenderedTarget {
        target_folder: validate_rendered_target(&rendered)?,
        tokens,
    })
}

fn formatted_date(raw: &str, format: &str, empty_value: &str) -> (String, String, String) {
    let parsed = parse_date(raw)
        .map(|d| (d, true))
        .or_else(|| parse_year_month(raw).map(|d| (d, false)));
    let Some((d, has_day)) = parsed else {
        return (empty_value.into(), empty_value.into(), empty_value.into());
    };
    let fmt = match (format, has_day) {
        ("compact", true) => "%Y%m%d",
        ("compact", false) => "%Y%m",
        ("year_month", _) | (_, false) => "%Y-%m",
        _ => "%Y-%m-%d",
    };
    (
        d.format(fmt).to_string(),
        format!("{:04}", d.year()),
        format!("{:02}", d.month()),
    )
}

fn parse_date(raw: &str) -> Option<NaiveDate> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    for cand in [raw, raw.get(..10).unwrap_or(raw)] {
        for fmt in ["%Y-%m-%d", "%Y/%m/%d", "%Y.%m.%d", "%Y%m%d"] {
            if let Ok(date) = NaiveDate::parse_from_str(cand, fmt) {
                return Some(date);
            }
        }
    }
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    (digits.len() >= 8)
        .then(|| NaiveDate::parse_from_str(&digits[..8], "%Y%m%d").ok())
        .flatten()
}

fn parse_year_month(raw: &str) -> Option<NaiveDate> {
    let digits: String = raw.trim().chars().filter(char::is_ascii_digit).collect();
    (digits.len() == 6)
        .then(|| NaiveDate::parse_from_str(&format!("{digits}01"), "%Y%m%d").ok())
        .flatten()
}

pub const MAX_RENDERED_TARGET_CHARS: usize = 512;

/// Validate a portable artist-relative target path (shared by rendered and fixed targets).
pub fn validate_portable_target(
    value: &str,
    trim_trailing_slash: bool,
    max_chars: Option<usize>,
    label: &str,
) -> Result<String> {
    let norm = value.replace('\\', "/");
    let raw = if trim_trailing_slash {
        norm.trim().trim_end_matches('/')
    } else {
        norm.trim()
    };
    let err = |bad: bool, msg: &str| if bad { bail!("{label} {msg}") } else { Ok(()) };
    err(
        raw.is_empty() || raw.starts_with('/'),
        "must be an artist-relative folder",
    )?;
    err(
        max_chars.is_some_and(|c| raw.chars().count() > c),
        "exceeds the total path length limit",
    )?;
    err(
        raw.as_bytes().get(1) == Some(&b':'),
        "must not use a drive path",
    )?;
    let mut parts = Vec::new();
    for p in raw.split('/') {
        err(p.is_empty(), "cannot contain empty path segments")?;
        err(matches!(p, "." | ".."), "cannot contain traversal segments")?;
        err(p.chars().count() > 180, "has an overlong path segment")?;
        err(
            p.ends_with([' ', '.']),
            "has an unsafe trailing path character",
        )?;
        err(
            p.chars().any(is_unsafe_path_char),
            "contains unsafe filename characters",
        )?;
        err(
            is_windows_reserved_component(p),
            "contains a reserved filename",
        )?;
        parts.push(p);
    }
    Ok(parts.join("/"))
}

pub fn validate_rendered_target(value: &str) -> Result<String> {
    validate_portable_target(
        value,
        true,
        Some(MAX_RENDERED_TARGET_CHARS),
        "rendered archive target",
    )
}

fn is_windows_reserved_component(component: &str) -> bool {
    let stem = component
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .and_then(|n| n.parse::<u8>().ok())
            .is_some_and(|n| (1..=9).contains(&n))
}

fn sanitize_token_value(value: &str, fallback: &str) -> String {
    let raw: String = value
        .trim()
        .chars()
        .take(MAX_TOKEN_VALUE_LEN)
        .map(|ch| if is_unsafe_token_char(ch) { '_' } else { ch })
        .collect();
    let out = raw.trim_matches([' ', '.']).to_string();
    if out.is_empty() || matches!(out.as_str(), "." | "..") || is_windows_reserved_component(&out) {
        if fallback.is_empty() {
            String::new()
        } else {
            sanitize_token_value(fallback, "untitled")
        }
    } else {
        out
    }
}

pub fn suffixed_target(target: &str, number: usize) -> String {
    match target.rsplit_once('/') {
        Some((parent, name)) => format!("{parent}/{name} ({number})"),
        None => format!("{target} ({number})"),
    }
}

pub fn rule_snapshot(profile: &Value, profile_source: &str) -> Value {
    json!({
        "version": SETTINGS_VERSION, "profile_id": profile["id"],
        "profile_name": profile["name"], "profile_source": profile_source, "profile": profile,
    })
}

//! Shared work-naming contract, migration preview, and CAS-checked rule switch.

use anyhow::{Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::pawchive::{
    ensure_pawchive_schema, get_app_setting, get_pawchive_settings, sanitize_path_component,
    set_app_setting, table_exists,
};
use crate::pawchive_groups::DatePrecision;

pub const DEFAULT_EMPTY_VALUE: &str = "untitled";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkNamingContext {
    pub site: String,
    pub service: String,
    pub creator_id: String,
    pub post_id: String,
    pub artist: String,
    pub title: String,
    pub tags: Vec<String>,
    pub tag_separator: String,
    pub date: String,
    pub date_precision: DatePrecision,
    pub date_basis: String,
    pub raw_published: String,
    pub raw_published_timezone_basis: String,
    pub manual_date_override: String,
    pub time: Option<String>,
    pub date_format: String,
    pub original_folder: String,
    pub original_name: String,
    pub index: Option<usize>,
    pub ext: Option<String>,
    pub task_date: Option<String>,
    pub local_artist_id: Option<i64>,
    pub local_plan_id: Option<i64>,
    pub local_media_id: Option<i64>,
}

impl Default for WorkNamingContext {
    fn default() -> Self {
        Self {
            site: String::new(),
            service: String::new(),
            creator_id: String::new(),
            post_id: String::new(),
            artist: String::new(),
            title: String::new(),
            tags: Vec::new(),
            tag_separator: "&".to_string(),
            date: String::new(),
            date_precision: DatePrecision::Unknown,
            date_basis: String::new(),
            raw_published: String::new(),
            raw_published_timezone_basis: String::new(),
            manual_date_override: String::new(),
            time: None,
            date_format: "iso".to_string(),
            original_folder: String::new(),
            original_name: String::new(),
            index: None,
            ext: None,
            task_date: None,
            local_artist_id: None,
            local_plan_id: None,
            local_media_id: None,
        }
    }
}

impl WorkNamingContext {
    pub fn effective_date(&self) -> &str {
        let ov = self.manual_date_override.trim();
        if ov.is_empty() {
            self.date.trim()
        } else {
            ov
        }
    }

    pub fn effective_date_basis(&self) -> &str {
        if !self.manual_date_override.trim().is_empty() {
            return "manual_override";
        }
        let basis = self.date_basis.trim();
        if basis.is_empty() {
            "unknown"
        } else {
            basis
        }
    }

    fn legacy_local_id(&self) -> Option<(&'static str, i64)> {
        self.local_plan_id
            .map(|id| ("local_plan_id", id))
            .or_else(|| self.local_media_id.map(|id| ("local_media_id", id)))
            .or_else(|| self.local_artist_id.map(|id| ("local_artist_id", id)))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NamingTemplateSet {
    pub folder: String,
    pub image: Option<String>,
    pub attachment: Option<String>,
    pub attachment_name: Option<String>,
    pub empty_value: Option<String>,
}

impl NamingTemplateSet {
    pub fn folder_only(folder: impl Into<String>) -> Self {
        Self {
            folder: folder.into(),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticVersion {
    LegacyLocal,
    LegacyDownload,
    WorkV2,
}

impl SemanticVersion {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LegacyLocal => "legacy_local",
            Self::LegacyDownload => "legacy_download",
            Self::WorkV2 => "work_v2",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "legacy_download" => Self::LegacyDownload,
            "work_v2" => Self::WorkV2,
            _ => Self::LegacyLocal,
        }
    }
}

impl std::fmt::Display for SemanticVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedToken {
    pub token: String,
    pub value: String,
    pub source: String,
    #[serde(default)]
    pub value_sanitized: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedNaming {
    pub folder_relative: String,
    pub image_filename: String,
    pub attachment_filename: String,
    pub tokens: Vec<RenderedToken>,
    pub warnings: Vec<String>,
    pub lossy: bool,
}

struct DateParts {
    date: String,
    year: String,
    month: String,
    has_minute: bool,
}

fn parse_compact_date(
    raw: &str,
    expected: DatePrecision,
) -> Option<(u32, Option<u32>, Option<u32>)> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    match expected {
        DatePrecision::Day => {
            let bytes = raw.as_bytes();
            if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
                return None;
            }
            let (year, month, day) = (
                raw.get(0..4)?.parse::<u32>().ok()?,
                raw.get(5..7)?.parse::<u32>().ok()?,
                raw.get(8..10)?.parse::<u32>().ok()?,
            );
            chrono::NaiveDate::from_ymd_opt(year as i32, month, day)?;
            Some((year, Some(month), Some(day)))
        }
        DatePrecision::Month => {
            let (year, month) = raw.split_once('-')?;
            if year.len() != 4 || month.len() != 2 {
                return None;
            }
            let (year, month) = (year.parse::<u32>().ok()?, month.parse::<u32>().ok()?);
            chrono::NaiveDate::from_ymd_opt(year as i32, month, 1)?;
            Some((year, Some(month), None))
        }
        DatePrecision::Year if raw.len() == 4 => Some((raw.parse::<u32>().ok()?, None, None)),
        _ => None,
    }
}

fn time_text(ctx: &WorkNamingContext, has_minute: bool) -> Option<String> {
    if !has_minute {
        return None;
    }
    let (hour, minute) = ctx
        .time
        .as_deref()?
        .trim()
        .split_once('-')
        .or_else(|| ctx.time.as_deref()?.trim().split_once(':'))?;
    if hour.len() != 2
        || minute.len() < 2
        || !hour.chars().all(|c| c.is_ascii_digit())
        || !minute.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let minute_text = minute.get(..2)?;
    let (h, m): (u32, u32) = (hour.parse().ok()?, minute_text.parse().ok()?);
    (h <= 23 && m <= 59).then(|| format!("{hour}-{minute_text}"))
}

fn date_parts(ctx: &WorkNamingContext) -> DateParts {
    let Some((year, month, day)) = parse_compact_date(ctx.effective_date(), ctx.date_precision)
    else {
        return DateParts {
            date: String::new(),
            year: String::new(),
            month: String::new(),
            has_minute: false,
        };
    };
    let time = if day.is_some() {
        time_text(ctx, true)
    } else {
        None
    };
    let has_minute = time.is_some();
    let fmt = ctx.date_format.trim();
    let mut date = match (fmt, month, day) {
        ("compact", Some(m), Some(d)) => format!("{year}{m:02}{d:02}"),
        ("compact", Some(m), None) => format!("{year}{m:02}"),
        ("compact" | "year_month", None, _) => year.to_string(),
        ("year_month", Some(m), _) => format!("{year}-{m:02}"),
        (_, Some(m), Some(d)) => format!("{year}-{m:02}-{d:02}"),
        (_, Some(m), None) => format!("{year}-{m:02}"),
        (_, None, _) => year.to_string(),
    };
    if let (Some(t), "iso_minute") = (&time, fmt) {
        date.push(' ');
        date.push_str(t);
    }
    DateParts {
        date,
        year: year.to_string(),
        month: month.map(|m| format!("{m:02}")).unwrap_or_default(),
        has_minute,
    }
}

fn sanitize_value(raw: &str) -> (String, bool) {
    let sanitized = sanitize_path_component(raw);
    let changed = sanitized != raw.trim();
    (sanitized, changed)
}

fn finalize_component(component: &str, warnings: &mut Vec<String>, lossy: &mut bool) -> String {
    let trimmed = sanitize_path_component(component);
    if trimmed.is_empty() {
        if !component.trim().is_empty() {
            *lossy = true;
            warnings.push(format!(
                "empty component after sanitization: {:?} was dropped",
                component
            ));
        }
        return String::new();
    }
    if trimmed != component {
        *lossy = true;
        warnings.push(format!(
            "component {component:?} needed trailing dot/space removal -> {trimmed:?}"
        ));
    }
    trimmed
}

struct Renderer<'a> {
    ctx: &'a WorkNamingContext,
    templates: &'a NamingTemplateSet,
    semantics: SemanticVersion,
    tokens: Vec<RenderedToken>,
    warnings: Vec<String>,
    lossy: bool,
}

impl<'a> Renderer<'a> {
    fn new(
        ctx: &'a WorkNamingContext,
        templates: &'a NamingTemplateSet,
        semantics: SemanticVersion,
    ) -> Self {
        Self {
            ctx,
            templates,
            semantics,
            tokens: Vec::new(),
            warnings: Vec::new(),
            lossy: false,
        }
    }

    fn empty_value(&self) -> &str {
        self.templates
            .empty_value
            .as_deref()
            .unwrap_or(DEFAULT_EMPTY_VALUE)
    }

    fn record(&mut self, token: &str, raw: &str, sanitized: bool, source: &str) {
        if sanitized {
            self.lossy = true;
        }
        self.tokens.push(RenderedToken {
            token: format!("{{{token}}}"),
            value: raw.to_string(),
            source: if sanitized {
                format!("{source}.sanitized")
            } else {
                source.to_string()
            },
            value_sanitized: sanitized,
        });
    }

    fn finish_token(
        &mut self,
        token: &str,
        raw: &str,
        src: &str,
        warn_with_src: bool,
    ) -> Option<String> {
        let (sanitized, changed) = sanitize_value(raw);
        if sanitized.is_empty() {
            let msg = if warn_with_src {
                format!("{{{token}}} ({src}) sanitized to an empty value and was dropped")
            } else {
                format!("{{{token}}} sanitized to an empty value and was dropped")
            };
            self.warnings.push(msg);
            self.lossy = true;
            return None;
        }
        self.record(token, raw, changed, src);
        Some(sanitized)
    }

    fn resolve(&mut self, token: &str, dates: &DateParts) -> Option<String> {
        let non_empty = |v: &str| {
            let t = v.trim();
            (!t.is_empty()).then(|| t.to_string())
        };
        let (raw, source): (String, &str) = match token {
            "time" => {
                let time = time_text(self.ctx, dates.has_minute)?;
                self.record(token, &time, false, "context.time");
                return Some(time);
            }
            "id" | "userID" | "user_id" => {
                let (value, src) = match (self.semantics, token) {
                    (SemanticVersion::LegacyLocal, _) => {
                        let (local_src, id) = self.ctx.legacy_local_id()?;
                        (id.to_string(), local_src)
                    }
                    (_, "id") => (non_empty(&self.ctx.post_id)?, "context.post_id"),
                    _ => (non_empty(&self.ctx.creator_id)?, "context.creator_id"),
                };
                return self.finish_token(token, &value, src, true);
            }
            "name" => {
                let raw_name = self
                    .templates
                    .attachment_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        let o = self.ctx.original_name.trim();
                        (!o.is_empty()).then_some(o)
                    })?;
                let src = if self.templates.attachment_name.is_some() {
                    "templates.attachment_name"
                } else {
                    "context.original_name"
                };
                return self.finish_token(token, raw_name, src, false);
            }
            "user" => (self.ctx.artist.clone(), "context.artist(display)"),
            "artist" => (self.ctx.artist.clone(), "context.artist"),
            "title" => (self.ctx.title.clone(), "context.title"),
            "tags" => (self.ctx.tags.join(&self.ctx.tag_separator), "context.tags"),
            "site" => (self.ctx.site.clone(), "context.site"),
            "service" => (self.ctx.service.clone(), "context.service"),
            "creator" | "creator_id" => (self.ctx.creator_id.clone(), "context.creator_id"),
            "date" => (dates.date.clone(), "context.effective_date"),
            "year" => (dates.year.clone(), "context.effective_date.year"),
            "month" => (dates.month.clone(), "context.effective_date.month"),
            "folder" => (self.ctx.original_folder.clone(), "context.original_folder"),
            "index" => (
                self.ctx.index.map(|i| i.to_string()).unwrap_or_default(),
                "context.index",
            ),
            "ext" => (
                self.ctx
                    .ext
                    .as_deref()
                    .map(|e| e.trim_start_matches('.').to_string())
                    .unwrap_or_default(),
                "context.ext",
            ),
            "task_date" => (
                self.ctx.task_date.clone().unwrap_or_default(),
                "context.task_date",
            ),
            _ => return None,
        };

        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        if raw == "." || raw == ".." {
            self.lossy = true;
            self.warnings.push(format!(
                "{{{token}}} ({source}) was a traversal component and was dropped"
            ));
            self.record(token, raw, false, source);
            return None;
        }
        let (sanitized, changed) = sanitize_value(raw);
        if sanitized.is_empty() {
            self.lossy = true;
            self.warnings.push(format!(
                "{{{token}}} ({source}) sanitized to an empty value and was dropped"
            ));
            self.record(token, raw, changed, source);
            return None;
        }
        self.record(token, raw, changed, source);
        Some(sanitized)
    }

    fn fill(&mut self, template: &str, dates: &DateParts) -> String {
        let mut out = String::with_capacity(template.len());
        let mut rest = template;
        while let Some(start) = rest.find('{') {
            out.push_str(&rest[..start]);
            let after = &rest[start + 1..];
            let Some(end) = after.find('}') else {
                self.warnings.push(format!(
                    "unmatched '{{' in template {template:?} was kept as literal text"
                ));
                out.push_str(&rest[start..]);
                rest = "";
                break;
            };
            let token = &after[..end];
            let close = start + 1 + end + 1;
            if token.is_empty() {
                self.warnings.push(format!(
                    "empty {{{}}} in template {template:?} was kept as literal text",
                    ""
                ));
                out.push_str(&rest[start..close]);
            } else {
                match self.resolve(token, dates) {
                    Some(text) => out.push_str(&text),
                    None if is_known_token(token) => out.push_str(self.empty_value()),
                    None => {
                        self.warnings.push(format!(
                            "unknown token {{{token}}} in template {template:?} was kept as literal text"
                        ));
                        out.push_str(&sanitize_path_component(token));
                        self.lossy = true;
                    }
                }
            }
            rest = &rest[close..];
        }
        out.push_str(rest);
        out
    }

    fn render_folder(&mut self, dates: &DateParts) -> String {
        let filled = self.fill(&self.templates.folder, dates);
        let mut components = Vec::new();
        for component in filled.split(['/', '\\']) {
            let component = component.split_whitespace().collect::<Vec<_>>().join(" ");
            if component.is_empty() {
                continue;
            }
            let component = finalize_component(&component, &mut self.warnings, &mut self.lossy);
            if component.is_empty() {
                continue;
            }
            if component == "." || component == ".." {
                self.lossy = true;
                self.warnings.push(format!(
                    "traversal component {component:?} was dropped from the folder path"
                ));
                continue;
            }
            components.push(component);
        }
        components.join("/")
    }

    fn render_file(
        &mut self,
        template: Option<&str>,
        dates: &DateParts,
        append_ext: bool,
    ) -> String {
        let Some(template) = template.map(str::trim).filter(|t| !t.is_empty()) else {
            return String::new();
        };
        let filled = self.fill(template, dates);
        let collapsed = filled.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed != filled {
            self.lossy = true;
            self.warnings.push(format!(
                "filename whitespace was collapsed: {filled:?} -> {collapsed:?}"
            ));
        }
        let cleaned = collapsed.replace(['/', '\\'], "_");
        if cleaned != collapsed {
            self.lossy = true;
            self.warnings.push(format!(
                "path separator removed from filename: {collapsed:?} -> {cleaned:?}"
            ));
        }
        let mut out = finalize_component(&cleaned, &mut self.warnings, &mut self.lossy);
        if out.is_empty() {
            return out;
        }
        if append_ext {
            if let Some(ext) = self
                .ctx
                .ext
                .as_deref()
                .map(|e| e.trim_start_matches('.').trim())
                .filter(|e| !e.is_empty())
            {
                if !out
                    .to_lowercase()
                    .ends_with(&format!(".{}", ext.to_lowercase()))
                {
                    out.push('.');
                    out.push_str(ext);
                }
            }
        }
        finalize_component(&out, &mut self.warnings, &mut self.lossy)
    }
}

const KNOWN_TOKENS: &[&str] = &[
    "user",
    "artist",
    "userID",
    "user_id",
    "id",
    "title",
    "tags",
    "name",
    "folder",
    "index",
    "ext",
    "date",
    "year",
    "month",
    "time",
    "site",
    "service",
    "creator",
    "creator_id",
    "task_date",
];

pub fn is_known_token(token: &str) -> bool {
    KNOWN_TOKENS.contains(&token)
}

pub fn render(
    context: &WorkNamingContext,
    templates: &NamingTemplateSet,
    semantics: SemanticVersion,
) -> RenderedNaming {
    let dates = date_parts(context);
    let mut renderer = Renderer::new(context, templates, semantics);
    let folder_relative = renderer.render_folder(&dates);
    let image_filename = renderer.render_file(templates.image.as_deref(), &dates, true);
    let attachment_filename = renderer.render_file(templates.attachment.as_deref(), &dates, false);
    if folder_relative.is_empty() {
        renderer
            .warnings
            .push("the folder rendering is empty".to_string());
    }
    RenderedNaming {
        folder_relative,
        image_filename,
        attachment_filename,
        tokens: renderer.tokens,
        warnings: renderer.warnings,
        lossy: renderer.lossy,
    }
}

// ---------------------------------------------------------------------------
// Migration preview
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamingMigrationPreview {
    pub work_key: i64,
    #[serde(default)]
    pub revision: i64,
    pub previews: Vec<NamingMigrationPreviewRow>,
    pub conflicts: Vec<NamingMigrationConflict>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamingMigrationPreviewRow {
    pub label: String,
    pub templates: NamingTemplateSet,
    pub semantics: SemanticVersion,
    pub rendered: RenderedNaming,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NamingMigrationConflictReason {
    TemplateTextDiffers,
    SameTextDifferentSemantics,
    SemanticsUndecidable,
}

impl NamingMigrationConflictReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TemplateTextDiffers => "template_text_differs",
            Self::SameTextDifferentSemantics => "same_text_different_semantics",
            Self::SemanticsUndecidable => "semantics_undecidable",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamingMigrationConflict {
    pub reason: NamingMigrationConflictReason,
    pub left_label: String,
    pub right_label: String,
    pub detail: String,
}

impl NamingMigrationConflict {
    pub fn reason_code(&self) -> &'static str {
        self.reason.as_str()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrganizeRuleSnapshot {
    pub folder_template: String,
    pub empty_value: String,
    pub date_format: String,
    pub tag_separator: String,
    pub profile_source: Option<String>,
}

pub fn read_organize_rule(
    conn: &Connection,
    artist_id: Option<i64>,
) -> Result<OrganizeRuleSnapshot> {
    let response = crate::folder_rename_format_settings(conn, artist_id)?;
    let profile = response
        .get("effective_profile")
        .ok_or_else(|| anyhow::anyhow!("archive format settings have no effective profile"))?;
    let str_field = |k: &str, default: &str| {
        profile
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or(default)
            .to_string()
    };
    Ok(OrganizeRuleSnapshot {
        folder_template: str_field("template", ""),
        empty_value: str_field("empty_value", DEFAULT_EMPTY_VALUE),
        date_format: str_field("date_format", "iso"),
        tag_separator: str_field("tag_separator", "&"),
        profile_source: response
            .get("profile_source")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn row(
    label: &str,
    templates: NamingTemplateSet,
    semantics: Option<SemanticVersion>,
    semantics_text: &str,
    context: &WorkNamingContext,
    notes: &mut Vec<String>,
) -> NamingMigrationPreviewRow {
    let resolved = semantics.unwrap_or(SemanticVersion::LegacyLocal);
    if semantics.is_none() {
        notes.push(format!(
            "{label}: stored semantic version {semantics_text:?} is unreadable or absent; \
             read as legacy local so nothing is claimed"
        ));
    }
    NamingMigrationPreviewRow {
        label: label.to_string(),
        rendered: render(context, &templates, resolved),
        templates,
        semantics: resolved,
    }
}

pub fn plan_naming_migration(
    conn: &Connection,
    work_key: i64,
    context: &WorkNamingContext,
    artist_id: Option<i64>,
) -> Result<NamingMigrationPreview> {
    let mut notes = Vec::new();
    let organize = read_organize_rule(conn, artist_id)?;
    let download = get_pawchive_settings(conn)?;

    let mut preview_context = context.clone();
    if !organize.tag_separator.trim().is_empty() {
        preview_context.tag_separator = organize.tag_separator.trim().to_string();
    }
    let ctx = &preview_context;

    let organize_templates = NamingTemplateSet {
        folder: organize.folder_template.clone(),
        empty_value: Some(organize.empty_value.clone()),
        ..Default::default()
    };
    let download_folder = download.folder_template.trim().to_string();
    let download_folder_absent = download_folder.is_empty();
    if download_folder_absent {
        notes.push(
            "no stored download folder template; legacy download semantics cannot be previewed"
                .to_string(),
        );
    }
    let legacy_download_templates = NamingTemplateSet {
        folder: download_folder,
        image: Some(download.image_template),
        attachment: Some(download.attachment_template),
        ..Default::default()
    };

    let previews = vec![
        row(
            "legacy_download",
            legacy_download_templates,
            (!download_folder_absent).then_some(SemanticVersion::LegacyDownload),
            "legacy_download",
            ctx,
            &mut notes,
        ),
        row(
            "new_shared",
            organize_templates.clone(),
            Some(SemanticVersion::WorkV2),
            "work_v2",
            ctx,
            &mut notes,
        ),
        row(
            "legacy_organize",
            organize_templates.clone(),
            Some(SemanticVersion::LegacyLocal),
            "legacy_local",
            ctx,
            &mut notes,
        ),
        row(
            "new_organize",
            organize_templates,
            Some(SemanticVersion::WorkV2),
            "work_v2",
            ctx,
            &mut notes,
        ),
    ];

    let conflicts = detect_conflicts(&previews, download_folder_absent);
    let revision = naming_revision(conn)?;
    Ok(NamingMigrationPreview {
        work_key,
        revision,
        previews,
        conflicts,
        notes,
    })
}

fn detect_conflicts(
    previews: &[NamingMigrationPreviewRow],
    download_undecidable: bool,
) -> Vec<NamingMigrationConflict> {
    let by_label = |label: &str| previews.iter().find(|r| r.label == label);
    let mut conflicts = Vec::new();
    compare_rule(
        by_label("legacy_download"),
        by_label("new_shared"),
        download_undecidable,
        &mut conflicts,
    );
    compare_semantics_only(
        by_label("legacy_organize"),
        by_label("new_organize"),
        &mut conflicts,
    );
    conflicts
}

fn push_conflict(
    conflicts: &mut Vec<NamingMigrationConflict>,
    reason: NamingMigrationConflictReason,
    left: &NamingMigrationPreviewRow,
    right: &NamingMigrationPreviewRow,
    detail: String,
) {
    conflicts.push(NamingMigrationConflict {
        reason,
        left_label: left.label.clone(),
        right_label: right.label.clone(),
        detail,
    });
}

fn compare_rule(
    left: Option<&NamingMigrationPreviewRow>,
    right: Option<&NamingMigrationPreviewRow>,
    left_undecidable: bool,
    conflicts: &mut Vec<NamingMigrationConflict>,
) {
    let (Some(left), Some(right)) = (left, right) else {
        return;
    };
    if left_undecidable {
        push_conflict(
            conflicts,
            NamingMigrationConflictReason::SemanticsUndecidable,
            left,
            right,
            format!(
                "{} has no stored template text, so its meaning cannot be decided; nothing is migrated from it",
                left.label
            ),
        );
    } else if left.templates.folder.trim() == right.templates.folder.trim() {
        compare_semantics_only(Some(left), Some(right), conflicts);
    } else {
        push_conflict(
            conflicts,
            NamingMigrationConflictReason::TemplateTextDiffers,
            left,
            right,
            format!(
                "{} is {:?} but {} is {:?}",
                left.label, left.templates.folder, right.label, right.templates.folder
            ),
        );
    }
}

fn compare_semantics_only(
    left: Option<&NamingMigrationPreviewRow>,
    right: Option<&NamingMigrationPreviewRow>,
    conflicts: &mut Vec<NamingMigrationConflict>,
) {
    let (Some(left), Some(right)) = (left, right) else {
        return;
    };
    if left.templates.folder.trim() != right.templates.folder.trim()
        || left.semantics == right.semantics
    {
        return;
    }
    push_conflict(
        conflicts,
        NamingMigrationConflictReason::SameTextDifferentSemantics,
        left,
        right,
        format!(
            "the same template {:?} means {} for {} but {} for {}; the meaning cannot be merged silently",
            left.templates.folder,
            left.semantics.as_str(),
            left.label,
            right.semantics.as_str(),
            right.label
        ),
    );
}

pub fn naming_rule_sources(
    conn: &Connection,
    artist_id: Option<i64>,
) -> Result<(OrganizeRuleSnapshot, crate::pawchive::PawchiveSettings)> {
    ensure_pawchive_schema(conn).context("pawchive schema")?;
    Ok((
        read_organize_rule(conn, artist_id)?,
        get_pawchive_settings(conn)?,
    ))
}

// ---------------------------------------------------------------------------
// Naming Revision & User Switch Application (B5 Gate)
// ---------------------------------------------------------------------------

pub fn naming_revision(conn: &Connection) -> Result<i64> {
    ensure_pawchive_schema(conn).context("pawchive schema")?;
    Ok(get_app_setting(conn, "pawchive_naming_revision")?
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(1))
}

pub fn check_archive_coordination(conn: &Connection) -> Result<Option<String>> {
    if !table_exists(conn, "folder_rename_plans")? {
        return Ok(None);
    }
    let active: i64 = conn.query_row(
        "SELECT COUNT(*) FROM folder_rename_plans
         WHERE status IN ('confirmed', 'executing', 'running')",
        [],
        |row| row.get(0),
    )?;
    Ok((active > 0).then(|| {
        format!(
            "cannot switch naming rules while {active} folder archive/split/merge operation(s) are active"
        )
    }))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NamingApplyRequest {
    pub expected_revision: i64,
    #[serde(default)]
    pub semantic_version: Option<String>,
    #[serde(default)]
    pub folder_template: Option<String>,
    #[serde(default)]
    pub image_template: Option<String>,
    #[serde(default)]
    pub attachment_template: Option<String>,
    #[serde(default)]
    pub empty_value: Option<String>,
    #[serde(default)]
    pub date_format: Option<String>,
    #[serde(default)]
    pub tag_separator: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamingApplyOutcome {
    pub revision: i64,
    pub previous_revision: i64,
    pub semantic_version: String,
    pub folder_template: String,
    pub image_template: String,
    pub attachment_template: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamingApplyError {
    RevisionConflict { expected: i64, current: i64 },
    ArchiveOperationInProgress(String),
    Database(String),
    Other(String),
}

impl std::fmt::Display for NamingApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RevisionConflict { expected, current } => write!(
                f,
                "naming revision conflict: expected revision {expected} but current revision is {current}"
            ),
            Self::ArchiveOperationInProgress(detail) => {
                write!(f, "archive operation in progress: {detail}")
            }
            Self::Database(err) => write!(f, "database error: {err}"),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for NamingApplyError {}

impl From<anyhow::Error> for NamingApplyError {
    fn from(e: anyhow::Error) -> Self {
        Self::Other(e.to_string())
    }
}

impl From<rusqlite::Error> for NamingApplyError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Database(e.to_string())
    }
}

pub fn apply_naming_migration(
    conn: &Connection,
    req: &NamingApplyRequest,
) -> Result<NamingApplyOutcome, NamingApplyError> {
    ensure_pawchive_schema(conn)?;
    let current_rev = naming_revision(conn)?;
    if req.expected_revision != current_rev {
        return Err(NamingApplyError::RevisionConflict {
            expected: req.expected_revision,
            current: current_rev,
        });
    }
    if let Some(reason) = check_archive_coordination(conn)? {
        return Err(NamingApplyError::ArchiveOperationInProgress(reason));
    }

    let mut settings = get_pawchive_settings(conn)?;
    if let Some(folder) = &req.folder_template {
        settings.folder_template = folder.clone();
    }
    if let Some(img) = &req.image_template {
        settings.image_template = img.clone();
    }
    if let Some(att) = &req.attachment_template {
        settings.attachment_template = att.clone();
    }

    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let current_rev = naming_revision(&tx)?;
    if req.expected_revision != current_rev {
        return Err(NamingApplyError::RevisionConflict {
            expected: req.expected_revision,
            current: current_rev,
        });
    }
    let (prev_rev, next_rev) = (current_rev, current_rev + 1);

    crate::pawchive::save_pawchive_settings(&tx, &settings)?;

    let mut organize_settings = crate::archive_profiles::load(&tx)?;
    if let Some(profiles) = organize_settings
        .get_mut("profiles")
        .and_then(Value::as_array_mut)
    {
        for p in profiles {
            if p.get("id").and_then(Value::as_str) == Some("default") {
                for (key, val) in [
                    ("template", &req.folder_template),
                    ("empty_value", &req.empty_value),
                    ("date_format", &req.date_format),
                    ("tag_separator", &req.tag_separator),
                ] {
                    if let Some(s) = val {
                        p[key] = Value::String(s.clone());
                    }
                }
            }
        }
    }
    crate::archive_profiles::set_folder_rename_format_settings(&tx, &organize_settings, None)?;
    set_app_setting(&tx, "pawchive_naming_revision", &next_rev.to_string())
        .map_err(|e| NamingApplyError::Database(e.to_string()))?;

    let target_sem = req.semantic_version.as_deref().unwrap_or("work_v2");
    crate::pawchive::record_pawchive_event(
        &tx,
        "info",
        "naming_switch",
        None,
        "",
        &format!("naming rule switched to revision {next_rev}"),
        &format!(
            "semantic_version={target_sem}, folder_template={}",
            settings.folder_template
        ),
    );
    tx.commit()?;

    Ok(NamingApplyOutcome {
        revision: next_rev,
        previous_revision: prev_rev,
        semantic_version: target_sem.to_string(),
        folder_template: settings.folder_template,
        image_template: settings.image_template,
        attachment_template: settings.attachment_template,
    })
}

pub fn switch_naming(
    conn: &Connection,
    req: &NamingApplyRequest,
) -> Result<NamingApplyOutcome, NamingApplyError> {
    apply_naming_migration(conn, req)
}

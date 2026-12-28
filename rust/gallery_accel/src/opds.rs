//! Read-only OPDS 1.2 (Atom XML) & OPDS 2.0 (JSON) catalog service and
//! unified comic/folder Reader manifest builder. Strictly paginated (`size <= 50`),
//! XML 1.0 escaped, read-only, and SFW-enforced on every query and archive entry.

use std::fmt::Write as _;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use chrono::{DateTime, NaiveDate, Utc};
use rusqlite::{params, params_from_iter, types::Value as SqlValue, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::archive_ops::{
    collect_candidate_passwords, inspect_archive_with_candidates, lookup_artist_id_for_archive,
};
use crate::folder_tree::normalize_folder;
use crate::media_roots::MediaRoots;
use crate::media_serve::{
    file_mtime_nanos_size, has_ext_ci, is_single_volume_with_ext, resolve_allowed_path,
    sanitize_zip_entry_path, BoundedTtlCache,
};
use crate::media_type::media_type_for_file;
use crate::model_config::{
    escape_like_literal, query_all, query_i64 as db_query_i64, query_opt_val, sql_placeholders,
    trim_non_empty,
};
use crate::natural_sort::natural_compare;
use crate::sfw_filter::{
    load_sfw_settings, sfw_item_allowed_sql_for_conn, table_exists, text_matches_blocked_keywords,
    SfwSettings,
};

pub const OPDS_XML_CONTENT_TYPE: &str = "application/atom+xml;profile=opds-catalog;charset=utf-8";
pub const OPDS_V2_CONTENT_TYPE: &str = "application/opds+json; charset=utf-8";
pub const OPENSEARCH_XML_CONTENT_TYPE: &str =
    "application/opensearchdescription+xml; charset=utf-8";

const OPDS_NAV_LINK_TYPE: &str = "application/atom+xml;profile=opds-catalog;kind=navigation";
const OPDS_ACQ_LINK_TYPE: &str = "application/atom+xml;profile=opds-catalog;kind=acquisition";
const OPDS_V2_MIME: &str = "application/opds+json";
const OPDS_PSE_REL: &str = "http://vaemendis.net/opds-pse/stream";
const OPDS_ACQ_REL: &str = "http://opds-spec.org/acquisition";
const OPDS_THUMB_REL: &str = "http://opds-spec.org/image/thumbnail";
const OPDS_IMAGE_REL: &str = "http://opds-spec.org/image";

/// Strict upper bound on OPDS page size (755k-scale redline).
pub const OPDS_MAX_PAGE_SIZE: usize = 50;
pub const OPDS_DEFAULT_PAGE_SIZE: usize = 50;
pub const OPDS_MAX_PAGE: usize = 100_000;

/// Maximum pages returned in a single folder reader manifest.
pub const MAX_READER_FOLDER_PAGES: usize = 5_000;

const ARCHIVE_PAGES_CACHE_MAX: usize = 64;
const ARCHIVE_PAGES_CACHE_TTL: Duration = Duration::from_secs(300);

type OpdsResult<T> = std::result::Result<T, OpdsError>;

#[derive(Debug, Clone)]
pub struct OpdsError {
    pub status: StatusCode,
    pub message: String,
    pub wrong_password: bool,
    pub requires_password: bool,
}

impl OpdsError {
    fn new(status: StatusCode, msg: impl Into<String>) -> Self {
        Self {
            status,
            message: msg.into(),
            wrong_password: false,
            requires_password: false,
        }
    }

    fn password_err(msg: &str, wrong_password: bool) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: msg.to_string(),
            wrong_password,
            requires_password: true,
        }
    }

    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, msg)
    }
    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, msg)
    }
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, msg)
    }

    pub fn internal(err: anyhow::Error) -> Self {
        log_error!("opds/reader operation failed: {err:#}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
    }

    pub fn to_json_body(&self) -> Value {
        let mut body = json!({ "error": self.message });
        if self.wrong_password {
            body["wrong_password"] = json!(true);
        }
        if self.requires_password {
            body["requires_password"] = json!(true);
        }
        body
    }
}

fn db_err(err: rusqlite::Error) -> OpdsError {
    OpdsError::internal(err.into())
}

fn query_rows<T>(
    conn: &Connection,
    sql: &str,
    bind: &[SqlValue],
    map: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> OpdsResult<Vec<T>> {
    query_all(conn, sql, params_from_iter(bind.iter()), map).map_err(db_err)
}

fn query_i64(conn: &Connection, sql: &str, bind: &[SqlValue]) -> OpdsResult<i64> {
    db_query_i64(conn, sql, params_from_iter(bind.iter())).map_err(db_err)
}

fn query_opt_i64(conn: &Connection, sql: &str, bind: &[SqlValue]) -> Option<i64> {
    query_opt_val(conn, sql, params_from_iter(bind.iter()))
        .ok()
        .flatten()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpdsPagination {
    pub page: usize,
    pub size: usize,
}

impl OpdsPagination {
    pub fn new(page: Option<usize>, size: Option<usize>) -> Self {
        Self {
            page: page.unwrap_or(1).clamp(1, OPDS_MAX_PAGE),
            size: size
                .unwrap_or(OPDS_DEFAULT_PAGE_SIZE)
                .clamp(1, OPDS_MAX_PAGE_SIZE),
        }
    }

    pub fn offset(self) -> i64 {
        ((self.page - 1).saturating_mul(self.size)) as i64
    }
    pub fn limit_plus_one(self) -> i64 {
        (self.size + 1) as i64
    }
    pub fn start_index_one_based(self) -> usize {
        (self.page - 1).saturating_mul(self.size).saturating_add(1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpdsFormat {
    Xml,
    V2Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpdsFeedKind {
    Navigation,
    Acquisition,
}

impl OpdsFeedKind {
    fn link_type(self) -> &'static str {
        match self {
            Self::Navigation => OPDS_NAV_LINK_TYPE,
            Self::Acquisition => OPDS_ACQ_LINK_TYPE,
        }
    }
}

/// Complete XML 1.0 escaping with invalid control character removal.
pub fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\u{0000}'..='\u{0008}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000E}'..='\u{001F}'
            | '\u{FFFE}'
            | '\u{FFFF}' => {}
            other => out.push(other),
        }
    }
    out
}

/// Percent-encode a single query parameter value (`application/x-www-form-urlencoded`).
pub fn url_encode_query_value(input: &str) -> String {
    url::form_urlencoded::byte_serialize(input.as_bytes()).collect()
}

/// Safe MIME type for OPDS acquisition links (executable types stay `application/octet-stream`).
pub fn opds_media_mime(file_name: &str) -> &'static str {
    let ext = file_name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "cbz" => "application/vnd.comicbook+zip",
        "cbr" => "application/vnd.comicbook-rar",
        "zip" | "ugoira" => "application/zip",
        "rar" => "application/x-rar-compressed",
        "7z" => "application/x-7z-compressed",
        "jpg" | "jpeg" | "jpe" | "jfif" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        _ => "application/octet-stream",
    }
}

const EPOCH_ZERO: &str = "1970-01-01T00:00:00Z";
const RFC3339_SECS: chrono::SecondsFormat = chrono::SecondsFormat::Secs;

fn format_rfc3339_ts(ts: i64) -> Option<String> {
    (ts > 0)
        .then(|| DateTime::<Utc>::from_timestamp(ts, 0))
        .flatten()
        .map(|dt| dt.to_rfc3339_opts(RFC3339_SECS, true))
}

fn format_rfc3339_item(date: &str, mtime: f64) -> String {
    if mtime.is_finite() && mtime > 0.0 {
        if let Some(ts) = format_rfc3339_ts(mtime as i64) {
            return ts;
        }
    }
    let trimmed = date.trim();
    if trimmed.len() >= 10 {
        if let Ok(naive) = NaiveDate::parse_from_str(&trimmed[..10], "%Y-%m-%d") {
            return format!("{naive}T00:00:00Z");
        }
    }
    EPOCH_ZERO.to_string()
}

fn short_hash(s: &str) -> String {
    blake3::hash(s.as_bytes()).to_hex()[..16].to_string()
}

fn norm_base(path: &str) -> String {
    path.replace('\\', "/").trim_end_matches('/').to_string()
}

fn append_artist_sfw_sql(
    alias: &str,
    sfw: &SfwSettings,
    sql: &mut String,
    bind: &mut Vec<SqlValue>,
) {
    if !sfw.enabled {
        return;
    }
    for kw in sfw.blocked_folder_keywords.iter().filter(|k| !k.is_empty()) {
        let _ = write!(
            sql,
            " AND instr(lower(COALESCE({alias}.name, '')), ?) = 0 AND instr(lower(COALESCE({alias}.path, '')), ?) = 0"
        );
        bind.extend([SqlValue::Text(kw.clone()), SqlValue::Text(kw.clone())]);
    }
}

fn is_single_volume_zip_like(path: &Path) -> bool {
    is_single_volume_with_ext(path, &["zip", "cbz", "ugoira"])
}

pub fn is_reader_archive_filename(file_name: &str) -> bool {
    media_type_for_file(file_name) == Some("archive")
        || has_ext_ci(Path::new(file_name), &["ugoira"])
}

fn sanitize_archive_image_entry(raw: &str) -> Option<String> {
    let clean = sanitize_zip_entry_path(raw, true)?;
    let base = clean.rsplit('/').next().unwrap_or(&clean);
    (media_type_for_file(base) == Some("image")).then_some(clean)
}

type ArchiveCacheKey = (String, u64, u128, bool, [u8; 32]);
static ARCHIVE_PAGES_CACHE: BoundedTtlCache<ArchiveCacheKey, Arc<Vec<String>>> =
    BoundedTtlCache::new(ARCHIVE_PAGES_CACHE_MAX, Some(ARCHIVE_PAGES_CACHE_TTL));

fn archive_cache_key(
    path: &Path,
    size: u64,
    mtime: u128,
    pwd: Option<&str>,
    sfw: &SfwSettings,
) -> ArchiveCacheKey {
    let mut h = blake3::Hasher::new();
    let mut feed = |s: &str| {
        h.update(&(s.len() as u64).to_le_bytes());
        h.update(s.as_bytes());
    };
    feed(pwd.filter(|p| !p.is_empty()).unwrap_or(""));
    if sfw.enabled {
        sfw.blocked_folder_keywords.iter().for_each(|k| feed(k));
    }
    (
        path.to_string_lossy().into_owned(),
        size,
        mtime,
        sfw.enabled,
        *h.finalize().as_bytes(),
    )
}

#[derive(Debug, Clone)]
pub struct ResolvedArchivePages {
    pub entries: Arc<Vec<String>>,
    pub is_encrypted: bool,
    pub effective_password: Option<String>,
    pub archive_size: u64,
    pub archive_mtime_nanos: u128,
}

fn collect_sorted_archive_images<'a>(
    names: impl Iterator<Item = &'a str>,
    sfw: &SfwSettings,
) -> Vec<String> {
    let mut pages: Vec<String> = names
        .filter_map(sanitize_archive_image_entry)
        .filter(|p| !sfw.enabled || !text_matches_blocked_keywords(p, sfw))
        .collect();
    pages.sort_by(|a, b| natural_compare(a, b));
    pages
}

fn try_list_zip_image_entries_fast(archive_path: &Path, sfw: &SfwSettings) -> Option<Vec<String>> {
    let mut archive = zip::ZipArchive::new(File::open(archive_path).ok()?).ok()?;
    let mut names = Vec::with_capacity(archive.len());
    for idx in 0..archive.len() {
        let raw = archive.by_index_raw(idx).ok()?;
        if raw.is_dir() {
            continue;
        }
        if raw.encrypted() {
            return None;
        }
        names.push(raw.name().to_string());
    }
    Some(collect_sorted_archive_images(
        names.iter().map(String::as_str),
        sfw,
    ))
}

fn list_and_cache_fast_zip(
    path: &Path,
    key: ArchiveCacheKey,
    sfw: &SfwSettings,
) -> Option<Arc<Vec<String>>> {
    let entries = Arc::new(try_list_zip_image_entries_fast(path, sfw)?);
    ARCHIVE_PAGES_CACHE.insert(key, Arc::clone(&entries));
    Some(entries)
}

/// Fast pure-Rust central-directory image page count for unencrypted `.zip`/`.cbz`/`.ugoira`
/// archives (zero subprocesses). Returns `None` for `.7z`/`.rar`/encrypted/missing files.
pub fn fast_zip_image_page_count(
    file_path: &str,
    roots: &MediaRoots,
    sfw: &SfwSettings,
) -> Option<usize> {
    let resolved = resolve_allowed_path(file_path, roots).ok()?;
    if !is_single_volume_zip_like(&resolved) {
        return None;
    }
    let (mtime, size) = file_mtime_nanos_size(&resolved)?;
    let key = archive_cache_key(&resolved, size, mtime, None, sfw);
    ARCHIVE_PAGES_CACHE
        .get(&key)
        .or_else(|| list_and_cache_fast_zip(&resolved, key, sfw))
        .map(|p| p.len())
}

/// Resolve the naturally sorted list of SFW-allowed image entries inside an archive.
pub fn resolve_archive_pages(
    conn: &Connection,
    archive_path: &Path,
    artist_id: Option<i64>,
    explicit_password: Option<&str>,
    sfw: &SfwSettings,
) -> OpdsResult<ResolvedArchivePages> {
    let (archive_mtime_nanos, archive_size) = file_mtime_nanos_size(archive_path)
        .ok_or_else(|| OpdsError::not_found("archive file not found"))?;
    let clean_pwd = explicit_password.map(str::trim).filter(|p| !p.is_empty());
    let key = archive_cache_key(
        archive_path,
        archive_size,
        archive_mtime_nanos,
        clean_pwd,
        sfw,
    );
    let finish = |entries, is_encrypted, effective_password| ResolvedArchivePages {
        entries,
        is_encrypted,
        effective_password,
        archive_size,
        archive_mtime_nanos,
    };

    if let Some(entries) = ARCHIVE_PAGES_CACHE.get(&key) {
        return Ok(finish(entries, false, clean_pwd.map(str::to_string)));
    }
    if is_single_volume_zip_like(archive_path) {
        if let Some(entries) = list_and_cache_fast_zip(archive_path, key.clone(), sfw) {
            return Ok(finish(entries, false, None));
        }
    }

    let resolved_artist_id = artist_id.or_else(|| lookup_artist_id_for_archive(conn, archive_path));
    let candidates = collect_candidate_passwords(Some(conn), resolved_artist_id, archive_path);
    let inspect =
        inspect_archive_with_candidates(archive_path, clean_pwd, &candidates).map_err(|err| {
            let msg = err.to_string();
            if msg.contains("密码错误") || msg.contains("Wrong password") {
                OpdsError::password_err("解压密码错误", true)
            } else {
                OpdsError::internal(err)
            }
        })?;
    if inspect.matched_password.is_none()
        && (inspect.header_encrypted || (inspect.is_encrypted && clean_pwd.is_some()))
    {
        let wrong = clean_pwd.is_some();
        let msg = if wrong {
            "解压密码错误"
        } else {
            "archive requires password"
        };
        return Err(OpdsError::password_err(msg, wrong));
    }

    let entries = Arc::new(collect_sorted_archive_images(
        inspect
            .entries
            .iter()
            .filter(|e| !e.is_dir)
            .map(|e| e.path.as_str()),
        sfw,
    ));
    if !inspect.is_encrypted {
        ARCHIVE_PAGES_CACHE.insert(key, Arc::clone(&entries));
    }
    let pwd = inspect
        .matched_password
        .or_else(|| clean_pwd.map(str::to_string));
    Ok(finish(entries, inspect.is_encrypted, pwd))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReaderPage {
    pub index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<i64>,
    pub name: String,
    pub url: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReaderManifest {
    pub ok: bool,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    pub title: String,
    pub page_count: usize,
    pub pages: Vec<ReaderPage>,
}

#[derive(Debug, Clone)]
pub struct FolderImageRow {
    pub id: i64,
    pub file_path: String,
    pub file_name: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub sort_key: String,
}

fn folder_images_where(
    conn: &Connection,
    artist_id: i64,
    artist_path: &str,
    raw_folder: &str,
    sfw: &SfwSettings,
) -> OpdsResult<(String, String, String, Vec<SqlValue>)> {
    if raw_folder.contains('\0') || raw_folder.replace('\\', "/").split('/').any(|s| s == "..") {
        return Err(OpdsError::bad_request("invalid folder path"));
    }
    let norm_folder = normalize_folder(raw_folder);
    if sfw.enabled && text_matches_blocked_keywords(&norm_folder, sfw) {
        return Err(OpdsError::forbidden("folder is hidden by SFW safety mode"));
    }
    let (sfw_sql, sfw_bind) = sfw_item_allowed_sql_for_conn(conn, "i", sfw);
    let mut where_sql = format!(
        "i.artist_id = ? AND i.missing = 0 AND i.media_type = 'image' AND i.is_archive = 0 AND {sfw_sql}"
    );
    let mut bind = vec![SqlValue::Integer(artist_id)];
    bind.extend(sfw_bind);
    let base = norm_base(artist_path);
    let base_dir = if norm_folder.is_empty() {
        base
    } else {
        let dir = format!("{base}/{norm_folder}");
        if artist_path.contains('\\') {
            let prefix = format!("{dir}/");
            where_sql.push_str(r#" AND substr(replace(i.file_path, '\', '/'), 1, ?) = ?"#);
            bind.extend([
                SqlValue::Integer(prefix.chars().count() as i64),
                SqlValue::Text(prefix),
            ]);
        } else {
            where_sql.push_str(" AND (i.file_path >= ? AND i.file_path < ?)");
            bind.extend([
                SqlValue::Text(format!("{dir}/")),
                SqlValue::Text(format!("{dir}0")),
            ]);
        }
        dir
    };
    Ok((norm_folder, base_dir, where_sql, bind))
}

fn load_active_artist_sfw(
    conn: &Connection,
    artist_id: i64,
    sfw: &SfwSettings,
    blocked_msg: &str,
) -> OpdsResult<(String, String)> {
    let Some((name, path)) = conn
        .query_row(
            "SELECT name, path FROM artists WHERE id = ?1 AND missing = 0",
            params![artist_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(db_err)?
    else {
        return Err(OpdsError::not_found("artist not found"));
    };
    if sfw.enabled
        && (text_matches_blocked_keywords(&name, sfw) || text_matches_blocked_keywords(&path, sfw))
    {
        return Err(OpdsError::forbidden(blocked_msg));
    }
    Ok((name, path))
}

fn folder_title(artist_name: &str, norm_folder: &str) -> String {
    if norm_folder.is_empty() {
        artist_name.to_string()
    } else {
        format!("{artist_name} / {norm_folder}")
    }
}

/// Query and naturally sort all SFW-allowed image items inside an artist folder.
pub fn list_folder_reader_images(
    conn: &Connection,
    artist_id: i64,
    rel_folder: &str,
    sfw: &SfwSettings,
) -> OpdsResult<(String, String, Vec<FolderImageRow>)> {
    let (artist_name, artist_path) =
        load_active_artist_sfw(conn, artist_id, sfw, "folder is hidden by SFW safety mode")?;
    let (norm_folder, base_dir, where_sql, mut bind) =
        folder_images_where(conn, artist_id, &artist_path, rel_folder, sfw)?;
    bind.push(SqlValue::Integer(MAX_READER_FOLDER_PAGES as i64));

    let sql = format!(
        "SELECT i.id, i.file_path, i.file_name, i.width, i.height
         FROM items i WHERE {where_sql} ORDER BY i.file_path ASC, i.id ASC LIMIT ?"
    );
    let mut rows = query_rows(conn, &sql, &bind, |row| {
        let (file_path, w, h): (String, i64, i64) = (row.get(1)?, row.get(3)?, row.get(4)?);
        let norm_full = file_path.replace('\\', "/");
        let sort_key = norm_full
            .strip_prefix(&base_dir)
            .and_then(|r| r.strip_prefix('/'))
            .or_else(|| norm_full.rsplit('/').next())
            .unwrap_or(&norm_full)
            .to_string();
        Ok(FolderImageRow {
            id: row.get(0)?,
            file_path,
            file_name: row.get(2)?,
            width: (w > 0).then_some(w),
            height: (h > 0).then_some(h),
            sort_key,
        })
    })?;
    rows.sort_by(|a, b| {
        natural_compare(&a.sort_key, &b.sort_key)
            .then_with(|| natural_compare(&a.file_name, &b.file_name))
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok((folder_title(&artist_name, &norm_folder), norm_folder, rows))
}

/// Build `GET /api/reader/manifest?artist_id=<id>&folder=<rel_folder>` payload.
pub fn build_folder_reader_manifest(
    conn: &Connection,
    artist_id: i64,
    rel_folder: &str,
    sfw: &SfwSettings,
) -> OpdsResult<ReaderManifest> {
    let (title, norm_folder, rows) = list_folder_reader_images(conn, artist_id, rel_folder, sfw)?;
    let pages: Vec<ReaderPage> = rows
        .into_iter()
        .enumerate()
        .map(|(index, r)| ReaderPage {
            index,
            item_id: Some(r.id),
            name: r.file_name,
            url: format!("/api/reader/page/{}/0", r.id),
            width: r.width,
            height: r.height,
        })
        .collect();
    Ok(ReaderManifest {
        ok: true,
        source: "folder".into(),
        item_id: None,
        artist_id: Some(artist_id),
        folder: Some(norm_folder),
        title,
        page_count: pages.len(),
        pages,
    })
}

/// Build `GET /api/reader/manifest?item_id=<archive_id>` payload.
pub fn build_archive_reader_manifest(
    item_id: i64,
    title: String,
    resolved: &ResolvedArchivePages,
) -> ReaderManifest {
    let pages: Vec<ReaderPage> = resolved
        .entries
        .iter()
        .enumerate()
        .map(|(index, name)| ReaderPage {
            index,
            item_id: None,
            name: name.clone(),
            url: format!("/api/reader/page/{item_id}/{index}"),
            width: None,
            height: None,
        })
        .collect();
    ReaderManifest {
        ok: true,
        source: "archive".into(),
        item_id: Some(item_id),
        artist_id: None,
        folder: None,
        title,
        page_count: pages.len(),
        pages,
    }
}

#[derive(Debug, Clone)]
pub enum OpdsEntryKind {
    Navigation {
        href_xml: String,
        href_v2: String,
        target_kind: OpdsFeedKind,
        rel: &'static str,
    },
    Publication {
        acquisition_href: Option<String>,
        acquisition_mime: Option<String>,
        pse_stream_href: Option<String>,
        pse_count: Option<usize>,
        manifest_href: Option<String>,
        subsection_href_xml: Option<String>,
        subsection_href_v2: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct OpdsEntry {
    pub id: String,
    pub title: String,
    pub updated: String,
    pub author: Option<String>,
    pub summary: Option<String>,
    pub issued: Option<String>,
    pub kind: OpdsEntryKind,
    pub thumbnail_href: Option<String>,
    pub image_href: Option<String>,
}

impl OpdsEntry {
    fn nav(
        id: String,
        title: String,
        updated: String,
        summary: Option<String>,
        path: &str,
        target_kind: OpdsFeedKind,
        rel: &'static str,
    ) -> Self {
        Self {
            id,
            title,
            updated,
            author: None,
            summary,
            issued: None,
            kind: OpdsEntryKind::Navigation {
                href_xml: paginated_href(path, "", 1, OPDS_DEFAULT_PAGE_SIZE, false),
                href_v2: paginated_href(path, "", 1, OPDS_DEFAULT_PAGE_SIZE, true),
                target_kind,
                rel,
            },
            thumbnail_href: None,
            image_href: None,
        }
    }

    fn with_covers(mut self, covers: (Option<String>, Option<String>)) -> Self {
        (self.thumbnail_href, self.image_href) = covers;
        self
    }
}

#[derive(Debug, Clone)]
pub struct OpdsFeed {
    pub id: String,
    pub title: String,
    pub updated: String,
    pub kind: OpdsFeedKind,
    pub self_href_xml: String,
    pub self_href_v2: String,
    pub prev_href_xml: Option<String>,
    pub next_href_xml: Option<String>,
    pub prev_href_v2: Option<String>,
    pub next_href_v2: Option<String>,
    pub pagination: Option<OpdsPagination>,
    pub total_results: Option<i64>,
    pub entries: Vec<OpdsEntry>,
}

#[derive(Default)]
struct FeedLink<'a> {
    rel: &'a str,
    href: &'a str,
    ty: &'a str,
    title: Option<&'a str>,
    templated: bool,
    pse_count: Option<usize>,
}

macro_rules! link {
    ($r:expr, $h:expr, $t:expr $(, $f:ident : $v:expr)*) => {
        FeedLink { rel: $r, href: $h, ty: $t, $($f: $v,)* ..Default::default() }
    };
}

impl<'a> FeedLink<'a> {
    fn write_xml(&self, out: &mut String, indent: &str) {
        let _ = write!(
            out,
            r#"{indent}<link rel="{}" href="{}" type="{}""#,
            xml_escape(self.rel),
            xml_escape(self.href),
            xml_escape(self.ty),
        );
        if let Some(t) = self.title {
            let _ = write!(out, r#" title="{}""#, xml_escape(t));
        }
        if let Some(c) = self.pse_count {
            let _ = write!(out, r#" pse:count="{c}""#);
        }
        out.push_str("/>\n");
    }

    fn to_v2(&self) -> Value {
        let mut v = json!({ "rel": self.rel, "href": self.href, "type": self.ty });
        if self.templated {
            v["templated"] = json!(true);
        }
        if let Some(c) = self.pse_count {
            v["properties"] = json!({ "count": c });
        }
        v
    }
}

fn set_non_empty(obj: &mut Value, key: &str, val: Option<&str>) {
    if let Some(s) = val.filter(|s| !s.is_empty()) {
        obj[key] = json!(s);
    }
}

impl OpdsFeed {
    fn paged(
        id: String,
        title: impl Into<String>,
        (base, extra): (&str, &str),
        pag: OpdsPagination,
        has_next: bool,
        entries: Vec<OpdsEntry>,
    ) -> Self {
        let hp = pag.page > 1;
        let u = |p, v2| paginated_href(base, extra, p, pag.size, v2);
        Self {
            id,
            title: title.into(),
            updated: Utc::now().to_rfc3339_opts(RFC3339_SECS, true),
            kind: OpdsFeedKind::Acquisition,
            self_href_xml: u(pag.page, false),
            self_href_v2: u(pag.page, true),
            prev_href_xml: hp.then(|| u(pag.page - 1, false)),
            next_href_xml: has_next.then(|| u(pag.page + 1, false)),
            prev_href_v2: hp.then(|| u(pag.page - 1, true)),
            next_href_v2: has_next.then(|| u(pag.page + 1, true)),
            pagination: Some(pag),
            total_results: None,
            entries,
        }
    }

    fn feed_links(&self, v2: bool) -> Vec<FeedLink<'_>> {
        let kind_ty = self.kind.link_type();
        let mut links = if v2 {
            vec![
                link!("self", &self.self_href_v2, OPDS_V2_MIME),
                link!("start", "/opds/v2", OPDS_V2_MIME),
                link!("alternate", &self.self_href_xml, kind_ty),
                link!("search", "/opds/v2/search{?q,page,size}", OPDS_V2_MIME, templated: true),
            ]
        } else {
            vec![
                link!("start", "/opds", OPDS_NAV_LINK_TYPE),
                link!("self", &self.self_href_xml, kind_ty),
                link!("alternate", &self.self_href_v2, OPDS_V2_MIME, title: Some("OPDS 2.0")),
                link!("search", "/opds/opensearch.xml", "application/opensearchdescription+xml", title: Some("Search Gallery")),
            ]
        };
        let (prev, next, nav_ty) = if v2 {
            (&self.prev_href_v2, &self.next_href_v2, OPDS_V2_MIME)
        } else {
            (&self.prev_href_xml, &self.next_href_xml, kind_ty)
        };
        for (rel, href) in [("previous", prev), ("next", next)] {
            if let Some(h) = href {
                links.push(link!(rel, h, nav_ty));
            }
        }
        links
    }

    fn pub_links(kind: &OpdsEntryKind, v2: bool) -> Vec<FeedLink<'_>> {
        let OpdsEntryKind::Publication {
            acquisition_href,
            acquisition_mime,
            pse_stream_href,
            pse_count,
            manifest_href,
            subsection_href_xml,
            subsection_href_v2,
        } = kind
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let (Some(h), Some(m)) = (acquisition_href, acquisition_mime) {
            out.push(link!(OPDS_ACQ_REL, h, m));
        }
        if let Some(h) = pse_stream_href {
            out.push(link!(OPDS_PSE_REL, h, "image/jpeg", templated: v2, pse_count: *pse_count));
        }
        let (sub_href, sub_ty) = if v2 {
            (subsection_href_v2, OPDS_V2_MIME)
        } else {
            (subsection_href_xml, OPDS_ACQ_LINK_TYPE)
        };
        if let Some(h) = sub_href {
            out.push(link!("subsection", h, sub_ty));
        }
        if let Some(h) = manifest_href {
            out.push(link!("alternate", h, "application/json"));
        }
        out
    }

    pub fn render(&self, format: OpdsFormat) -> (&'static str, String) {
        match format {
            OpdsFormat::Xml => (OPDS_XML_CONTENT_TYPE, self.to_atom_xml()),
            OpdsFormat::V2Json => (OPDS_V2_CONTENT_TYPE, self.to_opds2_json().to_string()),
        }
    }

    /// Render strictly valid OPDS 1.2 Atom XML with zero injection risk.
    pub fn to_atom_xml(&self) -> String {
        let mut out = String::with_capacity(2048 + self.entries.len() * 512);
        let _ = writeln!(
            out,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<feed xmlns=\"http://www.w3.org/2005/Atom\" xmlns:dc=\"http://purl.org/dc/terms/\" \
xmlns:opds=\"http://opds-spec.org/2010/catalog\" xmlns:pse=\"http://vaemendis.net/opds-pse/ns\" \
xmlns:opensearch=\"http://a9.com/-/spec/opensearch/1.1/\">\n\
  <id>{}</id>\n  <title>{}</title>\n  <updated>{}</updated>\n  <author><name>Gallery</name></author>",
            xml_escape(&self.id),
            xml_escape(&self.title),
            xml_escape(&self.updated),
        );
        for l in self.feed_links(false) {
            l.write_xml(&mut out, "  ");
        }
        if let Some(pag) = self.pagination {
            if let Some(total) = self.total_results {
                let _ = writeln!(
                    out,
                    "  <opensearch:totalResults>{total}</opensearch:totalResults>"
                );
            }
            let _ = writeln!(
                out,
                "  <opensearch:itemsPerPage>{}</opensearch:itemsPerPage>\n  <opensearch:startIndex>{}</opensearch:startIndex>",
                pag.size,
                pag.start_index_one_based(),
            );
        }

        for e in &self.entries {
            let _ = writeln!(
                out,
                "  <entry>\n    <id>{}</id>\n    <title>{}</title>\n    <updated>{}</updated>",
                xml_escape(&e.id),
                xml_escape(&e.title),
                xml_escape(&e.updated),
            );
            for (val, open, close) in [
                (&e.author, "<author><name>", "</name></author>"),
                (&e.issued, "<dc:issued>", "</dc:issued>"),
                (&e.summary, "<summary type=\"text\">", "</summary>"),
            ] {
                if let Some(s) = val.as_deref().filter(|s| !s.is_empty()) {
                    let _ = writeln!(out, "    {open}{}{close}", xml_escape(s));
                }
            }
            for (rel, href) in [
                (OPDS_THUMB_REL, &e.thumbnail_href),
                (OPDS_IMAGE_REL, &e.image_href),
            ] {
                if let Some(h) = href {
                    link!(rel, h, "image/jpeg").write_xml(&mut out, "    ");
                }
            }
            match &e.kind {
                OpdsEntryKind::Navigation {
                    href_xml,
                    target_kind,
                    rel,
                    ..
                } => {
                    link!(rel, href_xml, target_kind.link_type()).write_xml(&mut out, "    ");
                }
                OpdsEntryKind::Publication { .. } => {
                    for l in Self::pub_links(&e.kind, false) {
                        l.write_xml(&mut out, "    ");
                    }
                }
            }
            out.push_str("  </entry>\n");
        }
        out.push_str("</feed>\n");
        out
    }

    /// Render an OPDS 2.0 JSON catalog document (`application/opds+json`).
    pub fn to_opds2_json(&self) -> Value {
        let mut metadata =
            json!({ "title": self.title, "identifier": self.id, "modified": self.updated });
        if let Some(pag) = self.pagination {
            metadata["itemsPerPage"] = json!(pag.size);
            metadata["currentPage"] = json!(pag.page);
            if let Some(total) = self.total_results {
                metadata["numberOfItems"] = json!(total);
            }
        }
        let v2_links = |ls: Vec<FeedLink<'_>>| ls.iter().map(FeedLink::to_v2).collect::<Vec<_>>();
        let links = v2_links(self.feed_links(true));
        let (mut navigation, mut publications) = (Vec::new(), Vec::new());

        for e in &self.entries {
            match &e.kind {
                OpdsEntryKind::Navigation { href_v2, rel, .. } => {
                    let mut nav = json!({ "title": e.title, "href": href_v2, "type": OPDS_V2_MIME, "rel": rel });
                    set_non_empty(&mut nav, "description", e.summary.as_deref());
                    if let Some(ref thumb) = e.thumbnail_href {
                        nav["properties"] = json!({ "thumbnail": thumb });
                    }
                    navigation.push(nav);
                }
                OpdsEntryKind::Publication { pse_count, .. } => {
                    let mut pm =
                        json!({ "title": e.title, "identifier": e.id, "modified": e.updated });
                    if let Some(a) = e.author.as_deref().filter(|s| !s.is_empty()) {
                        pm["author"] = json!([{ "name": a }]);
                    }
                    set_non_empty(&mut pm, "description", e.summary.as_deref());
                    set_non_empty(&mut pm, "published", e.issued.as_deref());
                    if let Some(count) = pse_count {
                        pm["numberOfPages"] = json!(count);
                    }
                    let images: Vec<Value> = [(&e.thumbnail_href, 480), (&e.image_href, 1200)]
                        .into_iter()
                        .filter_map(|(h, w)| {
                            h.as_ref()
                                .map(|h| json!({ "href": h, "type": "image/jpeg", "width": w }))
                        })
                        .collect();
                    publications.push(json!({
                        "metadata": pm, "links": v2_links(Self::pub_links(&e.kind, true)), "images": images
                    }));
                }
            }
        }

        let mut root = json!({ "metadata": metadata, "links": links });
        if !navigation.is_empty() || self.kind == OpdsFeedKind::Navigation {
            root["navigation"] = Value::Array(navigation);
        }
        if !publications.is_empty() || self.kind == OpdsFeedKind::Acquisition {
            root["publications"] = Value::Array(publications);
        }
        root
    }
}

/// Render OpenSearch 1.1 XML description for `/opds/opensearch.xml`.
pub fn render_opensearch_xml() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<OpenSearchDescription xmlns=\"http://a9.com/-/spec/opensearch/1.1/\">\n\
  <ShortName>Gallery</ShortName>\n\
  <Description>Search Gallery artists, folders, archives and artworks</Description>\n\
  <InputEncoding>UTF-8</InputEncoding>\n\
  <OutputEncoding>UTF-8</OutputEncoding>\n\
  <Url type=\"{OPDS_ACQ_LINK_TYPE}\" template=\"/opds/search?q={{searchTerms}}&amp;page={{startPage?}}&amp;size={{count?}}\"/>\n\
  <Url type=\"application/opds+json\" template=\"/opds/v2/search?q={{searchTerms}}&amp;page={{startPage?}}&amp;size={{count?}}\"/>\n\
</OpenSearchDescription>\n"
    )
}

fn preview_pair(base: &str, sep: char) -> (Option<String>, Option<String>) {
    (
        Some(format!("{base}{sep}max=480")),
        Some(format!("{base}{sep}max=1200")),
    )
}

fn paginated_href(base: &str, extra_query: &str, page: usize, size: usize, v2: bool) -> String {
    let (path, append_v2) = if v2 && base == "/opds/search" {
        ("/opds/v2/search", false)
    } else {
        (base, v2)
    };
    let mut out = format!("{path}?");
    if !extra_query.is_empty() {
        let _ = write!(out, "{extra_query}&");
    }
    let _ = write!(out, "page={page}&size={size}");
    if append_v2 {
        out.push_str("&format=v2");
    }
    out
}

/// Build `GET /opds` & `GET /opds/v2` navigation root catalog.
pub fn build_root_feed() -> OpdsFeed {
    let now = Utc::now().to_rfc3339_opts(RFC3339_SECS, true);
    let entries = [
        (
            "artists",
            "按画师浏览 / Browse by Artist",
            "Browse artists with paginated sub-catalogs",
            "subsection",
        ),
        (
            "recent",
            "最近更新 / Recent Updates",
            "Recently updated artworks and archives",
            "http://opds-spec.org/sort/new",
        ),
        (
            "favorites",
            "我的收藏 / Favorites",
            "Favorited items and comic archives",
            "http://opds-spec.org/shelf",
        ),
        (
            "archives",
            "压缩包 / 漫画 / Archives & Comics",
            "Comic archives (.cbz/.zip/.cbr/.rar/.7z) with page streaming",
            "subsection",
        ),
    ]
    .into_iter()
    .map(|(k, title, summary, rel)| {
        let kind = if k == "artists" {
            OpdsFeedKind::Navigation
        } else {
            OpdsFeedKind::Acquisition
        };
        OpdsEntry::nav(
            format!("urn:gallery:opds:nav:{k}"),
            title.into(),
            now.clone(),
            Some(summary.into()),
            &format!("/opds/{k}"),
            kind,
            rel,
        )
    })
    .collect();
    OpdsFeed {
        id: "urn:gallery:opds:root".into(),
        title: "Gallery OPDS Catalog".into(),
        updated: now,
        kind: OpdsFeedKind::Navigation,
        self_href_xml: "/opds".into(),
        self_href_v2: "/opds/v2".into(),
        prev_href_xml: None,
        next_href_xml: None,
        prev_href_v2: None,
        next_href_v2: None,
        pagination: None,
        total_results: None,
        entries,
    }
}

/// Build paginated `GET /opds/artists?page=1&size=50` navigation feed.
pub fn build_artists_feed(conn: &Connection, pag: OpdsPagination) -> OpdsResult<OpdsFeed> {
    let sfw = load_sfw_settings(conn).map_err(OpdsError::internal)?;
    let (item_sfw_sql, item_sfw_bind) = sfw_item_allowed_sql_for_conn(conn, "i", &sfw);
    let (mut where_sql, mut bind) = ("a.missing = 0".to_string(), Vec::new());
    if sfw.enabled {
        append_artist_sfw_sql("a", &sfw, &mut where_sql, &mut bind);
        let _ = write!(
            where_sql,
            " AND EXISTS (SELECT 1 FROM items i WHERE i.artist_id = a.id AND i.missing = 0 AND {item_sfw_sql})"
        );
        bind.extend(item_sfw_bind.iter().cloned());
    }

    let (cnt_expr, join_sql) = if table_exists(conn, "artist_item_counts") && !sfw.enabled {
        (
            "COALESCE(c.visible_count, 0)",
            "LEFT JOIN artist_item_counts c ON c.artist_id = a.id",
        )
    } else {
        ("-1", "")
    };
    let sql = format!(
        "SELECT a.id, a.name, a.created_at, {cnt_expr} FROM artists a {join_sql}
         WHERE {where_sql} ORDER BY a.name COLLATE NOCASE ASC, a.id ASC LIMIT ? OFFSET ?"
    );
    bind.extend([
        SqlValue::Integer(pag.limit_plus_one()),
        SqlValue::Integer(pag.offset()),
    ]);
    let mut rows = query_rows(conn, &sql, &bind, |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    let has_next = rows.len() > pag.size;
    rows.truncate(pag.size);

    let total = (!sfw.enabled)
        .then(|| query_opt_i64(conn, "SELECT COUNT(*) FROM artists WHERE missing = 0", &[]))
        .flatten();
    let cover_sql = format!(
        "SELECT i.id FROM items i WHERE i.artist_id = ? AND i.missing = 0 AND i.media_type = 'image' AND {item_sfw_sql}
         ORDER BY i.date DESC, i.id DESC LIMIT 1"
    );
    let count_sql = format!(
        "SELECT COUNT(*) FROM items i WHERE i.artist_id = ? AND i.missing = 0 AND {item_sfw_sql}"
    );
    let entries = rows
        .into_iter()
        .map(|(aid, name, created_at, cached)| {
            let mut a_bind = vec![SqlValue::Integer(aid)];
            a_bind.extend(item_sfw_bind.iter().cloned());
            let cnt = (cached >= 0)
                .then_some(cached)
                .or_else(|| query_opt_i64(conn, &count_sql, &a_bind));
            let covers = query_opt_i64(conn, &cover_sql, &a_bind).map_or((None, None), |id| {
                preview_pair(&format!("/api/file/preview?item_id={id}"), '&')
            });
            OpdsEntry::nav(
                format!("urn:gallery:opds:artist:{aid}"),
                name,
                format_rfc3339_ts(created_at).unwrap_or_else(|| EPOCH_ZERO.to_string()),
                cnt.map(|c| format!("{c} items")),
                &format!("/opds/artist/{aid}"),
                OpdsFeedKind::Acquisition,
                "subsection",
            )
            .with_covers(covers)
        })
        .collect();

    let mut feed = OpdsFeed::paged(
        format!("urn:gallery:opds:artists:page:{}", pag.page),
        "Artists",
        ("/opds/artists", ""),
        pag,
        has_next,
        entries,
    );
    feed.kind = OpdsFeedKind::Navigation;
    feed.total_results = total;
    Ok(feed)
}

struct FeedCtx<'a> {
    conn: &'a Connection,
    roots: &'a MediaRoots,
    sfw: SfwSettings,
}

impl<'a> FeedCtx<'a> {
    fn load(conn: &'a Connection, roots: &'a MediaRoots) -> OpdsResult<Self> {
        Ok(Self {
            conn,
            roots,
            sfw: load_sfw_settings(conn).map_err(OpdsError::internal)?,
        })
    }

    fn query_item_entries(
        &self,
        from_where_order: &str,
        mut bind: Vec<SqlValue>,
        limit: i64,
        offset: i64,
        fixed_artist: Option<&str>,
    ) -> OpdsResult<Vec<OpdsEntry>> {
        let artist_col = if fixed_artist.is_some() {
            "''"
        } else {
            "a.name"
        };
        let sql = format!(
            "SELECT i.id, {artist_col}, i.file_path, i.file_name, i.folder_name, i.date, i.file_mtime, i.media_type, i.is_archive
             {from_where_order} LIMIT ? OFFSET ?"
        );
        bind.extend([SqlValue::Integer(limit), SqlValue::Integer(offset)]);
        query_rows(self.conn, &sql, &bind, |row| {
            let id: i64 = row.get(0)?;
            let artist = fixed_artist.map_or_else(|| row.get::<_, String>(1), |n| Ok(n.into()))?;
            let (file_path, file_name, folder_name, date): (String, String, String, String) =
                (row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?);
            let (file_mtime, media_type, is_archive): (f64, String, i64) =
                (row.get(6)?, row.get(7)?, row.get(8)?);
            let is_arch = is_archive != 0
                || media_type == "archive"
                || is_reader_archive_filename(&file_name);
            let is_image = media_type == "image";
            let pse_url =
                format!("/api/reader/page/{id}/{{pageNumber}}?width={{maxWidth}}&zero_based=true");
            let (summary, pse_stream_href, pse_count, manifest_href, covers) = if is_arch {
                let count = fast_zip_image_page_count(&file_path, self.roots, &self.sfw);
                let sum = match count {
                    Some(n) => format!("Comic Archive ({n} pages)"),
                    None => "Comic Archive".into(),
                };
                let covers = count.filter(|&c| c > 0).map_or((None, None), |_| {
                    preview_pair(&format!("/api/reader/page/{id}/0"), '?')
                });
                (
                    Some(sum),
                    Some(pse_url),
                    count,
                    Some(format!("/api/reader/manifest?item_id={id}")),
                    covers,
                )
            } else {
                let covers = if is_image {
                    preview_pair(&format!("/api/file/preview?item_id={id}"), '&')
                } else {
                    (None, None)
                };
                (
                    (!folder_name.is_empty()).then_some(folder_name),
                    is_image.then_some(pse_url),
                    is_image.then_some(1),
                    None,
                    covers,
                )
            };
            Ok(OpdsEntry {
                id: format!("urn:gallery:opds:item:{id}"),
                title: file_name.clone(),
                updated: format_rfc3339_item(&date, file_mtime),
                author: Some(artist),
                summary,
                issued: trim_non_empty(Some(&date)),
                kind: OpdsEntryKind::Publication {
                    acquisition_href: Some(format!("/opds/download/{id}")),
                    acquisition_mime: Some(opds_media_mime(&file_name).to_string()),
                    pse_stream_href,
                    pse_count,
                    manifest_href,
                    subsection_href_xml: None,
                    subsection_href_v2: None,
                },
                thumbnail_href: covers.0,
                image_href: covers.1,
            })
        })
    }

    fn acq_feed(
        &self,
        meta: (String, String, (&str, &str), OpdsPagination),
        tail: &str,
        bind: Vec<SqlValue>,
        fixed_artist: Option<&str>,
    ) -> OpdsResult<OpdsFeed> {
        let (id, title, href, pag) = meta;
        let mut entries =
            self.query_item_entries(tail, bind, pag.limit_plus_one(), pag.offset(), fixed_artist)?;
        let has_next = entries.len() > pag.size;
        entries.truncate(pag.size);
        Ok(OpdsFeed::paged(id, title, href, pag, has_next, entries))
    }

    fn joined_feed(
        &self,
        meta: (String, String, (&str, &str), OpdsPagination),
        (from_sql, extra_where, order_sql): (&str, &str, &str),
        mut bind: Vec<SqlValue>,
    ) -> OpdsResult<OpdsFeed> {
        let (sfw_sql, mut sfw_bind) = sfw_item_allowed_sql_for_conn(self.conn, "i", &self.sfw);
        let mut sfw_where = format!("i.missing = 0 AND a.missing = 0 AND {sfw_sql}");
        append_artist_sfw_sql("a", &self.sfw, &mut sfw_where, &mut sfw_bind);
        bind.extend(sfw_bind);
        let tail = format!("{from_sql} WHERE {extra_where}{sfw_where} ORDER BY {order_sql}");
        self.acq_feed(meta, &tail, bind, None)
    }
}

/// Build `GET /opds/artist/{artist_id}?page=1&size=50` (and optional `&folder=<rel>`).
pub fn build_artist_feed(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    folder: Option<&str>,
    pag: OpdsPagination,
) -> OpdsResult<OpdsFeed> {
    let ctx = FeedCtx::load(conn, roots)?;
    let (artist_name, artist_path) = load_active_artist_sfw(
        conn,
        artist_id,
        &ctx.sfw,
        "artist is hidden by SFW safety mode",
    )?;
    let artist_base = format!("/opds/artist/{artist_id}");
    if let Some(raw_folder) = folder {
        let (norm_folder, _, where_sql, bind) =
            folder_images_where(conn, artist_id, &artist_path, raw_folder, &ctx.sfw)?;
        let tail = format!("FROM items i WHERE {where_sql} ORDER BY i.file_path ASC, i.id ASC");
        let extra = format!("folder={}", url_encode_query_value(&norm_folder));
        let id = format!(
            "urn:gallery:opds:artist:{artist_id}:folder:{}:page:{}",
            short_hash(&norm_folder),
            pag.page
        );
        return ctx.acq_feed(
            (
                id,
                folder_title(&artist_name, &norm_folder),
                (&artist_base, &extra),
                pag,
            ),
            &tail,
            bind,
            Some(&artist_name),
        );
    }

    let (sfw_sql, sfw_bind) = sfw_item_allowed_sql_for_conn(conn, "i", &ctx.sfw);
    let mut artist_bind = vec![SqlValue::Integer(artist_id)];
    artist_bind.extend(sfw_bind);
    let base_where = format!("FROM items i WHERE i.artist_id = ? AND i.missing = 0 AND {sfw_sql}");
    let arch_where = format!("{base_where} AND (i.media_type = 'archive' OR i.is_archive = 1)");
    let folder_where = format!("{base_where} AND i.media_type = 'image' AND i.is_archive = 0");
    let archive_count = query_i64(conn, &format!("SELECT COUNT(*) {arch_where}"), &artist_bind)?;

    const DIR_KEY_EXPR: &str = "CASE
        WHEN length(i.file_path) > length(i.file_name)
             AND substr(i.file_path, length(i.file_path) - length(i.file_name) + 1) = i.file_name
        THEN rtrim(substr(i.file_path, 1, length(i.file_path) - length(i.file_name)), '/\\')
        ELSE i.folder_name
    END";
    let folder_count = query_i64(
        conn,
        &format!("SELECT COUNT(*) FROM (SELECT {DIR_KEY_EXPR} AS dir_key {folder_where} GROUP BY dir_key)"),
        &artist_bind,
    )?;

    let total = archive_count.saturating_add(folder_count);
    let offset = pag.offset();
    let mut entries = Vec::with_capacity(pag.size);
    if offset < archive_count {
        let arch_limit = (pag.size as i64).min(archive_count - offset);
        entries.extend(ctx.query_item_entries(
            &format!("{arch_where} ORDER BY i.date DESC, i.id DESC"),
            artist_bind.clone(),
            arch_limit,
            offset,
            Some(&artist_name),
        )?);
    }

    let remaining = pag.size.saturating_sub(entries.len());
    let folder_offset = offset.saturating_sub(archive_count);
    if remaining > 0 && folder_offset < folder_count {
        let mut bind = artist_bind;
        bind.extend([
            SqlValue::Integer(remaining as i64),
            SqlValue::Integer(folder_offset),
        ]);
        let folder_sql = format!(
            "SELECT {DIR_KEY_EXPR} AS dir_key, COUNT(*), MIN(i.id), MAX(i.date), MAX(i.file_mtime), MAX(i.folder_name)
             {folder_where} GROUP BY dir_key ORDER BY MAX(i.date) DESC, dir_key ASC LIMIT ? OFFSET ?"
        );
        let artist_trimmed = norm_base(&artist_path);
        entries.extend(query_rows(conn, &folder_sql, &bind, |r| {
            let (dir_key, page_count, cover_id): (String, i64, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
            let (latest_date, latest_mtime, folder_label): (String, f64, String) =
                (r.get(3)?, r.get(4)?, r.get(5)?);
            let dir_trimmed = norm_base(&dir_key);
            let rel_folder = if dir_trimmed == artist_trimmed {
                String::new()
            } else {
                normalize_folder(
                    dir_trimmed
                        .strip_prefix(&artist_trimmed)
                        .and_then(|s| s.strip_prefix('/'))
                        .unwrap_or(&dir_trimmed),
                )
            };
            let enc = url_encode_query_value(&rel_folder);
            let extra = format!("folder={enc}");
            let title = if !rel_folder.is_empty() {
                rel_folder.clone()
            } else if !folder_label.is_empty() {
                folder_label
            } else {
                format!("{artist_name} (Root)")
            };
            let pages = usize::try_from(page_count.max(0)).unwrap_or(0);
            let covers = preview_pair(&format!("/api/file/preview?item_id={cover_id}"), '&');
            Ok(OpdsEntry {
                id: format!("urn:gallery:opds:artist:{artist_id}:folder:{}", short_hash(&rel_folder)),
                title,
                updated: format_rfc3339_item(&latest_date, latest_mtime),
                author: Some(artist_name.clone()),
                summary: Some(format!("Folder Album ({pages} pages)")),
                issued: trim_non_empty(Some(&latest_date)),
                kind: OpdsEntryKind::Publication {
                    acquisition_href: None,
                    acquisition_mime: None,
                    pse_stream_href: Some(format!(
                        "/api/reader/folder-page/{artist_id}/{{pageNumber}}?folder={enc}&width={{maxWidth}}&zero_based=true"
                    )),
                    pse_count: Some(pages),
                    manifest_href: Some(format!("/api/reader/manifest?artist_id={artist_id}&folder={enc}")),
                    subsection_href_xml: Some(paginated_href(&artist_base, &extra, 1, OPDS_DEFAULT_PAGE_SIZE, false)),
                    subsection_href_v2: Some(paginated_href(&artist_base, &extra, 1, OPDS_DEFAULT_PAGE_SIZE, true)),
                },
                thumbnail_href: covers.0,
                image_href: covers.1,
            })
        })?);
    }

    let has_next = offset.saturating_add(entries.len() as i64) < total;
    let mut feed = OpdsFeed::paged(
        format!("urn:gallery:opds:artist:{artist_id}:page:{}", pag.page),
        artist_name,
        (&artist_base, ""),
        pag,
        has_next,
        entries,
    );
    feed.total_results = Some(total);
    Ok(feed)
}

/// Build `GET /opds/recent?page=1&size=50` (and `/opds/archives` when `archives_only = true`).
pub fn build_recent_feed(
    conn: &Connection,
    roots: &MediaRoots,
    pag: OpdsPagination,
    archives_only: bool,
) -> OpdsResult<OpdsFeed> {
    let (base, kind_id, title, extra) = if archives_only {
        (
            "/opds/archives",
            "archives",
            "Archives & Comics",
            "(i.media_type = 'archive' OR i.is_archive = 1) AND ",
        )
    } else {
        ("/opds/recent", "recent", "Recent Updates", "")
    };
    FeedCtx::load(conn, roots)?.joined_feed(
        (
            format!("urn:gallery:opds:{kind_id}:page:{}", pag.page),
            title.into(),
            (base, ""),
            pag,
        ),
        (
            "FROM items i JOIN artists a ON a.id = i.artist_id",
            extra,
            "i.date DESC, i.id DESC",
        ),
        Vec::new(),
    )
}

/// Build `GET /opds/favorites?page=1&size=50`.
pub fn build_favorites_feed(
    conn: &Connection,
    roots: &MediaRoots,
    pag: OpdsPagination,
) -> OpdsResult<OpdsFeed> {
    let feed_id = format!("urn:gallery:opds:favorites:page:{}", pag.page);
    let href = ("/opds/favorites", "");
    if !table_exists(conn, "item_favorites") {
        let mut feed = OpdsFeed::paged(feed_id, "Favorites", href, pag, false, vec![]);
        feed.total_results = Some(0);
        return Ok(feed);
    }
    FeedCtx::load(conn, roots)?.joined_feed(
        (feed_id, "Favorites".into(), href, pag),
        ("FROM item_favorites f JOIN items i ON i.id = f.item_id JOIN artists a ON a.id = i.artist_id", "", "f.created_at DESC, i.id DESC"),
        Vec::new(),
    )
}

/// Build `GET /opds/search?q=...&page=1&size=50` (and `/opds/v2/search`).
pub fn build_search_feed(
    conn: &Connection,
    roots: &MediaRoots,
    query: &str,
    pag: OpdsPagination,
) -> OpdsResult<OpdsFeed> {
    let q = query.trim();
    let extra = format!("q={}", url_encode_query_value(q));
    let href = ("/opds/search", extra.as_str());
    if q.is_empty() {
        let mut feed = OpdsFeed::paged(
            "urn:gallery:opds:search:empty".into(),
            "Search Results",
            href,
            pag,
            false,
            vec![],
        );
        (feed.prev_href_xml, feed.prev_href_v2, feed.total_results) = (None, None, Some(0));
        return Ok(feed);
    }

    let like_pat = format!("%{}%", escape_like_literal(q));
    let like_bind = [SqlValue::Text(like_pat.clone())];
    let (mut branches, mut bind) = (Vec::new(), Vec::new());
    let use_fts = q.chars().count() >= 3
        && !q
            .chars()
            .any(|c| c == '\0' || c == '\x1f' || ('\u{E000}'..='\u{E0FF}').contains(&c))
        && table_exists(conn, "items_search_fts");
    if use_fts {
        branches
            .push("i.id IN (SELECT rowid FROM items_search_fts WHERE search_text MATCH ?)".into());
        bind.push(SqlValue::Text(format!(
            "\"{}\"",
            q.to_ascii_lowercase().replace('"', "\"\"")
        )));
    } else {
        branches
            .push("(i.file_name LIKE ? ESCAPE '\\' OR i.folder_name LIKE ? ESCAPE '\\')".into());
        bind.extend([SqlValue::Text(like_pat.clone()), SqlValue::Text(like_pat)]);
    }
    for (enabled, sql, prefix, suffix) in [
        (
            true,
            "SELECT id FROM artists WHERE missing = 0 AND name LIKE ?1 ESCAPE '\\' LIMIT 64",
            "i.artist_id IN (",
            ")",
        ),
        (
            table_exists(conn, "tags") && table_exists(conn, "item_tags"),
            "SELECT id FROM tags WHERE name LIKE ?1 ESCAPE '\\' LIMIT 128",
            "EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id = i.id AND it.tag_id IN (",
            "))",
        ),
    ] {
        if enabled {
            let ids = query_rows(conn, sql, &like_bind, |r| r.get::<_, i64>(0))?;
            if !ids.is_empty() {
                branches.push(format!("{prefix}{}{suffix}", sql_placeholders(ids.len())));
                bind.extend(ids.into_iter().map(SqlValue::Integer));
            }
        }
    }

    let cond = format!("({}) AND ", branches.join(" OR "));
    FeedCtx::load(conn, roots)?.joined_feed(
        (
            format!(
                "urn:gallery:opds:search:{}:page:{}",
                short_hash(q),
                pag.page
            ),
            format!("Search: {q}"),
            href,
            pag,
        ),
        (
            "FROM items i JOIN artists a ON a.id = i.artist_id",
            &cond,
            "i.date DESC, i.id DESC",
        ),
        bind,
    )
}

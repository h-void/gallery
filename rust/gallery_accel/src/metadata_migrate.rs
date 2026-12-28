//! Streaming versioned JSONL metadata export/import and strictly read-only
//! external library migration parsers for Eagle, Billfish, and Hydrus.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use rusqlite::{
    params, params_from_iter, types::FromSql, types::Value as SqlValue, Connection,
    OptionalExtension, Params, Row, Transaction, TransactionBehavior,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::db_ops_analytics::{create_online_backup_in_dir, table_exists, OpsClientError};
use crate::fs_util::safe_canonicalize;
use crate::item_dates::canonical_of_raw;
use crate::media_serve::has_ext_ci;
use crate::media_type::parse_manual_date_input;
use crate::metadata_extract::{
    atomic_write_via_tmp, is_http_url, json_str, map_arr, map_first_i64, map_first_str, map_str,
    map_str_owned, path_file_name, path_file_stem, read_open_file_bounded, trim_owned,
    trimmed_non_empty,
};
use crate::model_config::{escape_like_literal, query_i64, query_opt_val, sql_placeholders};
use crate::sfw_filter::normalize_rating;

pub const JSONL_SCHEMA_VERSION: u32 = 1;

const EXPORT_BATCH_SIZE: i64 = 1000;
const MAX_JSONL_LINE_BYTES: usize = 2 * 1024 * 1024;
const MAX_EXTERNAL_FILE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_EXTERNAL_WALK_ENTRIES: usize = 500_000;
const MAX_REPORT_WARNINGS: usize = 50;
const MAX_SAMPLE_MATCHES: usize = 20;

const MEDIA_EXTS: &str = "jpg jpeg png gif webp avif bmp tif tiff jfif apng heic \
    mp4 webm mov mkv avi m4v psd psb clip zip cbz rar cbr 7z ugoira";
const SQL_MATCH_HASH: &str = "SELECT id, artist_id FROM items WHERE content_hash = ?1 AND missing = 0 AND hash_status = 'done'";
const SQL_MATCH_NAME: &str = "SELECT id, artist_id, file_size FROM items WHERE missing = 0 AND file_name = ?1 COLLATE NOCASE";
const SQL_MATCH_STEM: &str = "SELECT id, artist_id, file_name, file_size FROM items WHERE missing = 0 AND file_name LIKE ?1 ESCAPE '\\' COLLATE NOCASE";
const SQL_ITEM_TAGS: &str =
    "SELECT t.name FROM item_tags it JOIN tags t ON t.id = it.tag_id WHERE it.item_id = ?1";
const SQL_TAG_MAX_ORDER: &str =
    "SELECT COALESCE(MAX(sort_order), 0) FROM tags WHERE artist_id = ?1";
const SQL_TAG_FIND: &str = "SELECT id FROM tags WHERE artist_id = ?1 AND name = ?2";
const SQL_TAG_INS: &str =
    "INSERT OR IGNORE INTO tags (artist_id, name, sort_order) VALUES (?1, ?2, ?3)";
const SQL_ITEM_TAG_INS: &str = "INSERT OR IGNORE INTO item_tags (item_id, tag_id) VALUES (?1, ?2)";
const SQL_FAV_EXISTS: &str = "SELECT EXISTS(SELECT 1 FROM item_favorites WHERE item_id = ?1)";
const SQL_FAV_INS: &str = "INSERT OR IGNORE INTO item_favorites (item_id) VALUES (?1)";
const SQL_ITEM_MANUAL_DATE: &str = "SELECT manual_date FROM items WHERE id = ?1";
const SQL_SET_MANUAL_DATE: &str = "UPDATE items SET manual_date = ?1, date = ?2 WHERE id = ?3";
const SQL_ITEM_RATING: &str = "SELECT rating FROM item_content_ratings WHERE item_id = ?1";
const SQL_UPSERT_RATING: &str = "INSERT INTO item_content_ratings (item_id, rating, source, score, manual_override, updated_at) \
    VALUES (?1, ?2, 'import', 1.0, 1, ?3) ON CONFLICT(item_id) DO UPDATE SET rating=excluded.rating, source=excluded.source, \
    manual_override=1, updated_at=excluded.updated_at";
const SQL_ITEM_STARS: &str = "SELECT stars FROM item_ratings WHERE item_id = ?1";
const SQL_UPSERT_STARS: &str =
    "INSERT INTO item_ratings (item_id, stars, updated_at) VALUES (?1, ?2, ?3) \
    ON CONFLICT(item_id) DO UPDATE SET stars=excluded.stars, updated_at=excluded.updated_at";
const SQL_ITEM_META_URL: &str = "SELECT source_url FROM item_metadata WHERE item_id = ?1";
const SQL_UPSERT_META_URL: &str =
    "INSERT INTO item_metadata (item_id, source_kind, source_url, extracted_at) VALUES (?1, 'import', ?2, ?3) \
    ON CONFLICT(item_id) DO UPDATE SET source_url=excluded.source_url";
const SQL_CHAR_FIND: &str = "SELECT id, series FROM characters WHERE name = ?1";
const SQL_CHAR_INS: &str = "INSERT OR IGNORE INTO characters (name, series) VALUES (?1, ?2)";
const SQL_CHAR_SET_SERIES: &str = "UPDATE characters SET series = ?1 WHERE id = ?2";
const SQL_PROFILE_LINK_EXISTS: &str = "SELECT EXISTS(SELECT 1 FROM artist_profile_links WHERE artist_id = ?1 AND kind = ?2 AND url = ?3)";
const SQL_INS_PROFILE_LINK: &str = "INSERT OR IGNORE INTO artist_profile_links (artist_id, kind, platform, url, host) VALUES (?1, ?2, ?3, ?4, ?5)";

fn default_item_type() -> String {
    "item".into()
}
fn default_schema_version() -> u32 {
    JSONL_SCHEMA_VERSION
}
fn default_true() -> bool {
    true
}
fn bad_request(msg: impl Into<String>) -> anyhow::Error {
    anyhow!(OpsClientError::bad_request(msg))
}
fn push_capped<T>(list: &mut Vec<T>, max: usize, item: T) {
    if list.len() < max {
        list.push(item);
    }
}

// 1. Streaming Versioned JSONL Export (`schema_version = 1`).

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JsonlProfileLink {
    pub artist: String,
    pub kind: String,
    pub platform: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JsonlCharacterRecord {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonlHeaderRecord {
    #[serde(rename = "type")]
    pub record_type: String,
    pub schema_version: u32,
    pub exported_at: String,
    pub item_count: i64,
    #[serde(default)]
    pub profile_links: Vec<JsonlProfileLink>,
    #[serde(default)]
    pub characters: Vec<JsonlCharacterRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonlItemRecord {
    #[serde(rename = "type", default = "default_item_type")]
    pub record_type: String,
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub artist: String,
    pub rel_path: String,
    #[serde(default)]
    pub blake3: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stars: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonlExportSummary {
    pub schema_version: u32,
    pub item_count: usize,
    pub profile_link_count: usize,
    pub character_count: usize,
    pub exported_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonlExportFileResult {
    pub ok: bool,
    pub filename: String,
    pub path: String,
    pub size_bytes: u64,
    pub summary: JsonlExportSummary,
}

struct ItemPathRow {
    id: i64,
    artist_id: i64,
    artist: String,
    artist_path: String,
    file_path: String,
    folder_name: String,
    file_name: String,
}

impl ItemPathRow {
    fn from_row(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            artist_id: r.get(1)?,
            artist: r.get(2)?,
            artist_path: r.get(3)?,
            file_path: r.get(4)?,
            folder_name: r.get(5)?,
            file_name: r.get(6)?,
        })
    }
    fn rel_path(&self) -> String {
        compute_item_rel_path(
            &self.artist_path,
            &self.file_path,
            &self.folder_name,
            &self.file_name,
        )
    }
}

pub fn compute_item_rel_path(
    artist_path: &str,
    file_path: &str,
    folder_name: &str,
    file_name: &str,
) -> String {
    let (a_norm, f_norm) = (artist_path.replace('\\', "/"), file_path.replace('\\', "/"));
    let a_trim = a_norm.trim_end_matches('/');
    if !a_trim.is_empty() {
        if let Some(s) = f_norm
            .strip_prefix(a_trim)
            .and_then(|r| r.strip_prefix('/'))
            .filter(|s| !s.is_empty())
        {
            return s.to_string();
        }
    }
    let folder = folder_name.replace('\\', "/");
    let ft = folder.trim_matches('/');
    if !ft.is_empty() && !file_name.is_empty() {
        format!("{ft}/{file_name}")
    } else if !file_name.is_empty() {
        file_name.to_string()
    } else {
        f_norm
    }
}

fn query_vec<T>(
    conn: &Connection,
    sql: &str,
    p: &[SqlValue],
    f: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    let mut stmt = conn.prepare(sql)?;
    let rows: Vec<T> = stmt
        .query_map(params_from_iter(p.iter()), f)?
        .flatten()
        .collect();
    Ok(rows)
}

fn query_opt_artist<T>(
    conn: &Connection,
    base: &str,
    arg: &str,
    aid: Option<i64>,
    f: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    let mut p = vec![SqlValue::Text(arg.to_string())];
    let sql = match aid {
        Some(id) => {
            p.push(SqlValue::Integer(id));
            format!("{base} AND artist_id = ?2")
        }
        None => base.to_string(),
    };
    query_vec(conn, &sql, &p, f)
}

fn query_if_table<T>(
    conn: &Connection,
    table: &str,
    sql: &str,
    f: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    if !table_exists(conn, table) {
        return Ok(Vec::new());
    }
    query_vec(conn, sql, &[], f)
}

fn query_pairs<V: FromSql>(conn: &Connection, sql: &str, p: &[SqlValue]) -> Result<Vec<(i64, V)>> {
    query_vec(conn, sql, p, |r| Ok((r.get(0)?, r.get(1)?)))
}

fn load_chunk_str(
    conn: &Connection,
    enabled: bool,
    sql: &str,
    p: &[SqlValue],
    dst: &mut HashMap<i64, String>,
) -> Result<()> {
    if !enabled {
        return Ok(());
    }
    for (id, s) in query_pairs::<String>(conn, sql, p)? {
        if !s.trim().is_empty() {
            dst.insert(id, s);
        }
    }
    Ok(())
}

pub fn export_metadata_jsonl_to_writer<W: Write>(
    conn: &Connection,
    writer: &mut W,
) -> Result<JsonlExportSummary> {
    let exported_at = Utc::now().to_rfc3339();
    let total_items = query_i64(
        conn,
        "SELECT COUNT(*) FROM items i JOIN artists a ON a.id = i.artist_id WHERE i.missing = 0 AND a.missing = 0",
        [],
    )?;
    let q_links = "SELECT a.name, l.kind, l.platform, l.url FROM artist_profile_links l \
                   JOIN artists a ON a.id = l.artist_id WHERE a.missing = 0 ORDER BY a.name ASC, l.kind ASC, l.url ASC";
    let profile_links = query_if_table(conn, "artist_profile_links", q_links, |r| {
        Ok(JsonlProfileLink {
            artist: r.get(0)?,
            kind: r.get(1)?,
            platform: r.get(2)?,
            url: r.get(3)?,
        })
    })?;
    let characters = query_if_table(
        conn,
        "characters",
        "SELECT name, series FROM characters ORDER BY name ASC",
        |r| {
            Ok(JsonlCharacterRecord {
                name: r.get(0)?,
                series: r.get::<_, Option<String>>(1)?.and_then(|s| trim_owned(&s)),
            })
        },
    )?;

    let (profile_link_count, character_count) = (profile_links.len(), characters.len());
    serde_json::to_writer(
        &mut *writer,
        &JsonlHeaderRecord {
            record_type: "header".into(),
            schema_version: JSONL_SCHEMA_VERSION,
            exported_at: exported_at.clone(),
            item_count: total_items,
            profile_links,
            characters,
        },
    )?;
    writer.write_all(b"\n")?;

    let caps = TableCaps::detect(conn);
    let mut page_stmt = conn.prepare(
        "SELECT i.id, i.artist_id, a.name, a.path, i.file_path, i.folder_name, i.file_name, \
                COALESCE(i.content_hash, ''), i.manual_date \
         FROM items i JOIN artists a ON a.id = i.artist_id WHERE i.missing = 0 AND a.missing = 0 AND i.id > ?1 ORDER BY i.id ASC LIMIT ?2",
    )?;
    let (mut last_id, mut written) = (0i64, 0usize);
    loop {
        let batch: Vec<(ItemPathRow, String, Option<String>)> = page_stmt
            .query_map(params![last_id, EXPORT_BATCH_SIZE], |r| {
                Ok((ItemPathRow::from_row(r)?, r.get(7)?, r.get(8)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let Some((tail, _, _)) = batch.last() else {
            break;
        };
        last_id = tail.id;

        let ids: Vec<i64> = batch.iter().map(|(r, _, _)| r.id).collect();
        let (mut tags_map, mut fav_set) =
            (HashMap::<i64, Vec<String>>::new(), HashSet::<i64>::new());
        let (mut rating_map, mut stars_map, mut url_map) =
            (HashMap::new(), HashMap::new(), HashMap::new());
        for chunk in ids.chunks(500) {
            let ph = sql_placeholders(chunk.len());
            let p: Vec<SqlValue> = chunk.iter().map(|&id| SqlValue::Integer(id)).collect();
            let q_tags = format!("SELECT it.item_id, t.name FROM item_tags it JOIN tags t ON t.id = it.tag_id WHERE it.item_id IN ({ph}) ORDER BY it.item_id ASC, t.sort_order ASC, t.name ASC");
            for (id, tag) in query_pairs::<String>(conn, &q_tags, &p)? {
                tags_map.entry(id).or_default().push(tag);
            }
            if caps.has_favorites {
                let q = format!("SELECT item_id FROM item_favorites WHERE item_id IN ({ph})");
                fav_set.extend(query_vec(conn, &q, &p, |r| r.get::<_, i64>(0))?);
            }
            let q_rate =
                format!("SELECT item_id, rating FROM item_content_ratings WHERE item_id IN ({ph})");
            load_chunk_str(conn, caps.has_content_ratings, &q_rate, &p, &mut rating_map)?;
            if caps.has_item_ratings {
                let q = format!(
                    "SELECT item_id, stars FROM item_ratings WHERE item_id IN ({ph}) AND stars > 0"
                );
                stars_map.extend(query_pairs::<i64>(conn, &q, &p)?);
            }
            let q_url = format!("SELECT item_id, source_url FROM item_metadata WHERE item_id IN ({ph}) AND source_url != ''");
            load_chunk_str(conn, caps.has_item_metadata, &q_url, &p, &mut url_map)?;
        }
        for (row, blake3, manual_date) in batch {
            let rec = JsonlItemRecord {
                record_type: "item".into(),
                schema_version: JSONL_SCHEMA_VERSION,
                rel_path: row.rel_path(),
                artist: row.artist,
                blake3,
                tags: tags_map.remove(&row.id).unwrap_or_default(),
                favorite: fav_set.contains(&row.id),
                manual_date: manual_date.and_then(|d| trim_owned(&d)),
                rating: rating_map.remove(&row.id),
                stars: stars_map.remove(&row.id),
                source_url: url_map.remove(&row.id),
            };
            serde_json::to_writer(&mut *writer, &rec)?;
            writer.write_all(b"\n")?;
            written += 1;
        }
        writer.flush()?;
    }
    Ok(JsonlExportSummary {
        schema_version: JSONL_SCHEMA_VERSION,
        item_count: written,
        profile_link_count,
        character_count,
        exported_at,
    })
}

pub fn export_metadata_jsonl_to_file(
    conn: &Connection,
    data_dir: &Path,
) -> Result<JsonlExportFileResult> {
    let exports_dir = data_dir.join("exports");
    let filename = format!(
        "gallery-metadata-{}.jsonl",
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    );
    let final_path = exports_dir.join(&filename);
    let tmp_name = format!(".{filename}.tmp-{}", uuid::Uuid::new_v4().simple());
    let summary = atomic_write_via_tmp(&exports_dir, &final_path, &tmp_name, false, |tmp| {
        let mut bw = BufWriter::new(File::create(tmp)?);
        let s = export_metadata_jsonl_to_writer(conn, &mut bw)?;
        bw.into_inner()
            .map_err(|e| anyhow!("flush export writer failed: {e}"))?
            .sync_all()?;
        Ok(s)
    })?;
    Ok(JsonlExportFileResult {
        ok: true,
        filename,
        path: final_path.display().to_string(),
        size_bytes: fs::metadata(&final_path)?.len(),
        summary,
    })
}

// 2. Shared Idempotent Import Engine (JSONL + External Importers).

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonlImportOptions {
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default = "default_true")]
    pub import_profile_links: bool,
    #[serde(default = "default_true")]
    pub import_characters: bool,
}

impl Default for JsonlImportOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            import_profile_links: true,
            import_characters: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportMatchPreview {
    pub source_ref: String,
    pub matched_item_id: i64,
    pub match_kind: String,
    pub tags_to_add: Vec<String>,
    pub favorite: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manual_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stars: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetadataImportReport {
    pub ok: bool,
    pub dry_run: bool,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    pub total_records: usize,
    pub matched_by_hash: usize,
    pub matched_by_path: usize,
    pub matched_by_name_size: usize,
    pub unmatched: usize,
    pub ambiguous: usize,
    pub items_updated: usize,
    pub tags_added: usize,
    pub favorites_added: usize,
    pub dates_updated: usize,
    pub ratings_updated: usize,
    pub stars_updated: usize,
    pub source_urls_updated: usize,
    pub characters_imported: usize,
    pub profile_links_imported: usize,
    pub warnings: Vec<String>,
    pub sample_matches: Vec<ImportMatchPreview>,
}

impl MetadataImportReport {
    fn new(source: &str, dry_run: bool, total_records: usize, warnings: Vec<String>) -> Self {
        Self {
            ok: true,
            dry_run,
            source: source.into(),
            total_records,
            warnings,
            ..Default::default()
        }
    }
    fn push_warning(&mut self, msg: impl Into<String>) {
        push_capped(&mut self.warnings, MAX_REPORT_WARNINGS, msg.into());
    }
    fn push_sample(&mut self, s: ImportMatchPreview) {
        push_capped(&mut self.sample_matches, MAX_SAMPLE_MATCHES, s);
    }
}

struct ArtistLookup {
    by_exact: HashMap<String, (i64, String)>,
    by_lower: HashMap<String, Vec<(i64, String)>>,
    by_id: HashMap<i64, (String, String)>,
}

impl ArtistLookup {
    fn load(conn: &Connection) -> Result<Self> {
        let (mut by_exact, mut by_lower, mut by_id) = (
            HashMap::new(),
            HashMap::<String, Vec<(i64, String)>>::new(),
            HashMap::new(),
        );
        let rows: Vec<(i64, String, String)> = query_vec(
            conn,
            "SELECT id, name, path FROM artists WHERE missing = 0",
            &[],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        for (id, name, path) in rows {
            by_exact.insert(name.clone(), (id, path.clone()));
            by_lower
                .entry(name.to_ascii_lowercase())
                .or_default()
                .push((id, path.clone()));
            by_id.insert(id, (name, path));
        }
        Ok(Self {
            by_exact,
            by_lower,
            by_id,
        })
    }

    fn resolve(&self, name: &str) -> Option<(i64, &str)> {
        let t = trimmed_non_empty(name)?;
        self.by_exact
            .get(t)
            .map(|(id, p)| (*id, p.as_str()))
            .or_else(|| {
                self.by_lower
                    .get(&t.to_ascii_lowercase())
                    .filter(|l| l.len() == 1)
                    .map(|l| (l[0].0, l[0].1.as_str()))
            })
    }
}

fn find_item_by_artist_rel_path(
    conn: &Connection,
    artist_id: i64,
    artist_path: &str,
    rel_path: &str,
) -> Result<Option<i64>> {
    let rel_buf = rel_path.trim().replace('\\', "/");
    let rel = rel_buf.trim_start_matches('/');
    if rel.is_empty() {
        return Ok(None);
    }
    let mut cands = vec![format!(
        "{}/{rel}",
        artist_path.replace('\\', "/").trim_end_matches('/')
    )];
    if artist_path.contains('\\') {
        cands.push(format!(
            "{}\\{}",
            artist_path.trim_end_matches('\\'),
            rel.replace('/', "\\")
        ));
    }
    let q_path =
        "SELECT id FROM items WHERE artist_id = ?1 AND missing = 0 AND file_path = ?2 LIMIT 1";
    for cand in &cands {
        if let Some(id) = query_opt_val::<i64, _>(conn, q_path, params![artist_id, cand])? {
            return Ok(Some(id));
        }
    }
    let (folder_part, file_part) = rel.rsplit_once('/').unwrap_or(("", rel));
    if !file_part.is_empty() {
        let q = "SELECT id, file_path, folder_name, file_name FROM items WHERE artist_id = ?1 AND missing = 0 AND file_name = ?2";
        let args = [
            SqlValue::Integer(artist_id),
            SqlValue::Text(file_part.into()),
        ];
        let rows: Vec<(i64, String, String, String)> = query_vec(conn, q, &args, |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        for (id, fp, dir, fname) in rows {
            if compute_item_rel_path(artist_path, &fp, &dir, &fname) == rel
                || (folder_part.is_empty() && dir.is_empty() && fname == file_part)
            {
                return Ok(Some(id));
            }
        }
    }
    Ok(None)
}

#[derive(Default)]
struct ItemMergePatch<'a> {
    tags: &'a [String],
    favorite: bool,
    manual_date: Option<&'a str>,
    rating: Option<&'a str>,
    stars: Option<i64>,
    source_url: Option<&'a str>,
}

#[derive(Clone, Copy)]
struct TableCaps {
    has_favorites: bool,
    has_content_ratings: bool,
    has_item_ratings: bool,
    has_item_metadata: bool,
}

impl TableCaps {
    fn detect(conn: &Connection) -> Self {
        Self {
            has_favorites: table_exists(conn, "item_favorites"),
            has_content_ratings: table_exists(conn, "item_content_ratings"),
            has_item_ratings: table_exists(conn, "item_ratings"),
            has_item_metadata: table_exists(conn, "item_metadata"),
        }
    }
}

struct ImportCtx<'a> {
    conn: &'a Connection,
    caps: TableCaps,
    artists: &'a ArtistLookup,
    dry_run: bool,
    report: &'a mut MetadataImportReport,
}

impl ImportCtx<'_> {
    fn query_opt<T: FromSql>(&self, sql: &str, p: impl Params) -> Result<Option<T>> {
        Ok(query_opt_val(self.conn, sql, p)?)
    }
    fn item_val<T: FromSql>(&self, sql: &str, id: i64) -> Result<Option<T>> {
        self.query_opt(sql, [id])
    }
    fn exists(&self, sql: &str, p: impl Params) -> Result<bool> {
        Ok(self.conn.query_row(sql, p, |r| r.get(0))?)
    }
    fn exec_live(&self, sql: &str, p: impl Params) -> Result<()> {
        if !self.dry_run {
            self.conn.execute(sql, p)?;
        }
        Ok(())
    }

    fn apply_item_merge(
        &mut self,
        item_id: i64,
        artist_id: i64,
        patch: &ItemMergePatch<'_>,
        source_ref: &str,
        match_kind: &str,
    ) -> Result<()> {
        let (mut changed, mut tags_to_add, mut fav_add) = (false, Vec::new(), false);
        let (mut date_out, mut stars_out) = (None, None);
        let now = Utc::now().to_rfc3339();

        // 1. Tags (preserving per-artist BINARY case sensitivity).
        let norm_tags: BTreeSet<String> = patch.tags.iter().filter_map(|t| trim_owned(t)).collect();
        if !norm_tags.is_empty() {
            let existing: HashSet<String> = query_vec(
                self.conn,
                SQL_ITEM_TAGS,
                &[SqlValue::Integer(item_id)],
                |r| r.get(0),
            )?
            .into_iter()
            .collect();
            tags_to_add.extend(norm_tags.into_iter().filter(|t| !existing.contains(t)));
            if !tags_to_add.is_empty() {
                changed = true;
                self.report.tags_added += tags_to_add.len();
                if !self.dry_run {
                    let mut order: i64 =
                        self.conn
                            .query_row(SQL_TAG_MAX_ORDER, [artist_id], |r| r.get(0))?;
                    for tag in &tags_to_add {
                        let tag_id = match self
                            .query_opt::<i64>(SQL_TAG_FIND, params![artist_id, tag])?
                        {
                            Some(id) => id,
                            None => {
                                order += 1;
                                self.conn
                                    .execute(SQL_TAG_INS, params![artist_id, tag, order])?;
                                self.conn
                                    .query_row(SQL_TAG_FIND, params![artist_id, tag], |r| {
                                        r.get(0)
                                    })?
                            }
                        };
                        self.conn
                            .execute(SQL_ITEM_TAG_INS, params![item_id, tag_id])?;
                    }
                }
            }
        }
        // 2. Favorite.
        if patch.favorite && self.caps.has_favorites && !self.exists(SQL_FAV_EXISTS, [item_id])? {
            fav_add = true;
            changed = true;
            self.report.favorites_added += 1;
            self.exec_live(SQL_FAV_INS, [item_id])?;
        }
        // 3. Manual date.
        if let Some(t) = patch.manual_date.and_then(trimmed_non_empty) {
            match parse_manual_date_input(t) {
                Some(parsed) => {
                    let cur = self
                        .item_val::<Option<String>>(SQL_ITEM_MANUAL_DATE, item_id)?
                        .flatten();
                    if cur.as_deref().unwrap_or("") != parsed {
                        date_out = Some(parsed.clone());
                        changed = true;
                        self.report.dates_updated += 1;
                        self.exec_live(
                            SQL_SET_MANUAL_DATE,
                            params![parsed, canonical_of_raw(&parsed), item_id],
                        )?;
                    }
                }
                None => self.report.push_warning(format!(
                    "skipped invalid manual_date '{t}' for {source_ref}"
                )),
            }
        }
        // 4. Content rating.
        if let Some(norm) = self
            .caps
            .has_content_ratings
            .then_some(patch.rating)
            .flatten()
            .and_then(normalize_rating)
        {
            if self
                .item_val::<String>(SQL_ITEM_RATING, item_id)?
                .as_deref()
                != Some(norm)
            {
                changed = true;
                self.report.ratings_updated += 1;
                self.exec_live(SQL_UPSERT_RATING, params![item_id, norm, &now])?;
            }
        }
        // 5. Star rating.
        if let Some(stars) = patch
            .stars
            .filter(|s| (1..=5).contains(s) && self.caps.has_item_ratings)
        {
            if self.item_val::<i64>(SQL_ITEM_STARS, item_id)? != Some(stars) {
                stars_out = Some(stars);
                changed = true;
                self.report.stars_updated += 1;
                self.exec_live(SQL_UPSERT_STARS, params![item_id, stars, &now])?;
            }
        }
        // 6. Source URL (fill only when empty).
        if let Some(url) = self
            .caps
            .has_item_metadata
            .then_some(patch.source_url)
            .flatten()
            .and_then(trimmed_non_empty)
            .filter(|u| is_http_url(u))
        {
            let existing: Option<String> = self.item_val(SQL_ITEM_META_URL, item_id)?;
            if existing.as_deref().is_none_or(|c| c.trim().is_empty()) {
                changed = true;
                self.report.source_urls_updated += 1;
                self.exec_live(SQL_UPSERT_META_URL, params![item_id, url, &now])?;
            }
        }

        if changed {
            self.report.items_updated += 1;
        }
        self.report.push_sample(ImportMatchPreview {
            source_ref: source_ref.to_string(),
            matched_item_id: item_id,
            match_kind: match_kind.to_string(),
            tags_to_add,
            favorite: fav_add,
            manual_date: date_out,
            stars: stars_out,
        });
        Ok(())
    }

    fn import_header_entities(
        &mut self,
        header: &JsonlHeaderRecord,
        options: &JsonlImportOptions,
    ) -> Result<()> {
        if options.import_characters && table_exists(self.conn, "characters") {
            for ch in &header.characters {
                let Some(name) = trimmed_non_empty(&ch.name) else {
                    continue;
                };
                let series = ch.series.as_deref().and_then(trimmed_non_empty);
                let existing: Option<(i64, Option<String>)> = self
                    .conn
                    .query_row(SQL_CHAR_FIND, [name], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()?;
                match existing {
                    None => {
                        self.report.characters_imported += 1;
                        self.exec_live(SQL_CHAR_INS, params![name, series])?;
                    }
                    Some((id, cur))
                        if cur.as_deref().unwrap_or("").trim().is_empty() && series.is_some() =>
                    {
                        self.report.characters_imported += 1;
                        self.exec_live(SQL_CHAR_SET_SERIES, params![series, id])?;
                    }
                    _ => {}
                }
            }
        }
        if options.import_profile_links && table_exists(self.conn, "artist_profile_links") {
            for link in &header.profile_links {
                let Some((aid, _)) = self.artists.resolve(&link.artist) else {
                    continue;
                };
                let (kind, url_str) = (link.kind.trim(), link.url.trim());
                let Ok(parsed) = url::Url::parse(url_str) else {
                    continue;
                };
                let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
                if !matches!(kind, "social" | "subscription")
                    || !matches!(parsed.scheme(), "http" | "https")
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                    || host.is_empty()
                {
                    continue;
                }
                if !self.exists(SQL_PROFILE_LINK_EXISTS, params![aid, kind, url_str])? {
                    let platform = trimmed_non_empty(&link.platform).unwrap_or(&host);
                    self.report.profile_links_imported += 1;
                    self.exec_live(
                        SQL_INS_PROFILE_LINK,
                        params![aid, kind, platform, url_str, host],
                    )?;
                }
            }
        }
        Ok(())
    }
}

fn run_import_session(
    conn: &Connection,
    data_dir: &Path,
    backup_tag: &str,
    mut report: MetadataImportReport,
    apply: impl FnOnce(&mut ImportCtx<'_>) -> Result<()>,
) -> Result<MetadataImportReport> {
    if !report.dry_run {
        let backup = create_online_backup_in_dir(conn, data_dir, Some(backup_tag))
            .context("create pre-import online backup")?;
        report.backup_path = Some(backup.display().to_string());
    }
    let (caps, artists) = (TableCaps::detect(conn), ArtistLookup::load(conn)?);
    let tx = (!report.dry_run)
        .then(|| Transaction::new_unchecked(conn, TransactionBehavior::Immediate))
        .transpose()
        .with_context(|| format!("begin {} metadata import transaction", report.source))?;
    let mut ctx = ImportCtx {
        conn: tx.as_deref().unwrap_or(conn),
        caps,
        artists: &artists,
        dry_run: report.dry_run,
        report: &mut report,
    };
    apply(&mut ctx)?;
    if let Some(tx) = tx {
        tx.commit()
            .with_context(|| format!("commit {} metadata import transaction", report.source))?;
    }
    Ok(report)
}

fn parse_jsonl_obj<T: DeserializeOwned>(val: Value, kind: &str, line_no: usize) -> Result<T> {
    serde_json::from_value(val)
        .map_err(|e| bad_request(format!("invalid JSONL {kind} on line {line_no}: {e}")))
}

pub fn import_metadata_jsonl<R: BufRead>(
    conn: &Connection,
    data_dir: &Path,
    mut reader: R,
    options: &JsonlImportOptions,
) -> Result<MetadataImportReport> {
    let mut headers: Vec<JsonlHeaderRecord> = Vec::new();
    let mut items: Vec<JsonlItemRecord> = Vec::new();
    let (mut warnings, mut line_buf, mut line_no) = (Vec::new(), String::new(), 0usize);

    loop {
        line_buf.clear();
        if reader.read_line(&mut line_buf)? == 0 {
            break;
        }
        line_no += 1;
        if line_buf.len() > MAX_JSONL_LINE_BYTES {
            return Err(bad_request(format!(
                "JSONL line {line_no} exceeds maximum size of {MAX_JSONL_LINE_BYTES} bytes"
            )));
        }
        let Some(trimmed) = trimmed_non_empty(&line_buf) else {
            continue;
        };
        let val: Value = serde_json::from_str(trimmed)
            .map_err(|e| bad_request(format!("invalid JSON on line {line_no}: {e}")))?;
        let ver = val
            .get("schema_version")
            .and_then(Value::as_u64)
            .unwrap_or(u64::from(JSONL_SCHEMA_VERSION)) as u32;
        if ver != JSONL_SCHEMA_VERSION {
            return Err(bad_request(format!("unsupported JSONL schema_version {ver} on line {line_no} (expected {JSONL_SCHEMA_VERSION})")));
        }
        match val.get("type").and_then(Value::as_str).unwrap_or("item") {
            "header" => headers.push(parse_jsonl_obj(val, "header", line_no)?),
            "item" => items.push(parse_jsonl_obj(val, "item", line_no)?),
            other => push_capped(
                &mut warnings,
                MAX_REPORT_WARNINGS,
                format!("ignored unknown record type '{other}' on line {line_no}"),
            ),
        }
    }

    let report = MetadataImportReport::new("jsonl", options.dry_run, items.len(), warnings);
    run_import_session(conn, data_dir, "pre-import", report, |ctx| {
        for hdr in &headers {
            ctx.import_header_entities(hdr, options)?;
        }
        let mut hash_stmt = ctx.conn.prepare(
            "SELECT i.id, i.artist_id, a.name, a.path, i.file_path, i.folder_name, i.file_name \
             FROM items i JOIN artists a ON a.id = i.artist_id \
             WHERE i.content_hash = ?1 AND i.missing = 0 AND i.hash_status = 'done'",
        )?;
        for rec in &items {
            let source_ref = format!("{}/{}", rec.artist, rec.rel_path);
            let patch = ItemMergePatch {
                tags: &rec.tags,
                favorite: rec.favorite,
                manual_date: rec.manual_date.as_deref(),
                rating: rec.rating.as_deref(),
                stars: rec.stars,
                source_url: rec.source_url.as_deref(),
            };
            let mut targets: Vec<(i64, i64, &'static str)> = Vec::new();
            if let Some(hash) = trimmed_non_empty(&rec.blake3) {
                let rows: Vec<ItemPathRow> = hash_stmt
                    .query_map([hash], ItemPathRow::from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let wanted = rec.rel_path.trim().replace('\\', "/");
                if let Some(h) = (rows.len() > 1)
                    .then(|| {
                        rows.iter()
                            .find(|r| r.artist == rec.artist && r.rel_path() == wanted)
                    })
                    .flatten()
                {
                    targets.push((h.id, h.artist_id, "blake3"));
                } else {
                    targets.extend(rows.into_iter().map(|h| (h.id, h.artist_id, "blake3")));
                }
            }
            if targets.is_empty() {
                if let Some((aid, apath)) = ctx.artists.resolve(&rec.artist) {
                    if let Some(id) =
                        find_item_by_artist_rel_path(ctx.conn, aid, apath, &rec.rel_path)?
                    {
                        targets.push((id, aid, "artist_rel_path"));
                    }
                }
            }
            if targets.is_empty() {
                ctx.report.unmatched += 1;
                continue;
            }
            if targets[0].2 == "blake3" {
                ctx.report.matched_by_hash += 1;
            } else {
                ctx.report.matched_by_path += 1;
            }
            for (item_id, artist_id, kind) in targets {
                ctx.apply_item_merge(item_id, artist_id, &patch, &source_ref, kind)?;
            }
        }
        Ok(())
    })
}

// 3. Strictly Read-Only External Library Parsers (Eagle / Billfish / Hydrus).

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExternalImportFormat {
    Eagle,
    Billfish,
    Hydrus,
}

impl ExternalImportFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Eagle => "eagle",
            Self::Billfish => "billfish",
            Self::Hydrus => "hydrus",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "eagle" => Ok(Self::Eagle),
            "billfish" => Ok(Self::Billfish),
            "hydrus" => Ok(Self::Hydrus),
            other => Err(bad_request(format!("unsupported external import format '{other}'; expected 'eagle', 'billfish', or 'hydrus'"))),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExternalImportOptions {
    pub format: ExternalImportFormat,
    pub source_path: PathBuf,
    pub dry_run: bool,
    pub artist_id: Option<i64>,
    pub allowed_namespaces: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default)]
pub struct ExternalItemRecord {
    pub source_ref: String,
    pub file_name: Option<String>,
    pub file_stem: Option<String>,
    pub rel_path: Option<String>,
    pub artist_hint: Option<String>,
    pub file_size: Option<i64>,
    pub blake3: Option<String>,
    pub tags: Vec<String>,
    pub stars: Option<i64>,
    pub favorite: bool,
    pub source_url: Option<String>,
    pub note: Option<String>,
    pub character_names: Vec<String>,
}

fn require_dir(path: &Path, msg: &str) -> Result<PathBuf> {
    if !path.is_dir() {
        return Err(bad_request(msg));
    }
    safe_canonicalize(path).map_err(Into::into)
}

fn read_bounded_utf8_file(path: &Path) -> Result<String> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("stat external file {}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(anyhow!("skipped non-regular file {}", path.display()));
    }
    let bytes =
        read_open_file_bounded(File::open(path)?, MAX_EXTERNAL_FILE_BYTES).map_err(|_| {
            anyhow!(
                "external metadata file exceeds {MAX_EXTERNAL_FILE_BYTES} bytes: {}",
                path.display()
            )
        })?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn read_utf8_with_warning(path: &Path, label: &str, warnings: &mut Vec<String>) -> Option<String> {
    read_bounded_utf8_file(path)
        .map_err(|e| push_capped(warnings, MAX_REPORT_WARNINGS, format!("{label}: {e}")))
        .ok()
}

fn read_json_with_warning(path: &Path, label: &str, warnings: &mut Vec<String>) -> Option<Value> {
    let raw = read_utf8_with_warning(path, label, warnings)?;
    serde_json::from_str(&raw)
        .map_err(|e| {
            push_capped(
                warnings,
                MAX_REPORT_WARNINGS,
                format!("{label}: invalid JSON ({e})"),
            )
        })
        .ok()
}

fn walk_safe_files(
    root: &Path,
    limit_msg: Option<&str>,
    warnings: &mut Vec<String>,
    pred: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    let (mut out, mut visited) = (Vec::new(), 0usize);
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        visited += 1;
        if visited > MAX_EXTERNAL_WALK_ENTRIES {
            if let Some(msg) = limit_msg {
                warnings.push(msg.to_string());
            }
            break;
        }
        let Ok(e) = entry else { continue };
        if !e.file_type().is_file() || !pred(e.path()) {
            continue;
        }
        if let Some(canon) = safe_canonicalize(e.path())
            .ok()
            .filter(|c| c.starts_with(root))
        {
            out.push(canon);
        }
    }
    out.sort();
    out
}

fn combine_name_ext(name: &str, ext: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let ext = ext.trim().trim_start_matches('.');
    if ext.is_empty()
        || name
            .to_ascii_lowercase()
            .ends_with(&format!(".{}", ext.to_ascii_lowercase()))
    {
        Some(name.to_string())
    } else {
        Some(format!("{name}.{ext}"))
    }
}

fn rel_source_label(path: &Path, root: &Path, fallback: &str) -> String {
    path.strip_prefix(root)
        .ok()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|| {
            path.file_name()
                .map_or_else(|| fallback.into(), |n| n.to_string_lossy().into_owned())
        })
}

fn collect_eagle_folders(val: &Value, map: &mut HashMap<String, String>) {
    if let Some(arr) = val.as_array() {
        arr.iter().for_each(|i| collect_eagle_folders(i, map));
    } else if let Some(obj) = val.as_object() {
        if let (Some(id), Some(name)) = (map_str(obj, "id"), map_str(obj, "name")) {
            map.insert(id.to_string(), name.to_string());
        }
        if let Some(children) = obj.get("children") {
            collect_eagle_folders(children, map);
        }
    }
}

fn parse_eagle_info_dir(
    entry: &fs::DirEntry,
    root: &Path,
    folders: &HashMap<String, String>,
    warnings: &mut Vec<String>,
) -> Option<ExternalItemRecord> {
    if !entry
        .file_type()
        .is_ok_and(|ft| !ft.is_symlink() && ft.is_dir())
    {
        return None;
    }
    let path = entry.path();
    let dir_name = path_file_name(&path).filter(|n| n.to_ascii_lowercase().ends_with(".info"))?;
    let meta_path = path.join("metadata.json");
    if !meta_path.is_file() {
        return None;
    }
    let canon = safe_canonicalize(&meta_path)
        .ok()
        .filter(|c| c.starts_with(root))?;
    let source_ref = format!("{dir_name}/metadata.json");
    let Value::Object(obj) = read_json_with_warning(&canon, &source_ref, warnings)? else {
        return None;
    };

    let name = map_str(&obj, "name").unwrap_or("");
    let ext = obj.get("ext").and_then(Value::as_str).unwrap_or("");
    let tags = map_arr(&obj, "tags")
        .map(|a| a.iter().filter_map(json_str).map(str::to_string).collect())
        .unwrap_or_default();
    let artist_hint = map_arr(&obj, "folders").and_then(|a| {
        a.iter()
            .filter_map(Value::as_str)
            .find_map(|id| folders.get(id).cloned())
    });
    Some(ExternalItemRecord {
        source_ref,
        file_name: combine_name_ext(name, ext),
        file_stem: (!name.is_empty()).then(|| name.to_string()),
        artist_hint,
        file_size: map_first_i64(&obj, "size").filter(|&s| s > 0),
        tags,
        stars: map_first_i64(&obj, "star").filter(|s| (1..=5).contains(s)),
        source_url: map_str_owned(&obj, "url"),
        note: map_str_owned(&obj, "annotation"),
        ..Default::default()
    })
}

pub fn parse_eagle_library(source_path: &Path) -> Result<(Vec<ExternalItemRecord>, Vec<String>)> {
    let root = require_dir(
        source_path,
        "Eagle source_path must be an existing directory (.library or images folder)",
    )?;
    let mut folders = HashMap::new();
    let lib_meta = root.join("metadata.json");
    if lib_meta.is_file() {
        if let Some(f) = read_bounded_utf8_file(&lib_meta)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.get("folders").cloned())
        {
            collect_eagle_folders(&f, &mut folders);
        }
    }
    let images_dir = if root.join("images").is_dir() {
        root.join("images")
    } else {
        root.clone()
    };
    let (mut records, mut warnings, mut visited) = (Vec::new(), Vec::new(), 0usize);
    for entry in fs::read_dir(&images_dir)
        .with_context(|| format!("read Eagle images directory {}", images_dir.display()))?
        .flatten()
    {
        visited += 1;
        if visited > MAX_EXTERNAL_WALK_ENTRIES {
            warnings.push("Eagle scan truncated at entry safety limit".into());
            break;
        }
        records.extend(parse_eagle_info_dir(&entry, &root, &folders, &mut warnings));
    }
    Ok((records, warnings))
}

fn parse_billfish_entry(
    obj: &Map<String, Value>,
    source_ref: String,
) -> Option<ExternalItemRecord> {
    let raw_name = map_first_str(obj, "filename file_name name").unwrap_or("");
    let file_name = combine_name_ext(
        raw_name,
        obj.get("ext").and_then(Value::as_str).unwrap_or(""),
    );
    let rel_path = map_first_str(obj, "rel_path path").map(|s| s.replace('\\', "/"));
    let blake3 = map_str_owned(obj, "blake3");
    if file_name.is_none() && rel_path.is_none() && blake3.is_none() {
        return None;
    }
    let tags = map_arr(obj, "tags")
        .map(|a| {
            a.iter()
                .filter_map(|e| json_str(e).or_else(|| e.get("name").and_then(json_str)))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Some(ExternalItemRecord {
        source_ref,
        file_name,
        rel_path,
        blake3,
        tags,
        artist_hint: map_str_owned(obj, "artist folder"),
        file_size: map_first_i64(obj, "file_size size").filter(|&s| s > 0),
        stars: map_first_i64(obj, "score star rating").filter(|s| (1..=5).contains(s)),
        favorite: obj
            .get("favorite")
            .or_else(|| obj.get("is_favorite"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        source_url: map_str_owned(obj, "source_url url"),
        note: map_str_owned(obj, "note memo comment"),
        ..Default::default()
    })
}

pub fn parse_billfish_export(source_path: &Path) -> Result<(Vec<ExternalItemRecord>, Vec<String>)> {
    if !source_path.exists() {
        return Err(bad_request("Billfish source_path does not exist"));
    }
    let root = safe_canonicalize(source_path)?;
    let (mut records, mut warnings) = (Vec::new(), Vec::new());
    let files = if root.is_file() {
        vec![root.clone()]
    } else if root.is_dir() {
        walk_safe_files(&root, None, &mut warnings, |p| has_ext_ci(p, &["json"]))
    } else {
        return Err(bad_request(
            "Billfish source_path must be a JSON file or directory",
        ));
    };
    for path in files {
        let label = rel_source_label(&path, &root, "billfish.json");
        let Some(val) = read_json_with_warning(&path, &label, &mut warnings) else {
            continue;
        };
        let items_slice = val.as_array().or_else(|| {
            "items files materials data"
                .split(' ')
                .find_map(|k| val.get(k).and_then(Value::as_array))
        });
        if let Some(arr) = items_slice {
            for (i, obj) in arr
                .iter()
                .enumerate()
                .filter_map(|(i, v)| Some((i, v.as_object()?)))
            {
                records.extend(parse_billfish_entry(obj, format!("{label}#{i}")));
            }
        } else if let Some(obj) = val.as_object() {
            records.extend(parse_billfish_entry(obj, label));
        }
    }
    Ok((records, warnings))
}

fn split_hydrus_ns(line: &str) -> (Option<&str>, &str) {
    let t = line.trim();
    if is_http_url(t) {
        return (Some("url"), t);
    }
    if let Some((ns, val)) = t.split_once(':') {
        let (nt, vt) = (ns.trim(), val.trim());
        if !nt.is_empty()
            && !vt.is_empty()
            && nt.len() <= 32
            && nt
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-'))
        {
            return (Some(nt), vt);
        }
    }
    (None, t)
}

fn parse_hydrus_file(
    canon: &Path,
    root: &Path,
    allow: Option<&HashSet<String>>,
    warnings: &mut Vec<String>,
) -> Option<ExternalItemRecord> {
    let fname = path_file_name(canon)?;
    let source_ref = rel_source_label(canon, root, fname);
    let content = read_utf8_with_warning(canon, &source_ref, warnings)?;
    let inner = &fname[..fname.len() - 4];
    if inner.is_empty() {
        return None;
    }
    let is_media = inner
        .rsplit_once('.')
        .is_some_and(|(_, ext)| MEDIA_EXTS.split(' ').any(|e| e.eq_ignore_ascii_case(ext)));
    let (file_name, file_stem, blake3) =
        if inner.len() == 64 && inner.bytes().all(|b| b.is_ascii_hexdigit()) {
            (
                None,
                Some(inner.to_string()),
                Some(inner.to_ascii_lowercase()),
            )
        } else if is_media {
            (Some(inner.to_string()), None, None)
        } else {
            (None, Some(inner.to_string()), None)
        };

    let (mut tags, mut character_names, mut artist_hint, mut source_url) =
        (Vec::new(), Vec::new(), None, None);
    for line in content
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let (ns_opt, val) = split_hydrus_ns(line);
        if val.is_empty() {
            continue;
        }
        let ns = ns_opt.map(str::to_ascii_lowercase).unwrap_or_default();
        match ns.as_str() {
            "url" if source_url.is_none() && is_http_url(val) => source_url = Some(val.into()),
            "url" => {}
            "creator" | "artist" => {
                artist_hint.get_or_insert_with(|| val.into());
                if allow.is_some_and(|a| a.contains(&ns)) {
                    tags.push(val.into());
                }
            }
            other => {
                let allowed = allow.map_or(
                    !matches!(other, "md5" | "sha256" | "sha1" | "filename" | "page"),
                    |a| a.contains(other),
                );
                if allowed {
                    if other == "character" {
                        character_names.push(val.into());
                    }
                    tags.push(val.into());
                }
            }
        }
    }
    (!tags.is_empty() || source_url.is_some()).then_some(ExternalItemRecord {
        source_ref,
        file_name,
        file_stem,
        artist_hint,
        blake3,
        tags,
        source_url,
        character_names,
        ..Default::default()
    })
}

pub fn parse_hydrus_tag_dir(
    source_path: &Path,
    allowed_namespaces: Option<&[String]>,
) -> Result<(Vec<ExternalItemRecord>, Vec<String>)> {
    let root = require_dir(
        source_path,
        "Hydrus source_path must be an existing directory containing .txt sidecar tag files",
    )?;
    let allow: Option<HashSet<String>> =
        allowed_namespaces.map(|l| l.iter().map(|s| s.trim().to_ascii_lowercase()).collect());
    let mut warnings = Vec::new();
    let files = walk_safe_files(
        &root,
        Some("Hydrus scan truncated at entry safety limit"),
        &mut warnings,
        |p| {
            path_file_name(p)
                .is_some_and(|n| !n.starts_with('.') && n.to_ascii_lowercase().ends_with(".txt"))
        },
    );
    let mut records: Vec<_> = files
        .iter()
        .filter_map(|c| parse_hydrus_file(c, &root, allow.as_ref(), &mut warnings))
        .collect();
    records.sort_by(|a, b| a.source_ref.cmp(&b.source_ref));
    Ok((records, warnings))
}

enum MatchOutcome {
    Matched(i64, i64, &'static str),
    Ambiguous,
    Unmatched,
}

fn resolve_scoped_candidates(
    eff_artist: Option<(i64, &str)>,
    scoped_artist_id: Option<i64>,
    file_size: Option<i64>,
    query: impl Fn(Option<i64>) -> Result<Vec<(i64, i64, i64)>>,
) -> Result<Option<MatchOutcome>> {
    let mut cands = match eff_artist {
        Some((aid, _)) => {
            let scoped = query(Some(aid))?;
            if scoped.is_empty() && scoped_artist_id.is_none() {
                query(None)?
            } else {
                scoped
            }
        }
        None => query(None)?,
    };
    if cands.len() > 1 {
        if let Some(sz) = file_size {
            let by_sz: Vec<_> = cands.iter().copied().filter(|c| c.2 == sz).collect();
            if !by_sz.is_empty() {
                cands = by_sz;
            }
        }
    }
    Ok(match cands.len() {
        0 => None,
        1 => Some(MatchOutcome::Matched(cands[0].0, cands[0].1, "name_size")),
        _ => Some(MatchOutcome::Ambiguous),
    })
}

fn match_external_record(
    conn: &Connection,
    artists: &ArtistLookup,
    rec: &ExternalItemRecord,
    scoped_artist_id: Option<i64>,
) -> Result<MatchOutcome> {
    if let Some(ref hash) = rec.blake3 {
        let hits: Vec<(i64, i64)> =
            query_opt_artist(conn, SQL_MATCH_HASH, hash, scoped_artist_id, |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        match hits.as_slice() {
            [(id, aid)] => return Ok(MatchOutcome::Matched(*id, *aid, "blake3")),
            [_, _, ..] => return Ok(MatchOutcome::Ambiguous),
            [] => {}
        }
    }
    let eff_artist = match scoped_artist_id {
        Some(aid) => artists.by_id.get(&aid).map(|(_, p)| (aid, p.as_str())),
        None => rec.artist_hint.as_deref().and_then(|h| artists.resolve(h)),
    };
    if let (Some((aid, apath)), Some(ref rel)) = (eff_artist, &rec.rel_path) {
        if let Some(id) = find_item_by_artist_rel_path(conn, aid, apath, rel)? {
            return Ok(MatchOutcome::Matched(id, aid, "artist_rel_path"));
        }
    }
    if let Some(ref fname) = rec.file_name {
        if let Some(res) =
            resolve_scoped_candidates(eff_artist, scoped_artist_id, rec.file_size, |af| {
                query_opt_artist(conn, SQL_MATCH_NAME, fname, af, |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
            })?
        {
            return Ok(res);
        }
    }
    if let Some(ref stem) = rec.file_stem {
        let pat = format!("{}.%", escape_like_literal(stem));
        if let Some(res) =
            resolve_scoped_candidates(eff_artist, scoped_artist_id, rec.file_size, |af| {
                let rows: Vec<(i64, i64, String, i64)> =
                    query_opt_artist(conn, SQL_MATCH_STEM, &pat, af, |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })?;
                Ok(rows
                    .into_iter()
                    .filter(|(_, _, f, _)| {
                        path_file_stem(Path::new(f)).is_some_and(|s| s.eq_ignore_ascii_case(stem))
                    })
                    .map(|(id, aid, _, sz)| (id, aid, sz))
                    .collect())
            })?
        {
            return Ok(res);
        }
    }
    Ok(MatchOutcome::Unmatched)
}

pub fn import_external_library(
    conn: &Connection,
    data_dir: &Path,
    options: &ExternalImportOptions,
) -> Result<MetadataImportReport> {
    if options.artist_id.is_some_and(|aid| aid <= 0) {
        return Err(bad_request("artist_id must be positive"));
    }
    let (records, warnings) = match options.format {
        ExternalImportFormat::Eagle => parse_eagle_library(&options.source_path)?,
        ExternalImportFormat::Billfish => parse_billfish_export(&options.source_path)?,
        ExternalImportFormat::Hydrus => {
            parse_hydrus_tag_dir(&options.source_path, options.allowed_namespaces.as_deref())?
        }
    };
    let backup_tag = format!("pre-import-{}", options.format.as_str());
    let report = MetadataImportReport::new(
        options.format.as_str(),
        options.dry_run,
        records.len(),
        warnings,
    );
    run_import_session(conn, data_dir, &backup_tag, report, |ctx| {
        for rec in &records {
            match match_external_record(ctx.conn, ctx.artists, rec, options.artist_id)? {
                MatchOutcome::Matched(item_id, artist_id, kind) => {
                    match kind {
                        "blake3" => ctx.report.matched_by_hash += 1,
                        "artist_rel_path" => ctx.report.matched_by_path += 1,
                        _ => ctx.report.matched_by_name_size += 1,
                    }
                    let patch = ItemMergePatch {
                        tags: &rec.tags,
                        favorite: rec.favorite,
                        stars: rec.stars,
                        source_url: rec.source_url.as_deref(),
                        ..Default::default()
                    };
                    ctx.apply_item_merge(item_id, artist_id, &patch, &rec.source_ref, kind)?;
                }
                MatchOutcome::Ambiguous => {
                    ctx.report.ambiguous += 1;
                    ctx.report
                        .push_warning(format!("ambiguous match skipped for {}", rec.source_ref));
                }
                MatchOutcome::Unmatched => ctx.report.unmatched += 1,
            }
        }
        Ok(())
    })
}

pub fn import_report_to_json(report: &MetadataImportReport) -> Result<Value> {
    let mut val = serde_json::to_value(report)?;
    if let Some(obj) = val.as_object_mut() {
        obj.insert("ok".into(), json!(true));
    }
    Ok(val)
}

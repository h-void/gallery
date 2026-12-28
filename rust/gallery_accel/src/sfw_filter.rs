//! Server-side SFW privacy safety filter and shared AI/SFW schema initializer.

use std::collections::HashSet;

use anyhow::{Context, Result};
use rusqlite::{params, types::Value as SqlValue, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::db::{
    escape_like, load_json_setting, query_scalar_opt, query_vec_cached, save_json_setting,
    sql_placeholders, table_exists_bool,
};

pub const KEY_SFW_SETTINGS: &str = "sfw_settings_v1";
pub const VALID_CONTENT_RATINGS: [&str; 4] = ["general", "sensitive", "questionable", "explicit"];
const MAX_BLOCKED_KEYWORDS: usize = 128;
const MAX_BLOCKED_TAGS: usize = 256;

pub fn ensure_ai_sfw_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS app_settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at REAL NOT NULL DEFAULT (strftime('%s','now'))
        );
        CREATE TABLE IF NOT EXISTS character_cluster_cooldowns (
            item_id INTEGER PRIMARY KEY,
            artist_id INTEGER,
            cluster_key TEXT,
            reason TEXT NOT NULL,
            cooled_until TEXT NOT NULL,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_character_cluster_cooldowns_artist_until
            ON character_cluster_cooldowns(artist_id, cooled_until);
        CREATE INDEX IF NOT EXISTS idx_character_cluster_cooldowns_until
            ON character_cluster_cooldowns(cooled_until);
        CREATE TABLE IF NOT EXISTS item_auto_tags (
            item_id INTEGER NOT NULL,
            tag TEXT NOT NULL,
            category TEXT NOT NULL,
            confidence REAL NOT NULL,
            model_id TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            PRIMARY KEY(item_id, tag)
        );
        CREATE INDEX IF NOT EXISTS idx_item_auto_tags_tag
            ON item_auto_tags(tag COLLATE NOCASE, item_id);
        CREATE INDEX IF NOT EXISTS idx_item_auto_tags_category
            ON item_auto_tags(item_id, category, confidence DESC);
        CREATE TABLE IF NOT EXISTS item_content_ratings (
            item_id INTEGER PRIMARY KEY,
            rating TEXT NOT NULL CHECK(rating IN ('general','sensitive','questionable','explicit')),
            source TEXT NOT NULL,
            score REAL NOT NULL DEFAULT 0.0,
            manual_override INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_item_content_ratings_rating
            ON item_content_ratings(rating, item_id);",
    )
    .context("initialize AI/SFW tables")?;
    Ok(())
}

pub(crate) fn table_exists(conn: &Connection, table: &str) -> bool {
    table_exists_bool(conn, table)
}

pub fn normalize_rating(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "general" | "safe" => Some("general"),
        "sensitive" => Some("sensitive"),
        "questionable" => Some("questionable"),
        "explicit" => Some("explicit"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SfwSettings {
    pub enabled: bool,
    pub blocked_ratings: Vec<String>,
    pub blocked_folder_keywords: Vec<String>,
    pub blocked_tags: Vec<String>,
}

impl Default for SfwSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            blocked_ratings: ["questionable", "explicit"]
                .into_iter()
                .map(str::to_string)
                .collect(),
            blocked_folder_keywords: ["涩图", "r18", "r-18", "nsfw", "18+"]
                .into_iter()
                .map(str::to_string)
                .collect(),
            blocked_tags: ["nsfw", "r18", "r-18", "explicit"]
                .into_iter()
                .map(str::to_string)
                .collect(),
        }
    }
}

fn dedup_lower(items: Vec<String>, max: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .take(max)
        .collect()
}

impl SfwSettings {
    pub fn sanitize(mut self) -> Self {
        let mut seen_ratings = HashSet::new();
        self.blocked_ratings = self
            .blocked_ratings
            .into_iter()
            .filter_map(|r| normalize_rating(&r).map(str::to_string))
            .filter(|r| seen_ratings.insert(r.clone()))
            .collect();
        self.blocked_folder_keywords =
            dedup_lower(self.blocked_folder_keywords, MAX_BLOCKED_KEYWORDS);
        self.blocked_tags = dedup_lower(self.blocked_tags, MAX_BLOCKED_TAGS);
        self
    }

    pub fn to_response_json(&self) -> Value {
        json!({
            "ok": true,
            "enabled": self.enabled,
            "blocked_ratings": self.blocked_ratings,
            "blocked_folder_keywords": self.blocked_folder_keywords,
            "blocked_tags": self.blocked_tags,
        })
    }
}

pub fn load_sfw_settings(conn: &Connection) -> Result<SfwSettings> {
    Ok(load_json_setting::<SfwSettings>(conn, KEY_SFW_SETTINGS)?.sanitize())
}

pub fn save_sfw_settings(conn: &Connection, settings: &SfwSettings) -> Result<SfwSettings> {
    ensure_ai_sfw_tables(conn)?;
    let clean = settings.clone().sanitize();
    save_json_setting(conn, KEY_SFW_SETTINGS, &clean)?;
    crate::db::bump_db_write_generation();
    crate::artists::invalidate_artists_cache();
    Ok(clean)
}

fn parse_string_list_field(val: &Value, field: &str) -> std::result::Result<Vec<String>, String> {
    let arr = val
        .as_array()
        .ok_or_else(|| format!("{field} must be an array of strings"))?;
    arr.iter()
        .map(|entry| {
            entry
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("{field} entries must be strings"))
        })
        .collect()
}

pub fn merge_sfw_settings_update(
    existing: &SfwSettings,
    patch: &Value,
) -> std::result::Result<SfwSettings, String> {
    let obj = patch
        .as_object()
        .ok_or_else(|| "SFW settings payload must be a JSON object".to_string())?;
    let mut next = existing.clone();
    if let Some(v) = obj.get("enabled") {
        next.enabled = v.as_bool().ok_or("enabled must be a boolean")?;
    }
    if let Some(ratings_val) = obj.get("blocked_ratings") {
        next.blocked_ratings = parse_string_list_field(ratings_val, "blocked_ratings")?
            .into_iter()
            .map(|raw| {
                normalize_rating(&raw)
                    .map(str::to_string)
                    .ok_or_else(|| {
                        format!(
                            "invalid rating '{raw}'; expected one of general, sensitive, questionable, explicit"
                        )
                    })
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
    }
    if let Some(kw_val) = obj.get("blocked_folder_keywords") {
        next.blocked_folder_keywords = parse_string_list_field(kw_val, "blocked_folder_keywords")?;
    }
    if let Some(tags_val) = obj.get("blocked_tags") {
        next.blocked_tags = parse_string_list_field(tags_val, "blocked_tags")?;
    }
    Ok(next.sanitize())
}

pub fn is_sfw_enabled(conn: &Connection) -> bool {
    load_sfw_settings(conn).map(|s| s.enabled).unwrap_or(false)
}

fn sanitize_sql_alias(alias: &str) -> &str {
    let trimmed = alias.trim();
    if !trimmed.is_empty()
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        trimmed
    } else {
        "i"
    }
}

pub fn sfw_item_allowed_sql(alias: &str, settings: &SfwSettings) -> (String, Vec<SqlValue>) {
    sfw_item_allowed_sql_internal(alias, settings, true, true)
}

pub fn sfw_item_allowed_sql_for_conn(
    conn: &Connection,
    alias: &str,
    settings: &SfwSettings,
) -> (String, Vec<SqlValue>) {
    if !settings.enabled {
        return ("1 = 1".to_string(), Vec::new());
    }
    sfw_item_allowed_sql_internal(
        alias,
        settings,
        table_exists(conn, "item_content_ratings"),
        table_exists(conn, "item_auto_tags"),
    )
}

fn sfw_item_allowed_sql_internal(
    alias: &str,
    settings: &SfwSettings,
    include_ratings_table: bool,
    include_auto_tags_table: bool,
) -> (String, Vec<SqlValue>) {
    if !settings.enabled {
        return ("1 = 1".to_string(), Vec::new());
    }
    let clean = settings.clone().sanitize();
    let tbl = sanitize_sql_alias(alias);
    let mut clauses = Vec::new();
    let mut bind = Vec::new();

    if include_ratings_table && !clean.blocked_ratings.is_empty() {
        let ph = sql_placeholders(clean.blocked_ratings.len());
        clauses.push(format!(
            "NOT EXISTS (SELECT 1 FROM item_content_ratings _sfw_r \
             WHERE _sfw_r.item_id = {tbl}.id AND _sfw_r.rating IN ({ph}))"
        ));
        bind.extend(clean.blocked_ratings.iter().cloned().map(SqlValue::Text));
    }
    if !clean.blocked_tags.is_empty() {
        let ph = sql_placeholders(clean.blocked_tags.len());
        clauses.push(format!(
            "NOT EXISTS (SELECT 1 FROM item_tags _sfw_it \
             JOIN tags _sfw_t ON _sfw_t.id = _sfw_it.tag_id \
             WHERE _sfw_it.item_id = {tbl}.id AND lower(_sfw_t.name) IN ({ph}))"
        ));
        bind.extend(clean.blocked_tags.iter().cloned().map(SqlValue::Text));
        if include_auto_tags_table {
            clauses.push(format!(
                "NOT EXISTS (SELECT 1 FROM item_auto_tags _sfw_at \
                 WHERE _sfw_at.item_id = {tbl}.id AND lower(_sfw_at.tag) IN ({ph}))"
            ));
            bind.extend(clean.blocked_tags.iter().cloned().map(SqlValue::Text));
        }
    }
    for kw in &clean.blocked_folder_keywords {
        clauses.push(format!(
            "(instr(lower(COALESCE({tbl}.folder_name, '')), ?) = 0 \
              AND instr(lower(COALESCE({tbl}.file_path, '')), ?) = 0 \
              AND instr(lower(COALESCE({tbl}.file_name, '')), ?) = 0)"
        ));
        bind.extend(std::iter::repeat_n(SqlValue::Text(kw.clone()), 3));
    }

    if clauses.is_empty() {
        ("1 = 1".to_string(), Vec::new())
    } else {
        (format!("({})", clauses.join(" AND ")), bind)
    }
}

pub fn text_matches_blocked_keywords(text: &str, settings: &SfwSettings) -> bool {
    if text.is_empty() || settings.blocked_folder_keywords.is_empty() {
        return false;
    }
    let lower = text.replace('\\', "/").to_lowercase();
    settings
        .blocked_folder_keywords
        .iter()
        .any(|kw| !kw.is_empty() && lower.contains(kw))
}

pub fn check_item_allowed_in_sfw(conn: &Connection, item_id: i64) -> Result<bool> {
    let settings = load_sfw_settings(conn)?;
    if !settings.enabled {
        return Ok(true);
    }
    check_item_allowed_with_settings(conn, item_id, &settings)
}

pub fn check_item_allowed_with_settings(
    conn: &Connection,
    item_id: i64,
    settings: &SfwSettings,
) -> Result<bool> {
    if !settings.enabled {
        return Ok(true);
    }
    let clean = settings.clone().sanitize();
    let Some((file_path, file_name, folder_name)): Option<(String, String, String)> = conn
        .query_row(
            "SELECT COALESCE(file_path, ''), COALESCE(file_name, ''), COALESCE(folder_name, '')
             FROM items WHERE id = ?1",
            params![item_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
    else {
        return Ok(false);
    };
    if text_matches_blocked_keywords(&folder_name, &clean)
        || text_matches_blocked_keywords(&file_path, &clean)
        || text_matches_blocked_keywords(&file_name, &clean)
    {
        return Ok(false);
    }

    if !clean.blocked_ratings.is_empty() && table_exists(conn, "item_content_ratings") {
        if let Some(r) = query_scalar_opt::<String, _>(
            conn,
            "SELECT rating FROM item_content_ratings WHERE item_id = ?1",
            params![item_id],
        )? {
            let r_lower = r.trim().to_lowercase();
            if clean.blocked_ratings.iter().any(|b| b == &r_lower) {
                return Ok(false);
            }
        }
    }

    if !clean.blocked_tags.is_empty() {
        let blocked: HashSet<&str> = clean.blocked_tags.iter().map(String::as_str).collect();
        let has_blocked_tag = |sql: &str| -> Result<bool> {
            Ok(
                query_vec_cached(conn, sql, params![item_id], |r| r.get::<_, String>(0))?
                    .into_iter()
                    .any(|t| blocked.contains(t.trim().to_lowercase().as_str())),
            )
        };
        if table_exists(conn, "item_tags")
            && table_exists(conn, "tags")
            && has_blocked_tag(
                "SELECT t.name FROM item_tags it JOIN tags t ON t.id = it.tag_id WHERE it.item_id = ?1",
            )?
        {
            return Ok(false);
        }
        if table_exists(conn, "item_auto_tags")
            && has_blocked_tag("SELECT tag FROM item_auto_tags WHERE item_id = ?1")?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn check_path_allowed_in_sfw(conn: &Connection, abs_or_rel_path: &str) -> Result<bool> {
    let settings = load_sfw_settings(conn)?;
    if !settings.enabled {
        return Ok(true);
    }
    let clean = settings.sanitize();
    let trimmed = abs_or_rel_path.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    let stripped = trimmed
        .strip_prefix(r"\\?\")
        .or_else(|| trimmed.strip_prefix("//?/"))
        .unwrap_or(trimmed);
    let forward = stripped.replace('\\', "/");
    if text_matches_blocked_keywords(&forward, &clean) {
        return Ok(false);
    }
    if !table_exists(conn, "items") {
        return Ok(true);
    }
    let backslash = forward.replace('/', "\\");
    let mut matched_ids = query_vec_cached(
        conn,
        "SELECT id FROM items WHERE file_path = ?1 OR file_path = ?2 OR file_path = ?3",
        params![trimmed, forward, backslash],
        |r| r.get::<_, i64>(0),
    )?;
    let is_absolute =
        forward.starts_with('/') || (forward.len() >= 2 && forward.as_bytes()[1] == b':');
    if matched_ids.is_empty() && !is_absolute {
        let rel = forward.trim_start_matches("./").trim_start_matches('/');
        if !rel.is_empty() {
            let pattern = format!("%/{}", escape_like(rel));
            matched_ids = query_vec_cached(
                conn,
                "SELECT id FROM items WHERE replace(file_path, '\\', '/') LIKE ?1 ESCAPE '\\' LIMIT 16",
                params![pattern],
                |r| r.get::<_, i64>(0),
            )?;
        }
    }
    for item_id in matched_ids {
        if !check_item_allowed_with_settings(conn, item_id, &clean)? {
            return Ok(false);
        }
    }
    Ok(true)
}

//! Discover/commit service for the autonomous character organization pipeline
//! (RFC-2026-AUTONOMOUS-ORGANIZE v2, milestone 2).
//!
//! `discover_character_clusters` runs the chapter-2 pipeline over one artist's
//! unorganized items: stage-1 pre-filter against the verified reference
//! library, then stage-2/3 clustering via `character_clusters`, and returns
//! representative samples with filename/txt-derived `text_hints` for the
//! external VLM agent.
//!
//! `commit_cluster_decisions` re-runs the same deterministic discovery
//! (stateless — cluster ids must still resolve), enforces the anti-poisoning
//! gates, tags items through the shared same-hash group propagation, and
//! enrolls medoid/diverse prototypes as `source_type='cluster_verified'`
//! references (idempotent: an already-enrolled item/character pair is never
//! inserted twice; resubmitting a fully applied decision reports
//! `rejected/cluster_not_found` because the tagged items graduated out of the
//! unorganized set, and writes nothing).

use anyhow::{anyhow, bail, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;

use crate::character_ccip::{
    embed_candidate_with_roots, embedding_model_cache_key, load_cached_item_embeddings_batch,
    load_index_vectors, rank_characters_top2, store_cached_item_embeddings_batch,
    CCIP_EMBEDDING_DIM, CCIP_MEDIUM_THRESHOLD,
};
use crate::character_clusters::{cluster_unorganized, prefilter_hit, DEFAULT_MIN_SIMILARITY};
use crate::media_roots::MediaRoots;

/// Longest-edge spec for representative preview images (RFC chapter 5.1).
pub const REPRESENTATIVE_PREVIEW_MAX_EDGE: u32 = 768;

fn env_bool(key: &str) -> bool {
    std::env::var(key)
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// Stage-1 silent tagging switch. Deliberately default-off until the
/// real-library distribution scan (RFC chapter 6.5) validates the 0.7174
/// pre-filter floor against production reference data.
fn silent_prefilter_enabled() -> bool {
    env_bool("CHARACTER_CLUSTER_SILENT_PREFILTER")
}

/// Upper bound on unorganized items embedded per discover run so one bloated
/// artist cannot hold the blocking worker indefinitely.
fn discover_max_items() -> i64 {
    std::env::var("CHARACTER_CLUSTER_MAX_ITEMS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|v| *v > 0)
        .unwrap_or(400)
}

const HINT_STEM_CAP: usize = 12;
const HINT_TOKEN_CAP: usize = 24;
const HINT_TOTAL_CAP: usize = 32;
const HINT_TXT_DIRS_CAP: usize = 3;
const HINT_TXT_PER_DIR_CAP: usize = 5;
const HINT_TXT_CONTENT_CAP_CHARS: usize = 200;
const HINT_TXT_CONTENT_FILES_CAP: usize = 6;
const NOISE_ITEMS_PREVIEW_CAP: usize = 32;
const BACKLOG_DEFAULT_LIMIT: usize = 50;
const BACKLOG_MAX_LIMIT: usize = 500;

/// Built-in non-character attribute/format/costume/platform tags that must NOT
/// cause an item to "graduate" out of cluster discovery (unless an identical
/// name explicitly exists in `characters`). Additional tags may be configured
/// via `CHARACTER_CLUSTER_ATTRIBUTE_TAGS`, `app_settings` key
/// `character_cluster_attribute_tags`, or per-request `ignore_tags`.
const BUILTIN_ATTRIBUTE_TAGS: &[&str] = &[
    "",
    // Ratings / censorship
    "r18",
    "r-18",
    "r18g",
    "r-18g",
    "r15",
    "r-15",
    "nsfw",
    "sfw",
    "uncensored",
    "censored",
    "guro",
    "futa",
    "yuri",
    "bl",
    "无码",
    "有码",
    "去码",
    "圣光",
    "百合",
    // Media / format / resolution
    "psd",
    "psb",
    "clip",
    "gif",
    "png",
    "jpg",
    "jpeg",
    "webp",
    "mp4",
    "4k",
    "8k",
    "hd",
    "uhd",
    "cg",
    "cg集",
    "动图",
    "视频",
    "漫画",
    "comic",
    "manga",
    "doujin",
    "同人",
    "同人志",
    "插画",
    "壁纸",
    "头像",
    "封面",
    "立绘",
    "套图",
    "合集",
    "合购",
    "涩图",
    "色图",
    "ai",
    "ai图",
    // Process / variant / delivery
    "差分",
    "草稿",
    "线稿",
    "厚涂",
    "过程",
    "步骤",
    "摸鱼",
    "涂鸦",
    "练习",
    "无字",
    "去字",
    "无水印",
    "精修",
    "高清",
    "高画质",
    "特写",
    "全景",
    "wip",
    "sketch",
    "draft",
    "variant",
    "diff",
    "lineart",
    "bonus",
    "extra",
    "preview",
    "sample",
    "commission",
    "comm",
    "约稿",
    "特典",
    "正片",
    "预览",
    // Common costume / theme descriptors (not character names)
    "水着",
    "泳装",
    "泳衣",
    "比基尼",
    "兔女郎",
    "女仆",
    "黑丝",
    "白丝",
    "丝袜",
    "jk",
    "制服",
    "旗袍",
    "和服",
    "婚纱",
    "内衣",
    "礼服",
    "睡衣",
    "校服",
    "体操服",
    "死库水",
    "巫女",
    "修女",
    "兽耳",
    "猫耳",
    "狐耳",
    "足控",
    "swimsuit",
    "bikini",
    "bunny",
    "maid",
    "lingerie",
    "cosplay",
    "uniform",
    "kimono",
    "nude",
    // Platform / triage / generic buckets
    "fanbox",
    "patreon",
    "fantia",
    "pixiv",
    "gumroad",
    "skeb",
    "kemono",
    "coomer",
    "未整理",
    "待整理",
    "待分类",
    "未分类",
    "其他",
    "杂图",
    "misc",
    "other",
];

/// Additional generic folder/filename tokens that can never corroborate a
/// character identity in the `matched_text_hint` anti-poisoning gate.
const GENERIC_HINT_STOPWORDS: &[&str] = &[
    "spring",
    "summer",
    "autumn",
    "fall",
    "winter",
    "jan",
    "feb",
    "mar",
    "apr",
    "may",
    "jun",
    "jul",
    "aug",
    "sep",
    "sept",
    "oct",
    "nov",
    "dec",
    "january",
    "february",
    "march",
    "april",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
    "new",
    "update",
    "full",
    "final",
    "untitled",
    "default",
    "image",
    "images",
    "img",
    "pic",
    "pics",
    "photo",
    "photos",
    "art",
    "artwork",
    "work",
    "works",
    "file",
    "files",
    "folder",
    "page",
    "pages",
    "part",
    "set",
    "pack",
    "collection",
    "gallery",
    "archive",
    "twitter",
    "weibo",
    "lofter",
    "bcy",
    "post",
    "posts",
    "未命名",
    "新建文件夹",
    "默认",
    "更新",
    "全集",
    "完整版",
    "原图",
    "大图",
    "高清版",
    "合图",
    "单图",
    "精选",
    "打包",
    "资源",
];

fn is_event_or_resolution_code(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    if bytes.len() < 2 {
        return false;
    }
    // Resolution tags like `4k`, `8k`, `1080p`, `2160p`.
    if (bytes.ends_with(b"k") || bytes.ends_with(b"p"))
        && bytes[..bytes.len() - 1].iter().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    // Event codes like `c103`, `c104`, `c105`, `ff42`, `cp29`.
    for prefix in ["c", "ff", "cp", "pf"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if (2..=3).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_digit()) {
                return true;
            }
        }
    }
    false
}

fn is_counter_or_index_token(lower: &str) -> bool {
    if is_event_or_resolution_code(lower) {
        return true;
    }
    let bytes = lower.as_bytes();
    // Numeric index with a single trailing ASCII variant letter: `01a`, `02b`, `12v`.
    if bytes.len() >= 2
        && bytes.last().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes[..bytes.len() - 1].iter().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    // Common ASCII counter prefix + digits: `p1`, `p02`, `v2`, `ver1`, `img001`, `page2`, `part1`, `no1`.
    for prefix in [
        "p", "v", "ver", "img", "dsc", "pic", "page", "part", "vol", "no", "ep", "ch", "fig",
    ] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let trimmed = rest.trim_start_matches(['_', '-']);
            if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return true;
            }
        }
    }
    false
}

fn is_non_character_attribute_tag(name: &str, extra_ignore_tags: &BTreeSet<String>) -> bool {
    let lower = name.trim().to_lowercase();
    if lower.is_empty()
        || is_numeric_or_date_only(&lower)
        || is_event_or_resolution_code(&lower)
        || BUILTIN_ATTRIBUTE_TAGS.contains(&lower.as_str())
        || extra_ignore_tags.contains(&lower)
    {
        return true;
    }
    false
}

fn is_generic_single_hint_token(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || is_numeric_or_date_only(trimmed) {
        return true;
    }
    if trimmed.len() == 1 && trimmed.is_ascii() {
        return true;
    }
    let lower = trimmed.to_lowercase();
    if is_counter_or_index_token(&lower)
        || BUILTIN_ATTRIBUTE_TAGS.contains(&lower.as_str())
        || GENERIC_HINT_STOPWORDS.contains(&lower.as_str())
    {
        return true;
    }
    // Strip a leading 6/8-digit date prefix (e.g. `20240515水着` -> `水着`).
    let digit_prefix_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if matches!(digit_prefix_len, 6 | 8) && digit_prefix_len < trimmed.len() {
        let rest = trimmed[digit_prefix_len..].trim();
        if is_generic_single_hint_token(rest) {
            return true;
        }
    }
    false
}

fn is_generic_non_character_hint(raw: &str) -> bool {
    let trimmed = raw.trim();
    if is_generic_single_hint_token(trimmed) {
        return true;
    }
    // Composite strings (e.g. `"2024-05-15 水着 差分"`, `"202405_fanbox_summer_p01"`)
    // are generic whenever delimiter-splitting leaves no meaningful non-generic
    // token.
    !trimmed.split(is_hint_delimiter).any(|part| {
        let tok = part.trim();
        !tok.is_empty() && !is_generic_single_hint_token(tok)
    })
}

fn parse_tag_list_into(raw: &str, out: &mut BTreeSet<String>) {
    for part in raw.split([',', '，', ';', '；', '\n', '\r']) {
        let normalized = part.trim().to_lowercase();
        if !normalized.is_empty() {
            out.insert(normalized);
        }
    }
}

fn load_configured_extra_attribute_tags(
    conn: &Connection,
    request_ignore_tags: &[String],
) -> BTreeSet<String> {
    let mut extra = BTreeSet::new();
    if let Ok(env_raw) = std::env::var("CHARACTER_CLUSTER_ATTRIBUTE_TAGS") {
        parse_tag_list_into(&env_raw, &mut extra);
    }
    if let Ok(Some(setting_val)) = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = 'character_cluster_attribute_tags'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()
    {
        parse_tag_list_into(&setting_val, &mut extra);
    }
    for tag in request_ignore_tags {
        let normalized = tag.trim().to_lowercase();
        if !normalized.is_empty() {
            extra.insert(normalized);
        }
    }
    extra
}

fn format_not_in_tag_ids_clause(attr_tag_ids: &[i64]) -> String {
    if attr_tag_ids.is_empty() {
        "NOT EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id = i.id)".to_string()
    } else {
        let list = attr_tag_ids
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "NOT EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id = i.id AND it.tag_id NOT IN ({list}))"
        )
    }
}

fn load_artist_attribute_tag_ids(
    conn: &Connection,
    artist_id: i64,
    extra_ignore_tags: &BTreeSet<String>,
) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare_cached(
        "SELECT t.id, t.name,
                EXISTS (SELECT 1 FROM characters c WHERE c.name = t.name COLLATE NOCASE) AS is_char
         FROM tags t
         WHERE t.artist_id = ?1",
    )?;
    let rows = stmt
        .query_map(params![artist_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)? != 0,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut ids = Vec::new();
    for (id, name, is_char) in rows {
        if !is_char && is_non_character_attribute_tag(&name, extra_ignore_tags) {
            ids.push(id);
        }
    }
    ids.sort_unstable();
    Ok(ids)
}

fn item_already_graduated_in_tx(
    tx: &rusqlite::Transaction<'_>,
    item_id: i64,
    extra_ignore_tags: &BTreeSet<String>,
) -> Result<bool> {
    let mut stmt = tx.prepare_cached(
        "SELECT t.name,
                EXISTS (SELECT 1 FROM characters c WHERE c.name = t.name COLLATE NOCASE) AS is_char
         FROM item_tags it
         JOIN tags t ON t.id = it.tag_id
         WHERE it.item_id = ?1",
    )?;
    let rows = stmt
        .query_map(params![item_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (name, is_char) in rows {
        if is_char || !is_non_character_attribute_tag(&name, extra_ignore_tags) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn first_graduated_item_in_tx(
    tx: &rusqlite::Transaction<'_>,
    item_ids: &[i64],
    extra_ignore_tags: &BTreeSet<String>,
) -> Result<Option<i64>> {
    if item_ids.is_empty() {
        return Ok(None);
    }
    if item_ids.len() == 1 {
        return Ok(
            if item_already_graduated_in_tx(tx, item_ids[0], extra_ignore_tags)? {
                Some(item_ids[0])
            } else {
                None
            },
        );
    }
    let mut graduated = BTreeSet::new();
    for chunk in item_ids.chunks(250) {
        let ph = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT it.item_id, t.name,
                    EXISTS (SELECT 1 FROM characters c WHERE c.name = t.name COLLATE NOCASE) AS is_char
             FROM item_tags it
             JOIN tags t ON t.id = it.tag_id
             WHERE it.item_id IN ({ph})"
        );
        let mut stmt = tx.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)? != 0,
            ))
        })?;
        for row in rows {
            let (item_id, name, is_char) = row?;
            if is_char || !is_non_character_attribute_tag(&name, extra_ignore_tags) {
                graduated.insert(item_id);
            }
        }
    }
    Ok(item_ids.iter().copied().find(|id| graduated.contains(id)))
}

fn item_owned_and_present_in_tx(
    tx: &rusqlite::Transaction<'_>,
    artist_id: i64,
    item_id: i64,
) -> Result<bool> {
    let ok: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM items WHERE id = ?1 AND artist_id = ?2 AND COALESCE(missing, 0) = 0",
            params![item_id, artist_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(ok.is_some())
}

fn first_unavailable_item_in_tx(
    tx: &rusqlite::Transaction<'_>,
    artist_id: i64,
    item_ids: &[i64],
) -> Result<Option<i64>> {
    if item_ids.is_empty() {
        return Ok(None);
    }
    if item_ids.len() == 1 {
        return Ok(
            if item_owned_and_present_in_tx(tx, artist_id, item_ids[0])? {
                None
            } else {
                Some(item_ids[0])
            },
        );
    }
    let mut present = BTreeSet::new();
    for chunk in item_ids.chunks(250) {
        let ph = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT id FROM items
             WHERE artist_id = ?
               AND COALESCE(missing, 0) = 0
               AND id IN ({ph})"
        );
        let mut stmt = tx.prepare(&sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(std::iter::once(artist_id).chain(chunk.iter().copied())),
            |r| r.get::<_, i64>(0),
        )?;
        for row in rows {
            present.insert(row?);
        }
    }
    Ok(item_ids.iter().copied().find(|id| !present.contains(id)))
}

#[derive(Clone)]
struct OrganizeItem {
    id: i64,
    file_path: String,
    file_name: String,
    folder_name: String,
    media_type: String,
    content_hash: String,
}

struct DiscoveredCluster {
    cluster_id: i64,
    /// Item ids (ascending).
    members: Vec<i64>,
    medoid: i64,
    diverse: Option<i64>,
    mean_similarity: f32,
    is_all_duplicates: bool,
    text_hints: Vec<String>,
    ccip_hint: Option<Value>,
}

struct DiscoveredNoiseItem {
    item_id: i64,
    file_name: String,
    folder_name: String,
    text_hints: Vec<String>,
    ccip_hint: Option<Value>,
}

struct Discovery {
    artist_name: String,
    /// Items that were selected, embedded, and not pre-filtered away.
    items: Vec<OrganizeItem>,
    /// 768-dim embeddings aligned by index with `items` (commit reuses them
    /// for prototype enrollment without re-running inference).
    vectors: Vec<Vec<f32>>,
    clusters: Vec<DiscoveredCluster>,
    clusters_omitted: usize,
    noise_count: usize,
    noise_item_ids: Vec<i64>,
    noise_items: Vec<DiscoveredNoiseItem>,
    noise_items_omitted: usize,
    /// (item_id, character_name, score) — stage-1 matches regardless of the
    /// silent-tagging switch.
    prefilter_candidates: Vec<(i64, String, f32)>,
    /// Stage-1 matches actually tagged and excluded (switch on).
    pre_filtered_count: usize,
    embed_failed_count: usize,
    truncated: bool,
    after_item_id: i64,
    next_after_item_id: Option<i64>,
    total_artist_unorganized: usize,
}

fn embed_for_organize(roots: &MediaRoots, item: &OrganizeItem) -> Result<Vec<f32>> {
    embed_candidate_with_roots(roots, item.id, &item.file_path, &item.media_type)
}

/// Items of the artist that carry no character or OC tag. Attribute-only tags
/// (e.g. `R-18`, `差分`, `水着`, `C105`, or configured `ignore_tags`) stay
/// eligible so non-character markers never hide untagged characters, while OC
/// and canon tags applied via `tags-by-name` graduate immediately without
/// requiring a `characters` shell row. Supports keyset pagination via
/// `after_item_id` so large artists or unresolved noise never starve later items.
fn select_unorganized_items(
    conn: &Connection,
    artist_id: i64,
    after_item_id: i64,
    extra_ignore_tags: &BTreeSet<String>,
) -> Result<(Vec<OrganizeItem>, bool, Option<i64>, usize)> {
    let limit = discover_max_items();
    let attr_tag_ids = load_artist_attribute_tag_ids(conn, artist_id, extra_ignore_tags)?;
    let not_graduated_sql = format_not_in_tag_ids_clause(&attr_tag_ids);
    let base_where = format!(
        "WHERE i.artist_id = ?1
           AND i.missing = 0
           AND i.is_archive = 0
           AND (i.media_type IN ('image', 'video') OR i.media_type = '')
           AND {not_graduated_sql}"
    );
    let total_sql = format!("SELECT COUNT(*) FROM items i {base_where}");
    let total_artist_unorganized: usize = conn
        .query_row(&total_sql, params![artist_id], |r| r.get::<_, i64>(0))?
        .max(0) as usize;

    let batch_sql = format!(
        "SELECT i.id, i.file_path, i.file_name, COALESCE(i.folder_name, ''), i.media_type,
                CASE WHEN i.hash_status = 'done' THEN COALESCE(i.content_hash, '') ELSE '' END
         FROM items i
         {base_where}
           AND i.id > ?2
         ORDER BY i.id
         LIMIT ?3 + 1"
    );
    let mut stmt = conn.prepare(&batch_sql)?;
    let rows = stmt
        .query_map(params![artist_id, after_item_id, limit], |r| {
            Ok(OrganizeItem {
                id: r.get(0)?,
                file_path: r.get(1)?,
                file_name: r.get(2)?,
                folder_name: r.get(3)?,
                media_type: r.get(4)?,
                content_hash: r.get(5)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let truncated = rows.len() as i64 > limit;
    let mut rows = rows;
    if truncated {
        rows.truncate(limit as usize);
    }
    let next_after_item_id = if truncated {
        rows.last().map(|r| r.id)
    } else {
        None
    };
    Ok((
        rows,
        truncated,
        next_after_item_id,
        total_artist_unorganized,
    ))
}

fn parent_directory(file_path: &str) -> &str {
    match file_path.rfind(['/', '\\']) {
        Some(pos) => &file_path[..pos],
        None => "",
    }
}

fn normalize_dir_key(dir: &str) -> String {
    if dir.contains('\\') {
        dir.replace('\\', "/")
    } else {
        dir.to_string()
    }
}

fn file_stem(file_name: &str) -> &str {
    match file_name.rfind('.') {
        Some(pos) if pos > 0 => &file_name[..pos],
        _ => file_name,
    }
}

fn is_hint_delimiter(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '_' | '-'
                | '.'
                | '/'
                | '\\'
                | '+'
                | '&'
                | '~'
                | '～'
                | '!'
                | '！'
                | '?'
                | '？'
                | ':'
                | '：'
                | ';'
                | '；'
                | ','
                | '，'
                | '、'
                | '·'
                | '×'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '<'
                | '>'
                | '（'
                | '）'
                | '【'
                | '】'
                | '「'
                | '」'
                | '『'
                | '』'
                | '《'
                | '》'
                | '〈'
                | '〉'
                | '〔'
                | '〕'
                | '〖'
                | '〗'
                | '|'
                | '｜'
                | '@'
        )
}

fn is_numeric_or_date_only(s: &str) -> bool {
    let trimmed = s.trim();
    !trimmed.is_empty()
        && trimmed
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '-' | '_' | '.' | '/' | ' '))
}

/// Split folder names and file stems on ASCII/CJK brackets and punctuation,
/// stripping leading 6/8-digit date prefixes (e.g. `20240515雷电将军` -> `雷电将军`)
/// while dropping pure numbers, counter codes, and generic platform/attribute
/// stopwords so noisy tokens never consume hint slots or weaken the hint gate.
fn extract_hint_tokens(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in source.split(is_hint_delimiter) {
        let tok = raw.trim();
        if tok.is_empty() || is_numeric_or_date_only(tok) {
            continue;
        }
        if tok.chars().count() >= 2 && !is_generic_single_hint_token(tok) {
            out.push(tok.to_string());
        }
        let digit_prefix_len = tok.bytes().take_while(|b| b.is_ascii_digit()).count();
        if matches!(digit_prefix_len, 6 | 8) && digit_prefix_len < tok.len() {
            let rest = tok[digit_prefix_len..].trim();
            if rest.chars().count() >= 2 && !is_generic_single_hint_token(rest) {
                out.push(rest.to_string());
            }
        }
    }
    out
}

/// Filename/txt-derived cross-check material for the VLM (RFC chapter 2,
/// stage 3): folder names, file-name stems and their ASCII/CJK separator tokens,
/// plus same-directory `.txt` item names and (bounded, lossy) contents.
/// Everything is deduplicated and hard-capped; media paths never enter the output.
struct ArtistTextHintCache {
    txt_by_dir: HashMap<String, Vec<(String, String)>>,
    content_by_path: HashMap<String, Option<String>>,
}

impl ArtistTextHintCache {
    fn load(conn: &Connection, artist_id: i64) -> Result<Self> {
        let mut stmt = conn.prepare_cached(
            "SELECT file_name, file_path FROM items
             WHERE artist_id = ?1
               AND missing = 0
               AND lower(file_name) LIKE '%.txt'
             ORDER BY id",
        )?;
        let rows = stmt.query_map(params![artist_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut txt_by_dir: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for row in rows {
            let (file_name, file_path) = row?;
            let dir = parent_directory(&file_path);
            if dir.is_empty() {
                continue;
            }
            let entry = txt_by_dir.entry(normalize_dir_key(dir)).or_default();
            if entry.len() < HINT_TXT_PER_DIR_CAP {
                entry.push((file_name, file_path));
            }
        }
        Ok(Self {
            txt_by_dir,
            content_by_path: HashMap::new(),
        })
    }

    fn read_head(&mut self, roots: &MediaRoots, txt_path: &str) -> Option<String> {
        if let Some(cached) = self.content_by_path.get(txt_path) {
            return cached.clone();
        }
        let content = crate::media_roots::authorized_media_path(roots, txt_path)
            .ok()
            .and_then(|path| read_text_head(&path, 1024));
        self.content_by_path
            .insert(txt_path.to_string(), content.clone());
        content
    }
}

fn text_hints_for_members(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    members: &[&OrganizeItem],
) -> Result<Vec<String>> {
    let mut cache = ArtistTextHintCache::load(conn, artist_id)?;
    Ok(text_hints_for_members_cached(roots, members, &mut cache))
}

fn text_hints_for_members_cached(
    roots: &MediaRoots,
    members: &[&OrganizeItem],
    txt_cache: &mut ArtistTextHintCache,
) -> Vec<String> {
    let mut hints: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    fn push(hints: &mut Vec<String>, seen: &mut BTreeSet<String>, value: String) {
        let value = value.trim().to_string();
        if value.is_empty() || seen.contains(&value) || hints.len() >= HINT_TOTAL_CAP {
            return;
        }
        seen.insert(value.clone());
        hints.push(value);
    }

    let mut dirs: Vec<String> = members
        .iter()
        .map(|item| parent_directory(&item.file_path))
        .filter(|d| !d.is_empty())
        .map(normalize_dir_key)
        .collect();
    dirs.sort();
    dirs.dedup();

    for item in members {
        if !is_generic_non_character_hint(&item.folder_name) {
            push(&mut hints, &mut seen, item.folder_name.clone());
        }
    }
    for item in members.iter().take(HINT_STEM_CAP) {
        let stem = file_stem(&item.file_name);
        if !is_generic_non_character_hint(stem) {
            push(&mut hints, &mut seen, stem.to_string());
        }
    }
    // Separator tokens from folder names and file stems: "【原神】雷电将军(差分)"
    // and "20240515雷电将军_summer" yield "原神", "雷电将军", "summer".
    let mut token_count = 0;
    'folder_tokens: for item in members {
        for token in extract_hint_tokens(&item.folder_name) {
            if token == item.folder_name {
                continue;
            }
            let prev_len = hints.len();
            push(&mut hints, &mut seen, token);
            if hints.len() > prev_len {
                token_count += 1;
            }
            if token_count >= HINT_TOKEN_CAP || hints.len() >= HINT_TOTAL_CAP {
                break 'folder_tokens;
            }
        }
    }
    if token_count < HINT_TOKEN_CAP && hints.len() < HINT_TOTAL_CAP {
        'stem_tokens: for item in members {
            let stem = file_stem(&item.file_name);
            for token in extract_hint_tokens(stem) {
                if token == stem {
                    continue;
                }
                let prev_len = hints.len();
                push(&mut hints, &mut seen, token);
                if hints.len() > prev_len {
                    token_count += 1;
                }
                if token_count >= HINT_TOKEN_CAP || hints.len() >= HINT_TOTAL_CAP {
                    break 'stem_tokens;
                }
            }
        }
    }

    // Sibling .txt items: names first, then bounded lossy contents.
    let mut txt_files_read = 0;
    'dirs: for dir in dirs.iter().take(HINT_TXT_DIRS_CAP) {
        let Some(rows) = txt_cache.txt_by_dir.get(dir.as_str()).cloned() else {
            continue;
        };
        for (txt_name, txt_path) in rows {
            let txt_stem = file_stem(&txt_name);
            if !is_generic_non_character_hint(txt_stem) {
                push(&mut hints, &mut seen, txt_stem.to_string());
            }
            if txt_files_read >= HINT_TXT_CONTENT_FILES_CAP {
                continue;
            }
            if let Some(content) = txt_cache.read_head(roots, &txt_path) {
                txt_files_read += 1;
                if !is_generic_non_character_hint(&content) {
                    push(&mut hints, &mut seen, content);
                }
            }
            if hints.len() >= HINT_TOTAL_CAP {
                break 'dirs;
            }
        }
    }
    hints
}

fn read_text_head(path: &std::path::Path, max_bytes: usize) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; max_bytes];
    let mut filled = 0;
    while filled < max_bytes {
        let n = file.read(&mut buf[filled..]).ok()?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    let text = String::from_utf8_lossy(&buf);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(HINT_TXT_CONTENT_CAP_CHARS).collect())
}

fn ccip_hint_from_top2(top1: Option<(f32, &str)>, second: Option<f32>) -> Option<Value> {
    let (top, char_name) = top1?;
    if top < CCIP_MEDIUM_THRESHOLD {
        return None;
    }
    let gap = top - second.unwrap_or(0.0);
    Some(json!({
        "character_name": char_name,
        "score": (top * 10000.0).round() / 10000.0,
        "second_score": second.map(|s| (s * 10000.0).round() / 10000.0),
        "gap": (gap * 10000.0).round() / 10000.0,
        "strong_match": prefilter_hit(top, second),
    }))
}

fn cluster_json(cluster: &DiscoveredCluster) -> Value {
    let mut samples = vec![json!({
        "item_id": cluster.medoid,
        "role": "medoid",
        "preview_url": format!(
            "/api/file/preview?item_id={}&max_edge={REPRESENTATIVE_PREVIEW_MAX_EDGE}",
            cluster.medoid
        ),
    })];
    if let Some(diverse) = cluster.diverse {
        samples.push(json!({
            "item_id": diverse,
            "role": "diverse",
            "preview_url": format!(
                "/api/file/preview?item_id={}&max_edge={REPRESENTATIVE_PREVIEW_MAX_EDGE}",
                diverse
            ),
        }));
    }
    json!({
        "cluster_id": cluster.cluster_id,
        "size": cluster.members.len(),
        "mean_similarity": (cluster.mean_similarity * 1000.0).round() / 1000.0,
        "is_all_duplicates": cluster.is_all_duplicates,
        "text_hints": cluster.text_hints,
        "ccip_hint": cluster.ccip_hint,
        "representative_samples": samples,
        "item_ids": cluster.members,
    })
}

fn noise_item_json(noise: &DiscoveredNoiseItem) -> Value {
    json!({
        "item_id": noise.item_id,
        "file_name": noise.file_name,
        "folder_name": noise.folder_name,
        "preview_url": format!(
            "/api/file/preview?item_id={}&max_edge={REPRESENTATIVE_PREVIEW_MAX_EDGE}",
            noise.item_id
        ),
        "text_hints": noise.text_hints,
        "ccip_hint": noise.ccip_hint,
    })
}

struct CommitHintScope {
    cluster_ids: BTreeSet<i64>,
    noise_item_ids: BTreeSet<i64>,
}

#[allow(clippy::too_many_arguments)]
fn run_discovery(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    min_similarity: f32,
    max_clusters: Option<usize>,
    apply_silent_tags: bool,
    after_item_id: i64,
    extra_ignore_tags: &BTreeSet<String>,
    commit_scope: Option<&CommitHintScope>,
) -> Result<Discovery> {
    let artist_name: String = conn
        .query_row(
            "SELECT name FROM artists WHERE id = ?",
            params![artist_id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| anyhow!("artist not found"))?;

    let (selected, truncated, next_after_item_id, total_artist_unorganized) =
        select_unorganized_items(conn, artist_id, after_item_id, extra_ignore_tags)?;
    let hashes: Vec<&str> = selected
        .iter()
        .map(|i| i.content_hash.as_str())
        .filter(|h| !h.is_empty())
        .collect();
    let mut db_cached = load_cached_item_embeddings_batch(conn, &hashes);
    let mut newly_embedded: Vec<(String, Vec<f32>)> = Vec::new();
    let mut embedded: Vec<(OrganizeItem, Vec<f32>)> = Vec::with_capacity(selected.len());
    let mut embed_failed_count = 0usize;
    for item in selected {
        if !item.content_hash.is_empty() {
            if let Some(cached_vec) = db_cached.get(&item.content_hash) {
                embedded.push((item, cached_vec.clone()));
                continue;
            }
        }
        match embed_for_organize(roots, &item) {
            Ok(vector) if vector.len() == CCIP_EMBEDDING_DIM => {
                if !item.content_hash.is_empty() {
                    db_cached.insert(item.content_hash.clone(), vector.clone());
                    newly_embedded.push((item.content_hash.clone(), vector.clone()));
                }
                embedded.push((item, vector));
            }
            _ => {
                embed_failed_count += 1;
            }
        }
    }
    if !newly_embedded.is_empty() {
        let pairs: Vec<(&str, &[f32])> = newly_embedded
            .iter()
            .map(|(h, v)| (h.as_str(), v.as_slice()))
            .collect();
        store_cached_item_embeddings_batch(conn, &pairs);
    }

    // Stage 1: pre-filter against the verified library (RFC chapter 2).
    // Commit re-discovery skips Stage 1 and CCIP hints because commit never
    // runs silent tagging and never consumes `prefilter_candidates` or `ccip_hint`.
    let mut prefilter_candidates: Vec<(i64, String, f32)> = Vec::new();
    type Stage1Ranking = (Option<(f32, String)>, Option<f32>);
    let mut stage1_rankings: HashMap<i64, Stage1Ranking> = HashMap::new();
    if commit_scope.is_none() {
        let refs = load_index_vectors(conn)?;
        if !refs.is_empty() {
            stage1_rankings.reserve(embedded.len());
            for (item, vector) in embedded.iter() {
                let (top1, second) = rank_characters_top2(vector, &refs);
                if let Some((top, char_name)) = top1 {
                    if prefilter_hit(top, second) {
                        prefilter_candidates.push((item.id, char_name.to_string(), top));
                    }
                    stage1_rankings.insert(item.id, (Some((top, char_name.to_string())), second));
                }
            }
        }
    }
    let mut pre_filtered_count = 0usize;
    let writable = !conn.is_readonly(rusqlite::MAIN_DB).unwrap_or(false);
    if apply_silent_tags && writable && !prefilter_candidates.is_empty() {
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        // Re-verify inside BEGIN IMMEDIATE that each candidate still belongs to
        // `artist_id`, is non-missing, and has not concurrently graduated.
        let mut eligible_candidates: Vec<(i64, String, f32)> =
            Vec::with_capacity(prefilter_candidates.len());
        let mut excluded: BTreeSet<i64> = BTreeSet::new();
        for (item_id, character_name, score) in &prefilter_candidates {
            let owned_present = item_owned_and_present_in_tx(&tx, artist_id, *item_id)?;
            let graduated = if owned_present {
                item_already_graduated_in_tx(&tx, *item_id, extra_ignore_tags)?
            } else {
                false
            };
            if !owned_present || graduated {
                // Concurrently moved, deleted/missing, or organized: never tag
                // and drop from remaining clustering input.
                excluded.insert(*item_id);
                continue;
            }
            eligible_candidates.push((*item_id, character_name.clone(), *score));
        }
        // Every candidate matched exactly one character (ranked[0]); tag each
        // item with its own match, never with the union of the batch's
        // matches — one batch regularly spans several characters.
        let mut ids_by_tag: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
        for (item_id, character_name, _) in &eligible_candidates {
            let tag_id = get_or_create_tag(&tx, artist_id, character_name)?;
            ids_by_tag.entry(tag_id).or_default().push(*item_id);
            excluded.insert(*item_id);
        }
        for (tag_id, ids) in &ids_by_tag {
            let res = crate::tags_write::update_item_tags_in_tx(&tx, ids, &[*tag_id], "add")?;
            if let Some(arr) = res["changed_item_ids"].as_array() {
                for v in arr {
                    if let Some(id) = v.as_i64() {
                        excluded.insert(id);
                    }
                }
            }
        }
        tx.commit()?;
        pre_filtered_count = eligible_candidates.len();
        prefilter_candidates = eligible_candidates;
        // Tagged (and concurrently graduated/unavailable) items leave the
        // clustering input; the next discover run will not select them again.
        embedded.retain(|(item, _)| !excluded.contains(&item.id));
    }

    // Stage 2/3 over the remaining unknowns.
    let (items, vectors): (Vec<OrganizeItem>, Vec<Vec<f32>>) = embedded.into_iter().unzip();
    let result = cluster_unorganized(&vectors, min_similarity)?;
    let noise_count = result.noise.len();
    let noise_item_ids: Vec<i64> = result.noise.iter().map(|&i| items[i].id).collect();
    let mut txt_cache = ArtistTextHintCache::load(conn, artist_id)?;

    let mut noise_items = Vec::new();
    let noise_items_omitted = if let Some(scope) = commit_scope {
        if !scope.noise_item_ids.is_empty() {
            for &idx in &result.noise {
                let item = &items[idx];
                if !scope.noise_item_ids.contains(&item.id) {
                    continue;
                }
                let text_hints = text_hints_for_members_cached(roots, &[item], &mut txt_cache);
                noise_items.push(DiscoveredNoiseItem {
                    item_id: item.id,
                    file_name: item.file_name.clone(),
                    folder_name: item.folder_name.clone(),
                    text_hints,
                    ccip_hint: None,
                });
            }
        }
        0
    } else {
        let noise_cap = max_clusters
            .unwrap_or(NOISE_ITEMS_PREVIEW_CAP)
            .min(NOISE_ITEMS_PREVIEW_CAP);
        for &idx in result.noise.iter().take(noise_cap) {
            let item = &items[idx];
            let text_hints = text_hints_for_members_cached(roots, &[item], &mut txt_cache);
            let ccip_hint = stage1_rankings.get(&item.id).and_then(|(top1, second)| {
                ccip_hint_from_top2(top1.as_ref().map(|(s, n)| (*s, n.as_str())), *second)
            });
            noise_items.push(DiscoveredNoiseItem {
                item_id: item.id,
                file_name: item.file_name.clone(),
                folder_name: item.folder_name.clone(),
                text_hints,
                ccip_hint,
            });
        }
        noise_count.saturating_sub(noise_items.len())
    };

    let cluster_limit = max_clusters
        .map(|cap| cap.min(result.clusters.len()))
        .unwrap_or(result.clusters.len());
    let clusters_omitted = result.clusters.len().saturating_sub(cluster_limit);

    let mut clusters = Vec::with_capacity(cluster_limit);
    for cluster in &result.clusters[..cluster_limit] {
        let mut member_ids: Vec<i64> = cluster.members.iter().map(|i| items[*i].id).collect();
        member_ids.sort_unstable();
        // Use the cluster's smallest immutable `items.id` as its stable
        // identifier so committing or pre-filtering sibling clusters never
        // shifts remaining cluster IDs.
        let stable_cluster_id = member_ids[0];
        let need_text_hints = commit_scope
            .map(|scope| scope.cluster_ids.contains(&stable_cluster_id))
            .unwrap_or(true);
        let text_hints = if need_text_hints {
            let member_items: Vec<&OrganizeItem> =
                cluster.members.iter().map(|i| &items[*i]).collect();
            text_hints_for_members_cached(roots, &member_items, &mut txt_cache)
        } else {
            Vec::new()
        };
        let medoid_item_id = items[cluster.medoid].id;
        let ccip_hint = if commit_scope.is_none() {
            stage1_rankings
                .get(&medoid_item_id)
                .and_then(|(top1, second)| {
                    ccip_hint_from_top2(top1.as_ref().map(|(s, n)| (*s, n.as_str())), *second)
                })
        } else {
            None
        };
        clusters.push(DiscoveredCluster {
            cluster_id: stable_cluster_id,
            members: member_ids,
            medoid: medoid_item_id,
            diverse: cluster.diverse.map(|i| items[i].id),
            mean_similarity: cluster.mean_similarity,
            is_all_duplicates: cluster.is_all_duplicates,
            text_hints,
            ccip_hint,
        });
    }

    Ok(Discovery {
        artist_name,
        items,
        vectors,
        clusters,
        clusters_omitted,
        noise_count,
        noise_item_ids,
        noise_items,
        noise_items_omitted,
        prefilter_candidates,
        pre_filtered_count,
        embed_failed_count,
        truncated,
        after_item_id,
        next_after_item_id,
        total_artist_unorganized,
    })
}

pub fn discover_character_clusters(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    min_similarity: Option<f32>,
    max_clusters: Option<usize>,
) -> Result<Value> {
    discover_character_clusters_with_options(
        conn,
        roots,
        artist_id,
        min_similarity,
        max_clusters,
        None,
        &[],
    )
}

pub fn discover_character_clusters_with_options(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    min_similarity: Option<f32>,
    max_clusters: Option<usize>,
    after_item_id: Option<i64>,
    ignore_tags: &[String],
) -> Result<Value> {
    let min_similarity = min_similarity.unwrap_or(DEFAULT_MIN_SIMILARITY);
    if !(0.0..=1.0).contains(&min_similarity) {
        bail!("min_similarity must be within 0.0..=1.0");
    }
    let after_item_id = after_item_id.unwrap_or(0).max(0);
    let extra_ignore_tags = load_configured_extra_attribute_tags(conn, ignore_tags);
    let silent = silent_prefilter_enabled();
    let discovery = run_discovery(
        conn,
        roots,
        artist_id,
        min_similarity,
        max_clusters,
        silent,
        after_item_id,
        &extra_ignore_tags,
        None,
    )?;
    let prefilter_json: Vec<Value> = discovery
        .prefilter_candidates
        .iter()
        .map(|(item_id, name, score)| {
            json!({
                "item_id": item_id,
                "character_name": name,
                "score": (score * 10000.0).round() / 10000.0,
            })
        })
        .collect();
    Ok(json!({
        "artist_id": artist_id,
        "artist_name": discovery.artist_name,
        "min_similarity": min_similarity,
        "after_item_id": discovery.after_item_id,
        "next_after_item_id": discovery.next_after_item_id,
        "total_artist_unorganized": discovery.total_artist_unorganized,
        "silent_tagging_enabled": silent,
        "pre_filter_candidates_count": discovery.prefilter_candidates.len(),
        "prefilter_candidates": prefilter_json,
        "pre_filtered_count": discovery.pre_filtered_count,
        "total_unorganized_items": discovery.items.len(),
        "embed_failed_count": discovery.embed_failed_count,
        "unclustered_noise_count": discovery.noise_count,
        "noise_item_ids": discovery.noise_item_ids,
        "noise_items": discovery.noise_items.iter().map(noise_item_json).collect::<Vec<_>>(),
        "noise_items_omitted": discovery.noise_items_omitted,
        "truncated": discovery.truncated,
        "clusters_omitted": discovery.clusters_omitted,
        "clusters": discovery.clusters.iter().map(cluster_json).collect::<Vec<_>>(),
    }))
}

/// Pure-SQLite backlog summary of artists with unorganized image/video items,
/// ordered by descending unorganized count. Runs with zero ONNX inference so
/// external agents can schedule work without blind artist scanning.
pub fn cluster_backlog_summary(
    conn: &Connection,
    limit: Option<usize>,
    ignore_tags: &[String],
) -> Result<Value> {
    let limit = limit
        .unwrap_or(BACKLOG_DEFAULT_LIMIT)
        .clamp(1, BACKLOG_MAX_LIMIT);
    let extra_ignore_tags = load_configured_extra_attribute_tags(conn, ignore_tags);

    let attr_tag_ids: Vec<i64> = {
        let mut stmt = conn.prepare(
            "SELECT t.id, t.name,
                    EXISTS (SELECT 1 FROM characters c WHERE c.name = t.name COLLATE NOCASE) AS is_char
             FROM tags t",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)? != 0,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut ids: Vec<i64> = rows
            .into_iter()
            .filter(|(_, name, is_char)| {
                !is_char && is_non_character_attribute_tag(name, &extra_ignore_tags)
            })
            .map(|(id, _, _)| id)
            .collect();
        ids.sort_unstable();
        ids
    };

    let has_embeddings_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'ccip_item_embeddings')",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
        != 0;
    let not_graduated_sql = format_not_in_tag_ids_clause(&attr_tag_ids);
    let model_key = embedding_model_cache_key();

    let rows: Vec<(i64, String, usize, usize)> = if has_embeddings_table {
        let sql = format!(
            "SELECT a.id, a.name, COUNT(*) AS unorganized_count,
                    SUM(CASE WHEN i.hash_status = 'done' AND COALESCE(i.content_hash, '') != ''
                              AND EXISTS (
                                SELECT 1 FROM ccip_item_embeddings e
                                WHERE e.content_hash = i.content_hash AND e.model_key = ?1
                              )
                             THEN 1 ELSE 0 END) AS cached_count
             FROM items i
             JOIN artists a ON a.id = i.artist_id
             WHERE i.missing = 0
               AND i.is_archive = 0
               AND (i.media_type IN ('image', 'video') OR i.media_type = '')
               AND {not_graduated_sql}
             GROUP BY a.id, a.name
             ORDER BY unorganized_count DESC, a.id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let collected: std::result::Result<Vec<_>, rusqlite::Error> = stmt
            .query_map(params![model_key], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?.max(0) as usize,
                    r.get::<_, i64>(3)?.max(0) as usize,
                ))
            })?
            .collect();
        collected?
    } else {
        let sql = format!(
            "SELECT a.id, a.name, COUNT(*) AS unorganized_count
             FROM items i
             JOIN artists a ON a.id = i.artist_id
             WHERE i.missing = 0
               AND i.is_archive = 0
               AND (i.media_type IN ('image', 'video') OR i.media_type = '')
               AND {not_graduated_sql}
             GROUP BY a.id, a.name
             ORDER BY unorganized_count DESC, a.id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let collected: std::result::Result<Vec<_>, rusqlite::Error> = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?.max(0) as usize,
                    0usize,
                ))
            })?
            .collect();
        collected?
    };

    let total_artists_with_backlog = rows.len();
    let total_unorganized_items: usize = rows.iter().map(|(_, _, c, _)| *c).sum();
    let artists: Vec<Value> = rows
        .into_iter()
        .take(limit)
        .map(
            |(artist_id, artist_name, unorganized_count, cached_embeddings_count)| {
                json!({
                    "artist_id": artist_id,
                    "artist_name": artist_name,
                    "unorganized_count": unorganized_count,
                    "cached_embeddings_count": cached_embeddings_count,
                })
            },
        )
        .collect();

    Ok(json!({
        "total_artists_with_backlog": total_artists_with_backlog,
        "total_unorganized_items": total_unorganized_items,
        "limit": limit,
        "artists": artists,
    }))
}

fn get_or_create_tag(conn: &Connection, artist_id: i64, name: &str) -> Result<i64> {
    if let Some(id) = conn
        .query_row(
            "SELECT id FROM tags WHERE artist_id = ? AND name = ?",
            params![artist_id, name],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    {
        return Ok(id);
    }
    conn.execute(
        "INSERT INTO tags (artist_id, name, sort_order)
         VALUES (?1, ?2, COALESCE((SELECT MAX(sort_order) FROM tags WHERE artist_id = ?1), 0) + 1)",
        params![artist_id, name],
    )?;
    Ok(conn.last_insert_rowid())
}

fn get_or_create_character(
    conn: &Connection,
    name: &str,
    series: Option<&str>,
) -> Result<(i64, String)> {
    let existing: Option<(i64, String, Option<String>)> = match conn
        .query_row(
            "SELECT id, name, series FROM characters WHERE name = ?1",
            params![name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
    {
        Some(found) => Some(found),
        None => conn
            .query_row(
                "SELECT id, name, series FROM characters WHERE name = ?1 COLLATE NOCASE ORDER BY id LIMIT 1",
                params![name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?,
    };
    match existing {
        Some((id, canonical_name, stored_series)) => {
            if let Some(series) = series {
                if !series.is_empty() && stored_series.map(|s| s.is_empty()).unwrap_or(true) {
                    conn.execute(
                        "UPDATE characters SET series = ? WHERE id = ?",
                        params![series, id],
                    )?;
                }
            }
            Ok((id, canonical_name))
        }
        None => {
            conn.execute(
                "INSERT INTO characters (name, series) VALUES (?, ?)",
                params![name, series],
            )?;
            Ok((conn.last_insert_rowid(), name.to_string()))
        }
    }
}

#[derive(serde::Deserialize)]
struct DecisionCharacter {
    #[serde(alias = "character_name")]
    name: String,
    #[serde(default, alias = "franchise", alias = "ip_work")]
    series: Option<String>,
}

#[derive(serde::Deserialize)]
struct ClusterDecision {
    cluster_id: i64,
    #[serde(default)]
    item_ids: Vec<i64>,
    verdict: String,
    #[serde(default)]
    matched_text_hint: Option<String>,
    #[serde(default)]
    is_multi_character_shot: bool,
    #[serde(default)]
    characters: Vec<DecisionCharacter>,
    #[serde(default)]
    enroll_prototypes: Vec<i64>,
    #[serde(default)]
    min_similarity: Option<f32>,
    #[serde(default)]
    after_item_id: Option<i64>,
}

#[derive(serde::Deserialize)]
struct NoiseDecision {
    item_id: i64,
    verdict: String,
    #[serde(default)]
    matched_text_hint: Option<String>,
    #[serde(default)]
    is_multi_character_shot: bool,
    #[serde(default)]
    characters: Vec<DecisionCharacter>,
    #[serde(default)]
    min_similarity: Option<f32>,
    #[serde(default)]
    after_item_id: Option<i64>,
}

#[derive(serde::Serialize)]
struct DecisionOutcome {
    cluster_id: i64,
    status: &'static str,
    reason: String,
    tagged_item_ids: Vec<i64>,
    enrolled_reference_ids: Vec<i64>,
    enroll_verified: Option<bool>,
}

#[derive(serde::Serialize)]
struct NoiseDecisionOutcome {
    item_id: i64,
    status: &'static str,
    reason: String,
    tagged_item_ids: Vec<i64>,
    enrolled_reference_ids: Vec<i64>,
    enroll_verified: Option<bool>,
}

fn now_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn is_valid_matched_text_hint(hint: &str, text_hints: &[String]) -> bool {
    let normalized = hint.trim();
    if is_generic_non_character_hint(normalized) {
        return false;
    }
    let lower = normalized.to_lowercase();
    text_hints.iter().any(|h| h.trim().to_lowercase() == lower)
}

#[derive(Debug, PartialEq, Eq)]
enum EnrollPrototypesOutcome {
    Enrolled(Vec<i64>),
    UnavailableItem(i64),
}

fn enroll_prototypes_in_tx(
    tx: &rusqlite::Transaction<'_>,
    discovery: &Discovery,
    artist_id: i64,
    character_id: i64,
    enroll_items: &[(i64, &'static str)],
    verified: i64,
) -> Result<EnrollPrototypesOutcome> {
    // Distinguish missing/deleted/moved items up front before inserting any row
    // so a concurrently recycled prototype cleanly rejects that decision rather
    // than hitting a batch-aborting `character_references.item_id` FK 500.
    let mut item_is_video: HashMap<i64, bool> = HashMap::with_capacity(enroll_items.len());
    for &(item_id, _) in enroll_items {
        let state: Option<(bool, i64, bool)> = tx
            .query_row(
                "SELECT COALESCE(media_type, 'image') = 'video', artist_id, COALESCE(missing, 0) != 0
                 FROM items WHERE id = ?",
                params![item_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((is_video, row_artist_id, is_missing)) = state else {
            return Ok(EnrollPrototypesOutcome::UnavailableItem(item_id));
        };
        if row_artist_id != artist_id || is_missing {
            return Ok(EnrollPrototypesOutcome::UnavailableItem(item_id));
        }
        item_is_video.insert(item_id, is_video);
    }

    let mut enrolled_ids = Vec::new();
    let vector_by_item: HashMap<i64, &Vec<f32>> = discovery
        .items
        .iter()
        .enumerate()
        .map(|(idx, item)| (item.id, &discovery.vectors[idx]))
        .collect();
    for &(item_id, role) in enroll_items {
        let already: Option<(i64, i64)> = tx
            .query_row(
                "SELECT id, COALESCE(verified, 1) FROM character_references
                 WHERE character_id = ? AND item_id = ? AND source_type = 'cluster_verified'",
                params![character_id, item_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((existing_id, existing_verified)) = already {
            if verified == 1 && existing_verified == 0 {
                tx.execute(
                    "UPDATE character_references
                     SET verified = 1, prototype_role = ?1, embedding_updated_at = ?2
                     WHERE id = ?3",
                    params![role, now_epoch(), existing_id],
                )?;
                enrolled_ids.push(existing_id);
            }
            continue;
        }
        if item_is_video.get(&item_id).copied().unwrap_or(false) {
            continue;
        }
        let Some(vector) = vector_by_item.get(&item_id) else {
            continue;
        };
        let blob = crate::character_ccip::pack_embedding_blob(vector)?;
        let (repo, variant, file) = crate::character_ccip::embedding_model_meta();
        tx.execute(
            "INSERT INTO character_references
             (character_id, embedding, embedding_dim, source_type, item_id, created_at,
              embedding_model_repo_id, embedding_model_variant, embedding_model_file,
              embedding_updated_at, prototype_role, verified)
             VALUES (?, ?, ?, 'cluster_verified', ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                character_id,
                blob,
                CCIP_EMBEDDING_DIM as i64,
                item_id,
                now_epoch(),
                repo,
                variant,
                file,
                now_epoch(),
                role,
                verified,
            ],
        )?;
        enrolled_ids.push(tx.last_insert_rowid());
    }
    Ok(EnrollPrototypesOutcome::Enrolled(enrolled_ids))
}

/// RFC chapter 5.2 server-side gates. Runs inside the caller's transaction:
/// tagging goes through `update_item_tags_in_tx` (same-hash group union +
/// folder-plan invalidation), enrollment writes `cluster_verified` references
/// whose `verified` flag follows the text-hint gate.
#[allow(clippy::too_many_arguments)]
fn process_decision(
    tx: &rusqlite::Transaction<'_>,
    discovery: &Discovery,
    artist_id: i64,
    decision: &ClusterDecision,
    extra_ignore_tags: &BTreeSet<String>,
) -> Result<DecisionOutcome> {
    let mut outcome = DecisionOutcome {
        cluster_id: decision.cluster_id,
        status: "applied",
        reason: String::new(),
        tagged_item_ids: Vec::new(),
        enrolled_reference_ids: Vec::new(),
        enroll_verified: None,
    };
    let Some(cluster) = discovery
        .clusters
        .iter()
        .find(|c| c.cluster_id == decision.cluster_id)
    else {
        outcome.status = "rejected";
        outcome.reason = "cluster_not_found".into();
        return Ok(outcome);
    };
    if decision.item_ids.is_empty() {
        outcome.status = "rejected";
        outcome.reason = "empty_item_ids".into();
        return Ok(outcome);
    }
    let member_set: BTreeSet<i64> = cluster.members.iter().copied().collect();
    if let Some(offending) = decision.item_ids.iter().find(|id| !member_set.contains(id)) {
        outcome.status = "rejected";
        outcome.reason = format!("item_set_changed:{offending}");
        return Ok(outcome);
    }
    if let Some(item_id) = first_unavailable_item_in_tx(tx, artist_id, &decision.item_ids)? {
        outcome.status = "rejected";
        outcome.reason = format!("item_not_available:{item_id}");
        return Ok(outcome);
    }
    if let Some(item_id) = first_graduated_item_in_tx(tx, &decision.item_ids, extra_ignore_tags)? {
        outcome.status = "rejected";
        outcome.reason = format!("item_already_organized:{item_id}");
        return Ok(outcome);
    }
    let decision_item_set: BTreeSet<i64> = decision.item_ids.iter().copied().collect();
    // Enrollment may only use the two cluster representatives (RFC chapter
    // 5.2 assert 3). Validated before any write so a bad decision stays
    // atomic.
    let mut enroll_items: Vec<(i64, &'static str)> = Vec::new();
    if decision.verdict == "CONFIRMED_CANON" && !decision.is_multi_character_shot {
        let allowed: Vec<(i64, &'static str)> = std::iter::once((cluster.medoid, "medoid"))
            .chain(cluster.diverse.iter().map(|d| (*d, "diverse")))
            .collect();
        let requested = if decision.enroll_prototypes.is_empty() {
            allowed
                .iter()
                .map(|(id, _)| *id)
                .filter(|id| decision_item_set.contains(id))
                .collect()
        } else {
            decision.enroll_prototypes.clone()
        };
        for item_id in requested {
            if !decision_item_set.contains(&item_id) {
                outcome.status = "rejected";
                outcome.reason = format!("invalid_enroll_prototype:{item_id}");
                return Ok(outcome);
            }
            match allowed.iter().find(|(id, _)| *id == item_id) {
                Some((_, role)) => {
                    if !enroll_items.iter().any(|(id, _)| *id == item_id) {
                        enroll_items.push((item_id, role));
                    }
                }
                None => {
                    outcome.status = "rejected";
                    outcome.reason = format!("invalid_enroll_prototype:{item_id}");
                    return Ok(outcome);
                }
            }
        }
    }

    match decision.verdict.as_str() {
        "UNKNOWN_CLUSTER" => {
            outcome.status = "skipped";
            return Ok(outcome);
        }
        "ORIGINAL_CHARACTER" | "CONFIRMED_CANON" => {}
        other => {
            outcome.status = "rejected";
            outcome.reason = format!("invalid_verdict:{other}");
            return Ok(outcome);
        }
    }

    let names: Vec<(String, Option<String>)> = {
        let mut seen = BTreeSet::new();
        let mut ordered = Vec::new();
        for character in &decision.characters {
            let name = character.name.trim().to_string();
            if !name.is_empty() && ordered.len() < 8 && seen.insert(name.clone()) {
                let series = character
                    .series
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                ordered.push((name, series));
            }
        }
        ordered
    };
    if names.is_empty() {
        outcome.status = "rejected";
        outcome.reason = "missing_characters".into();
        return Ok(outcome);
    }

    // Tags: character names become artist tags through the shared write path
    // (same-hash group union, folder-plan invalidation included). OC verdicts
    // only create artist tags and never pollute the global `characters` table.
    let mut tag_ids = Vec::new();
    let mut primary_character_id: Option<i64> = None;
    for (idx, (name, series)) in names.iter().enumerate() {
        let tag_name = if decision.verdict != "ORIGINAL_CHARACTER" {
            let (character_id, canonical_name) =
                get_or_create_character(tx, name, series.as_deref())?;
            if idx == 0 {
                primary_character_id = Some(character_id);
            }
            canonical_name
        } else {
            name.clone()
        };
        let tag_id = get_or_create_tag(tx, artist_id, &tag_name)?;
        if !tag_ids.contains(&tag_id) {
            tag_ids.push(tag_id);
        }
    }
    let tagged =
        crate::tags_write::update_item_tags_in_tx(tx, &decision.item_ids, &tag_ids, "add")?;
    outcome.tagged_item_ids = tagged["changed_item_ids"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_i64()).collect())
        .unwrap_or_default();

    if decision.verdict == "ORIGINAL_CHARACTER" {
        // RFC chapter 2 stage 5: OC is tagged but never enters the one-person
        // reference library.
        outcome.enroll_verified = Some(false);
        return Ok(outcome);
    }

    // CONFIRMED_CANON: the text-hint gate decides verified vs staging.
    let hint_ok = decision
        .matched_text_hint
        .as_deref()
        .map(|hint| is_valid_matched_text_hint(hint, &cluster.text_hints))
        .unwrap_or(false);
    if decision.is_multi_character_shot || names.len() > 1 {
        // RFC chapter 3.3 hard rule: multi-character shots are tagged but
        // never enroll any vector, not even into the staging pool.
        outcome.enroll_verified = Some(false);
        outcome.reason = "multi_character_shot".into();
        return Ok(outcome);
    }
    let verified: i64 = if hint_ok {
        outcome.enroll_verified = Some(true);
        1
    } else {
        outcome.status = "needs_review";
        outcome.reason = "hint_mismatch".into();
        outcome.enroll_verified = Some(false);
        0
    };

    // Resolve the character id once; every decision names exactly one
    // character for enrollment purposes (multi-name decisions are tagged for
    // all, but prototypes belong to the primary/first character).
    let (primary_name, primary_series) = &names[0];
    let character_id = match primary_character_id {
        Some(id) => id,
        None => get_or_create_character(tx, primary_name, primary_series.as_deref())?.0,
    };
    match enroll_prototypes_in_tx(
        tx,
        discovery,
        artist_id,
        character_id,
        &enroll_items,
        verified,
    )? {
        EnrollPrototypesOutcome::Enrolled(ids) => {
            outcome.enrolled_reference_ids = ids;
        }
        EnrollPrototypesOutcome::UnavailableItem(item_id) => {
            outcome.status = "rejected";
            outcome.reason = format!("item_not_available:{item_id}");
            outcome.enroll_verified = Some(false);
        }
    }
    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
fn process_noise_decision(
    tx: &rusqlite::Transaction<'_>,
    roots: &MediaRoots,
    discovery: &Discovery,
    artist_id: i64,
    decision: &NoiseDecision,
    extra_ignore_tags: &BTreeSet<String>,
) -> Result<NoiseDecisionOutcome> {
    let mut outcome = NoiseDecisionOutcome {
        item_id: decision.item_id,
        status: "applied",
        reason: String::new(),
        tagged_item_ids: Vec::new(),
        enrolled_reference_ids: Vec::new(),
        enroll_verified: None,
    };
    if !discovery.noise_item_ids.contains(&decision.item_id) {
        outcome.status = "rejected";
        outcome.reason = "noise_item_not_found".into();
        return Ok(outcome);
    }
    if !item_owned_and_present_in_tx(tx, artist_id, decision.item_id)? {
        outcome.status = "rejected";
        outcome.reason = format!("item_not_available:{}", decision.item_id);
        return Ok(outcome);
    }
    if item_already_graduated_in_tx(tx, decision.item_id, extra_ignore_tags)? {
        outcome.status = "rejected";
        outcome.reason = format!("item_already_organized:{}", decision.item_id);
        return Ok(outcome);
    }
    match decision.verdict.as_str() {
        "UNKNOWN_CLUSTER" => {
            outcome.status = "skipped";
            return Ok(outcome);
        }
        "ORIGINAL_CHARACTER" | "CONFIRMED_CANON" => {}
        other => {
            outcome.status = "rejected";
            outcome.reason = format!("invalid_verdict:{other}");
            return Ok(outcome);
        }
    }
    let names: Vec<(String, Option<String>)> = {
        let mut seen = BTreeSet::new();
        let mut ordered = Vec::new();
        for character in &decision.characters {
            let name = character.name.trim().to_string();
            if !name.is_empty() && ordered.len() < 8 && seen.insert(name.clone()) {
                let series = character
                    .series
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                ordered.push((name, series));
            }
        }
        ordered
    };
    if names.is_empty() {
        outcome.status = "rejected";
        outcome.reason = "missing_characters".into();
        return Ok(outcome);
    }
    let mut tag_ids = Vec::new();
    let mut primary_character_id: Option<i64> = None;
    for (idx, (name, series)) in names.iter().enumerate() {
        let tag_name = if decision.verdict != "ORIGINAL_CHARACTER" {
            let (character_id, canonical_name) =
                get_or_create_character(tx, name, series.as_deref())?;
            if idx == 0 {
                primary_character_id = Some(character_id);
            }
            canonical_name
        } else {
            name.clone()
        };
        let tag_id = get_or_create_tag(tx, artist_id, &tag_name)?;
        if !tag_ids.contains(&tag_id) {
            tag_ids.push(tag_id);
        }
    }
    let tagged = crate::tags_write::update_item_tags_in_tx(
        tx,
        &[decision.item_ids_single()],
        &tag_ids,
        "add",
    )?;
    outcome.tagged_item_ids = tagged["changed_item_ids"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_i64()).collect())
        .unwrap_or_default();

    if decision.verdict == "ORIGINAL_CHARACTER" {
        outcome.enroll_verified = Some(false);
        return Ok(outcome);
    }
    if decision.is_multi_character_shot || names.len() > 1 {
        outcome.enroll_verified = Some(false);
        outcome.reason = "multi_character_shot".into();
        return Ok(outcome);
    }
    let text_hints: Vec<String> = if let Some(cached) = discovery
        .noise_items
        .iter()
        .find(|n| n.item_id == decision.item_id)
    {
        cached.text_hints.clone()
    } else if let Some(item) = discovery.items.iter().find(|i| i.id == decision.item_id) {
        text_hints_for_members(tx, roots, artist_id, &[item])?
    } else {
        Vec::new()
    };
    let hint_ok = decision
        .matched_text_hint
        .as_deref()
        .map(|hint| is_valid_matched_text_hint(hint, &text_hints))
        .unwrap_or(false);
    let verified: i64 = if hint_ok {
        outcome.enroll_verified = Some(true);
        1
    } else {
        outcome.status = "needs_review";
        outcome.reason = "hint_mismatch".into();
        outcome.enroll_verified = Some(false);
        0
    };
    let (primary_name, primary_series) = &names[0];
    let character_id = match primary_character_id {
        Some(id) => id,
        None => get_or_create_character(tx, primary_name, primary_series.as_deref())?.0,
    };
    match enroll_prototypes_in_tx(
        tx,
        discovery,
        artist_id,
        character_id,
        &[(decision.item_id, "medoid")],
        verified,
    )? {
        EnrollPrototypesOutcome::Enrolled(ids) => {
            outcome.enrolled_reference_ids = ids;
        }
        EnrollPrototypesOutcome::UnavailableItem(item_id) => {
            outcome.status = "rejected";
            outcome.reason = format!("item_not_available:{item_id}");
            outcome.enroll_verified = Some(false);
        }
    }
    Ok(outcome)
}

impl NoiseDecision {
    #[inline]
    fn item_ids_single(&self) -> i64 {
        self.item_id
    }
}

pub fn commit_cluster_decisions(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    decisions: &[Value],
) -> Result<Value> {
    commit_cluster_and_noise_decisions(conn, roots, artist_id, decisions, &[])
}

pub fn commit_cluster_and_noise_decisions(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    decisions: &[Value],
    noise_decisions: &[Value],
) -> Result<Value> {
    commit_cluster_and_noise_decisions_with_options(
        conn,
        roots,
        artist_id,
        decisions,
        noise_decisions,
        None,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
pub fn commit_cluster_and_noise_decisions_with_options(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    decisions: &[Value],
    noise_decisions: &[Value],
    after_item_id: Option<i64>,
    ignore_tags: &[String],
) -> Result<Value> {
    if decisions.is_empty() && noise_decisions.is_empty() {
        bail!("decisions must not be empty");
    }
    let parsed: Vec<ClusterDecision> = decisions
        .iter()
        .map(|d| {
            serde_json::from_value::<ClusterDecision>(d.clone())
                .map_err(|e| anyhow!("invalid decision: {e}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let parsed_noise: Vec<NoiseDecision> = noise_decisions
        .iter()
        .map(|d| {
            serde_json::from_value::<NoiseDecision>(d.clone())
                .map_err(|e| anyhow!("invalid noise decision: {e}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let min_similarity = parsed
        .first()
        .and_then(|d| d.min_similarity)
        .or_else(|| parsed_noise.first().and_then(|d| d.min_similarity))
        .unwrap_or(DEFAULT_MIN_SIMILARITY);
    if !(0.0..=1.0).contains(&min_similarity) {
        bail!("min_similarity must be within 0.0..=1.0");
    }
    let after_item_id = after_item_id
        .or_else(|| parsed.first().and_then(|d| d.after_item_id))
        .or_else(|| parsed_noise.first().and_then(|d| d.after_item_id))
        .unwrap_or(0)
        .max(0);
    let extra_ignore_tags = load_configured_extra_attribute_tags(conn, ignore_tags);
    // Stateless re-discovery over the same cursor window: cluster ids are
    // keyed by each cluster's smallest immutable `items.id`, so sibling
    // commits or prefilter writes never shift remaining ids. Silent tagging is
    // suppressed so commit never mutates state outside its own transaction.
    let commit_scope = CommitHintScope {
        cluster_ids: parsed.iter().map(|d| d.cluster_id).collect(),
        noise_item_ids: parsed_noise.iter().map(|d| d.item_id).collect(),
    };
    let discovery = run_discovery(
        conn,
        roots,
        artist_id,
        min_similarity,
        None,
        false,
        after_item_id,
        &extra_ignore_tags,
        Some(&commit_scope),
    )?;

    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let mut outcomes = Vec::new();
    let mut seen_clusters: BTreeSet<i64> = BTreeSet::new();
    for decision in &parsed {
        if !seen_clusters.insert(decision.cluster_id) {
            outcomes.push(serde_json::to_value(DecisionOutcome {
                cluster_id: decision.cluster_id,
                status: "rejected",
                reason: "duplicate_cluster_id".into(),
                tagged_item_ids: Vec::new(),
                enrolled_reference_ids: Vec::new(),
                enroll_verified: None,
            })?);
            continue;
        }
        outcomes.push(serde_json::to_value(process_decision(
            &tx,
            &discovery,
            artist_id,
            decision,
            &extra_ignore_tags,
        )?)?);
    }
    let mut noise_outcomes = Vec::new();
    let mut seen_noise: BTreeSet<i64> = BTreeSet::new();
    for decision in &parsed_noise {
        if !seen_noise.insert(decision.item_id) {
            noise_outcomes.push(serde_json::to_value(NoiseDecisionOutcome {
                item_id: decision.item_id,
                status: "rejected",
                reason: "duplicate_noise_item_id".into(),
                tagged_item_ids: Vec::new(),
                enrolled_reference_ids: Vec::new(),
                enroll_verified: None,
            })?);
            continue;
        }
        noise_outcomes.push(serde_json::to_value(process_noise_decision(
            &tx,
            roots,
            &discovery,
            artist_id,
            decision,
            &extra_ignore_tags,
        )?)?);
    }
    tx.commit()?;

    let status_of = |arr: &[Value], key: &str| arr.iter().filter(|r| r["status"] == key).count();
    let applied_count = status_of(&outcomes, "applied") + status_of(&noise_outcomes, "applied");
    let needs_review_count =
        status_of(&outcomes, "needs_review") + status_of(&noise_outcomes, "needs_review");
    let skipped_count = status_of(&outcomes, "skipped") + status_of(&noise_outcomes, "skipped");
    let rejected_count = status_of(&outcomes, "rejected") + status_of(&noise_outcomes, "rejected");
    let mut response = json!({
        "artist_id": artist_id,
        "results": outcomes,
        "applied_count": applied_count,
        "needs_review_count": needs_review_count,
        "skipped_count": skipped_count,
        "rejected_count": rejected_count,
    });
    if !noise_outcomes.is_empty() {
        response["noise_results"] = json!(noise_outcomes);
    }
    Ok(response)
}

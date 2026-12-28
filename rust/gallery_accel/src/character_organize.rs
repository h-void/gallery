//! Discover/commit service for the autonomous character organization pipeline (RFC v2).
//!
//! `discover_character_clusters` runs stage-1 pre-filter + stage-2/3 clustering over an
//! artist's unorganized items; `commit_cluster_decisions` deterministically re-discovers,
//! enforces anti-poisoning gates (`hint`/`multi-char`/`OC`/`UNKNOWN`), tags items, and
//! enrolls medoid/diverse prototypes as `source_type='cluster_verified'`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read;

use anyhow::{anyhow, bail, Result};
use rusqlite::{params, Connection};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::character_ccip::{
    embed_candidates_batch_with_roots, embedding_model_cache_key,
    load_cached_item_embeddings_batch, load_index_vectors, rank_characters_top2,
    CCIP_EMBEDDING_DIM, CCIP_MEDIUM_THRESHOLD, CREATE_RECOGNITION_RESULTS_SQL,
};
use crate::character_clusters::{cluster_unorganized, prefilter_hit, DEFAULT_MIN_SIMILARITY};
use crate::media_roots::MediaRoots;
use crate::media_serve::now_unix_secs_f64 as now_epoch;
use crate::ml_embeddings_store::{ml_embeddings_db_path, MlEmbeddingsStore};
use crate::model_config::{
    env_bool, env_parse, extend_json_object, in_immediate_tx, items_mtime_size_exprs, json_i64_vec,
    query_all, query_all_cached, query_i64, query_opt, query_opt_val, sql_placeholders,
    trim_non_empty, utc_now_iso, SqlWhere,
};
pub use crate::sfw_filter::ensure_ai_sfw_tables;
use crate::sfw_filter::table_exists;

pub const REPRESENTATIVE_PREVIEW_MAX_EDGE: u32 = 768;
pub const DEFAULT_CLUSTER_COOLDOWN_DAYS: i64 = 30;
const MAX_CLUSTER_COOLDOWN_DAYS: i64 = 3650;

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

/// Built-in non-character attribute/format/costume/platform tags that must NOT graduate items.
const BUILTIN_ATTRIBUTE_TAGS: &str = "\
r18 r-18 r18g r-18g r15 r-15 nsfw sfw uncensored censored guro futa yuri bl 无码 有码 去码 圣光 百合 \
psd psb clip gif png jpg jpeg webp mp4 4k 8k hd uhd cg cg集 动图 视频 漫画 comic manga doujin 同人 \
同人志 插画 壁纸 头像 封面 立绘 套图 合集 合购 涩图 色图 ai ai图 \
差分 草稿 线稿 厚涂 过程 步骤 摸鱼 涂鸦 练习 无字 去字 无水印 精修 高清 高画质 特写 全景 \
wip sketch draft variant diff lineart bonus extra preview sample commission comm 约稿 特典 正片 预览 \
水着 泳装 泳衣 比基尼 兔女郎 女仆 黑丝 白丝 丝袜 jk 制服 旗袍 和服 婚纱 内衣 礼服 睡衣 校服 \
体操服 死库水 巫女 修女 兽耳 猫耳 狐耳 足控 swimsuit bikini bunny maid lingerie cosplay uniform kimono nude \
fanbox patreon fantia pixiv gumroad skeb kemono coomer 未整理 待整理 待分类 未分类 其他 杂图 misc other";

/// Additional generic folder/filename tokens that can never corroborate `matched_text_hint`.
const GENERIC_HINT_STOPWORDS: &str = "\
spring summer autumn fall winter jan feb mar apr may jun jul aug sep sept oct nov dec \
january february march april june july august september october november december \
new update full final untitled default image images img pic pics photo photos art artwork work works \
file files folder page pages part set pack collection gallery archive twitter weibo lofter bcy post posts \
未命名 新建文件夹 默认 更新 全集 完整版 原图 大图 高清版 合图 单图 精选 打包 资源";

const HINT_DELIMITERS: &str =
    "_-./\\+&~～!！?？:：;；,，、·×()[]{}<>（）【】「」『』《》〈〉〔〕〖〗|｜@";

fn has_word(list: &str, word: &str) -> bool {
    list.split_ascii_whitespace().any(|w| w == word)
}

fn is_dismiss_verdict(verdict: &str) -> bool {
    matches!(
        verdict,
        "UNKNOWN_CLUSTER" | "DISMISS" | "dismiss" | "DISMISSED" | "dismissed"
    )
}

fn app_setting_str(conn: &Connection, key: &str) -> Option<String> {
    query_opt_val(conn, "SELECT value FROM app_settings WHERE key = ?1", [key])
        .ok()
        .flatten()
}

fn open_embeddings_store() -> Option<MlEmbeddingsStore> {
    ml_embeddings_db_path()
        .is_file()
        .then(|| MlEmbeddingsStore::open_default().ok())
        .flatten()
}

fn configured_cluster_cooldown_days(conn: &Connection, override_days: Option<i64>) -> i64 {
    override_days
        .or_else(|| {
            app_setting_str(conn, "character_cluster_cooldown_days")
                .and_then(|s| s.trim().parse::<i64>().ok())
                .filter(|&d| d > 0)
        })
        .or_else(|| env_parse::<i64>("CHARACTER_CLUSTER_COOLDOWN_DAYS").filter(|&d| d > 0))
        .unwrap_or(DEFAULT_CLUSTER_COOLDOWN_DAYS)
        .clamp(1, MAX_CLUSTER_COOLDOWN_DAYS)
}

fn record_cluster_cooldowns_in_tx(
    tx: &rusqlite::Transaction<'_>,
    artist_id: i64,
    item_ids: &[i64],
    cluster_key: Option<&str>,
    reason: &str,
    cooldown_days: i64,
) -> Result<String> {
    let now = chrono::Utc::now();
    let created_at = now.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let cooled_until = (now
        + chrono::Duration::days(cooldown_days.clamp(1, MAX_CLUSTER_COOLDOWN_DAYS)))
    .format("%Y-%m-%dT%H:%M:%SZ")
    .to_string();
    let mut stmt = tx.prepare_cached(
        "INSERT INTO character_cluster_cooldowns
         (item_id, artist_id, cluster_key, reason, cooled_until, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(item_id) DO UPDATE SET
           artist_id = excluded.artist_id, cluster_key = excluded.cluster_key,
           reason = excluded.reason, cooled_until = excluded.cooled_until,
           created_at = excluded.created_at",
    )?;
    for &item_id in item_ids {
        stmt.execute(params![
            item_id,
            artist_id,
            cluster_key,
            reason,
            cooled_until,
            created_at
        ])?;
    }
    Ok(cooled_until)
}

fn silent_prefilter_enabled() -> bool {
    env_bool("CHARACTER_CLUSTER_SILENT_PREFILTER", false)
}

fn discover_max_items() -> i64 {
    env_parse::<i64>("CHARACTER_CLUSTER_MAX_ITEMS")
        .filter(|&v| v > 0)
        .unwrap_or(400)
}

fn is_event_or_resolution_code(lower: &str) -> bool {
    let b = lower.as_bytes();
    b.len() >= 2
        && (((b.ends_with(b"k") || b.ends_with(b"p"))
            && b[..b.len() - 1].iter().all(u8::is_ascii_digit))
            || ["c", "ff", "cp", "pf"].iter().any(|p| {
                lower.strip_prefix(p).is_some_and(|r| {
                    (2..=3).contains(&r.len()) && r.bytes().all(|c| c.is_ascii_digit())
                })
            }))
}

fn is_counter_or_index_token(lower: &str) -> bool {
    let b = lower.as_bytes();
    is_event_or_resolution_code(lower)
        || (b.len() >= 2
            && b.last().is_some_and(u8::is_ascii_alphabetic)
            && b[..b.len() - 1].iter().all(u8::is_ascii_digit))
        || [
            "p", "v", "ver", "img", "dsc", "pic", "page", "part", "vol", "no", "ep", "ch", "fig",
        ]
        .iter()
        .any(|p| {
            lower.strip_prefix(p).is_some_and(|r| {
                let t = r.trim_start_matches(['_', '-']);
                !t.is_empty() && t.bytes().all(|c| c.is_ascii_digit())
            })
        })
}

fn is_non_character_attribute_tag(name: &str, extra_ignore_tags: &BTreeSet<String>) -> bool {
    let lower = name.trim().to_lowercase();
    lower.is_empty()
        || is_numeric_or_date_only(&lower)
        || is_event_or_resolution_code(&lower)
        || has_word(BUILTIN_ATTRIBUTE_TAGS, &lower)
        || extra_ignore_tags.contains(&lower)
}

fn strip_date_prefix(s: &str) -> Option<&str> {
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    (matches!(digits, 6 | 8) && digits < s.len()).then(|| s[digits..].trim())
}

fn is_generic_single_hint_token(raw: &str) -> bool {
    let t = raw.trim();
    if t.is_empty() || is_numeric_or_date_only(t) || (t.len() == 1 && t.is_ascii()) {
        return true;
    }
    let lower = t.to_lowercase();
    is_counter_or_index_token(&lower)
        || has_word(BUILTIN_ATTRIBUTE_TAGS, &lower)
        || has_word(GENERIC_HINT_STOPWORDS, &lower)
        || strip_date_prefix(t).is_some_and(is_generic_single_hint_token)
}

fn is_generic_non_character_hint(raw: &str) -> bool {
    let t = raw.trim();
    is_generic_single_hint_token(t)
        || !t
            .split(is_hint_delimiter)
            .map(str::trim)
            .any(|tok| !tok.is_empty() && !is_generic_single_hint_token(tok))
}

fn parse_tag_list_into(raw: &str, out: &mut BTreeSet<String>) {
    out.extend(
        raw.split([',', '，', ';', '；', '\n', '\r'])
            .map(|p| p.trim().to_lowercase())
            .filter(|s| !s.is_empty()),
    );
}

fn load_configured_extra_attribute_tags(
    conn: &Connection,
    request_ignore_tags: &[String],
) -> BTreeSet<String> {
    let mut extra = BTreeSet::new();
    if let Ok(env_raw) = std::env::var("CHARACTER_CLUSTER_ATTRIBUTE_TAGS") {
        parse_tag_list_into(&env_raw, &mut extra);
    }
    if let Some(val) = app_setting_str(conn, "character_cluster_attribute_tags") {
        parse_tag_list_into(&val, &mut extra);
    }
    extra.extend(
        request_ignore_tags
            .iter()
            .map(|t| t.trim().to_lowercase())
            .filter(|s| !s.is_empty()),
    );
    extra
}

fn format_not_in_tag_ids_clause(attr_tag_ids: &[i64]) -> String {
    if attr_tag_ids.is_empty() {
        "NOT EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id = i.id)".into()
    } else {
        let list = attr_tag_ids
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        format!("NOT EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id = i.id AND it.tag_id NOT IN ({list}))")
    }
}

fn load_attribute_tag_ids(
    conn: &Connection,
    artist_id: Option<i64>,
    extra_ignore_tags: &BTreeSet<String>,
) -> Result<Vec<i64>> {
    let sql = format!(
        "SELECT t.id, t.name, EXISTS (SELECT 1 FROM characters c WHERE c.name = t.name COLLATE NOCASE)
         FROM tags t {}",
        if artist_id.is_some() { "WHERE t.artist_id = ?1" } else { "" }
    );
    let rows = query_all_cached(
        conn,
        &sql,
        rusqlite::params_from_iter(artist_id.iter()),
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)? != 0,
            ))
        },
    )?;
    let mut ids: Vec<i64> = rows
        .into_iter()
        .filter(|(_, name, is_char)| {
            !is_char && is_non_character_attribute_tag(name, extra_ignore_tags)
        })
        .map(|(id, _, _)| id)
        .collect();
    ids.sort_unstable();
    Ok(ids)
}

fn first_graduated_item_in_tx(
    tx: &rusqlite::Transaction<'_>,
    item_ids: &[i64],
    extra_ignore_tags: &BTreeSet<String>,
) -> Result<Option<i64>> {
    let mut graduated = BTreeSet::new();
    for chunk in item_ids.chunks(250) {
        let sql = format!(
            "SELECT it.item_id, t.name,
                    EXISTS (SELECT 1 FROM characters c WHERE c.name = t.name COLLATE NOCASE)
             FROM item_tags it JOIN tags t ON t.id = it.tag_id WHERE it.item_id IN ({})",
            sql_placeholders(chunk.len())
        );
        for (item_id, name, is_char) in
            query_all(tx, &sql, rusqlite::params_from_iter(chunk), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)? != 0,
                ))
            })?
        {
            if is_char || !is_non_character_attribute_tag(&name, extra_ignore_tags) {
                graduated.insert(item_id);
            }
        }
    }
    Ok(item_ids.iter().copied().find(|id| graduated.contains(id)))
}

fn first_unavailable_item_in_tx(
    tx: &rusqlite::Transaction<'_>,
    artist_id: i64,
    item_ids: &[i64],
) -> Result<Option<i64>> {
    let mut present = BTreeSet::new();
    for chunk in item_ids.chunks(250) {
        let sql = format!(
            "SELECT id FROM items WHERE artist_id = ? AND COALESCE(missing, 0) = 0 AND id IN ({})",
            sql_placeholders(chunk.len())
        );
        let p = rusqlite::params_from_iter(std::iter::once(artist_id).chain(chunk.iter().copied()));
        present.extend(query_all(tx, &sql, p, |r| r.get::<_, i64>(0))?);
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
    file_mtime: i64,
    file_size: i64,
}

struct DiscoveredCluster {
    cluster_id: i64,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DiscoveryOrderMode {
    #[default]
    Id,
    FolderAligned,
}

impl DiscoveryOrderMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Id => "id",
            Self::FolderAligned => "folder_aligned",
        }
    }

    pub fn parse_opt(raw: Option<&str>) -> Result<Self> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(Self::Id),
            Some(s) if s.eq_ignore_ascii_case("id") => Ok(Self::Id),
            Some(s) if s.eq_ignore_ascii_case("folder_aligned") => Ok(Self::FolderAligned),
            Some(other) => bail!("invalid order_mode '{other}': expected 'id' or 'folder_aligned'"),
        }
    }
}

fn folder_aligned_soft_cap(limit: i64) -> i64 {
    limit.saturating_add(100).min(500).max(limit)
}

struct Discovery {
    artist_name: String,
    items: Vec<OrganizeItem>,
    vectors: Vec<Vec<f32>>,
    clusters: Vec<DiscoveredCluster>,
    clusters_omitted: usize,
    noise_count: usize,
    noise_item_ids: Vec<i64>,
    noise_items: Vec<DiscoveredNoiseItem>,
    noise_items_omitted: usize,
    prefilter_candidates: Vec<(i64, String, f32)>,
    pre_filtered_count: usize,
    embed_failed_count: usize,
    truncated: bool,
    order_mode: DiscoveryOrderMode,
    after_item_id: i64,
    after_folder: Option<String>,
    next_after_item_id: Option<i64>,
    next_after_folder: Option<String>,
    total_artist_unorganized: usize,
    cooled_skipped_count: usize,
}

struct UnorganizedBatch {
    items: Vec<OrganizeItem>,
    truncated: bool,
    next_after_item_id: Option<i64>,
    next_after_folder: Option<String>,
    total_artist_unorganized: usize,
    cooled_skipped_count: usize,
}

fn select_unorganized_items(
    conn: &Connection,
    artist_id: i64,
    after_item_id: i64,
    order_mode: DiscoveryOrderMode,
    after_folder: Option<&str>,
    extra_ignore_tags: &BTreeSet<String>,
    include_cooled: bool,
) -> Result<UnorganizedBatch> {
    let limit = discover_max_items();
    let attr_tag_ids = load_attribute_tag_ids(conn, Some(artist_id), extra_ignore_tags)?;
    let not_graduated_sql = format_not_in_tag_ids_clause(&attr_tag_ids);
    let filter_cooled = !include_cooled && table_exists(conn, "character_cluster_cooldowns");
    let now_iso = utc_now_iso();
    let base_uncooled = format!(
        "WHERE i.artist_id = ?1 AND i.missing = 0 AND i.is_archive = 0
           AND (i.media_type IN ('image', 'video') OR i.media_type = '') AND {not_graduated_sql}"
    );
    let (cooled_skipped_count, total_artist_unorganized) = if filter_cooled {
        let cond = "EXISTS (SELECT 1 FROM character_cluster_cooldowns cc WHERE cc.item_id = i.id AND cc.cooled_until > ?2)";
        let sql = format!(
            "SELECT COALESCE(SUM(CASE WHEN {cond} THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN NOT {cond} THEN 1 ELSE 0 END), 0)
             FROM items i {base_uncooled}"
        );
        let (c, u): (i64, i64) = conn.query_row(&sql, params![artist_id, now_iso], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        (c.max(0) as usize, u.max(0) as usize)
    } else {
        let total = query_i64(
            conn,
            &format!("SELECT COUNT(*) FROM items i {base_uncooled}"),
            params![artist_id],
        )?;
        (0, total.max(0) as usize)
    };

    let (mtime_expr, size_expr) = items_mtime_size_exprs(conn, "i.");
    let map_item = |r: &rusqlite::Row<'_>| {
        Ok(OrganizeItem {
            id: r.get(0)?,
            file_path: r.get(1)?,
            file_name: r.get(2)?,
            folder_name: r.get(3)?,
            media_type: r.get(4)?,
            content_hash: r.get(5)?,
            file_mtime: r.get(6)?,
            file_size: r.get(7)?,
        })
    };

    match order_mode {
        DiscoveryOrderMode::Id => {
            let cooldown_clause = if filter_cooled {
                "AND NOT EXISTS (SELECT 1 FROM character_cluster_cooldowns cc WHERE cc.item_id = i.id AND cc.cooled_until > ?4)"
            } else {
                ""
            };
            let batch_sql = format!(
                "SELECT i.id, i.file_path, i.file_name, COALESCE(i.folder_name, ''), i.media_type,
                        CASE WHEN i.hash_status = 'done' THEN COALESCE(i.content_hash, '') ELSE '' END,
                        {mtime_expr}, {size_expr}
                 FROM items i {base_uncooled} {cooldown_clause} AND i.id > ?2 ORDER BY i.id LIMIT ?3 + 1"
            );
            let mut bind: Vec<rusqlite::types::Value> =
                vec![artist_id.into(), after_item_id.into(), limit.into()];
            if filter_cooled {
                bind.push(now_iso.into());
            }
            let mut rows = query_all(
                conn,
                &batch_sql,
                rusqlite::params_from_iter(&bind),
                map_item,
            )?;
            let truncated = rows.len() as i64 > limit;
            if truncated {
                rows.truncate(limit as usize);
            }
            let next_after_item_id = truncated.then(|| rows.last().map(|r| r.id)).flatten();
            Ok(UnorganizedBatch {
                items: rows,
                truncated,
                next_after_item_id,
                next_after_folder: None,
                total_artist_unorganized,
                cooled_skipped_count,
            })
        }
        DiscoveryOrderMode::FolderAligned => {
            if after_folder.is_none() && after_item_id > 0 {
                bail!("after_folder is required when paginating folder_aligned mode with after_item_id > 0");
            }
            let soft_cap = folder_aligned_soft_cap(limit);
            let mut bind: Vec<rusqlite::types::Value> = vec![artist_id.into()];
            let mut extra_clauses = String::new();
            if filter_cooled {
                bind.push(now_iso.into());
                extra_clauses.push_str(&format!(
                    " AND NOT EXISTS (SELECT 1 FROM character_cluster_cooldowns cc WHERE cc.item_id = i.id AND cc.cooled_until > ?{})",
                    bind.len()
                ));
            }
            if let Some(af) = after_folder {
                let folder_idx = bind.len() + 1;
                let id_idx = bind.len() + 2;
                bind.push(af.to_string().into());
                bind.push(after_item_id.into());
                extra_clauses.push_str(&format!(
                    " AND (COALESCE(i.folder_name, '') > ?{folder_idx} OR (COALESCE(i.folder_name, '') = ?{folder_idx} AND i.id > ?{id_idx}))"
                ));
            }
            let limit_idx = bind.len() + 1;
            bind.push((soft_cap.saturating_add(1)).into());
            let batch_sql = format!(
                "SELECT i.id, i.file_path, i.file_name, COALESCE(i.folder_name, ''), i.media_type,
                        CASE WHEN i.hash_status = 'done' THEN COALESCE(i.content_hash, '') ELSE '' END,
                        {mtime_expr}, {size_expr}
                 FROM items i {base_uncooled}{extra_clauses}
                 ORDER BY COALESCE(i.folder_name, '') ASC, i.id ASC
                 LIMIT ?{limit_idx}"
            );
            let mut rows = query_all(
                conn,
                &batch_sql,
                rusqlite::params_from_iter(&bind),
                map_item,
            )?;
            let target_end = limit as usize;
            let mut truncated = false;
            if rows.len() > target_end {
                let boundary_folder = rows[target_end - 1].folder_name.as_str();
                let mut end = target_end;
                if !boundary_folder.is_empty() {
                    let mut scan = target_end;
                    while scan < rows.len() && rows[scan].folder_name == boundary_folder {
                        scan += 1;
                    }
                    if scan <= soft_cap as usize {
                        end = scan;
                    }
                }
                truncated = end < rows.len();
                rows.truncate(end);
            }
            let next_after_item_id = truncated.then(|| rows.last().map(|r| r.id)).flatten();
            let next_after_folder = truncated
                .then(|| rows.last().map(|r| r.folder_name.clone()))
                .flatten();
            Ok(UnorganizedBatch {
                items: rows,
                truncated,
                next_after_item_id,
                next_after_folder,
                total_artist_unorganized,
                cooled_skipped_count,
            })
        }
    }
}

fn parent_directory(file_path: &str) -> &str {
    file_path
        .rfind(['/', '\\'])
        .map_or("", |pos| &file_path[..pos])
}
fn normalize_dir_key(dir: &str) -> String {
    if dir.contains('\\') {
        dir.replace('\\', "/")
    } else {
        dir.into()
    }
}
fn file_stem(file_name: &str) -> &str {
    file_name
        .rfind('.')
        .filter(|&p| p > 0)
        .map_or(file_name, |p| &file_name[..p])
}
fn is_hint_delimiter(c: char) -> bool {
    c.is_whitespace() || HINT_DELIMITERS.contains(c)
}
fn is_numeric_or_date_only(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '-' | '_' | '.' | '/' | ' '))
}

fn extract_hint_tokens(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in source.split(is_hint_delimiter).map(str::trim) {
        if tok.is_empty() || is_numeric_or_date_only(tok) {
            continue;
        }
        for cand in std::iter::once(tok).chain(strip_date_prefix(tok)) {
            if cand.chars().count() >= 2 && !is_generic_single_hint_token(cand) {
                out.push(cand.into());
            }
        }
    }
    out
}

struct ArtistTextHintCache {
    txt_by_dir: HashMap<String, Vec<(String, String)>>,
    content_by_path: HashMap<String, Option<String>>,
}

impl ArtistTextHintCache {
    fn load(conn: &Connection, artist_id: i64) -> Result<Self> {
        let rows = query_all_cached(
            conn,
            "SELECT file_name, file_path FROM items
             WHERE artist_id = ?1 AND missing = 0 AND lower(file_name) LIKE '%.txt' ORDER BY id",
            params![artist_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )?;
        let mut txt_by_dir: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for (file_name, file_path) in rows {
            let dir = parent_directory(&file_path);
            if !dir.is_empty() {
                let entry = txt_by_dir.entry(normalize_dir_key(dir)).or_default();
                if entry.len() < HINT_TXT_PER_DIR_CAP {
                    entry.push((file_name, file_path));
                }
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
            .and_then(|p| read_text_head(&p, 1024));
        self.content_by_path
            .insert(txt_path.into(), content.clone());
        content
    }
}

fn push_hint(hints: &mut Vec<String>, seen: &mut BTreeSet<String>, val: &str) -> bool {
    let val = val.trim();
    if val.is_empty() || hints.len() >= HINT_TOTAL_CAP || !seen.insert(val.to_string()) {
        return false;
    }
    hints.push(val.to_string());
    true
}

fn text_hints_for_members_cached(
    roots: &MediaRoots,
    members: &[&OrganizeItem],
    txt_cache: &mut ArtistTextHintCache,
) -> Vec<String> {
    let (mut hints, mut seen) = (Vec::new(), BTreeSet::new());
    let mut dirs: Vec<String> = members
        .iter()
        .map(|i| parent_directory(&i.file_path))
        .filter(|d| !d.is_empty())
        .map(normalize_dir_key)
        .collect();
    dirs.sort();
    dirs.dedup();

    for src in members.iter().map(|i| i.folder_name.as_str()).chain(
        members
            .iter()
            .take(HINT_STEM_CAP)
            .map(|i| file_stem(&i.file_name)),
    ) {
        if !is_generic_non_character_hint(src) {
            push_hint(&mut hints, &mut seen, src);
        }
    }

    let mut token_count = 0usize;
    'tokens: for src in members
        .iter()
        .map(|i| i.folder_name.as_str())
        .chain(members.iter().map(|i| file_stem(&i.file_name)))
    {
        for tok in extract_hint_tokens(src) {
            if tok != src && push_hint(&mut hints, &mut seen, &tok) {
                token_count += 1;
            }
            if token_count >= HINT_TOKEN_CAP || hints.len() >= HINT_TOTAL_CAP {
                break 'tokens;
            }
        }
    }

    let mut txt_files_read = 0usize;
    'dirs: for dir in dirs.iter().take(HINT_TXT_DIRS_CAP) {
        let Some(rows) = txt_cache.txt_by_dir.get(dir.as_str()).cloned() else {
            continue;
        };
        for (txt_name, txt_path) in rows {
            let txt_stem = file_stem(&txt_name);
            if !is_generic_non_character_hint(txt_stem) {
                push_hint(&mut hints, &mut seen, txt_stem);
            }
            if txt_files_read < HINT_TXT_CONTENT_FILES_CAP {
                if let Some(content) = txt_cache.read_head(roots, &txt_path) {
                    txt_files_read += 1;
                    if !is_generic_non_character_hint(&content) {
                        push_hint(&mut hints, &mut seen, &content);
                    }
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
    let mut buf = Vec::with_capacity(max_bytes);
    std::fs::File::open(path)
        .ok()?
        .take(max_bytes as u64)
        .read_to_end(&mut buf)
        .ok()?;
    let text = String::from_utf8_lossy(&buf);
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.chars().take(HINT_TXT_CONTENT_CAP_CHARS).collect())
}

fn round4(v: f32) -> f32 {
    (v * 10000.0).round() / 10000.0
}
fn preview_url(item_id: i64, max_edge: u32) -> String {
    format!("/api/file/preview?item_id={item_id}&max_edge={max_edge}")
}

fn ccip_hint_from_top2(top1: Option<(f32, &str)>, second: Option<f32>) -> Option<Value> {
    let (top, char_name) = top1.filter(|(s, _)| *s >= CCIP_MEDIUM_THRESHOLD)?;
    Some(json!({
        "character_name": char_name, "score": round4(top),
        "second_score": second.map(round4), "gap": round4(top - second.unwrap_or(0.0)),
        "strong_match": prefilter_hit(top, second),
    }))
}

fn cluster_json(c: &DiscoveredCluster) -> Value {
    let mut samples = vec![json!({
        "item_id": c.medoid, "role": "medoid",
        "preview_url": preview_url(c.medoid, REPRESENTATIVE_PREVIEW_MAX_EDGE),
    })];
    if let Some(diverse) = c.diverse {
        samples.push(json!({
            "item_id": diverse, "role": "diverse",
            "preview_url": preview_url(diverse, REPRESENTATIVE_PREVIEW_MAX_EDGE),
        }));
    }
    json!({
        "cluster_id": c.cluster_id, "size": c.members.len(),
        "mean_similarity": (c.mean_similarity * 1000.0).round() / 1000.0,
        "is_all_duplicates": c.is_all_duplicates,
        "text_hints": c.text_hints, "ccip_hint": c.ccip_hint,
        "representative_samples": samples, "item_ids": c.members,
    })
}

fn noise_item_json(n: &DiscoveredNoiseItem) -> Value {
    json!({
        "item_id": n.item_id, "file_name": n.file_name, "folder_name": n.folder_name,
        "preview_url": preview_url(n.item_id, REPRESENTATIVE_PREVIEW_MAX_EDGE),
        "text_hints": n.text_hints, "ccip_hint": n.ccip_hint,
    })
}

struct CommitHintScope {
    cluster_ids: BTreeSet<i64>,
    noise_item_ids: BTreeSet<i64>,
}

struct DiscoveryOptions<'a> {
    min_similarity: f32,
    max_clusters: Option<usize>,
    apply_silent_tags: bool,
    order_mode: DiscoveryOrderMode,
    after_item_id: i64,
    after_folder: Option<&'a str>,
    extra_ignore_tags: &'a BTreeSet<String>,
    commit_scope: Option<&'a CommitHintScope>,
    include_cooled: bool,
}

fn run_discovery(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    opts: &DiscoveryOptions<'_>,
) -> Result<Discovery> {
    let artist_name: String = query_opt_val(
        conn,
        "SELECT name FROM artists WHERE id = ?",
        params![artist_id],
    )?
    .ok_or_else(|| anyhow!("artist not found"))?;
    let batch = select_unorganized_items(
        conn,
        artist_id,
        opts.after_item_id,
        opts.order_mode,
        opts.after_folder,
        opts.extra_ignore_tags,
        opts.include_cooled,
    )?;
    let model_key = embedding_model_cache_key();
    let selected_ids: Vec<i64> = batch.items.iter().map(|i| i.id).collect();
    let item_cache_map = open_embeddings_store()
        .and_then(|s| s.get_item_embeddings_batch(&selected_ids, &model_key).ok())
        .unwrap_or_default();
    let hashes: Vec<&str> = batch
        .items
        .iter()
        .map(|i| i.content_hash.as_str())
        .filter(|h| !h.is_empty())
        .collect();
    let mut db_cached = load_cached_item_embeddings_batch(conn, &hashes);
    let mut resolved: Vec<Option<(OrganizeItem, Vec<f32>)>> =
        (0..batch.items.len()).map(|_| None).collect();
    let (mut to_persist, mut embed_failed_count) = (Vec::new(), 0usize);
    let mut uncached_leaders: Vec<(usize, OrganizeItem)> = Vec::new();
    let mut uncached_hash_leader: HashMap<String, usize> = HashMap::new();
    let mut uncached_followers: HashMap<usize, Vec<(usize, OrganizeItem)>> = HashMap::new();

    for (idx, item) in batch.items.into_iter().enumerate() {
        if let Some(c) = item_cache_map.get(&item.id).filter(|c| {
            c.file_mtime == item.file_mtime
                && c.file_size == item.file_size
                && c.vector.len() == CCIP_EMBEDDING_DIM
        }) {
            resolved[idx] = Some((item, c.vector.clone()));
            continue;
        }
        if let Some(vec) = (!item.content_hash.is_empty())
            .then(|| db_cached.get(&item.content_hash))
            .flatten()
        {
            to_persist.push((item.id, vec.clone(), item.file_mtime, item.file_size, None));
            resolved[idx] = Some((item, vec.clone()));
            continue;
        }
        if !item.content_hash.is_empty() {
            if let Some(&leader_pos) = uncached_hash_leader.get(&item.content_hash) {
                uncached_followers
                    .entry(leader_pos)
                    .or_default()
                    .push((idx, item));
                continue;
            }
            uncached_hash_leader.insert(item.content_hash.clone(), uncached_leaders.len());
        }
        uncached_leaders.push((idx, item));
    }

    if !uncached_leaders.is_empty() {
        let inputs: Vec<(i64, &str, &str)> = uncached_leaders
            .iter()
            .map(|(_, item)| (item.id, item.file_path.as_str(), item.media_type.as_str()))
            .collect();
        let mut results_iter = embed_candidates_batch_with_roots(roots, &inputs).into_iter();
        for (leader_pos, (idx, item)) in uncached_leaders.into_iter().enumerate() {
            let followers = uncached_followers.remove(&leader_pos).unwrap_or_default();
            match results_iter.next() {
                Some(Ok(vec)) if vec.len() == CCIP_EMBEDDING_DIM => {
                    let h = (!item.content_hash.is_empty()).then(|| {
                        db_cached.insert(item.content_hash.clone(), vec.clone());
                        item.content_hash.clone()
                    });
                    for (f_idx, f_item) in followers {
                        to_persist.push((
                            f_item.id,
                            vec.clone(),
                            f_item.file_mtime,
                            f_item.file_size,
                            None,
                        ));
                        resolved[f_idx] = Some((f_item, vec.clone()));
                    }
                    to_persist.push((item.id, vec.clone(), item.file_mtime, item.file_size, h));
                    resolved[idx] = Some((item, vec));
                }
                _ => embed_failed_count += 1 + followers.len(),
            }
        }
    }
    let mut embedded: Vec<(OrganizeItem, Vec<f32>)> = resolved.into_iter().flatten().collect();
    let writable = !conn.is_readonly(rusqlite::MAIN_DB).unwrap_or(false);
    if !to_persist.is_empty() && writable {
        if let Ok(mut store) = MlEmbeddingsStore::open_default() {
            let _ = store.upsert_batch_with_hashes(&model_key, &to_persist);
        }
    }

    // Stage 1: pre-filter against verified library (skipped during commit re-discovery).
    let (mut prefilter_candidates, mut stage1_rankings) = (Vec::new(), HashMap::new());
    if opts.commit_scope.is_none() {
        let refs = load_index_vectors(conn)?;
        if !refs.is_empty() {
            stage1_rankings.reserve(embedded.len());
            for (item, vector) in &embedded {
                let (top1, second) = rank_characters_top2(vector, &refs);
                if let Some((top, name)) = top1 {
                    if prefilter_hit(top, second) {
                        prefilter_candidates.push((item.id, name.to_string(), top));
                    }
                    stage1_rankings.insert(item.id, (top, name.to_string(), second));
                }
            }
        }
    }
    let mut pre_filtered_count = 0usize;
    if opts.apply_silent_tags && writable && !prefilter_candidates.is_empty() {
        let (eligible, excluded) = in_immediate_tx(conn, |tx| {
            let (mut eligible, mut excluded) = (Vec::new(), BTreeSet::new());
            for (item_id, name, score) in &prefilter_candidates {
                if check_items_eligible_in_tx(tx, artist_id, &[*item_id], opts.extra_ignore_tags)?
                    .is_some()
                {
                    excluded.insert(*item_id);
                } else {
                    eligible.push((*item_id, name.clone(), *score));
                }
            }
            let mut ids_by_tag: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
            for (item_id, name, _) in &eligible {
                ids_by_tag
                    .entry(get_or_create_tag(tx, artist_id, name)?)
                    .or_default()
                    .push(*item_id);
                excluded.insert(*item_id);
            }
            for (tag_id, ids) in &ids_by_tag {
                let res = crate::tags_write::update_item_tags_in_tx(tx, ids, &[*tag_id], "add")?;
                excluded.extend(json_i64_vec(&res, "changed_item_ids"));
            }
            Ok((eligible, excluded))
        })?;
        pre_filtered_count = eligible.len();
        prefilter_candidates = eligible;
        embedded.retain(|(item, _)| !excluded.contains(&item.id));
    }

    // Stage 2/3 over remaining unorganized items.
    let (items, vectors): (Vec<OrganizeItem>, Vec<Vec<f32>>) = embedded.into_iter().unzip();
    let result = cluster_unorganized(&vectors, opts.min_similarity)?;
    let noise_count = result.noise.len();
    let noise_item_ids: Vec<i64> = result.noise.iter().map(|&i| items[i].id).collect();
    let mut txt_cache = ArtistTextHintCache::load(conn, artist_id)?;
    let lookup_hint = |id: i64| {
        opts.commit_scope.is_none().then(|| {
            stage1_rankings
                .get(&id)
                .and_then(|(top, name, sec)| ccip_hint_from_top2(Some((*top, name.as_str())), *sec))
        })?
    };

    let noise_cap = opts
        .max_clusters
        .unwrap_or(NOISE_ITEMS_PREVIEW_CAP)
        .min(NOISE_ITEMS_PREVIEW_CAP);
    let noise_items: Vec<DiscoveredNoiseItem> = result
        .noise
        .iter()
        .copied()
        .filter(|&i| {
            opts.commit_scope
                .is_none_or(|s| s.noise_item_ids.contains(&items[i].id))
        })
        .take(if opts.commit_scope.is_some() {
            usize::MAX
        } else {
            noise_cap
        })
        .map(|idx| {
            let item = &items[idx];
            DiscoveredNoiseItem {
                item_id: item.id,
                file_name: item.file_name.clone(),
                folder_name: item.folder_name.clone(),
                text_hints: text_hints_for_members_cached(roots, &[item], &mut txt_cache),
                ccip_hint: lookup_hint(item.id),
            }
        })
        .collect();
    let noise_items_omitted = if opts.commit_scope.is_some() {
        0
    } else {
        noise_count.saturating_sub(noise_items.len())
    };

    let cluster_limit = opts
        .max_clusters
        .map_or(result.clusters.len(), |c| c.min(result.clusters.len()));
    let clusters_omitted = result.clusters.len().saturating_sub(cluster_limit);
    let clusters = result.clusters[..cluster_limit]
        .iter()
        .map(|c| {
            let mut members: Vec<i64> = c.members.iter().map(|&i| items[i].id).collect();
            members.sort_unstable();
            let cluster_id = members[0];
            let text_hints = if opts
                .commit_scope
                .is_none_or(|s| s.cluster_ids.contains(&cluster_id))
            {
                let m: Vec<&OrganizeItem> = c.members.iter().map(|&i| &items[i]).collect();
                text_hints_for_members_cached(roots, &m, &mut txt_cache)
            } else {
                Vec::new()
            };
            let medoid = items[c.medoid].id;
            DiscoveredCluster {
                cluster_id,
                members,
                medoid,
                diverse: c.diverse.map(|i| items[i].id),
                mean_similarity: c.mean_similarity,
                is_all_duplicates: c.is_all_duplicates,
                text_hints,
                ccip_hint: lookup_hint(medoid),
            }
        })
        .collect();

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
        truncated: batch.truncated,
        order_mode: opts.order_mode,
        after_item_id: opts.after_item_id,
        after_folder: opts.after_folder.map(str::to_string),
        next_after_item_id: batch.next_after_item_id,
        next_after_folder: batch.next_after_folder,
        total_artist_unorganized: batch.total_artist_unorganized,
        cooled_skipped_count: batch.cooled_skipped_count,
    })
}

pub fn discover_character_clusters(
    c: &Connection,
    r: &MediaRoots,
    id: i64,
    min_s: Option<f32>,
    max_c: Option<usize>,
) -> Result<Value> {
    discover_character_clusters_full(c, r, id, min_s, max_c, None, &[], false)
}

pub fn discover_character_clusters_with_options(
    c: &Connection,
    r: &MediaRoots,
    id: i64,
    min_s: Option<f32>,
    max_c: Option<usize>,
    after: Option<i64>,
    ign: &[String],
) -> Result<Value> {
    discover_character_clusters_full(c, r, id, min_s, max_c, after, ign, false)
}

#[allow(clippy::too_many_arguments)]
pub fn discover_character_clusters_full(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    min_similarity: Option<f32>,
    max_clusters: Option<usize>,
    after_item_id: Option<i64>,
    ignore_tags: &[String],
    include_cooled: bool,
) -> Result<Value> {
    discover_character_clusters_v2(
        conn,
        roots,
        artist_id,
        min_similarity,
        max_clusters,
        None,
        after_item_id,
        None,
        ignore_tags,
        include_cooled,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn discover_character_clusters_v2(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    min_similarity: Option<f32>,
    max_clusters: Option<usize>,
    order_mode: Option<&str>,
    after_item_id: Option<i64>,
    after_folder: Option<&str>,
    ignore_tags: &[String],
    include_cooled: bool,
) -> Result<Value> {
    let min_similarity = min_similarity.unwrap_or(DEFAULT_MIN_SIMILARITY);
    if !(0.0..=1.0).contains(&min_similarity) {
        bail!("min_similarity must be within 0.0..=1.0");
    }
    let parsed_order_mode = DiscoveryOrderMode::parse_opt(order_mode)?;
    let extra_ignore_tags = load_configured_extra_attribute_tags(conn, ignore_tags);
    let silent = silent_prefilter_enabled();
    let d = run_discovery(
        conn,
        roots,
        artist_id,
        &DiscoveryOptions {
            min_similarity,
            max_clusters,
            apply_silent_tags: silent,
            order_mode: parsed_order_mode,
            after_item_id: after_item_id.unwrap_or(0).max(0),
            after_folder,
            extra_ignore_tags: &extra_ignore_tags,
            commit_scope: None,
            include_cooled,
        },
    )?;
    let prefilter_json: Vec<Value> = d
        .prefilter_candidates
        .iter()
        .map(|(item_id, name, score)| json!({"item_id": item_id, "character_name": name, "score": round4(*score)}))
        .collect();
    Ok(json!({
        "artist_id": artist_id, "artist_name": d.artist_name, "min_similarity": min_similarity,
        "order_mode": d.order_mode.as_str(),
        "after_item_id": d.after_item_id, "next_after_item_id": d.next_after_item_id,
        "after_folder": d.after_folder, "next_after_folder": d.next_after_folder,
        "total_artist_unorganized": d.total_artist_unorganized,
        "cooled_skipped_count": d.cooled_skipped_count, "include_cooled": include_cooled,
        "silent_tagging_enabled": silent,
        "pre_filter_candidates_count": d.prefilter_candidates.len(),
        "prefilter_candidates": prefilter_json, "pre_filtered_count": d.pre_filtered_count,
        "total_unorganized_items": d.items.len(), "embed_failed_count": d.embed_failed_count,
        "unclustered_noise_count": d.noise_count, "noise_item_ids": d.noise_item_ids,
        "noise_items": d.noise_items.iter().map(noise_item_json).collect::<Vec<_>>(),
        "noise_items_omitted": d.noise_items_omitted, "truncated": d.truncated,
        "clusters_omitted": d.clusters_omitted,
        "clusters": d.clusters.iter().map(cluster_json).collect::<Vec<_>>(),
    }))
}

/// Pure-SQLite backlog summary of artists with unorganized image/video items.
pub fn cluster_backlog_summary(
    conn: &Connection,
    limit: Option<usize>,
    ignore_tags: &[String],
) -> Result<Value> {
    cluster_backlog_summary_with_options(conn, limit, ignore_tags, false)
}

pub fn cluster_backlog_summary_with_options(
    conn: &Connection,
    limit: Option<usize>,
    ignore_tags: &[String],
    include_cooled: bool,
) -> Result<Value> {
    let limit = limit
        .unwrap_or(BACKLOG_DEFAULT_LIMIT)
        .clamp(1, BACKLOG_MAX_LIMIT);
    let extra_ignore_tags = load_configured_extra_attribute_tags(conn, ignore_tags);
    let attr_tag_ids = load_attribute_tag_ids(conn, None, &extra_ignore_tags)?;
    let (has_embeddings, has_cooldowns) = (
        table_exists(conn, "ccip_item_embeddings"),
        table_exists(conn, "character_cluster_cooldowns"),
    );
    let filter_cooled = !include_cooled && has_cooldowns;
    let not_graduated_sql = format_not_in_tag_ids_clause(&attr_tag_ids);
    let (model_key, now_iso) = (embedding_model_cache_key(), utc_now_iso());

    let cooled_items_count = has_cooldowns
        .then(|| {
            query_i64(
                conn,
                "SELECT COUNT(*) FROM character_cluster_cooldowns WHERE cooled_until > ?1",
                params![now_iso],
            )
            .ok()
        })
        .flatten()
        .unwrap_or(0)
        .max(0) as usize;
    let cache_item_ids: HashSet<i64> = open_embeddings_store()
        .and_then(|s| s.cached_item_fingerprints(&model_key).ok())
        .map(|m| m.into_keys().collect())
        .unwrap_or_default();

    let cooldown_clause = if filter_cooled {
        "AND NOT EXISTS (SELECT 1 FROM character_cluster_cooldowns cc WHERE cc.item_id = i.id AND cc.cooled_until > ?)"
    } else {
        ""
    };
    let legacy_expr = if has_embeddings {
        "CASE WHEN i.hash_status = 'done' AND COALESCE(i.content_hash, '') != ''
              AND EXISTS (SELECT 1 FROM ccip_item_embeddings e WHERE e.content_hash = i.content_hash AND e.model_key = ?)
              THEN 1 ELSE 0 END"
    } else {
        "0"
    };
    let sql = format!(
        "SELECT a.id, a.name, i.id, {legacy_expr}
         FROM items i JOIN artists a ON a.id = i.artist_id
         WHERE i.missing = 0 AND i.is_archive = 0
           AND (i.media_type IN ('image', 'video') OR i.media_type = '')
           AND {not_graduated_sql} {cooldown_clause}"
    );
    let mut bind: Vec<rusqlite::types::Value> = Vec::new();
    if has_embeddings {
        bind.push(model_key.into());
    }
    if filter_cooled {
        bind.push(now_iso.into());
    }
    let mut by_artist: HashMap<i64, (String, usize, usize)> = HashMap::new();
    for (aid, aname, item_id, legacy_hit) in
        query_all(conn, &sql, rusqlite::params_from_iter(&bind), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?
    {
        let e = by_artist.entry(aid).or_insert_with(|| (aname, 0, 0));
        e.1 += 1;
        e.2 += usize::from(legacy_hit != 0 || cache_item_ids.contains(&item_id));
    }
    let mut rows: Vec<_> = by_artist
        .into_iter()
        .map(|(id, (n, u, c))| (id, n, u, c))
        .collect();
    rows.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));

    let total_artists_with_backlog = rows.len();
    let total_unorganized_items: usize = rows.iter().map(|r| r.2).sum();
    let artists: Vec<Value> = rows
        .into_iter()
        .take(limit)
        .map(|(id, name, unorg, cached)| {
            json!({ "artist_id": id, "artist_name": name, "unorganized_count": unorg, "cached_embeddings_count": cached })
        })
        .collect();
    Ok(json!({
        "total_artists_with_backlog": total_artists_with_backlog,
        "total_unorganized_items": total_unorganized_items,
        "cooled_items_count": cooled_items_count,
        "include_cooled": include_cooled, "limit": limit, "artists": artists,
    }))
}

fn get_or_create_tag(conn: &Connection, artist_id: i64, name: &str) -> Result<i64> {
    if let Some(id) = query_opt_val(
        conn,
        "SELECT id FROM tags WHERE artist_id = ? AND name = ?",
        params![artist_id, name],
    )? {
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
    let existing = query_opt(
        conn,
        "SELECT id, name, series FROM characters WHERE name = ?1 COLLATE NOCASE
         ORDER BY (name = ?1) DESC, id ASC LIMIT 1",
        params![name],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        },
    )?;
    match existing {
        Some((id, canonical_name, stored_series)) => {
            if let Some(s) = series
                .filter(|s| !s.is_empty() && stored_series.as_deref().is_none_or(str::is_empty))
            {
                conn.execute(
                    "UPDATE characters SET series = ? WHERE id = ?",
                    params![s, id],
                )?;
            }
            Ok((id, canonical_name))
        }
        None => {
            conn.execute(
                "INSERT INTO characters (name, series) VALUES (?, ?)",
                params![name, series],
            )?;
            Ok((conn.last_insert_rowid(), name.into()))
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
struct CommonDecision {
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
    order_mode: Option<String>,
    #[serde(default)]
    after_item_id: Option<i64>,
    #[serde(default)]
    after_folder: Option<String>,
    #[serde(default)]
    cooldown_days: Option<i64>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(serde::Deserialize)]
struct ClusterDecision {
    cluster_id: i64,
    #[serde(default)]
    item_ids: Vec<i64>,
    #[serde(default)]
    enroll_prototypes: Vec<i64>,
    #[serde(flatten)]
    common: CommonDecision,
}

#[derive(serde::Deserialize)]
struct NoiseDecision {
    item_id: i64,
    #[serde(flatten)]
    common: CommonDecision,
}

#[derive(serde::Serialize)]
struct CommonOutcome {
    status: &'static str,
    reason: String,
    tagged_item_ids: Vec<i64>,
    enrolled_reference_ids: Vec<i64>,
    enroll_verified: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cooled_item_ids: Vec<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cooled_until: Option<String>,
}

impl CommonOutcome {
    fn applied() -> Self {
        Self {
            status: "applied",
            reason: String::new(),
            tagged_item_ids: Vec::new(),
            enrolled_reference_ids: Vec::new(),
            enroll_verified: None,
            cooled_item_ids: Vec::new(),
            cooled_until: None,
        }
    }
    fn rejected(reason: impl Into<String>) -> Self {
        Self {
            status: "rejected",
            reason: reason.into(),
            ..Self::applied()
        }
    }
    fn into_json(self, id_key: &str, id: i64) -> Result<Value> {
        let mut v = json!({ id_key: id });
        extend_json_object(&mut v, serde_json::to_value(self)?);
        Ok(v)
    }
}

fn is_valid_matched_text_hint(hint: &str, text_hints: &[String]) -> bool {
    let norm = hint.trim();
    !is_generic_non_character_hint(norm)
        && text_hints
            .iter()
            .any(|h| h.trim().to_lowercase() == norm.to_lowercase())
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
    let mut item_is_video = HashMap::with_capacity(enroll_items.len());
    for &(item_id, _) in enroll_items {
        let state = query_opt(
            tx,
            "SELECT COALESCE(media_type, 'image') = 'video', artist_id, COALESCE(missing, 0) != 0 FROM items WHERE id = ?",
            params![item_id],
            |r| Ok((r.get::<_, bool>(0)?, r.get::<_, i64>(1)?, r.get::<_, bool>(2)?)),
        )?;
        match state {
            Some((is_video, row_aid, false)) if row_aid == artist_id => {
                item_is_video.insert(item_id, is_video);
            }
            _ => return Ok(EnrollPrototypesOutcome::UnavailableItem(item_id)),
        }
    }
    let vector_by_item: HashMap<i64, &Vec<f32>> = discovery
        .items
        .iter()
        .zip(&discovery.vectors)
        .map(|(i, v)| (i.id, v))
        .collect();
    let mut enrolled_ids = Vec::new();
    for &(item_id, role) in enroll_items {
        let already = query_opt(
            tx,
            "SELECT id, COALESCE(verified, 1) FROM character_references
             WHERE character_id = ? AND item_id = ? AND source_type = 'cluster_verified'",
            params![character_id, item_id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )?;
        if let Some((existing_id, existing_verified)) = already {
            if verified == 1 && existing_verified == 0 {
                tx.execute(
                    "UPDATE character_references SET verified = 1, prototype_role = ?1, embedding_updated_at = ?2 WHERE id = ?3",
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
        let ts = now_epoch();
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
                ts,
                repo,
                variant,
                file,
                ts,
                role,
                verified
            ],
        )?;
        enrolled_ids.push(tx.last_insert_rowid());
    }
    Ok(EnrollPrototypesOutcome::Enrolled(enrolled_ids))
}

struct DecisionTarget<'a> {
    item_ids: &'a [i64],
    cooldown_key: &'a str,
    enroll_items: &'a [(i64, &'static str)],
}

fn check_items_eligible_in_tx(
    tx: &rusqlite::Transaction<'_>,
    artist_id: i64,
    item_ids: &[i64],
    extra_ignore_tags: &BTreeSet<String>,
) -> Result<Option<CommonOutcome>> {
    if let Some(id) = first_unavailable_item_in_tx(tx, artist_id, item_ids)? {
        return Ok(Some(CommonOutcome::rejected(format!(
            "item_not_available:{id}"
        ))));
    }
    if let Some(id) = first_graduated_item_in_tx(tx, item_ids, extra_ignore_tags)? {
        return Ok(Some(CommonOutcome::rejected(format!(
            "item_already_organized:{id}"
        ))));
    }
    Ok(None)
}

/// Shared RFC chapter 5.2 verdict, tagging, anti-poisoning gate, and enrollment logic.
fn apply_verdict_and_enroll_in_tx(
    tx: &rusqlite::Transaction<'_>,
    discovery: &Discovery,
    artist_id: i64,
    common: &CommonDecision,
    target: &DecisionTarget<'_>,
    load_text_hints: impl FnOnce() -> Result<Vec<String>>,
) -> Result<CommonOutcome> {
    if is_dismiss_verdict(&common.verdict) {
        let def_reason = if common.verdict == "UNKNOWN_CLUSTER" {
            "UNKNOWN_CLUSTER"
        } else {
            "dismiss"
        };
        let reason = trim_non_empty(common.reason.as_deref()).unwrap_or_else(|| def_reason.into());
        let cooled_until = record_cluster_cooldowns_in_tx(
            tx,
            artist_id,
            target.item_ids,
            Some(target.cooldown_key),
            &reason,
            configured_cluster_cooldown_days(tx, common.cooldown_days),
        )?;
        return Ok(CommonOutcome {
            status: "skipped",
            reason,
            cooled_item_ids: target.item_ids.to_vec(),
            cooled_until: Some(cooled_until),
            ..CommonOutcome::applied()
        });
    }
    if !matches!(
        common.verdict.as_str(),
        "ORIGINAL_CHARACTER" | "CONFIRMED_CANON"
    ) {
        return Ok(CommonOutcome::rejected(format!(
            "invalid_verdict:{}",
            common.verdict
        )));
    }
    let (mut seen, mut names) = (BTreeSet::new(), Vec::new());
    for ch in &common.characters {
        let name = ch.name.trim().to_string();
        if !name.is_empty() && names.len() < 8 && seen.insert(name.clone()) {
            names.push((name, trim_non_empty(ch.series.as_deref())));
        }
    }
    if names.is_empty() {
        return Ok(CommonOutcome::rejected("missing_characters"));
    }

    let mut outcome = CommonOutcome::applied();
    let (mut tag_ids, mut primary_char_id) = (Vec::new(), None);
    for (idx, (name, series)) in names.iter().enumerate() {
        let tag_name = if common.verdict != "ORIGINAL_CHARACTER" {
            let (cid, canonical) = get_or_create_character(tx, name, series.as_deref())?;
            if idx == 0 {
                primary_char_id = Some(cid);
            }
            canonical
        } else {
            name.clone()
        };
        let tag_id = get_or_create_tag(tx, artist_id, &tag_name)?;
        if !tag_ids.contains(&tag_id) {
            tag_ids.push(tag_id);
        }
    }
    let tagged = crate::tags_write::update_item_tags_in_tx(tx, target.item_ids, &tag_ids, "add")?;
    outcome.tagged_item_ids = json_i64_vec(&tagged, "changed_item_ids");

    if common.verdict == "ORIGINAL_CHARACTER" {
        outcome.enroll_verified = Some(false);
        return Ok(outcome);
    }
    if common.is_multi_character_shot || names.len() > 1 {
        outcome.enroll_verified = Some(false);
        outcome.reason = "multi_character_shot".into();
        return Ok(outcome);
    }
    let text_hints = load_text_hints()?;
    let hint_ok = common
        .matched_text_hint
        .as_deref()
        .is_some_and(|h| is_valid_matched_text_hint(h, &text_hints));
    let verified = if hint_ok {
        outcome.enroll_verified = Some(true);
        1
    } else {
        outcome.status = "needs_review";
        outcome.reason = "hint_mismatch".into();
        outcome.enroll_verified = Some(false);
        0
    };
    let character_id = match primary_char_id {
        Some(id) => id,
        None => get_or_create_character(tx, &names[0].0, names[0].1.as_deref())?.0,
    };
    match enroll_prototypes_in_tx(
        tx,
        discovery,
        artist_id,
        character_id,
        target.enroll_items,
        verified,
    )? {
        EnrollPrototypesOutcome::Enrolled(ids) => outcome.enrolled_reference_ids = ids,
        EnrollPrototypesOutcome::UnavailableItem(item_id) => {
            outcome.status = "rejected";
            outcome.reason = format!("item_not_available:{item_id}");
            outcome.enroll_verified = Some(false);
        }
    }
    Ok(outcome)
}

fn process_decision(
    tx: &rusqlite::Transaction<'_>,
    discovery: &Discovery,
    artist_id: i64,
    decision: &ClusterDecision,
    extra_ignore_tags: &BTreeSet<String>,
) -> Result<CommonOutcome> {
    let Some(cluster) = discovery
        .clusters
        .iter()
        .find(|c| c.cluster_id == decision.cluster_id)
    else {
        return Ok(CommonOutcome::rejected("cluster_not_found"));
    };
    if decision.item_ids.is_empty() {
        return Ok(CommonOutcome::rejected("empty_item_ids"));
    }
    let member_set: BTreeSet<i64> = cluster.members.iter().copied().collect();
    if let Some(offending) = decision.item_ids.iter().find(|id| !member_set.contains(id)) {
        return Ok(CommonOutcome::rejected(format!(
            "item_set_changed:{offending}"
        )));
    }
    if let Some(rej) =
        check_items_eligible_in_tx(tx, artist_id, &decision.item_ids, extra_ignore_tags)?
    {
        return Ok(rej);
    }
    let decision_item_set: BTreeSet<i64> = decision.item_ids.iter().copied().collect();
    let mut enroll_items = Vec::new();
    if decision.common.verdict == "CONFIRMED_CANON" && !decision.common.is_multi_character_shot {
        let allowed: Vec<(i64, &'static str)> = std::iter::once((cluster.medoid, "medoid"))
            .chain(cluster.diverse.iter().map(|&d| (d, "diverse")))
            .collect();
        let requested = if decision.enroll_prototypes.is_empty() {
            allowed
                .iter()
                .map(|&(id, _)| id)
                .filter(|id| decision_item_set.contains(id))
                .collect()
        } else {
            decision.enroll_prototypes.clone()
        };
        for item_id in requested {
            let Some(&(_, role)) = allowed
                .iter()
                .find(|&&(id, _)| id == item_id && decision_item_set.contains(&id))
            else {
                return Ok(CommonOutcome::rejected(format!(
                    "invalid_enroll_prototype:{item_id}"
                )));
            };
            if !enroll_items.iter().any(|&(id, _)| id == item_id) {
                enroll_items.push((item_id, role));
            }
        }
    }
    let key = format!("artist:{artist_id}:cluster:{}", decision.cluster_id);
    apply_verdict_and_enroll_in_tx(
        tx,
        discovery,
        artist_id,
        &decision.common,
        &DecisionTarget {
            item_ids: &decision.item_ids,
            cooldown_key: &key,
            enroll_items: &enroll_items,
        },
        || Ok(cluster.text_hints.clone()),
    )
}

fn process_noise_decision(
    tx: &rusqlite::Transaction<'_>,
    roots: &MediaRoots,
    discovery: &Discovery,
    artist_id: i64,
    decision: &NoiseDecision,
    extra_ignore_tags: &BTreeSet<String>,
) -> Result<CommonOutcome> {
    if !discovery.noise_item_ids.contains(&decision.item_id) {
        return Ok(CommonOutcome::rejected("noise_item_not_found"));
    }
    if let Some(rej) =
        check_items_eligible_in_tx(tx, artist_id, &[decision.item_id], extra_ignore_tags)?
    {
        return Ok(rej);
    }
    let key = format!("artist:{artist_id}:noise:{}", decision.item_id);
    apply_verdict_and_enroll_in_tx(
        tx,
        discovery,
        artist_id,
        &decision.common,
        &DecisionTarget {
            item_ids: &[decision.item_id],
            cooldown_key: &key,
            enroll_items: &[(decision.item_id, "medoid")],
        },
        || {
            if let Some(c) = discovery
                .noise_items
                .iter()
                .find(|n| n.item_id == decision.item_id)
            {
                return Ok(c.text_hints.clone());
            }
            if let Some(item) = discovery.items.iter().find(|i| i.id == decision.item_id) {
                let mut cache = ArtistTextHintCache::load(tx, artist_id)?;
                return Ok(text_hints_for_members_cached(roots, &[item], &mut cache));
            }
            Ok(Vec::new())
        },
    )
}

pub fn commit_cluster_decisions(
    c: &Connection,
    r: &MediaRoots,
    id: i64,
    d: &[Value],
) -> Result<Value> {
    commit_cluster_and_noise_decisions_full(c, r, id, d, &[], None, &[], false)
}

pub fn commit_cluster_and_noise_decisions(
    c: &Connection,
    r: &MediaRoots,
    id: i64,
    d: &[Value],
    n: &[Value],
) -> Result<Value> {
    commit_cluster_and_noise_decisions_full(c, r, id, d, n, None, &[], false)
}

#[allow(clippy::too_many_arguments)]
pub fn commit_cluster_and_noise_decisions_with_options(
    c: &Connection,
    r: &MediaRoots,
    id: i64,
    d: &[Value],
    n: &[Value],
    after: Option<i64>,
    ign: &[String],
) -> Result<Value> {
    commit_cluster_and_noise_decisions_full(c, r, id, d, n, after, ign, false)
}

fn parse_decisions<T: DeserializeOwned>(raw: &[Value], label: &str) -> Result<Vec<T>> {
    raw.iter()
        .map(|d| serde_json::from_value(d.clone()).map_err(|e| anyhow!("invalid {label}: {e}")))
        .collect()
}

fn first_common<T>(
    parsed: &[ClusterDecision],
    noise: &[NoiseDecision],
    f: impl Fn(&CommonDecision) -> Option<T>,
) -> Option<T> {
    parsed
        .first()
        .and_then(|d| f(&d.common))
        .or_else(|| noise.first().and_then(|d| f(&d.common)))
}

#[allow(clippy::too_many_arguments)]
pub fn commit_cluster_and_noise_decisions_full(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    decisions: &[Value],
    noise_decisions: &[Value],
    after_item_id: Option<i64>,
    ignore_tags: &[String],
    include_cooled: bool,
) -> Result<Value> {
    commit_cluster_and_noise_decisions_v2(
        conn,
        roots,
        artist_id,
        decisions,
        noise_decisions,
        None,
        after_item_id,
        None,
        ignore_tags,
        include_cooled,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn commit_cluster_and_noise_decisions_v2(
    conn: &Connection,
    roots: &MediaRoots,
    artist_id: i64,
    decisions: &[Value],
    noise_decisions: &[Value],
    order_mode: Option<&str>,
    after_item_id: Option<i64>,
    after_folder: Option<&str>,
    ignore_tags: &[String],
    include_cooled: bool,
) -> Result<Value> {
    if decisions.is_empty() && noise_decisions.is_empty() {
        bail!("decisions must not be empty");
    }
    let parsed: Vec<ClusterDecision> = parse_decisions(decisions, "decision")?;
    let parsed_noise: Vec<NoiseDecision> = parse_decisions(noise_decisions, "noise decision")?;
    let min_similarity = first_common(&parsed, &parsed_noise, |c| c.min_similarity)
        .unwrap_or(DEFAULT_MIN_SIMILARITY);
    if !(0.0..=1.0).contains(&min_similarity) {
        bail!("min_similarity must be within 0.0..=1.0");
    }
    let raw_order_mode = order_mode
        .map(str::to_string)
        .or_else(|| first_common(&parsed, &parsed_noise, |c| c.order_mode.clone()));
    let parsed_order_mode = DiscoveryOrderMode::parse_opt(raw_order_mode.as_deref())?;
    let after_item_id = after_item_id
        .or_else(|| first_common(&parsed, &parsed_noise, |c| c.after_item_id))
        .unwrap_or(0)
        .max(0);
    let owned_after_folder = after_folder
        .map(str::to_string)
        .or_else(|| first_common(&parsed, &parsed_noise, |c| c.after_folder.clone()));
    let extra_ignore_tags = load_configured_extra_attribute_tags(conn, ignore_tags);
    let commit_scope = CommitHintScope {
        cluster_ids: parsed.iter().map(|d| d.cluster_id).collect(),
        noise_item_ids: parsed_noise.iter().map(|d| d.item_id).collect(),
    };
    let discovery = run_discovery(
        conn,
        roots,
        artist_id,
        &DiscoveryOptions {
            min_similarity,
            max_clusters: None,
            apply_silent_tags: false,
            order_mode: parsed_order_mode,
            after_item_id,
            after_folder: owned_after_folder.as_deref(),
            extra_ignore_tags: &extra_ignore_tags,
            commit_scope: Some(&commit_scope),
            include_cooled,
        },
    )?;

    let needs_cooldown = parsed
        .iter()
        .map(|d| &d.common)
        .chain(parsed_noise.iter().map(|d| &d.common))
        .any(|c| is_dismiss_verdict(&c.verdict));
    if needs_cooldown
        && !conn.is_readonly(rusqlite::MAIN_DB).unwrap_or(false)
        && !table_exists(conn, "character_cluster_cooldowns")
    {
        ensure_ai_sfw_tables(conn)?;
    }

    let (outcomes, noise_outcomes) = in_immediate_tx(conn, |tx| {
        let (mut outcomes, mut noise_outcomes) = (
            Vec::with_capacity(parsed.len()),
            Vec::with_capacity(parsed_noise.len()),
        );
        let (mut seen_clusters, mut seen_noise) = (BTreeSet::new(), BTreeSet::new());
        for d in &parsed {
            let out = if !seen_clusters.insert(d.cluster_id) {
                CommonOutcome::rejected("duplicate_cluster_id")
            } else {
                process_decision(tx, &discovery, artist_id, d, &extra_ignore_tags)?
            };
            outcomes.push(out.into_json("cluster_id", d.cluster_id)?);
        }
        for d in &parsed_noise {
            let out = if !seen_noise.insert(d.item_id) {
                CommonOutcome::rejected("duplicate_noise_item_id")
            } else {
                process_noise_decision(tx, roots, &discovery, artist_id, d, &extra_ignore_tags)?
            };
            noise_outcomes.push(out.into_json("item_id", d.item_id)?);
        }
        Ok((outcomes, noise_outcomes))
    })?;

    let count_status = |key: &str| {
        outcomes
            .iter()
            .chain(&noise_outcomes)
            .filter(|r| r["status"] == key)
            .count()
    };
    let cooled_count: usize = outcomes
        .iter()
        .chain(&noise_outcomes)
        .filter_map(|r| r.get("cooled_item_ids").and_then(Value::as_array))
        .map(Vec::len)
        .sum();
    let mut response = json!({
        "artist_id": artist_id, "order_mode": discovery.order_mode.as_str(),
        "results": outcomes,
        "applied_count": count_status("applied"), "needs_review_count": count_status("needs_review"),
        "skipped_count": count_status("skipped"), "rejected_count": count_status("rejected"),
        "cooled_count": cooled_count,
    });
    if !noise_outcomes.is_empty() {
        response["noise_results"] = json!(noise_outcomes);
    }
    Ok(response)
}

/// Inspect active or historical `UNKNOWN_CLUSTER` / `dismiss` cooldown records.
pub fn list_cluster_cooldowns(
    conn: &Connection,
    artist_id: Option<i64>,
    active_only: bool,
    limit: i64,
    offset: i64,
) -> Result<Value> {
    let (limit, offset) = (limit.clamp(1, 500), offset.max(0));
    let default_days = configured_cluster_cooldown_days(conn, None);
    if !table_exists(conn, "character_cluster_cooldowns") {
        return Ok(json!({
            "ok": true, "active_count": 0, "total_count": 0,
            "cooldown_days_default": default_days, "limit": limit, "offset": offset, "items": [],
        }));
    }
    let now_iso = utc_now_iso();
    let mut cw = SqlWhere::default();
    cw.push_opt("artist_id = ?", artist_id);
    let count_sql = format!(
        "SELECT COALESCE(SUM(CASE WHEN cooled_until > ? THEN 1 ELSE 0 END), 0), COUNT(*)
         FROM character_cluster_cooldowns {}",
        cw.clause()
    );
    cw.bind.insert(0, now_iso.clone().into());
    let (active_count, total_count): (i64, i64) =
        conn.query_row(&count_sql, cw.params(), |r| Ok((r.get(0)?, r.get(1)?)))?;

    let mut w = SqlWhere::default();
    w.push_opt("cc.artist_id = ?", artist_id);
    if active_only {
        w.push_bind("cc.cooled_until > ?", now_iso.clone());
    }
    let sql = format!(
        "SELECT cc.item_id, cc.artist_id, COALESCE(a.name, ''), cc.cluster_key, cc.reason,
                cc.cooled_until, cc.created_at, COALESCE(i.file_name, ''), COALESCE(i.folder_name, '')
         FROM character_cluster_cooldowns cc
         LEFT JOIN items i ON i.id = cc.item_id
         LEFT JOIN artists a ON a.id = COALESCE(cc.artist_id, i.artist_id)
         {} ORDER BY cc.created_at DESC, cc.item_id ASC LIMIT ? OFFSET ?",
        w.clause()
    );
    w.bind.extend([limit.into(), offset.into()]);
    let items = query_all(conn, &sql, w.params(), |r| {
        let cooled_until: String = r.get(5)?;
        Ok(json!({
            "item_id": r.get::<_, i64>(0)?, "artist_id": r.get::<_, Option<i64>>(1)?,
            "artist_name": r.get::<_, String>(2)?, "cluster_key": r.get::<_, Option<String>>(3)?,
            "reason": r.get::<_, String>(4)?, "active": cooled_until > now_iso,
            "cooled_until": cooled_until, "created_at": r.get::<_, String>(6)?,
            "file_name": r.get::<_, String>(7)?, "folder_name": r.get::<_, String>(8)?,
        }))
    })?;
    Ok(json!({
        "ok": true, "active_count": active_count, "total_count": total_count,
        "cooldown_days_default": default_days, "limit": limit, "offset": offset, "items": items,
    }))
}

pub fn clear_cluster_cooldowns(
    conn: &Connection,
    artist_id: Option<i64>,
    item_id: Option<i64>,
    expired_only: bool,
) -> Result<Value> {
    if !table_exists(conn, "character_cluster_cooldowns") {
        return Ok(json!({ "ok": true, "deleted_count": 0 }));
    }
    let mut w = SqlWhere::default();
    w.push_opt("artist_id = ?", artist_id);
    w.push_opt("item_id = ?", item_id);
    if expired_only {
        w.push_bind("cooled_until <= ?", utc_now_iso());
    }
    let deleted = conn.execute(
        &format!("DELETE FROM character_cluster_cooldowns {}", w.clause()),
        w.params(),
    )?;
    Ok(json!({ "ok": true, "deleted_count": deleted }))
}

pub fn list_recognition_results(
    conn: &Connection,
    status: Option<&str>,
    artist_id: Option<i64>,
    character_id: Option<i64>,
    min_score: Option<f64>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<Value> {
    let (limit, offset) = (
        limit.unwrap_or(100).clamp(1, 500),
        offset.unwrap_or(0).max(0),
    );
    if !table_exists(conn, "character_recognition_results") {
        return Ok(json!({
            "ok": true, "total": 0, "counts_by_status": {},
            "limit": limit, "offset": offset, "items": [],
        }));
    }
    let counts_by_status: serde_json::Map<String, Value> = query_all(
        conn,
        "SELECT r.status, COUNT(*) FROM character_recognition_results r
         JOIN items i ON i.id = r.item_id WHERE COALESCE(i.missing, 0) = 0 GROUP BY r.status",
        [],
        |r| Ok((r.get::<_, String>(0)?, json!(r.get::<_, i64>(1)?))),
    )?
    .into_iter()
    .collect();

    let mut w = SqlWhere::default();
    w.push("COALESCE(i.missing, 0) = 0");
    if let Some(raw) = status.map(str::trim).filter(|s| !s.is_empty()) {
        let statuses: Vec<String> = if raw.eq_ignore_ascii_case("pending") {
            vec!["accepted".into(), "needs_review".into()]
        } else {
            raw.split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        };
        if !statuses.is_empty() {
            w.push(format!(
                "r.status IN ({})",
                sql_placeholders(statuses.len())
            ));
            w.bind.extend(statuses.into_iter().map(Into::into));
        }
    }
    w.push_opt("i.artist_id = ?", artist_id);
    w.push_opt("r.character_id = ?", character_id);
    w.push_opt(
        "COALESCE(r.top_score, 0.0) >= ?",
        min_score.filter(|s| s.is_finite()),
    );

    let where_sql = w.clause();
    let total = query_i64(
        conn,
        &format!("SELECT COUNT(*) FROM character_recognition_results r JOIN items i ON i.id = r.item_id {where_sql}"),
        w.params(),
    )?;
    w.bind.extend([limit.into(), offset.into()]);
    let query_sql = format!(
        "SELECT r.id, r.item_id, i.artist_id, COALESCE(a.name, ''), COALESCE(i.file_name, ''),
                COALESCE(i.folder_name, ''), r.character_id, c.name, c.series, r.status,
                r.top_score, r.second_score, r.gap, r.threshold, r.reference_count, r.checked_at,
                COALESCE(r.error, '')
         FROM character_recognition_results r
         JOIN items i ON i.id = r.item_id
         LEFT JOIN artists a ON a.id = i.artist_id
         LEFT JOIN characters c ON c.id = r.character_id
         {where_sql} ORDER BY r.checked_at DESC, r.id DESC LIMIT ? OFFSET ?"
    );
    let items = query_all(conn, &query_sql, w.params(), |r| {
        let item_id: i64 = r.get(1)?;
        Ok(json!({
            "id": r.get::<_, i64>(0)?, "item_id": item_id, "artist_id": r.get::<_, i64>(2)?,
            "artist_name": r.get::<_, String>(3)?, "file_name": r.get::<_, String>(4)?,
            "folder_name": r.get::<_, String>(5)?, "preview_url": preview_url(item_id, 512),
            "character_id": r.get::<_, Option<i64>>(6)?, "character_name": r.get::<_, Option<String>>(7)?,
            "character_series": r.get::<_, Option<String>>(8)?, "status": r.get::<_, String>(9)?,
            "top_score": r.get::<_, Option<f64>>(10)?, "second_score": r.get::<_, Option<f64>>(11)?,
            "gap": r.get::<_, Option<f64>>(12)?, "threshold": r.get::<_, Option<f64>>(13)?,
            "reference_count": r.get::<_, i64>(14)?, "checked_at": r.get::<_, f64>(15)?,
            "error": r.get::<_, String>(16)?,
        }))
    })?;
    Ok(json!({
        "ok": true, "total": total, "counts_by_status": counts_by_status,
        "limit": limit, "offset": offset, "items": items,
    }))
}

#[derive(serde::Deserialize)]
struct RecognitionResolveItemAction {
    item_id: i64,
    action: String,
    #[serde(default)]
    character_id: Option<i64>,
    #[serde(default)]
    character_name: Option<String>,
    #[serde(default)]
    cooldown_days: Option<i64>,
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct RecognitionResolvePayload {
    actions: Vec<RecognitionResolveItemAction>,
    action: Option<String>,
    item_ids: Vec<i64>,
    character_id: Option<i64>,
    character_name: Option<String>,
    cooldown_days: Option<i64>,
}

fn upsert_recognition_resolution(
    tx: &rusqlite::Transaction<'_>,
    item_id: i64,
    character_id: Option<i64>,
    status: &str,
    error: &str,
) -> rusqlite::Result<usize> {
    tx.execute(
        "INSERT INTO character_recognition_results (item_id, character_id, status, checked_at, error)
         VALUES (?1, ?2, ?3, strftime('%s','now'), ?4)
         ON CONFLICT(item_id) DO UPDATE SET
           character_id = COALESCE(excluded.character_id, character_recognition_results.character_id),
           status = excluded.status, checked_at = excluded.checked_at, error = excluded.error",
        params![item_id, character_id, status, error],
    )
}

fn resolve_single_recognition_action(
    tx: &rusqlite::Transaction<'_>,
    act: &RecognitionResolveItemAction,
) -> Result<(&'static str, Value)> {
    let fail = |r: String| {
        Ok((
            "failed",
            json!({"item_id": act.item_id, "status": "failed", "reason": r}),
        ))
    };
    let Some((artist_id, missing)) = query_opt(
        tx,
        "SELECT artist_id, COALESCE(missing, 0) FROM items WHERE id = ?1",
        params![act.item_id],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
    )?
    else {
        return fail("item_not_found".into());
    };
    if missing != 0 {
        return fail("item_missing".into());
    }
    match act.action.trim().to_ascii_lowercase().as_str() {
        "confirm" | "accept" | "apply" => {
            let stored_cid: Option<i64> = query_opt_val(
                tx,
                "SELECT character_id FROM character_recognition_results WHERE item_id = ?1",
                params![act.item_id],
            )?
            .flatten();
            let resolved_cid = act.character_id.or(stored_cid);
            let resolved_name = match (trim_non_empty(act.character_name.as_deref()), resolved_cid)
            {
                (Some(n), _) => Some(n),
                (None, Some(cid)) => query_opt_val(
                    tx,
                    "SELECT name FROM characters WHERE id = ?1",
                    params![cid],
                )?,
                (None, None) => None,
            };
            let Some(tag_name) = resolved_name else {
                return fail("missing_character".into());
            };
            let final_cid = match resolved_cid {
                Some(cid) => Some(cid),
                None => query_opt_val(
                    tx,
                    "SELECT id FROM characters WHERE name = ?1 COLLATE NOCASE LIMIT 1",
                    params![tag_name],
                )?,
            };
            let tag_id = get_or_create_tag(tx, artist_id, &tag_name)?;
            let tagged =
                crate::tags_write::update_item_tags_in_tx(tx, &[act.item_id], &[tag_id], "add")?;
            upsert_recognition_resolution(tx, act.item_id, final_cid, "confirmed", "")?;
            let _ = tx.execute(
                "DELETE FROM character_cluster_cooldowns WHERE item_id = ?1",
                params![act.item_id],
            );
            Ok((
                "confirmed",
                json!({
                    "item_id": act.item_id, "status": "confirmed", "character_id": final_cid,
                    "tag_name": tag_name, "tag_id": tag_id,
                    "tagged_item_ids": json_i64_vec(&tagged, "changed_item_ids"),
                }),
            ))
        }
        "reject" | "dismiss" => {
            upsert_recognition_resolution(
                tx,
                act.item_id,
                None,
                "rejected",
                "rejected_by_operator",
            )?;
            let cooled_until = if act.cooldown_days == Some(0) {
                None
            } else {
                let days = configured_cluster_cooldown_days(tx, act.cooldown_days);
                Some(record_cluster_cooldowns_in_tx(
                    tx,
                    artist_id,
                    &[act.item_id],
                    Some(&format!("recognition_reject:{}", act.item_id)),
                    "recognition_rejected",
                    days,
                )?)
            };
            Ok((
                "rejected",
                json!({ "item_id": act.item_id, "status": "rejected", "cooled_until": cooled_until }),
            ))
        }
        other => fail(format!("invalid_action:{other}")),
    }
}

pub fn resolve_recognition_results(conn: &Connection, payload: &Value) -> Result<Value> {
    let parsed: RecognitionResolvePayload = serde_json::from_value(payload.clone())
        .map_err(|e| anyhow!("invalid recognition resolve payload: {e}"))?;
    let mut actions = parsed.actions;
    if actions.is_empty() && !parsed.item_ids.is_empty() {
        let Some(action) = trim_non_empty(parsed.action.as_deref()) else {
            bail!("action is required when item_ids is provided");
        };
        actions.extend(
            parsed
                .item_ids
                .into_iter()
                .map(|item_id| RecognitionResolveItemAction {
                    item_id,
                    action: action.clone(),
                    character_id: parsed.character_id,
                    character_name: parsed.character_name.clone(),
                    cooldown_days: parsed.cooldown_days,
                }),
        );
    }
    if actions.is_empty() {
        bail!("actions or item_ids must not be empty");
    }
    if actions.len() > 500 {
        bail!("too many recognition resolve actions (max 500)");
    }

    ensure_ai_sfw_tables(conn)?;
    conn.execute(CREATE_RECOGNITION_RESULTS_SQL, [])?;
    let (confirmed_count, rejected_count, failed_count, results) = in_immediate_tx(conn, |tx| {
        let (mut confirmed, mut rejected, mut failed) = (0usize, 0usize, 0usize);
        let mut results = Vec::with_capacity(actions.len());
        for act in &actions {
            let (kind, val) = resolve_single_recognition_action(tx, act)?;
            match kind {
                "confirmed" => confirmed += 1,
                "rejected" => rejected += 1,
                _ => failed += 1,
            }
            results.push(val);
        }
        Ok((confirmed, rejected, failed, results))
    })?;
    crate::db::bump_db_write_generation();
    Ok(json!({
        "ok": true, "confirmed_count": confirmed_count, "rejected_count": rejected_count,
        "failed_count": failed_count, "results": results,
    }))
}

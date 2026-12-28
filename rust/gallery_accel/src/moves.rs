use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result};
use rusqlite::{Connection, Params, Row};
use serde::Serialize;
use serde_json::{json, Value};

use crate::db::{query_vec, query_vec_cached, sql_placeholders};
use crate::fs_util::display_path;
use crate::media_roots::MediaRoots;
use crate::normalize_pagination;

const BATCH_CHUNK_SIZE: usize = 500;

fn display_or_empty(path: &str, roots: &MediaRoots) -> String {
    if path.is_empty() {
        String::new()
    } else {
        display_path(path, roots)
    }
}

#[derive(Clone, Debug)]
struct ArtistContext {
    id: i64,
    name: String,
    path: String,
}

#[derive(Default)]
struct ArtistContextStore {
    by_id: HashMap<i64, Option<ArtistContext>>,
}

impl ArtistContextStore {
    fn load(conn: &Connection, artist_ids: impl IntoIterator<Item = Option<i64>>) -> Result<Self> {
        let ids: Vec<i64> = artist_ids
            .into_iter()
            .flatten()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut by_id = HashMap::with_capacity(ids.len());
        for chunk in ids.chunks(BATCH_CHUNK_SIZE) {
            let sql = format!(
                "SELECT id, name, path FROM artists WHERE id IN ({})",
                sql_placeholders(chunk.len())
            );
            for ctx in query_vec(conn, &sql, rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok(ArtistContext {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    path: r.get(2)?,
                })
            })? {
                by_id.insert(ctx.id, Some(ctx));
            }
        }
        for id in ids {
            by_id.entry(id).or_insert(None);
        }
        Ok(Self { by_id })
    }

    fn get(&self, artist_id: Option<i64>) -> Option<&ArtistContext> {
        self.by_id.get(&artist_id?)?.as_ref()
    }
}

#[derive(Clone, Serialize, Debug)]
struct ArtistPairInfo {
    item_artist_id: Option<i64>,
    candidate_artist_id: Option<i64>,
    item_artist_name: String,
    candidate_artist_name: String,
    item_artist_path: String,
    candidate_artist_path: String,
    display_item_artist_path: String,
    display_candidate_artist_path: String,
    is_cross_artist: bool,
    same_artist_name: bool,
}

impl ArtistPairInfo {
    fn build(
        roots: &MediaRoots,
        item: (Option<i64>, String, String),
        candidate: (Option<i64>, String, String),
        is_cross_artist: bool,
    ) -> Self {
        let (item_artist_id, item_artist_name, item_artist_path) = item;
        let (candidate_artist_id, candidate_artist_name, candidate_artist_path) = candidate;
        let same_artist_name = !item_artist_name.is_empty()
            && !candidate_artist_name.is_empty()
            && item_artist_name.to_lowercase() == candidate_artist_name.to_lowercase();
        let display_item_artist_path = display_or_empty(&item_artist_path, roots);
        let display_candidate_artist_path = display_or_empty(&candidate_artist_path, roots);
        Self {
            item_artist_id,
            candidate_artist_id,
            item_artist_name,
            candidate_artist_name,
            item_artist_path,
            candidate_artist_path,
            display_item_artist_path,
            display_candidate_artist_path,
            is_cross_artist,
            same_artist_name,
        }
    }

    fn from_contexts(
        roots: &MediaRoots,
        item_artist_id: Option<i64>,
        candidate_artist_id: Option<i64>,
        item_artist: Option<&ArtistContext>,
        candidate_artist: Option<&ArtistContext>,
    ) -> Self {
        let is_cross_artist = matches!(
            (item_artist, candidate_artist),
            (Some(item), Some(cand)) if item.id != cand.id
        );
        Self::build(
            roots,
            (
                item_artist_id,
                item_artist.map(|a| a.name.clone()).unwrap_or_default(),
                item_artist.map(|a| a.path.clone()).unwrap_or_default(),
            ),
            (
                candidate_artist_id,
                candidate_artist.map(|a| a.name.clone()).unwrap_or_default(),
                candidate_artist.map(|a| a.path.clone()).unwrap_or_default(),
            ),
            is_cross_artist,
        )
    }
}

pub(crate) fn move_candidate_where(status: &str, hide_grouped: bool) -> (String, Vec<String>) {
    let mut clauses = vec!["mc.status=?".to_string()];
    if status == "pending" {
        clauses.push("mc.reason != 'missing_hash_not_ready'".to_string());
        // A pending row whose linked scan candidate already resolved or was
        // superseded can never execute; filter out terminal scan candidates (A2).
        clauses.push(
            "(mc.scan_candidate_id IS NULL OR NOT EXISTS (
              SELECT 1 FROM scan_candidates sc
              WHERE sc.id = mc.scan_candidate_id
                AND sc.status IN ('resolved','superseded')
            ))"
            .to_string(),
        );
    }
    if hide_grouped && status == "pending" {
        clauses.push(
            "NOT (
              mc.reason='manual_needed'
              AND i.artist_id IS NOT NULL
              AND mc.artist_id IS NOT NULL
              AND i.artist_id != mc.artist_id
              AND NOT EXISTS (
                SELECT 1 FROM move_candidates dup
                WHERE dup.status='pending' AND dup.id != mc.id
                  AND (
                    (mc.scan_candidate_id IS NOT NULL AND dup.scan_candidate_id=mc.scan_candidate_id)
                    OR (mc.new_path != '' AND dup.new_path=mc.new_path)
                  )
              )
            )"
            .to_string(),
        );
    }
    (clauses.join(" AND "), vec![status.to_string()])
}

fn batch_artist_lookup(
    conn: &Connection,
    table: &str,
    ids: &[i64],
) -> Result<HashMap<i64, Option<i64>>> {
    let unique: Vec<i64> = ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut map = HashMap::with_capacity(unique.len());
    for chunk in unique.chunks(BATCH_CHUNK_SIZE) {
        let sql = format!(
            "SELECT id, artist_id FROM {table} WHERE id IN ({})",
            sql_placeholders(chunk.len())
        );
        for (id, artist_id) in
            query_vec(conn, &sql, rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })?
        {
            map.insert(id, Some(artist_id));
        }
    }
    for id in unique {
        map.entry(id).or_insert(None);
    }
    Ok(map)
}

// ---------------------------------------------------------------------------
// Move candidates list
// ---------------------------------------------------------------------------

#[derive(Clone, Serialize, Debug)]
struct MoveRow {
    id: i64,
    scan_candidate_id: Option<i64>,
    item_id: Option<i64>,
    artist_id: i64,
    old_path: String,
    new_path: String,
    reason: String,
    content_hash: String,
    item_hash: String,
    hash_match: bool,
    st_dev: Option<i64>,
    st_ino: Option<i64>,
    status: String,
    created_at: f64,
    resolved_at: Option<f64>,
    display_old_path: String,
    display_new_path: String,
    #[serde(flatten)]
    artists: ArtistPairInfo,
    can_confirm: bool,
}

#[derive(Clone, Debug)]
struct BasicMoveRow {
    id: i64,
    scan_candidate_id: Option<i64>,
    item_id: Option<i64>,
    artist_id: i64,
    old_path: String,
    new_path: String,
    reason: String,
    content_hash: String,
    st_dev: Option<i64>,
    st_ino: Option<i64>,
    status: String,
    created_at: f64,
    resolved_at: Option<f64>,
}

fn basic_move_from_row(row: &Row<'_>) -> rusqlite::Result<BasicMoveRow> {
    Ok(BasicMoveRow {
        id: row.get("id")?,
        scan_candidate_id: row.get("scan_candidate_id")?,
        item_id: row.get("item_id")?,
        artist_id: row.get("artist_id")?,
        old_path: row.get("old_path")?,
        new_path: row.get("new_path")?,
        reason: row.get("reason")?,
        content_hash: row.get("content_hash")?,
        st_dev: row.get("st_dev")?,
        st_ino: row.get("st_ino")?,
        status: row.get("status")?,
        created_at: row.get("created_at")?,
        resolved_at: row.get("resolved_at")?,
    })
}

type ItemMoveContextEntry = (Option<i64>, Option<String>, Option<i64>);

fn batch_item_context_lookup(
    conn: &Connection,
    ids: &[i64],
) -> Result<HashMap<i64, ItemMoveContextEntry>> {
    let unique: Vec<i64> = ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut map = HashMap::with_capacity(unique.len());
    for chunk in unique.chunks(BATCH_CHUNK_SIZE) {
        let sql = format!(
            "SELECT id, artist_id, content_hash, missing FROM items WHERE id IN ({})",
            sql_placeholders(chunk.len())
        );
        for (id, entry) in query_vec(conn, &sql, rusqlite::params_from_iter(chunk.iter()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                (
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ),
            ))
        })? {
            map.insert(id, entry);
        }
    }
    for id in unique {
        map.entry(id).or_insert((None, None, None));
    }
    Ok(map)
}

fn query_move_rows<P: Params>(
    conn: &Connection,
    roots: &MediaRoots,
    sql: &str,
    params: P,
) -> Result<Vec<MoveRow>> {
    let basic_rows = query_vec(conn, sql, params, basic_move_from_row)?;
    let item_ids: Vec<i64> = basic_rows.iter().filter_map(|r| r.item_id).collect();
    let candidate_ids: Vec<i64> = basic_rows
        .iter()
        .filter_map(|r| r.scan_candidate_id)
        .collect();
    let item_ctx_by_id = batch_item_context_lookup(conn, &item_ids)?;
    let cand_artist_by_sc = batch_artist_lookup(conn, "scan_candidates", &candidate_ids)?;
    let store = ArtistContextStore::load(
        conn,
        basic_rows.iter().flat_map(|row| {
            let item_artist = row
                .item_id
                .and_then(|id| item_ctx_by_id.get(&id).and_then(|c| c.0));
            let cand_artist = row
                .scan_candidate_id
                .and_then(|id| cand_artist_by_sc.get(&id).copied())
                .flatten()
                .or(Some(row.artist_id));
            [item_artist, cand_artist]
        }),
    )?;
    Ok(basic_rows
        .into_iter()
        .map(|row| {
            let item_ctx = row.item_id.and_then(|id| item_ctx_by_id.get(&id));
            let item_artist_id = item_ctx.and_then(|c| c.0);
            let candidate_artist_id = row
                .scan_candidate_id
                .and_then(|id| cand_artist_by_sc.get(&id).copied())
                .flatten()
                .or(Some(row.artist_id));
            let item_hash = item_ctx.and_then(|c| c.1.clone()).unwrap_or_default();
            let item_missing = item_ctx.and_then(|c| c.2);
            let artists = ArtistPairInfo::from_contexts(
                roots,
                item_artist_id,
                candidate_artist_id,
                store.get(item_artist_id),
                store.get(candidate_artist_id),
            );
            let display_old_path = display_or_empty(&row.old_path, roots);
            let display_new_path = display_or_empty(&row.new_path, roots);
            let hash_match = !item_hash.is_empty()
                && !row.content_hash.is_empty()
                && item_hash == row.content_hash;
            let can_confirm = row.status == "pending"
                && row.item_id.is_some()
                && item_missing == Some(1)
                && item_artist_id.is_some()
                && item_artist_id == candidate_artist_id;
            MoveRow {
                id: row.id,
                scan_candidate_id: row.scan_candidate_id,
                item_id: row.item_id,
                artist_id: row.artist_id,
                old_path: row.old_path,
                new_path: row.new_path,
                reason: row.reason,
                content_hash: row.content_hash,
                item_hash,
                hash_match,
                st_dev: row.st_dev,
                st_ino: row.st_ino,
                status: row.status,
                created_at: row.created_at,
                resolved_at: row.resolved_at,
                display_old_path,
                display_new_path,
                artists,
                can_confirm,
            }
        })
        .collect())
}

pub fn move_candidates_response(
    conn: &Connection,
    roots: &MediaRoots,
    status: &str,
    hide_grouped: bool,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<Value> {
    let (limit, offset) = normalize_pagination(limit, offset);
    let (where_sql, params) = move_candidate_where(status, hide_grouped);
    let total: i64 = conn
        .query_row(
            &format!(
                "SELECT COUNT(*) FROM move_candidates mc
                 LEFT JOIN items i ON i.id = mc.item_id WHERE {where_sql}"
            ),
            rusqlite::params_from_iter(params.iter()),
            |row| row.get(0),
        )
        .context("count move candidates")?;
    let mut query_params = params;
    query_params.push(limit.to_string());
    query_params.push(offset.to_string());
    let candidates = query_move_rows(
        conn,
        roots,
        &format!(
            "SELECT mc.* FROM move_candidates mc
             LEFT JOIN items i ON i.id = mc.item_id
             WHERE {where_sql}
             ORDER BY mc.created_at DESC, mc.id DESC LIMIT ? OFFSET ?"
        ),
        rusqlite::params_from_iter(query_params.iter()),
    )?;
    let waiting_hash_count = if status == "pending" {
        conn.prepare_cached(
            "SELECT COUNT(*) FROM (
                SELECT 's' || id AS key FROM scan_candidates
                WHERE status IN ('pending', 'candidate')
                  AND hash_status IN ('pending', '', 'error', 'processing')
                UNION
                SELECT CASE WHEN scan_candidate_id IS NOT NULL
                            THEN 's' || scan_candidate_id ELSE 'm' || id END AS key
                FROM move_candidates
                WHERE status='pending' AND reason='missing_hash_not_ready'
            )",
        )?
        .query_row([], |row| row.get(0))
        .context("count waiting hash candidates")?
    } else {
        0
    };
    Ok(json!({
        "candidates": candidates,
        "total": total,
        "limit": limit,
        "offset": offset,
        "has_more": offset.saturating_add(limit) < total,
        "waiting_hash_count": waiting_hash_count,
    }))
}

// ---------------------------------------------------------------------------
// Move candidate groups
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct GroupSourceRow {
    id: i64,
    item_id: Option<i64>,
    artist_id: i64,
    reason: String,
    scan_candidate_id: Option<i64>,
    new_path: String,
    source_item_exists: Option<i64>,
    source_item_missing: Option<i64>,
    joined_scan_candidate_id: Option<i64>,
    scan_candidate_status: Option<String>,
    scan_candidate_path: Option<String>,
    item_artist_id: Option<i64>,
}

#[derive(Serialize, Debug)]
struct GroupRow {
    #[serde(flatten)]
    artists: ArtistPairInfo,
    reason: String,
    candidate_count: i64,
    can_apply: bool,
    blocked_reason: String,
    blocked_candidate_count: i64,
    applicable_candidate_count: i64,
    sample_candidates: Vec<MoveRow>,
    move_ids: Vec<i64>,
    blocked_move_ids: Vec<i64>,
    #[serde(skip_serializing)]
    sample_ids: Vec<i64>,
}

fn is_stale_group_row(row: &GroupSourceRow) -> bool {
    (row.item_id.is_some() && row.source_item_exists.is_none())
        || (row.scan_candidate_id.is_some() && row.joined_scan_candidate_id.is_none())
        || (row.joined_scan_candidate_id.is_some()
            && (!matches!(
                row.scan_candidate_status.as_deref(),
                Some("pending") | Some("candidate")
            ) || row.scan_candidate_path.as_deref().unwrap_or("") != row.new_path))
        || (row.source_item_exists.is_some() && row.source_item_missing.unwrap_or(0) == 0)
}

fn duplicate_target_move_ids(rows: &[GroupSourceRow]) -> HashSet<i64> {
    let mut ids_by_target: HashMap<(&'static str, String), Vec<i64>> = HashMap::new();
    for row in rows {
        if let Some(sc_id) = row.scan_candidate_id {
            ids_by_target
                .entry(("scan_candidate", sc_id.to_string()))
                .or_default()
                .push(row.id);
        }
        if !row.new_path.is_empty() {
            ids_by_target
                .entry(("path", row.new_path.clone()))
                .or_default()
                .push(row.id);
        }
    }
    ids_by_target
        .into_values()
        .filter(|ids| ids.len() > 1)
        .flatten()
        .collect()
}

fn compare_groups(left: &GroupRow, right: &GroupRow) -> Ordering {
    (!left.can_apply)
        .cmp(&(!right.can_apply))
        .then_with(|| right.candidate_count.cmp(&left.candidate_count))
        .then_with(|| {
            left.artists
                .item_artist_name
                .to_lowercase()
                .cmp(&right.artists.item_artist_name.to_lowercase())
        })
        .then_with(|| {
            left.artists
                .candidate_artist_name
                .to_lowercase()
                .cmp(&right.artists.candidate_artist_name.to_lowercase())
        })
}

fn move_group_totals_sql(where_sql: &str) -> String {
    format!(
        "
        WITH filtered AS (
            SELECT
                mc.id,
                mc.item_id,
                mc.scan_candidate_id,
                COALESCE(mc.new_path, '') AS new_path,
                mc.reason,
                mc.artist_id AS candidate_artist_id,
                i.artist_id AS item_artist_id,
                i.id AS source_item_exists,
                i.missing AS source_item_missing,
                sc.id AS sc_id,
                sc.status AS sc_status,
                sc.file_path AS sc_path
            FROM move_candidates mc
            LEFT JOIN items i ON i.id = mc.item_id
            LEFT JOIN scan_candidates sc ON sc.id = mc.scan_candidate_id
            WHERE {where_sql}
        ),
        live AS (
            SELECT * FROM filtered f
            WHERE (f.item_id IS NULL OR f.source_item_exists IS NOT NULL)
              AND (f.scan_candidate_id IS NULL OR f.sc_id IS NOT NULL)
              AND (f.sc_id IS NULL OR f.sc_status IN ('pending','candidate'))
              AND (f.sc_id IS NULL OR COALESCE(f.sc_path, '') = f.new_path)
              AND (f.source_item_exists IS NULL OR f.source_item_missing = 1)
        ),
        annotated AS (
            SELECT
                live.*,
                CASE
                    WHEN live.scan_candidate_id IS NOT NULL
                    THEN COUNT(*) OVER (PARTITION BY live.scan_candidate_id)
                    ELSE 0
                END AS scan_cand_dup_count,
                CASE
                    WHEN live.new_path <> ''
                    THEN COUNT(*) OVER (PARTITION BY live.new_path)
                    ELSE 0
                END AS new_path_dup_count
            FROM live
        )
        SELECT
            annotated.item_artist_id,
            ia.name,
            ia.path,
            annotated.candidate_artist_id,
            ca.name,
            ca.path,
            annotated.reason,
            COUNT(*) AS candidate_count,
            SUM(CASE WHEN annotated.scan_cand_dup_count > 1
                       OR annotated.new_path_dup_count > 1
                THEN 1 ELSE 0 END) AS blocked_count
        FROM annotated
        LEFT JOIN artists ia ON ia.id = annotated.item_artist_id
        LEFT JOIN artists ca ON ca.id = annotated.candidate_artist_id
        GROUP BY annotated.item_artist_id, ia.name, ia.path,
                 annotated.candidate_artist_id, ca.name, ca.path, annotated.reason
        "
    )
}

fn sample_moves_by_id(
    conn: &Connection,
    roots: &MediaRoots,
    ids: &[i64],
) -> Result<HashMap<i64, MoveRow>> {
    let mut by_id = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(BATCH_CHUNK_SIZE) {
        let sql = format!(
            "SELECT * FROM move_candidates WHERE id IN ({}) ORDER BY created_at, id",
            sql_placeholders(chunk.len())
        );
        for row in query_move_rows(conn, roots, &sql, rusqlite::params_from_iter(chunk.iter()))? {
            by_id.insert(row.id, row);
        }
    }
    Ok(by_id)
}

pub fn move_candidate_groups_response(
    conn: &Connection,
    roots: &MediaRoots,
    status: &str,
    sample_limit: Option<i64>,
) -> Result<Value> {
    let sample_limit = sample_limit.unwrap_or(5).clamp(0, 50);
    let (where_sql, params) = move_candidate_where(status, false);
    let detail_sql = format!(
        "SELECT mc.id, mc.item_id, mc.artist_id AS candidate_artist_id, mc.reason,
                mc.scan_candidate_id, mc.new_path,
                i.id AS source_item_exists, i.missing AS source_item_missing,
                sc.id AS joined_scan_candidate_id, sc.status AS scan_candidate_status,
                sc.file_path AS scan_candidate_path, i.artist_id AS item_artist_id
         FROM move_candidates mc
         LEFT JOIN items i ON i.id = mc.item_id
         LEFT JOIN scan_candidates sc ON sc.id = mc.scan_candidate_id
         WHERE {where_sql}
         ORDER BY mc.created_at, mc.id
         LIMIT 5000"
    );
    let moves: Vec<GroupSourceRow> = query_vec_cached(
        conn,
        &detail_sql,
        rusqlite::params_from_iter(params.iter()),
        |row| {
            Ok(GroupSourceRow {
                id: row.get(0)?,
                item_id: row.get(1)?,
                artist_id: row.get(2)?,
                reason: row.get(3)?,
                scan_candidate_id: row.get(4)?,
                new_path: row.get(5)?,
                source_item_exists: row.get(6)?,
                source_item_missing: row.get(7)?,
                joined_scan_candidate_id: row.get(8)?,
                scan_candidate_status: row.get(9)?,
                scan_candidate_path: row.get(10)?,
                item_artist_id: row.get(11)?,
            })
        },
    )?
    .into_iter()
    .filter(|row| !is_stale_group_row(row))
    .collect();
    let duplicate_ids = if status == "pending" {
        duplicate_target_move_ids(&moves)
    } else {
        HashSet::new()
    };

    let mut groups_by_key: HashMap<(Option<i64>, Option<i64>, String), GroupRow> = HashMap::new();
    for (
        item_artist_id,
        item_name,
        item_path,
        candidate_artist_id,
        cand_name,
        cand_path,
        reason,
        candidate_count,
        blocked_count,
    ) in query_vec_cached(
        conn,
        &move_group_totals_sql(&where_sql),
        rusqlite::params_from_iter(params.iter()),
        |row| {
            Ok((
                row.get::<_, Option<i64>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, i64>(8)?,
            ))
        },
    )? {
        let cand_id = Some(candidate_artist_id);
        let is_cross_artist =
            matches!((item_artist_id, cand_id), (Some(item), Some(cand)) if item != cand);
        let can_apply_base = is_cross_artist && reason == "manual_needed";
        let (can_apply, applicable_candidate_count) = if blocked_count > 0 {
            let applicable = (candidate_count - blocked_count).max(0);
            (can_apply_base && applicable > 0, applicable)
        } else if can_apply_base {
            (true, candidate_count)
        } else {
            (false, 0)
        };
        let key = (item_artist_id, cand_id, reason.clone());
        groups_by_key.insert(
            key,
            GroupRow {
                artists: ArtistPairInfo::build(
                    roots,
                    (
                        item_artist_id,
                        item_name.unwrap_or_default(),
                        item_path.unwrap_or_default(),
                    ),
                    (
                        cand_id,
                        cand_name.unwrap_or_default(),
                        cand_path.unwrap_or_default(),
                    ),
                    is_cross_artist,
                ),
                reason,
                candidate_count,
                can_apply,
                blocked_reason: if blocked_count > 0 {
                    "duplicate_target_candidates".to_string()
                } else {
                    String::new()
                },
                blocked_candidate_count: blocked_count,
                applicable_candidate_count,
                sample_candidates: Vec::new(),
                sample_ids: Vec::new(),
                move_ids: Vec::new(),
                blocked_move_ids: Vec::new(),
            },
        );
    }

    for row in moves {
        let key = (row.item_artist_id, Some(row.artist_id), row.reason);
        if let Some(group) = groups_by_key.get_mut(&key) {
            group.move_ids.push(row.id);
            if (group.sample_ids.len() as i64) < sample_limit {
                group.sample_ids.push(row.id);
            }
            if duplicate_ids.contains(&row.id) {
                group.blocked_move_ids.push(row.id);
            }
        }
    }

    let mut groups: Vec<GroupRow> = groups_by_key.into_values().collect();
    let sample_ids: Vec<i64> = groups
        .iter()
        .flat_map(|g| g.sample_ids.iter().copied())
        .collect();
    let sample_by_id = sample_moves_by_id(conn, roots, &sample_ids)?;
    for group in &mut groups {
        group.sample_candidates = group
            .sample_ids
            .iter()
            .filter_map(|id| sample_by_id.get(id).cloned())
            .collect();
    }
    groups.sort_by(compare_groups);
    Ok(json!({
        "count": groups.len() as i64,
        "groups": groups,
    }))
}

// ---------------------------------------------------------------------------
// Move history
// ---------------------------------------------------------------------------

#[derive(Clone, Serialize, Debug)]
struct HistoryRow {
    id: i64,
    item_id: i64,
    artist_id: i64,
    old_path: String,
    new_path: String,
    reason: String,
    status: String,
    details: String,
    created_at: f64,
    applied_at: Option<f64>,
    reverted_at: Option<f64>,
    display_old_path: String,
    display_new_path: String,
    #[serde(flatten)]
    artists: ArtistPairInfo,
    can_confirm: bool,
}

#[derive(Clone, Debug)]
struct BasicHistoryRow {
    id: i64,
    item_id: i64,
    artist_id: i64,
    old_path: String,
    new_path: String,
    reason: String,
    status: String,
    details: String,
    created_at: f64,
    applied_at: Option<f64>,
    reverted_at: Option<f64>,
}

fn basic_history_from_row(row: &Row<'_>) -> rusqlite::Result<BasicHistoryRow> {
    Ok(BasicHistoryRow {
        id: row.get("id")?,
        item_id: row.get("item_id")?,
        artist_id: row.get("artist_id")?,
        old_path: row.get("old_path")?,
        new_path: row.get("new_path")?,
        reason: row.get("reason")?,
        status: row.get("status")?,
        details: row.get("details")?,
        created_at: row.get("created_at")?,
        applied_at: row.get("applied_at")?,
        reverted_at: row.get("reverted_at")?,
    })
}

pub fn move_history_response(
    conn: &Connection,
    roots: &MediaRoots,
    status: Option<&str>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<Value> {
    let (limit, offset) = normalize_pagination(limit, offset);
    let total: i64 = if let Some(s) = status {
        conn.query_row(
            "SELECT COUNT(*) FROM move_history WHERE status=?",
            [s],
            |r| r.get(0),
        )
        .context("count move history")?
    } else {
        conn.query_row("SELECT COUNT(*) FROM move_history", [], |r| r.get(0))
            .context("count move history")?
    };
    let rows = if let Some(s) = status {
        query_vec_cached(
            conn,
            "SELECT * FROM move_history WHERE status=? ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
            (s, limit, offset),
            basic_history_from_row,
        )?
    } else {
        query_vec_cached(
            conn,
            "SELECT * FROM move_history ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
            (limit, offset),
            basic_history_from_row,
        )?
    };
    let item_ids: Vec<i64> = rows.iter().map(|r| r.item_id).collect();
    let artist_by_item = batch_artist_lookup(conn, "items", &item_ids)?;
    let store = ArtistContextStore::load(
        conn,
        rows.iter().flat_map(|row| {
            [
                artist_by_item.get(&row.item_id).copied().flatten(),
                Some(row.artist_id),
            ]
        }),
    )?;
    let history: Vec<HistoryRow> = rows
        .into_iter()
        .map(|row| {
            let item_artist_id = artist_by_item.get(&row.item_id).copied().flatten();
            let candidate_artist_id = Some(row.artist_id);
            let artists = ArtistPairInfo::from_contexts(
                roots,
                item_artist_id,
                candidate_artist_id,
                store.get(item_artist_id),
                store.get(candidate_artist_id),
            );
            let can_confirm = !artists.is_cross_artist;
            let display_old_path = display_or_empty(&row.old_path, roots);
            let display_new_path = display_or_empty(&row.new_path, roots);
            HistoryRow {
                id: row.id,
                item_id: row.item_id,
                artist_id: row.artist_id,
                old_path: row.old_path,
                new_path: row.new_path,
                reason: row.reason,
                status: row.status,
                details: row.details,
                created_at: row.created_at,
                applied_at: row.applied_at,
                reverted_at: row.reverted_at,
                display_old_path,
                display_new_path,
                artists,
                can_confirm,
            }
        })
        .collect();
    Ok(json!({
        "history": history,
        "total": total,
        "limit": limit,
        "offset": offset,
        "has_more": offset.saturating_add(limit) < total,
    }))
}

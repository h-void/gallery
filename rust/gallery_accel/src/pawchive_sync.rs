//! Subscription post listing, cursor pagination, discovery paging, and sync round orchestration.

use super::*;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PawchivePostRow {
    pub id: i64,
    pub post_id: String,
    pub title: Option<String>,
    pub published_at: Option<String>,
    pub day: String,
    pub source_url: String,
    pub state: String,
    pub reason: String,
    pub manifest_version: i64,
    pub required_assets: usize,
    pub proven_assets: usize,
    pub unverified_assets: usize,
    pub missing_assets: usize,
    pub deferred_assets: usize,
    pub observed_state: String,
    pub observed_files: i64,
    pub legacy_status: Option<String>,
    #[serde(default)]
    pub date_skipped: bool,
    #[serde(default)]
    pub last_attempt_state: String,
    #[serde(default)]
    pub has_external_links: bool,
    #[serde(default)]
    pub has_direct_files: bool,
    #[serde(default)]
    pub external_link_count: usize,
    #[serde(default)]
    pub direct_file_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PawchivePostPage {
    pub posts: Vec<PawchivePostRow>,
    pub total: usize,
    pub next_cursor: Option<i64>,
}

fn external_link_count(raw: Option<&str>) -> usize {
    raw.and_then(|j| serde_json::from_str::<Vec<String>>(j).ok())
        .map_or(0, |v| v.len())
}

fn assessments_by_post(
    conn: &Connection,
    page_ids: &[i64],
    settings: &PawchiveSettings,
) -> Result<std::collections::HashMap<i64, PostAssessment>> {
    Ok(load_post_evidence_for_ids(conn, page_ids, settings)?
        .iter()
        .map(|row| (row.post_db_id, derive_assessment(row)))
        .collect())
}

pub fn list_subscription_posts(
    conn: &Connection,
    subscription_id: i64,
    day: Option<&str>,
    cursor: Option<i64>,
    limit: Option<i64>,
) -> Result<PawchivePostPage> {
    let settings = get_pawchive_settings(conn)?;
    let limit = limit
        .unwrap_or(crate::DEFAULT_ITEM_PAGE_LIMIT)
        .clamp(1, crate::MAX_ITEM_PAGE_LIMIT);
    let day_filter = day.filter(|v| !v.trim().is_empty());
    let post_day = post_day_sql("p", post_source_date_column(conn));

    let mut posts = query_vec(
        conn,
        &format!(
            "SELECT p.id, p.post_id, p.title, p.published_at, {post_day} AS day,
                    p.assessment_state, p.assessment_reason, p.manifest_version,
                    p.observed_state, p.observed_files, p.legacy_status,
                    s.service, s.user_id,
                    COALESCE((SELECT ap.state FROM pawchive_attempt_posts ap
                               JOIN pawchive_attempts a ON a.attempt_id = ap.attempt_id
                               WHERE ap.post_id = p.id
                               ORDER BY a.created_at DESC, a.attempt_id DESC LIMIT 1), ''),
                    p.external_links
             FROM kemono_posts p
             JOIN kemono_subscriptions s ON s.id = p.subscription_id
             WHERE p.subscription_id = ?1
               AND (?2 IS NULL OR {post_day} = ?2)
               AND (?3 IS NULL OR p.id > ?3)
             ORDER BY p.id ASC LIMIT ?4"
        ),
        params![subscription_id, day_filter, cursor, limit + 1],
        |r| {
            let (post_id, service, user_id): (String, String, String) =
                (r.get(1)?, r.get(11)?, r.get(12)?);
            let (state, reason): (String, String) = (r.get(5)?, r.get(6)?);
            let ext_links: Option<String> = r.get(14)?;
            let ext_count = external_link_count(ext_links.as_deref());
            Ok(PawchivePostRow {
                id: r.get(0)?,
                source_url: build_post_url(&service, &user_id, &post_id),
                post_id,
                title: r.get(2)?,
                published_at: r.get(3)?,
                day: r.get(4)?,
                state: PostState::parse(&state)
                    .unwrap_or(PostState::Pending)
                    .as_str()
                    .to_string(),
                date_skipped: reason == DAY_FOLDER_REASON,
                reason,
                manifest_version: r.get(7)?,
                observed_state: r.get(8)?,
                observed_files: r.get(9)?,
                legacy_status: r.get(10)?,
                last_attempt_state: r.get(13)?,
                has_external_links: ext_count > 0,
                external_link_count: ext_count,
                ..PawchivePostRow::default()
            })
        },
    )?;

    let next_cursor = if posts.len() as i64 > limit {
        posts.pop();
        posts.last().map(|r| r.id)
    } else {
        None
    };

    let page_ids: Vec<i64> = posts.iter().map(|r| r.id).collect();
    let by_post = assessments_by_post(conn, &page_ids, &settings)?;
    for post in &mut posts {
        if let Some(a) = by_post.get(&post.id) {
            post.state = a.state.as_str().to_string();
            post.reason = a.reason.clone();
            post.required_assets = a.required_assets;
            post.proven_assets = a.proven_assets;
            post.unverified_assets = a.unverified_assets;
            post.missing_assets = a.missing_assets;
            post.deferred_assets = a.deferred_assets;
            post.date_skipped = a.date_skipped;
            post.has_direct_files = a.required_assets > 0;
            post.direct_file_count = a.required_assets;
        }
    }

    let total: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM kemono_posts p
             WHERE p.subscription_id = ?1 AND (?2 IS NULL OR {post_day} = ?2)"
        ),
        params![subscription_id, day_filter],
        |r| r.get(0),
    )?;

    Ok(PawchivePostPage {
        posts,
        total: total.max(0) as usize,
        next_cursor,
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostListFilter {
    #[serde(default)]
    pub day: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub artist_id: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StablePostRow {
    pub id: i64,
    pub post_id: String,
    pub subscription_id: i64,
    pub artist_id: Option<i64>,
    pub artist_name: Option<String>,
    pub title: Option<String>,
    pub day: String,
    pub source_url: String,
    pub state: String,
    pub manifest_version: i64,
    pub required_assets: usize,
    pub proven_assets: usize,
    pub missing_assets: usize,
    #[serde(default)]
    pub date_skipped: bool,
    pub manual_attempt: bool,
    #[serde(default)]
    pub has_external_links: bool,
    #[serde(default)]
    pub has_direct_files: bool,
    #[serde(default)]
    pub external_link_count: usize,
    #[serde(default)]
    pub direct_file_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StablePostPage {
    pub posts: Vec<StablePostRow>,
    pub total: usize,
    pub next_cursor: Option<String>,
    pub snapshot_revision: String,
    pub truncated: bool,
}

const STABLE_CURSOR_VERSION: &str = "v1";
const STABLE_CURSOR_SEP: char = '\u{1f}';

fn encode_stable_cursor(day: &str, id: i64) -> String {
    format!("{STABLE_CURSOR_VERSION}{STABLE_CURSOR_SEP}{day}{STABLE_CURSOR_SEP}{id}")
}

fn decode_stable_cursor(raw: &str) -> Result<(String, i64)> {
    let body = raw
        .strip_prefix(STABLE_CURSOR_VERSION)
        .and_then(|r| r.strip_prefix(STABLE_CURSOR_SEP))
        .ok_or_else(|| anyhow!("unrecognised list cursor"))?;
    let (day, id) = body
        .rsplit_once(STABLE_CURSOR_SEP)
        .ok_or_else(|| anyhow!("unrecognised list cursor"))?;
    let id = id
        .parse::<i64>()
        .map_err(|_| anyhow!("unrecognised list cursor"))?;
    Ok((day.to_string(), id))
}

struct PostListWhere {
    clauses: Vec<String>,
    params: Vec<rusqlite::types::Value>,
}

impl PostListWhere {
    fn build(
        subscription_id: Option<i64>,
        filter: &PostListFilter,
        post_day: &str,
        has_external_links: &str,
    ) -> Self {
        let non_empty = |v: Option<&str>| {
            v.map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let mut clauses = Vec::new();
        let mut params = Vec::new();

        if let Some(sub_id) = subscription_id {
            params.push(rusqlite::types::Value::Integer(sub_id));
            clauses.push(format!("p.subscription_id = ?{}", params.len()));
        }
        if let Some(day) = non_empty(filter.day.as_deref()) {
            params.push(rusqlite::types::Value::Text(day));
            clauses.push(format!("{post_day} = ?{}", params.len()));
        }
        if let Some(state) = non_empty(filter.state.as_deref()) {
            match state.as_str() {
                "missing" => clauses.push(
                    "p.assessment_state IN ('pending', 'partial', 'unverified', 'unavailable', 'unassessed', 'external')"
                        .to_string(),
                ),
                "completed" => {
                    clauses.push("p.assessment_state IN ('verified', 'confirmed')".to_string())
                }
                "external" => clauses.push(format!(
                    "(p.assessment_state = 'external' OR {has_external_links} = 1)"
                )),
                _ => {
                    params.push(rusqlite::types::Value::Text(state));
                    clauses.push(format!("p.assessment_state = ?{}", params.len()));
                }
            }
        }
        if let Some(search) = non_empty(filter.search.as_deref()) {
            params.push(rusqlite::types::Value::Text(search));
            let idx = params.len();
            clauses.push(format!(
                "(instr(lower(COALESCE(p.title, '')), lower(?{idx})) > 0 \
                  OR instr(lower(p.post_id), lower(?{idx})) > 0 \
                  OR p.id = CAST(?{idx} AS INTEGER))"
            ));
        }
        if let Some(artist_id) = filter.artist_id {
            params.push(rusqlite::types::Value::Integer(artist_id));
            clauses.push(format!("s.artist_id = ?{}", params.len()));
        }
        Self { clauses, params }
    }

    fn where_sql(&self) -> String {
        if self.clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", self.clauses.join(" AND "))
        }
    }
}

fn query_filtered_set_snapshot(
    conn: &Connection,
    where_clause: &PostListWhere,
    post_day: &str,
) -> Result<(usize, String)> {
    let day_num =
        format!("(ABS(COALESCE(CAST(replace({post_day}, '-', '') AS INTEGER), 0)) % 100000000)");
    let where_sql = where_clause.where_sql();
    let sql = format!(
        "SELECT COUNT(*),
                COALESCE(MIN(p.id), 0), COALESCE(MAX(p.id), 0),
                COALESCE(SUM(p.id & 1073741823), 0), COALESCE(SUM((p.id >> 30) & 1073741823), 0),
                COALESCE(SUM(p.manifest_version & 65535), 0),
                COALESCE(SUM((p.manifest_version >> 16) & 65535), 0),
                COALESCE(SUM((((p.id & 1048575) * 2654435761) & 1048575) * (p.manifest_version & 65535)), 0),
                COALESCE(SUM({day_num}), 0),
                COALESCE(SUM((((p.id & 1048575) * 2246822519) & 1048575) * ({day_num} & 65535)), 0),
                COALESCE(SUM((((p.id & 1048575) * 3266489917) & 1048575) * (({day_num} >> 16) & 65535)), 0),
                COALESCE(SUM(CASE WHEN {post_day} = '' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(length({post_day})), 0),
                COALESCE(MIN({post_day}), ''),
                COALESCE(MAX({post_day}), '')
         FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         {where_sql}"
    );
    let (nums, min_day, max_day): ([i64; 13], String, String) = conn.prepare(&sql)?.query_row(
        rusqlite::params_from_iter(where_clause.params.iter()),
        |row| {
            let mut nums = [0_i64; 13];
            for (i, slot) in nums.iter_mut().enumerate() {
                *slot = row.get(i)?;
            }
            Ok((nums, row.get(13)?, row.get(14)?))
        },
    )?;

    let mut hasher = blake3::Hasher::new();
    for num in nums {
        hasher.update(&num.to_le_bytes());
    }
    for s in [&min_day, &max_day] {
        hasher.update(&(s.len() as u64).to_le_bytes());
        hasher.update(s.as_bytes());
    }
    Ok((
        nums[0].max(0) as usize,
        format!("snap_{}", hasher.finalize().to_hex()),
    ))
}

pub fn list_filtered_post_ids(
    conn: &Connection,
    subscription_id: Option<i64>,
    filter: &PostListFilter,
    limit: usize,
) -> Result<(Vec<i64>, bool)> {
    let post_day = post_day_sql("p", post_source_date_column(conn));
    let has_external_links = has_external_links_sql("p");
    let mut filter_where =
        PostListWhere::build(subscription_id, filter, &post_day, &has_external_links);
    let where_sql = filter_where.where_sql();
    filter_where.params.push(rusqlite::types::Value::Integer(
        (limit as i64).saturating_add(1),
    ));
    let limit_idx = filter_where.params.len();
    let mut ids = query_vec(
        conn,
        &format!(
            "SELECT p.id FROM kemono_posts p
             JOIN kemono_subscriptions s ON s.id = p.subscription_id
             {where_sql}
             ORDER BY CASE WHEN {post_day} = '' THEN 1 ELSE 0 END, {post_day} ASC, p.id ASC
             LIMIT ?{limit_idx}"
        ),
        rusqlite::params_from_iter(filter_where.params.iter()),
        |r| r.get::<_, i64>(0),
    )?;
    let truncated = ids.len() > limit;
    ids.truncate(limit);
    Ok((ids, truncated))
}

pub fn list_artist_posts_page(
    conn: &Connection,
    subscription_id: Option<i64>,
    cursor: Option<&str>,
    limit: Option<i64>,
    filter: PostListFilter,
) -> Result<StablePostPage> {
    let settings = get_pawchive_settings(conn)?;
    let limit = limit
        .unwrap_or(crate::DEFAULT_ITEM_PAGE_LIMIT)
        .clamp(1, crate::MAX_ITEM_PAGE_LIMIT);
    let cursor_key = cursor.map(decode_stable_cursor).transpose()?;
    let post_day = post_day_sql("p", post_source_date_column(conn));
    let has_external_links = has_external_links_sql("p");
    let mut filter_where =
        PostListWhere::build(subscription_id, &filter, &post_day, &has_external_links);

    let savepoint = SavepointGuard::begin(conn, "pawchive_artist_posts_page")?;
    let (total, snapshot_revision) = query_filtered_set_snapshot(conn, &filter_where, &post_day)?;

    let mut posts = if total == 0 {
        Vec::new()
    } else {
        if let Some((cursor_day, cursor_id)) = cursor_key.as_ref() {
            if cursor_day.is_empty() {
                filter_where
                    .params
                    .push(rusqlite::types::Value::Integer(*cursor_id));
                let id_idx = filter_where.params.len();
                filter_where
                    .clauses
                    .push(format!("({post_day} = '' AND p.id > ?{id_idx})"));
            } else {
                filter_where
                    .params
                    .push(rusqlite::types::Value::Text(cursor_day.clone()));
                let day_idx = filter_where.params.len();
                filter_where
                    .params
                    .push(rusqlite::types::Value::Integer(*cursor_id));
                let id_idx = filter_where.params.len();
                filter_where.clauses.push(format!(
                    "({post_day} = '' OR {post_day} > ?{day_idx} OR ({post_day} = ?{day_idx} AND p.id > ?{id_idx}))"
                ));
            }
        }
        let where_sql = filter_where.where_sql();
        filter_where
            .params
            .push(rusqlite::types::Value::Integer(limit + 1));
        let limit_idx = filter_where.params.len();
        query_vec(
            conn,
            &format!(
                "SELECT p.id, p.subscription_id, p.post_id, p.title, {post_day},
                        p.assessment_state, p.manifest_version, s.artist_id, a.name,
                        s.service, s.user_id, p.external_links
                 FROM kemono_posts p
                 JOIN kemono_subscriptions s ON s.id = p.subscription_id
                 LEFT JOIN artists a ON a.id = s.artist_id
                 {where_sql}
                 ORDER BY CASE WHEN {post_day} = '' THEN 1 ELSE 0 END, {post_day} ASC, p.id ASC
                 LIMIT ?{limit_idx}"
            ),
            rusqlite::params_from_iter(filter_where.params.iter()),
            |r| {
                let (post_id, service, user_id): (String, String, String) =
                    (r.get(2)?, r.get(9)?, r.get(10)?);
                let ext_links: Option<String> = r.get(11)?;
                let ext_count = external_link_count(ext_links.as_deref());
                Ok(StablePostRow {
                    id: r.get(0)?,
                    source_url: build_post_url(&service, &user_id, &post_id),
                    post_id,
                    subscription_id: r.get(1)?,
                    artist_id: r.get(7)?,
                    artist_name: r.get(8)?,
                    title: r.get(3)?,
                    day: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    state: r.get(5)?,
                    manifest_version: r.get(6)?,
                    has_external_links: ext_count > 0,
                    external_link_count: ext_count,
                    ..StablePostRow::default()
                })
            },
        )?
    };

    let truncated = posts.len() > limit as usize;
    posts.truncate(limit as usize);
    let next_cursor = truncated
        .then(|| posts.last().map(|r| encode_stable_cursor(&r.day, r.id)))
        .flatten();

    let page_ids: Vec<i64> = posts.iter().map(|r| r.id).collect();
    let assessment_by_post = assessments_by_post(conn, &page_ids, &settings)?;
    let mut manual_attempt_posts = HashSet::with_capacity(page_ids.len());
    for chunk in page_ids.chunks(200) {
        let ph = sql_placeholders(chunk.len(), 1);
        for id in query_vec(
            conn,
            &format!(
                "SELECT DISTINCT ap.post_id
                 FROM pawchive_attempt_posts ap
                 JOIN pawchive_attempts a ON a.attempt_id = ap.attempt_id
                 WHERE a.intent = 'manual' AND ap.post_id IN ({ph})"
            ),
            rusqlite::params_from_iter(chunk.iter()),
            |r| r.get::<_, i64>(0),
        )? {
            manual_attempt_posts.insert(id);
        }
    }

    for post in &mut posts {
        if let Some(a) = assessment_by_post.get(&post.id) {
            post.required_assets = a.required_assets;
            post.proven_assets = a.proven_assets;
            post.missing_assets = a.missing_assets;
            post.date_skipped = a.date_skipped;
            post.has_direct_files = a.required_assets > 0;
            post.direct_file_count = a.required_assets;
        }
        post.manual_attempt = manual_attempt_posts.contains(&post.id);
    }
    savepoint.release()?;

    Ok(StablePostPage {
        posts,
        total,
        next_cursor,
        snapshot_revision,
        truncated,
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubscriptionSummary {
    pub subscription_id: i64,
    pub enabled: bool,
    pub discovery_complete: bool,
    pub gap_days: usize,
    pub posts: usize,
    pub verified: usize,
    pub confirmed: usize,
    pub ignored: usize,
    pub partial: usize,
    pub pending: usize,
    pub unverified: usize,
    pub unavailable: usize,
    pub external: usize,
    pub not_required: usize,
    pub unresolved: usize,
}

pub fn subscription_summary(
    conn: &Connection,
    subscription_id: i64,
) -> Result<SubscriptionSummary> {
    let (enabled, discovery_complete): (i64, i64) = conn.query_row(
        "SELECT enabled, discovery_complete FROM kemono_subscriptions WHERE id = ?1",
        params![subscription_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut summary = SubscriptionSummary {
        subscription_id,
        enabled: enabled != 0,
        discovery_complete: discovery_complete != 0,
        gap_days: pending_coverage_day_count(conn, subscription_id)?,
        ..SubscriptionSummary::default()
    };
    let counts = query_vec(
        conn,
        "SELECT assessment_state, COUNT(*) FROM kemono_posts
         WHERE subscription_id = ?1 GROUP BY assessment_state",
        params![subscription_id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
    )?;
    for (state, count) in counts {
        let count = count.max(0) as usize;
        summary.posts += count;
        match PostState::parse(&state) {
            Some(PostState::Verified) => summary.verified += count,
            Some(PostState::Confirmed) => summary.confirmed += count,
            Some(PostState::Ignored) => summary.ignored += count,
            Some(PostState::Partial) => summary.partial += count,
            Some(PostState::Pending) => summary.pending += count,
            Some(PostState::Unverified) => summary.unverified += count,
            Some(PostState::Unavailable) => summary.unavailable += count,
            Some(PostState::External) => summary.external += count,
            Some(PostState::NotRequired) => summary.not_required += count,
            None => summary.unresolved += count,
        }
    }
    summary.unresolved += summary.partial
        + summary.pending
        + summary.unverified
        + summary.unavailable
        + summary.external;
    Ok(summary)
}

pub fn run_pawchive_reconcile(
    pool: &Arc<DbPool>,
    trigger: &str,
    only_subscription: Option<i64>,
) -> Result<serde_json::Value> {
    let sync_guard = PawchiveSyncGuard::attach_if_running();
    let result = run_pawchive_reconcile_inner(pool, trigger, only_subscription);
    sync_guard.disarm();
    result
}

fn run_pawchive_reconcile_inner(
    pool: &Arc<DbPool>,
    trigger: &str,
    only_subscription: Option<i64>,
) -> Result<serde_json::Value> {
    let run_id: i64 = {
        let conn = pool.get()?;
        conn.execute(
            "INSERT INTO pawchive_reconcile_runs (trigger, started_at, status)
             VALUES (?1, ?2, 'running')",
            params![trigger, Utc::now().to_rfc3339()],
        )?;
        conn.last_insert_rowid()
    };

    let run_result: Result<serde_json::Value> = (|| {
        let (observed, truncated, observation_failed) =
            match observe_post_folders(pool, only_subscription) {
                ObserveRound::Completed {
                    observed,
                    truncated,
                } => (observed, truncated, false),
                ObserveRound::Failed => (0, false, true),
            };
        let (digest, recovered) = {
            let conn = pool.get()?;
            let recovered = reset_stale_download_claims(&conn, 60)?;
            let _ = link_evidence_to_items(&conn);
            let digest = match only_subscription {
                Some(sub_id) => reassess_subscription_posts(&conn, sub_id)?,
                None => reassess_all_posts(&conn)?,
            };
            (digest, recovered)
        };
        let summary = serde_json::json!({
            "run_id": run_id,
            "trigger": trigger,
            "observed_folders": observed,
            "observation_truncated": truncated,
            "observation_failed": observation_failed,
            "recovered_claims": recovered,
            "posts": digest.posts,
            "verified": digest.verified,
            "confirmed": digest.confirmed,
            "partial": digest.partial,
            "pending": digest.pending,
            "unverified": digest.unverified,
            "unavailable": digest.unavailable,
            "external": digest.external,
            "not_required": digest.not_required,
            "claimable": digest.claimable(),
        });
        let conn = pool.get()?;
        conn.execute(
            "UPDATE pawchive_reconcile_runs SET finished_at = ?1, status = 'finished', summary = ?2
             WHERE id = ?3",
            params![Utc::now().to_rfc3339(), summary.to_string(), run_id],
        )?;
        record_pawchive_event(
            &conn,
            "info",
            "reconcile",
            None,
            "",
            &format!(
                "对账完成：{} 篇作品，{} 篇已核验、{} 篇已确认、{} 篇待核验、{} 篇可下载",
                digest.posts,
                digest.verified,
                digest.confirmed,
                digest.unverified,
                digest.claimable()
            ),
            trigger,
        );
        Ok(summary)
    })();
    if let Err(ref err) = run_result {
        if let Ok(conn) = pool.get() {
            let _ = conn.execute(
                "UPDATE pawchive_reconcile_runs SET finished_at = ?1, status = 'failed', summary = ?2
                 WHERE id = ?3 AND status = 'running'",
                params![
                    Utc::now().to_rfc3339(),
                    serde_json::json!({ "error": err.to_string() }).to_string(),
                    run_id
                ],
            );
        }
    }
    run_result
}

fn apply_throttle_response(
    throttle: &crate::pawchive_throttle::PawchiveThrottle,
    resp: &reqwest::Response,
) {
    match resp.status() {
        s if s.is_success() => throttle.note_success(),
        reqwest::StatusCode::TOO_MANY_REQUESTS => {
            throttle.note_rate_limit(retry_after_seconds(resp.headers()));
        }
        reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::UNAUTHORIZED => {
            throttle.note_access_denied();
        }
        _ => {}
    }
}

async fn paced_api_get_text(client: &reqwest::Client, url: &str, what: &str) -> Result<String> {
    let throttle = crate::pawchive_throttle::pawchive_throttle();
    throttle.wait().await;
    let resp = client
        .get(url)
        .header(reqwest::header::USER_AGENT, PAWCHIVE_USER_AGENT)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .context("failed to send request to pawchive api")?;
    apply_throttle_response(throttle, &resp);
    if !resp.status().is_success() {
        return Err(anyhow!(
            "pawchive api returned HTTP status {}",
            resp.status()
        ));
    }
    resp.text()
        .await
        .with_context(|| format!("failed to read {what} body"))
}

pub async fn fetch_creator_posts_api(
    client: &reqwest::Client,
    service: &str,
    user_id: &str,
    offset: u64,
) -> Result<Vec<PawchivePost>> {
    fetch_creator_posts_api_at(client, PAWCHIVE_API_BASE, service, user_id, offset).await
}

async fn fetch_creator_posts_api_at(
    client: &reqwest::Client,
    base: &str,
    service: &str,
    user_id: &str,
    offset: u64,
) -> Result<Vec<PawchivePost>> {
    let body = paced_api_get_text(
        client,
        &format!("{base}/{service}/user/{user_id}?o={offset}"),
        "posts response",
    )
    .await?;
    serde_json::from_str(&body).context("failed to parse posts json")
}

pub async fn fetch_post_detail(
    client: &reqwest::Client,
    service: &str,
    user_id: &str,
    post_id: &str,
) -> Result<PawchivePost> {
    fetch_post_detail_at(client, PAWCHIVE_API_BASE, service, user_id, post_id).await
}

pub(super) async fn fetch_post_detail_at(
    client: &reqwest::Client,
    base: &str,
    service: &str,
    user_id: &str,
    post_id: &str,
) -> Result<PawchivePost> {
    let body = paced_api_get_text(
        client,
        &format!("{base}/{service}/user/{user_id}/post/{post_id}"),
        "post detail",
    )
    .await?;
    if let Ok(post) = serde_json::from_str::<PawchivePost>(&body) {
        return Ok(post);
    }
    let mut posts: Vec<PawchivePost> =
        serde_json::from_str(&body).context("failed to parse post detail json")?;
    posts
        .pop()
        .ok_or_else(|| anyhow!("pawchive post detail response was an empty list"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostAwaitingDetail {
    pub post_db_id: i64,
    pub subscription_id: i64,
    pub service: String,
    pub user_id: String,
    pub post_id: String,
}

pub(super) fn posts_awaiting_detail(
    conn: &Connection,
    limit: usize,
    only_subscription: Option<i64>,
) -> Result<Vec<PostAwaitingDetail>> {
    query_vec(
        conn,
        "SELECT p.id, p.subscription_id, s.service, s.user_id, p.post_id
         FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         LEFT JOIN pawchive_remote_works w
                ON w.site_id = s.site_id AND w.service = s.service
               AND w.creator_id = s.user_id AND w.post_id = p.post_id
         LEFT JOIN pawchive_work_manifests m
                ON m.work_id = w.work_id AND m.is_current = 1
         WHERE COALESCE(m.completeness, '') IN ('unknown', 'legacy_unknown', '')
           AND (?2 IS NULL OR p.subscription_id = ?2)
         ORDER BY CASE WHEN COALESCE(NULLIF(p.published_at, ''), p.created_at, '') = ''
                       THEN 1 ELSE 0 END,
                  substr(COALESCE(NULLIF(p.published_at, ''), p.created_at, ''), 1, 10) ASC,
                  p.id ASC
         LIMIT ?1",
        params![limit as i64, only_subscription],
        |r| {
            Ok(PostAwaitingDetail {
                post_db_id: r.get(0)?,
                subscription_id: r.get(1)?,
                service: r.get(2)?,
                user_id: r.get(3)?,
                post_id: r.get(4)?,
            })
        },
    )
}

async fn log_event_async(
    pool: &Arc<DbPool>,
    level: &'static str,
    kind: &'static str,
    message: impl Into<String>,
    detail: impl Into<String>,
) -> Result<()> {
    let (message, detail) = (message.into(), detail.into());
    with_pool_blocking(pool, move |conn| {
        record_pawchive_event(conn, level, kind, None, "", &message, &detail);
        Ok(())
    })
    .await
}

async fn fetch_pending_post_details(
    pool: &Arc<DbPool>,
    client: &reqwest::Client,
    only_subscription: Option<i64>,
) -> Result<(usize, usize)> {
    let pending = with_pool_blocking(pool, move |conn| {
        posts_awaiting_detail(conn, PAWCHIVE_DETAIL_MAX_POSTS, only_subscription)
    })
    .await?;
    if pending.is_empty() {
        return Ok((0, 0));
    }
    let (mut read, mut failed) = (0usize, 0usize);
    for PostAwaitingDetail {
        subscription_id,
        service,
        user_id,
        post_id,
        ..
    } in pending
    {
        if crate::pawchive_throttle::pawchive_throttle().rate_limited() {
            break;
        }
        match fetch_post_detail(client, &service, &user_id, &post_id).await {
            Ok(post) => {
                let recorded = with_pool_blocking(pool, move |conn| {
                    Ok(record_discovered_posts(conn, subscription_id, &[post], None).is_ok())
                })
                .await?;
                if recorded {
                    read += 1;
                } else {
                    failed += 1;
                }
            }
            Err(err) => {
                if err.to_string().contains("HTTP status 404") {
                    // Mark partial with all `*_present = false` so existing files/links stay intact.
                    let dummy = PawchivePost {
                        id: post_id,
                        user: user_id,
                        service,
                        has_full: Some(false),
                        ..PawchivePost::default()
                    };
                    let _ = with_pool_blocking(pool, move |conn| {
                        let _ = record_discovered_posts(conn, subscription_id, &[dummy], None);
                        Ok(())
                    })
                    .await;
                }
                failed += 1;
            }
        }
    }
    if read > 0 || failed > 0 {
        let detail = if failed > 0 {
            format!("{failed} 篇详情未取到，留待下一轮")
        } else {
            String::new()
        };
        log_event_async(
            pool,
            "info",
            "detail",
            format!("核对 {read} 篇作品详情"),
            detail,
        )
        .await?;
    }
    Ok((read, failed))
}

pub struct DiscoveryOutcome {
    pub posts: Vec<PawchivePost>,
    pub next_offset: u64,
    pub complete: bool,
}

pub struct DiscoveryPage {
    pub offset: u64,
    pub posts: Vec<PawchivePost>,
    pub cursor_after: Option<u64>,
    pub reached_tail: bool,
}

pub async fn fetch_creator_posts_paged(
    client: &reqwest::Client,
    service: &str,
    user_id: &str,
    max_pages: usize,
) -> Result<Vec<PawchivePost>> {
    Ok(
        fetch_creator_posts_resumed(client, service, user_id, 0, max_pages, &mut |_| Ok(0))
            .await?
            .posts,
    )
}

pub async fn fetch_creator_posts_resumed(
    client: &reqwest::Client,
    service: &str,
    user_id: &str,
    start_offset: u64,
    max_pages: usize,
    on_page: &mut (dyn FnMut(DiscoveryPage) -> Result<usize> + Send),
) -> Result<DiscoveryOutcome> {
    fetch_creator_posts_resumed_at(
        client,
        PAWCHIVE_API_BASE,
        service,
        user_id,
        start_offset,
        max_pages,
        on_page,
    )
    .await
}

pub async fn fetch_creator_announcement_passwords_at(
    client: &reqwest::Client,
    base: &str,
    service: &str,
    user_id: &str,
) -> Vec<String> {
    fetch_creator_announcement_passwords_with_throttle(
        client,
        base,
        service,
        user_id,
        crate::pawchive_throttle::pawchive_throttle(),
    )
    .await
}

async fn fetch_creator_announcement_passwords_with_throttle(
    client: &reqwest::Client,
    base: &str,
    service: &str,
    user_id: &str,
    throttle: &crate::pawchive_throttle::PawchiveThrottle,
) -> Vec<String> {
    if throttle.rate_limited() {
        return Vec::new();
    }
    throttle.wait().await;
    if throttle.rate_limited() {
        return Vec::new();
    }
    let url = format!(
        "{}/{}/user/{}/announcements",
        base.trim_end_matches('/'),
        service.trim(),
        user_id.trim()
    );
    let resp = match client
        .get(&url)
        .header(reqwest::header::USER_AGENT, PAWCHIVE_USER_AGENT)
        .header("Accept", "text/css")
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    apply_throttle_response(throttle, &resp);
    let items: Vec<serde_json::Value> = if resp.status().is_success() {
        resp.text()
            .await
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    } else {
        return Vec::new();
    };
    let (mut found, mut seen) = (Vec::new(), HashSet::new());
    for content in items
        .iter()
        .filter_map(|v| v.get("content").and_then(|c| c.as_str()))
    {
        for pwd in extract_archive_passwords(content) {
            if seen.insert(pwd.clone()) {
                found.push(pwd);
            }
        }
    }
    found
}

pub async fn fetch_creator_announcement_passwords(
    client: &reqwest::Client,
    service: &str,
    user_id: &str,
) -> Vec<String> {
    fetch_creator_announcement_passwords_at(client, PAWCHIVE_API_BASE, service, user_id).await
}

pub(super) async fn fetch_creator_posts_resumed_at(
    client: &reqwest::Client,
    base: &str,
    service: &str,
    user_id: &str,
    start_offset: u64,
    max_pages: usize,
    on_page: &mut (dyn FnMut(DiscoveryPage) -> Result<usize> + Send),
) -> Result<DiscoveryOutcome> {
    fetch_creator_posts_resumed_core(
        client,
        base,
        service,
        user_id,
        start_offset,
        max_pages,
        |page| {
            let res = on_page(page);
            async move { res }
        },
    )
    .await
}

async fn fetch_creator_posts_resumed_core<F, Fut>(
    client: &reqwest::Client,
    base: &str,
    service: &str,
    user_id: &str,
    start_offset: u64,
    max_pages: usize,
    mut on_page: F,
) -> Result<DiscoveryOutcome>
where
    F: FnMut(DiscoveryPage) -> Fut,
    Fut: std::future::Future<Output = Result<usize>>,
{
    let start_page = (start_offset / PAWCHIVE_POSTS_PAGE_SIZE) as usize;
    let mut collected = Vec::new();
    let mut seen = HashSet::new();
    let mut complete = false;
    let mut pages_read = 0usize;
    let budget = max_pages.max(1);

    // Bounded drift sweep: forward from head (start_page > 0), backward before cursor (start_page > 1).
    let sweep_ranges: [Option<(usize, isize)>; 2] = [
        (start_page > 0).then_some((0usize, 1isize)),
        (start_page > 1).then_some((start_page.saturating_sub(1), -1isize)),
    ];
    for (mut page, step) in sweep_ranges.into_iter().flatten() {
        for swept in 1..=PAWCHIVE_DISCOVERY_SWEEP_MAX_PAGES {
            if crate::pawchive_throttle::pawchive_throttle().rate_limited() {
                break;
            }
            let offset = page as u64 * PAWCHIVE_POSTS_PAGE_SIZE;
            let posts = fetch_creator_posts_api_at(client, base, service, user_id, offset).await?;
            let received = posts.len();
            let fresh: Vec<PawchivePost> = posts
                .into_iter()
                .filter(|p| seen.insert(p.id.clone()))
                .collect();
            collected.extend(fresh.iter().cloned());
            let new_to_ledger = on_page(DiscoveryPage {
                offset,
                posts: fresh,
                cursor_after: None,
                reached_tail: false,
            })
            .await?;
            let all_new =
                received == PAWCHIVE_POSTS_PAGE_SIZE as usize && new_to_ledger >= received;
            if !all_new || swept >= PAWCHIVE_DISCOVERY_SWEEP_MAX_PAGES || (step < 0 && page == 0) {
                break;
            }
            page = (page as isize + step) as usize;
        }
    }

    for page in start_page..start_page + budget {
        if crate::pawchive_throttle::pawchive_throttle().rate_limited() {
            break;
        }
        let offset = page as u64 * PAWCHIVE_POSTS_PAGE_SIZE;
        let posts = fetch_creator_posts_api_at(client, base, service, user_id, offset).await?;
        let received = posts.len();
        pages_read += 1;
        let fresh: Vec<PawchivePost> = posts
            .into_iter()
            .filter(|p| seen.insert(p.id.clone()))
            .collect();
        collected.extend(fresh.iter().cloned());
        let reached_tail = received < PAWCHIVE_POSTS_PAGE_SIZE as usize;
        let cursor_after = if reached_tail {
            0
        } else {
            offset + PAWCHIVE_POSTS_PAGE_SIZE
        };
        on_page(DiscoveryPage {
            offset,
            posts: fresh,
            cursor_after: Some(cursor_after),
            reached_tail,
        })
        .await?;
        if reached_tail {
            complete = true;
            break;
        }
    }
    let next_offset = if complete {
        0
    } else {
        (start_page + pages_read) as u64 * PAWCHIVE_POSTS_PAGE_SIZE
    };
    Ok(DiscoveryOutcome {
        posts: collected,
        next_offset,
        complete,
    })
}

const AUTO_NETDISK_BASELINE_KEY: &str = "pawchive_auto_netdisk_baseline_v1";

pub(super) fn auto_netdisk_baseline(conn: &Connection) -> Result<i64> {
    conn.execute(
        "INSERT OR IGNORE INTO app_settings(key, value, updated_at)
         VALUES (?1, (SELECT COALESCE(MAX(id), 0) FROM kemono_posts), strftime('%s','now'))",
        [AUTO_NETDISK_BASELINE_KEY],
    )?;
    Ok(conn.query_row(
        "SELECT CAST(value AS INTEGER) FROM app_settings WHERE key = ?1",
        [AUTO_NETDISK_BASELINE_KEY],
        |r| r.get(0),
    )?)
}

pub(super) fn dispatch_subscription_netdisk(
    conn: &Connection,
    roots: &MediaRoots,
    baseline: i64,
) -> Result<usize> {
    use crate::netdisk::{
        bridge_move_is_isolated, create_bridge_task, default_bridge_identity,
        latest_bridge_session, load_bridge_task, load_netdisk_settings, netdisk_is_disconnected,
        resolve_netdisk_staging_directory, submit_bridge_task,
    };

    let settings = load_netdisk_settings(conn)?;
    if !settings.enabled || !settings.bridge_configured || netdisk_is_disconnected(conn)? {
        return Ok(0);
    }
    let bridge_id = default_bridge_identity();
    let Some(session_id) = latest_bridge_session(conn, bridge_id)? else {
        return Ok(0);
    };
    if settings.auto_start && !bridge_move_is_isolated(conn, bridge_id)? {
        return Ok(0);
    }
    let staging_dir = if settings.staging_dir.trim().is_empty() {
        resolve_netdisk_staging_directory(roots)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
    } else {
        settings.staging_dir.clone()
    };
    let has_external_links = has_external_links_sql("p");
    let post_day = post_day_sql("p", post_source_date_column(conn));
    let registered_current_filter = (!settings.auto_start).then_some(1_i64);
    let posts = query_vec(
        conn,
        &format!(
            "SELECT p.id, p.manifest_version,
                    (SELECT t.task_id FROM netdisk_bridge_tasks t WHERE t.post_id=p.id
                     ORDER BY t.created_at DESC, t.rowid DESC LIMIT 1),
                    p.post_id
             FROM kemono_posts p JOIN kemono_subscriptions s ON s.id = p.subscription_id
             WHERE p.id > ?1 AND s.enabled=1 AND s.mode='auto'
               AND (s.since_date IS NULL OR s.since_date='' OR {post_day}>=s.since_date)
               AND {has_external_links} = 1
               AND NOT EXISTS (
                   SELECT 1 FROM netdisk_bridge_tasks t WHERE t.post_id=p.id AND t.state != 'issued'
               )
               AND (?2 IS NULL OR NOT EXISTS (
                   SELECT 1 FROM netdisk_bridge_tasks t2 WHERE t2.post_id=p.id
                     AND t2.state = 'issued' AND t2.manifest_version = p.manifest_version
               ))
             ORDER BY p.id LIMIT 32",
        ),
        params![baseline, registered_current_filter],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
            ))
        },
    )?;

    let netdisk_event = |level: &str, msg: &str, detail: &str| {
        record_pawchive_event(conn, level, "netdisk", None, "", msg, detail);
    };
    let mut created = 0;
    for (post_id, manifest_version, existing_task, source_post_id) in posts {
        let task = if let Some(task_id) = existing_task {
            let Some(task) = load_bridge_task(conn, &task_id)? else {
                continue;
            };
            if task.state != crate::netdisk::BRIDGE_TASK_REGISTERED {
                continue;
            }
            if task.manifest_version != manifest_version {
                let (raw_links, content): (Option<String>, Option<String>) = query_opt(
                    conn,
                    "SELECT external_links, content FROM kemono_posts WHERE id = ?1",
                    [post_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?
                .unwrap_or((None, None));
                let current_links: Vec<String> = raw_links
                    .as_deref()
                    .and_then(|j| serde_json::from_str(j).ok())
                    .unwrap_or_default();
                if current_links.is_empty() {
                    continue;
                }
                let derived_password = content
                    .as_deref()
                    .and_then(|c| extract_archive_passwords(c).into_iter().next());
                let refrozen = conn.execute(
                    "UPDATE netdisk_bridge_tasks
                     SET manifest_version = ?1, links = ?2,
                         password = COALESCE(?3, password), updated_at = ?4
                     WHERE task_id = ?5 AND state = ?6",
                    params![
                        manifest_version,
                        serde_json::to_string(&current_links)?,
                        derived_password,
                        Utc::now().timestamp(),
                        task.task_id,
                        crate::netdisk::BRIDGE_TASK_REGISTERED
                    ],
                )?;
                if refrozen == 0 {
                    continue;
                }
                let Some(refrozen) = load_bridge_task(conn, &task_id)? else {
                    continue;
                };
                refrozen
            } else {
                task
            }
        } else {
            match create_bridge_task(conn, bridge_id, &session_id, post_id, &[], None) {
                Ok(task) => {
                    created += 1;
                    task
                }
                Err(_) => {
                    netdisk_event("warn", "网盘任务登记失败", &source_post_id);
                    continue;
                }
            }
        };
        if settings.auto_start && submit_bridge_task(conn, &task, &staging_dir).is_err() {
            netdisk_event("warn", "网盘任务待开始", &source_post_id);
        }
    }
    if created > 0 {
        netdisk_event("info", &format!("新建 {created} 个网盘任务"), "scheduled");
    }
    Ok(created)
}

pub async fn run_pawchive_sync(
    pool: Arc<DbPool>,
    roots: MediaRoots,
    trigger: SyncTrigger,
    only_subscription: Option<i64>,
) -> Result<serde_json::Value> {
    let sync_guard = PawchiveSyncGuard::attach_if_running();
    let result = run_pawchive_sync_inner(pool, roots, trigger, only_subscription).await;
    sync_guard.disarm();
    result
}

fn record_round_event(conn: &Connection, level: &str, msg: &str, trigger: SyncTrigger) {
    record_pawchive_event(conn, level, "round", None, "", msg, trigger.as_str());
}

async fn run_pawchive_sync_inner(
    pool: Arc<DbPool>,
    roots: MediaRoots,
    trigger: SyncTrigger,
    only_subscription: Option<i64>,
) -> Result<serde_json::Value> {
    let (settings, subscriptions) = with_pool_blocking(&pool, |conn| {
        Ok((get_pawchive_settings(conn)?, list_subscriptions(conn)?))
    })
    .await?;
    if !settings.enabled {
        log_event_async(
            &pool,
            "warn",
            "round",
            "未执行：订阅下载总开关未开启",
            trigger.as_str(),
        )
        .await?;
        return Ok(serde_json::json!({
            "enabled": false,
            "trigger": trigger.as_str(),
            "synced_subscriptions": 0,
            "discovered_posts": 0,
            "downloaded_files": 0,
            "missing_days": 0,
        }));
    }
    let netdisk_baseline =
        if settings.auto_netdisk && trigger.downloads() && only_subscription.is_none() {
            Some(with_pool_blocking(&pool, auto_netdisk_baseline).await?)
        } else {
            None
        };
    let client = pawchive_http_client()?;

    let (mut synced_subs, mut discovered_posts, mut downloaded_files) = (0, 0, 0);
    let (mut missing_days_before, mut discovery_failures, mut discovery_incomplete) = (0, 0, false);

    let covers_all = matches!(trigger, SyncTrigger::Manual | SyncTrigger::Check);
    let in_round = |sub: &&SubscriptionRecord| {
        only_subscription.is_none_or(|id| sub.id == id)
            && (covers_all || (sub.enabled && sub.mode.is_auto()))
    };
    for sub in subscriptions.iter().filter(in_round) {
        if crate::pawchive_throttle::pawchive_throttle().rate_limited() {
            break;
        }
        let start_offset = sub.discovery_offset.max(0) as u64;
        let artist_name = sub.artist_name.clone().unwrap_or_default();
        let since_date = sub.since_date.clone();
        let sub_id = sub.id;
        let page_posts_ctr = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pages_saved_ctr = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (page_pool, page_posts_ref, pages_saved_ref) = (
            Arc::clone(&pool),
            Arc::clone(&page_posts_ctr),
            Arc::clone(&pages_saved_ctr),
        );
        let posts_res = fetch_creator_posts_resumed_core(
            &client,
            PAWCHIVE_API_BASE,
            &sub.service,
            &sub.user_id,
            start_offset,
            PAWCHIVE_DISCOVERY_MAX_PAGES,
            move |page: DiscoveryPage| {
                let (page_pool, since_date, posts_ref, saved_ref) = (
                    Arc::clone(&page_pool),
                    since_date.clone(),
                    Arc::clone(&page_posts_ref),
                    Arc::clone(&pages_saved_ref),
                );
                async move {
                    let new_posts = with_pool_blocking(&page_pool, move |conn| {
                        let new_posts = record_discovered_posts(
                            conn,
                            sub_id,
                            &page.posts,
                            since_date.as_deref(),
                        )?;
                        if let Some(next) = page.cursor_after {
                            conn.execute(
                                "UPDATE kemono_subscriptions
                                 SET discovery_offset = ?1, discovery_complete = ?2, updated_at = ?3
                                 WHERE id = ?4",
                                params![
                                    next as i64,
                                    page.reached_tail as i64,
                                    Utc::now().to_rfc3339(),
                                    sub_id
                                ],
                            )?;
                        }
                        Ok(new_posts)
                    })
                    .await?;
                    posts_ref.fetch_add(new_posts, std::sync::atomic::Ordering::Relaxed);
                    saved_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Ok(new_posts)
                }
            },
        )
        .await;
        let page_posts = page_posts_ctr.load(std::sync::atomic::Ordering::Relaxed);
        let pages_saved = pages_saved_ctr.load(std::sync::atomic::Ordering::Relaxed);
        let announcement_pwds = if posts_res.is_ok()
            && !crate::pawchive_throttle::pawchive_throttle().rate_limited()
            && sub.artist_id.unwrap_or(0) > 0
        {
            fetch_creator_announcement_passwords(&client, &sub.service, &sub.user_id).await
        } else {
            Vec::new()
        };
        let sub_artist_id = sub.artist_id;
        let sub_discovery_complete = sub.discovery_complete;
        let settings_for_sub = settings.clone();
        let posts_summary = posts_res.map(|o| (o.next_offset, o.complete));
        let rate_limited_now = crate::pawchive_throttle::pawchive_throttle().rate_limited();
        let (s_synced, s_disc, s_miss, s_fail, s_inc) = with_pool_blocking(&pool, move |conn| {
            if let Some(aid) = sub_artist_id.filter(|&id| id > 0) {
                for pwd in &announcement_pwds {
                    crate::archive_ops::seed_artist_archive_password(conn, aid, pwd);
                }
            }
            match posts_summary {
                Ok((next_offset, complete)) => {
                    if pages_saved == 0 && next_offset == start_offset && rate_limited_now {
                        return Ok((0, 0, 0, 0, !sub_discovery_complete));
                    }
                    let _ = reassess_subscription(conn, sub_id, &settings_for_sub);
                    let _ = refresh_subscription_coverage(conn, sub_id);
                    let now = Utc::now().to_rfc3339();
                    let _ = conn.execute(
                        "UPDATE kemono_subscriptions
                         SET discovery_offset = ?1, last_discovery_at = ?2,
                             discovery_complete = ?3, last_error = NULL, updated_at = ?2
                         WHERE id = ?4",
                        params![next_offset as i64, now, complete as i64, sub_id],
                    );
                    let pending_count = pending_coverage_day_count(conn, sub_id).unwrap_or(0);
                    let pending = pending_coverage_days(conn, sub_id).unwrap_or_default();
                    record_pawchive_event(
                        conn,
                        "info",
                        "discover",
                        Some(sub_id),
                        &artist_name,
                        &format!("发现 {page_posts} 个帖子，{pending_count} 天待补"),
                        &coverage_gap_summary(&pending),
                    );
                    Ok((1, page_posts, pending_count, 0, !complete))
                }
                Err(e) => {
                    let err_str = e.to_string();
                    let pending_count = pending_coverage_day_count(conn, sub_id).unwrap_or(0);
                    let _ = conn.execute(
                        "UPDATE kemono_subscriptions SET last_error = ?1, updated_at = ?2 WHERE id = ?3",
                        params![err_str, Utc::now().to_rfc3339(), sub_id],
                    );
                    record_pawchive_event(
                        conn,
                        "error",
                        "discover",
                        Some(sub_id),
                        &artist_name,
                        "检查失败",
                        &format!("{err_str}（已保存 {pages_saved} 页，{page_posts} 个帖子）"),
                    );
                    Ok((0, page_posts, pending_count, 1, false))
                }
            }
        })
        .await?;
        synced_subs += s_synced;
        discovered_posts += s_disc;
        missing_days_before += s_miss;
        discovery_failures += s_fail;
        discovery_incomplete |= s_inc;
    }

    let roots_for_reconcile = roots.clone();
    with_pool_blocking(&pool, move |conn| {
        let recovered = reset_stale_download_claims(conn, 60)?;
        let restored = reconcile_published_files(conn, &roots_for_reconcile).unwrap_or(0);
        if recovered > 0 || restored > 0 {
            let _ = reassess_all_posts(conn);
            record_round_event(
                conn,
                "warn",
                &format!("{recovered} 个中断的下载已重新排队，{restored} 个已发布文件已按账本恢复"),
                trigger,
            );
        }
        Ok(())
    })
    .await?;

    if let Err(error) = fetch_pending_post_details(&pool, &client, only_subscription).await {
        log_event_async(
            &pool,
            "warn",
            "detail",
            "作品详情核对未完成",
            error.to_string(),
        )
        .await?;
    }

    let observe_pool = Arc::clone(&pool);
    let observe_outcome =
        tokio::task::spawn_blocking(move || observe_post_folders(&observe_pool, only_subscription))
            .await
            .map_err(|err| anyhow!("pawchive folder observation task failed: {err}"))?;
    let (observed, observation_truncated) = match observe_outcome {
        ObserveRound::Completed {
            observed,
            truncated,
        } => (observed, truncated),
        ObserveRound::Failed => {
            log_event_async(
                &pool,
                "warn",
                "round",
                "作品目录核对未完成",
                "本轮未能读取本地目录，不据此判定缺失",
            )
            .await?;
            (0, false)
        }
    };
    if observed > 0 || observation_truncated {
        with_pool_blocking(&pool, move |conn| {
            record_round_event(
                conn,
                "info",
                &format!("已核对 {observed} 篇作品的本地目录"),
                trigger,
            );
            if observation_truncated {
                record_round_event(
                    conn,
                    "warn",
                    &format!("本轮只核对了前 {PAWCHIVE_OBSERVE_MAX_POSTS} 篇，其余留待下一轮"),
                    trigger,
                );
            }
            Ok(())
        })
        .await?;
    }

    let (rows, outstanding_posts): (Vec<(i64, String)>, usize) =
        if trigger.downloads() && only_subscription.is_none() {
            with_pool_blocking(&pool, move |conn| {
                let queue = schedule_round_order(conn, matches!(trigger, SyncTrigger::Scheduled))?;
                let dirs: std::collections::HashMap<i64, String> = query_vec(
                    conn,
                    "SELECT id, target_dir FROM kemono_subscriptions",
                    [],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                )?
                .into_iter()
                .collect();
                let rows = queue
                    .posts
                    .into_iter()
                    .map(|s| {
                        (
                            s.post_id,
                            dirs.get(&s.subscription_id).cloned().unwrap_or_default(),
                        )
                    })
                    .collect();
                Ok((rows, queue.outstanding))
            })
            .await?
        } else {
            (Vec::new(), 0)
        };

    if outstanding_posts > rows.len() {
        log_event_async(
            &pool,
            "warn",
            "round",
            format!(
                "本轮队列取了 {} / {outstanding_posts} 篇待办（每位画师每轮上限 {PAWCHIVE_ROUND_MAX_POSTS_PER_SUBSCRIPTION} 篇），其余留待下一轮",
                rows.len()
            ),
            trigger.as_str(),
        )
        .await?;
    }

    for (post_id, target_dir) in rows {
        if crate::pawchive_throttle::pawchive_throttle().rate_limited() {
            break;
        }
        let artist_dir = PathBuf::from(&target_dir);
        match download_post_files_with_settings(
            &pool,
            &client,
            post_id,
            &artist_dir,
            &roots,
            &settings,
        )
        .await
        {
            Ok(cnt) => downloaded_files += cnt,
            Err(error) => {
                let _ = log_event_async(
                    &pool,
                    "warn",
                    "download",
                    "作品下载未开始",
                    format!("{post_id}: {error}"),
                )
                .await;
            }
        }
    }

    if let Some(wait) = crate::pawchive_throttle::pawchive_throttle().seconds_until_allowed() {
        let _ = log_event_async(
            &pool,
            "warn",
            "round",
            format!("源站限流，本轮提前结束（等待 {wait} 秒）"),
            trigger.as_str(),
        )
        .await;
    }

    let netdisk_jobs = if let Some(baseline) = netdisk_baseline {
        let roots_nd = roots.clone();
        with_pool_blocking(&pool, move |conn| {
            dispatch_subscription_netdisk(conn, &roots_nd, baseline)
        })
        .await?
    } else {
        0
    };

    let in_round_sub_ids: Vec<i64> = subscriptions
        .iter()
        .filter(in_round)
        .map(|sub| sub.id)
        .collect();
    let total_subscriptions = subscriptions.len();
    let (final_missing_days, covered_subscriptions) = with_pool_blocking(&pool, move |conn| {
        let _ = link_evidence_to_items(conn);
        let covered = in_round_sub_ids.len();
        let total: usize = in_round_sub_ids
            .into_iter()
            .map(|id| pending_coverage_day_count(conn, id).unwrap_or(0))
            .sum();
        let discovery_note = if discovery_failures > 0 {
            format!("，{discovery_failures} 个订阅发现失败")
        } else if discovery_incomplete {
            "，历史尚未遍历完".to_string()
        } else {
            String::new()
        };
        let summary_msg = if trigger.downloads() {
            format!(
                "同步完成：{synced_subs}/{covered} 个订阅，新增 {discovered_posts} 个帖子，下载 {downloaded_files} 个文件，{total} 天待补{discovery_note}"
            )
        } else {
            format!(
                "检查完成：{synced_subs}/{covered} 个订阅，新增 {discovered_posts} 个帖子，{total} 天待补{discovery_note}"
            )
        };
        record_round_event(conn, "info", &summary_msg, trigger);
        Ok((total, covered))
    })
    .await?;

    Ok(serde_json::json!({
        "enabled": true,
        "trigger": trigger.as_str(),
        "synced_subscriptions": synced_subs,
        "covered_subscriptions": covered_subscriptions,
        "total_subscriptions": total_subscriptions,
        "discovery_failures": discovery_failures,
        "discovery_incomplete": discovery_incomplete,
        "discovered_posts": discovered_posts,
        "downloaded_files": downloaded_files,
        "netdisk_jobs": netdisk_jobs,
        "missing_days_before": missing_days_before,
        "missing_days": final_missing_days,
    }))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PawchiveSyncStatus {
    pub running: bool,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub trigger: Option<String>,
    pub last_error: Option<String>,
    /// Named `last_summary` (not `last_result`) to satisfy frontend contract tests.
    pub last_summary: Option<serde_json::Value>,
}

static PAWCHIVE_SYNC_STATUS: OnceLock<Mutex<PawchiveSyncStatus>> = OnceLock::new();
static PAWCHIVE_LAST_ROUND: OnceLock<Mutex<Option<std::time::Instant>>> = OnceLock::new();

fn lock_once<T: Default>(cell: &'static OnceLock<Mutex<T>>) -> std::sync::MutexGuard<'static, T> {
    cell.get_or_init(|| Mutex::new(T::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn lock_sync_status() -> std::sync::MutexGuard<'static, PawchiveSyncStatus> {
    lock_once(&PAWCHIVE_SYNC_STATUS)
}

fn lock_last_round() -> std::sync::MutexGuard<'static, Option<std::time::Instant>> {
    lock_once(&PAWCHIVE_LAST_ROUND)
}

pub fn pawchive_round_due(interval_hours: u32) -> bool {
    let interval = std::time::Duration::from_secs(u64::from(interval_hours.max(1)) * 3600);
    lock_last_round().is_none_or(|last| last.elapsed() >= interval)
}

pub fn pawchive_sync_status() -> PawchiveSyncStatus {
    lock_sync_status().clone()
}

pub fn try_begin_pawchive_sync(trigger: SyncTrigger) -> bool {
    let mut guard = lock_sync_status();
    if guard.running {
        return false;
    }
    guard.running = true;
    guard.started_at = Some(Utc::now().to_rfc3339());
    guard.finished_at = None;
    guard.trigger = Some(trigger.as_str().to_string());
    guard.last_error = None;
    *lock_last_round() = Some(std::time::Instant::now());
    true
}

pub(super) struct PawchiveSyncGuard {
    active: bool,
}

impl PawchiveSyncGuard {

    fn attach_if_running() -> Self {
        Self {
            active: lock_sync_status().running,
        }
    }

    fn disarm(mut self) {
        self.active = false;
    }
}

impl Drop for PawchiveSyncGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut guard = lock_sync_status();
        if guard.running {
            guard.running = false;
            guard.finished_at = Some(Utc::now().to_rfc3339());
            guard.last_error = Some("sync task aborted or panicked".to_string());
        }
    }
}

pub fn finish_pawchive_sync(result: Result<serde_json::Value>) {
    let mut guard = lock_sync_status();
    guard.running = false;
    guard.finished_at = Some(Utc::now().to_rfc3339());
    match result {
        Ok(value) => {
            guard.last_error = None;
            guard.last_summary = Some(value);
        }
        Err(error) => {
            guard.last_error = Some(error.to_string());
        }
    }
}

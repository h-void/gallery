//! Manual post selection, acquisition attempts, scoped file download, and post decisions.

use super::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManualResourcePlan {
    pub file_id: i64,
    pub post_id: i64,
    pub resource_key: String,
    pub file_type: String,
    pub planned_state: String,
    pub target_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManualPostPlan {
    pub post_id: i64,
    pub post_id_value: String,
    pub work_id: String,
    pub title: Option<String>,
    pub day: String,
    pub state: String,
    pub manifest_version: i64,
    pub resources: Vec<ManualResourcePlan>,
    pub no_direct_resources: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionOutcome {
    pub selection_id: String,
    pub request_id: String,
    pub reused: bool,
    pub posts: usize,
    pub resources: usize,
    pub expires_at: String,
    pub plans: Vec<ManualPostPlan>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionError {
    RequestConflict,
    UnknownPosts(Vec<i64>),
    ExpiredSelection(String),
    NotFound(String),
    Internal(String),
}

impl std::fmt::Display for SelectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RequestConflict => write!(f, "request id already used for another request"),
            Self::UnknownPosts(ids) => write!(f, "unknown posts: {ids:?}"),
            Self::ExpiredSelection(id) => write!(f, "selection expired: {id}"),
            Self::NotFound(id) => write!(f, "not found: {id}"),
            Self::Internal(err) => write!(f, "internal error: {err}"),
        }
    }
}

impl std::error::Error for SelectionError {}

/// Automatic rounds obey switches/assessment; manual attempts bypass scheduling
/// switches while still obeying authorized roots and no-overwrite publish.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DownloadPostPolicy<'a> {
    Automatic,
    Manual {
        attempt_id: &'a str,
        force_file_ids: &'a [i64],
    },
}

impl DownloadPostPolicy<'_> {
    pub(super) fn honours_assessment(&self) -> bool {
        matches!(self, Self::Automatic)
    }

    pub(super) fn is_manual(&self) -> bool {
        matches!(self, Self::Manual { .. })
    }

    pub(super) fn attempt_id(&self) -> Option<&str> {
        match self {
            Self::Automatic => None,
            Self::Manual { attempt_id, .. } => Some(attempt_id),
        }
    }

    pub(super) fn excludes_file(&self, file_id: i64) -> bool {
        match self {
            Self::Automatic => false,
            Self::Manual { force_file_ids, .. } => {
                !force_file_ids.is_empty() && !force_file_ids.contains(&file_id)
            }
        }
    }

    pub(super) fn job_scope(&self, post_id: &str, file_id: i64) -> String {
        match self {
            Self::Automatic => format!("{post_id}:{file_id}"),
            Self::Manual { attempt_id, .. } => format!("{post_id}:{file_id}:{attempt_id}"),
        }
    }
}

pub(super) fn attempt_target_suffix(
    post_db_id: i64,
    file_id: i64,
    policy: DownloadPostPolicy<'_>,
) -> String {
    match policy {
        DownloadPostPolicy::Automatic => target_suffix(post_db_id, &file_id.to_string()),
        DownloadPostPolicy::Manual { attempt_id, .. } => ledger_digest(
            "at",
            &[&post_db_id.to_string(), &file_id.to_string(), attempt_id],
        )
        .chars()
        .take(8)
        .collect(),
    }
}

pub const PAWCHIVE_SELECTION_TTL_MINUTES: i64 = 30;
pub const PAWCHIVE_FILTER_SELECTION_MAX_POSTS: usize = 5000;

pub fn plan_manual_post(
    conn: &Connection,
    post_db_id: i64,
    settings: &PawchiveSettings,
) -> Result<Option<ManualPostPlan>> {
    plan_manual_post_with_source_date(conn, post_db_id, settings, post_source_date_column(conn))
}

fn plan_manual_post_with_source_date(
    conn: &Connection,
    post_db_id: i64,
    settings: &PawchiveSettings,
    source_date: &str,
) -> Result<Option<ManualPostPlan>> {
    let post_day = post_day_sql("p", source_date);
    let post: Option<(i64, String, Option<String>, String, i64, String)> = conn
        .prepare_cached(&format!(
            "SELECT p.subscription_id, p.post_id, p.title, {post_day},
                    p.manifest_version, p.assessment_state
             FROM kemono_posts p WHERE p.id = ?1"
        ))?
        .query_row(params![post_db_id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .optional()?;
    let Some((subscription_id, post_id_value, title, day, manifest_version, state)) = post else {
        return Ok(None);
    };
    let work_id = work_id_for_post(conn, post_db_id)?.unwrap_or_default();
    if !work_id.is_empty() {
        let up_to_date = ledger_holds_observation(
            conn,
            subscription_id,
            &work_id,
            &manifest_version.to_string(),
            None,
        )
        .unwrap_or(false)
            && !conn
                .prepare_cached(
                    "SELECT EXISTS(
                         SELECT 1 FROM kemono_files f
                         WHERE f.post_id = ?1 AND f.delivery_source = 'download'
                           AND f.integrity = 'verified' AND f.publish_job_id IS NOT NULL
                           AND NOT EXISTS (
                               SELECT 1 FROM pawchive_acquisition_events e
                               WHERE e.work_id = ?2 AND e.evidence_strength = 'strong'
                                 AND e.publish_job_id = f.publish_job_id
                           )
                     )",
                )
                .and_then(|mut s| {
                    s.query_row(params![post_db_id, work_id], |r| r.get::<_, bool>(0))
                })
                .unwrap_or(true);
        if !up_to_date {
            let _ = materialize_work_ledger(conn, post_db_id);
        }
    }

    let acquired: HashSet<String> = if work_id.is_empty() {
        HashSet::new()
    } else {
        query_vec_cached(
            conn,
            "SELECT resource_version_id FROM pawchive_acquisition_events
             WHERE work_id = ?1 AND evidence_strength = 'strong'",
            params![work_id],
            |r| r.get::<_, String>(0),
        )?
        .into_iter()
        .collect()
    };

    let mut resources = Vec::new();
    for file in list_post_files(conn, post_db_id)? {
        if !file.present_in_manifest || !wants_type(settings, &file.file_type) {
            continue;
        }
        let (version_key, _) = resource_version_evidence(
            file.expected_blake3.as_deref().unwrap_or(""),
            &file.hash_source,
            &file.resume_validator,
            file.expected_length,
        );
        let rvid = resource_version_id_for(&work_id, &file.source_identity, &version_key);
        resources.push(ManualResourcePlan {
            file_id: file.id,
            post_id: post_db_id,
            resource_key: file.remote_path,
            file_type: file.file_type,
            planned_state: if acquired.contains(&rvid) {
                "covered"
            } else {
                "fetch"
            }
            .to_string(),
            target_path: file.target_path,
        });
    }

    Ok(Some(ManualPostPlan {
        post_id: post_db_id,
        post_id_value,
        work_id,
        title,
        day,
        state,
        manifest_version,
        no_direct_resources: resources.is_empty(),
        resources,
    }))
}

fn selection_fingerprint(post_ids: &[i64], file_ids: &[i64]) -> String {
    let sorted = |ids: &[i64]| {
        let mut out: Vec<String> = ids.iter().map(i64::to_string).collect();
        out.sort();
        out.dedup();
        out
    };
    let (posts, files) = (sorted(post_ids), sorted(file_ids));
    let mut parts: Vec<&str> = vec!["selection", "v1"];
    parts.extend(posts.iter().map(String::as_str));
    parts.push("|");
    parts.extend(files.iter().map(String::as_str));
    ledger_digest("sel", &parts)
}

#[derive(Debug, Clone)]
pub struct FilterSelectionOutcome {
    pub outcome: SelectionOutcome,
    pub matched: usize,
    pub truncated: bool,
}

pub fn record_selection_for_filter(
    conn: &Connection,
    request_id: &str,
    subscription_id: Option<i64>,
    filter: &PostListFilter,
    file_ids: &[i64],
    settings: &PawchiveSettings,
) -> Result<FilterSelectionOutcome, SelectionError> {
    let (post_ids, truncated) = list_filtered_post_ids(
        conn,
        subscription_id,
        filter,
        PAWCHIVE_FILTER_SELECTION_MAX_POSTS,
    )
    .map_err(|e| SelectionError::Internal(e.to_string()))?;
    if post_ids.is_empty() {
        return Err(SelectionError::UnknownPosts(Vec::new()));
    }
    let matched = if truncated {
        PAWCHIVE_FILTER_SELECTION_MAX_POSTS
    } else {
        post_ids.len()
    };
    let outcome = record_selection(conn, request_id, &post_ids, file_ids, settings)?;
    Ok(FilterSelectionOutcome {
        outcome,
        matched,
        truncated,
    })
}

impl From<rusqlite::Error> for SelectionError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Internal(err.to_string())
    }
}

fn reuse_frozen_selection(
    conn: &Connection,
    request_id: &str,
    fingerprint: &str,
) -> Result<Option<SelectionOutcome>, SelectionError> {
    let existing: Option<(String, String, i64, i64, String)> = query_opt(
        conn,
        "SELECT selection_id, request_fingerprint, posts, resources, expires_at
             FROM pawchive_selections WHERE request_id = ?1",
        params![request_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    let Some((selection_id, stored_fp, posts, resources, expires_at)) = existing else {
        return Ok(None);
    };
    if stored_fp != fingerprint {
        return Err(SelectionError::RequestConflict);
    }
    Ok(Some(SelectionOutcome {
        selection_id,
        request_id: request_id.to_string(),
        reused: true,
        posts: posts as usize,
        resources: resources as usize,
        expires_at,
        plans: Vec::new(),
    }))
}

pub fn record_selection(
    conn: &Connection,
    request_id: &str,
    post_ids: &[i64],
    file_ids: &[i64],
    settings: &PawchiveSettings,
) -> Result<SelectionOutcome, SelectionError> {
    let request_id = request_id.trim();
    if request_id.is_empty() {
        return Err(SelectionError::NotFound(
            "request id is required".to_string(),
        ));
    }
    let mut wanted_posts = post_ids.to_vec();
    wanted_posts.sort();
    wanted_posts.dedup();
    if wanted_posts.is_empty() {
        return Err(SelectionError::UnknownPosts(Vec::new()));
    }
    let fingerprint = selection_fingerprint(&wanted_posts, file_ids);
    if let Some(outcome) = reuse_frozen_selection(conn, request_id, &fingerprint)? {
        return Ok(outcome);
    }

    let source_date = post_source_date_column(conn);
    let mut missing = Vec::new();
    let mut plans = Vec::with_capacity(wanted_posts.len());
    for post_id in &wanted_posts {
        match plan_manual_post_with_source_date(conn, *post_id, settings, source_date) {
            Ok(Some(plan)) => plans.push(plan),
            Ok(None) => missing.push(*post_id),
            Err(e) => return Err(SelectionError::Internal(e.to_string())),
        }
    }
    if !missing.is_empty() {
        return Err(SelectionError::UnknownPosts(missing));
    }

    let requested_files: HashSet<i64> = file_ids.iter().copied().collect();
    if !requested_files.is_empty() {
        for plan in &mut plans {
            plan.resources
                .retain(|r| requested_files.contains(&r.file_id));
            plan.no_direct_resources = plan.resources.is_empty();
        }
    }

    let now = Utc::now();
    let created_at = now.to_rfc3339();
    let expires_at = (now + Duration::minutes(PAWCHIVE_SELECTION_TTL_MINUTES)).to_rfc3339();
    let selection_id = ledger_digest("selid", &[request_id, &fingerprint, &created_at]);
    let resource_count: usize = plans.iter().map(|p| p.resources.len()).sum();

    let tx = crate::db::begin_immediate_tx(conn)?;
    let inserted = match tx.execute(
        "INSERT INTO pawchive_selections
             (selection_id, request_id, request_fingerprint, posts, resources, created_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            selection_id,
            request_id,
            fingerprint,
            plans.len() as i64,
            resource_count as i64,
            created_at,
            expires_at
        ],
    ) {
        Ok(n) => n,
        Err(error) => {
            if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
                let _ = tx.rollback();
                if let Some(outcome) = reuse_frozen_selection(conn, request_id, &fingerprint)? {
                    return Ok(outcome);
                }
            }
            return Err(error.into());
        }
    };
    debug_assert!(inserted == 1);
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO pawchive_selection_members
                 (selection_id, post_id, work_id, manifest_version, resource_key,
                  resource_version_id, target_path, planned_state)
             VALUES (?1, ?2, ?3, ?4, ?5, '', ?6, ?7)
             ON CONFLICT(selection_id, post_id, resource_key) DO NOTHING",
        )?;
        for plan in &plans {
            for r in &plan.resources {
                stmt.execute(params![
                    selection_id,
                    plan.post_id,
                    plan.work_id,
                    plan.manifest_version,
                    r.resource_key,
                    r.target_path,
                    r.planned_state
                ])?;
            }
        }
    }
    tx.commit()?;

    Ok(SelectionOutcome {
        selection_id,
        request_id: request_id.to_string(),
        reused: false,
        posts: plans.len(),
        resources: resource_count,
        expires_at,
        plans,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttemptOutcome {
    pub attempt_id: String,
    pub selection_id: String,
    pub request_id: String,
    pub posts: usize,
    pub resources: usize,
    pub no_direct_resources: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptError {
    RequestConflict(String),
    SelectionExpired(String),
    SelectionEmpty(String),
    NotFound(String),
    Internal(String),
}

impl std::fmt::Display for AttemptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RequestConflict(id) => {
                write!(f, "request id already used for another selection: {id}")
            }
            Self::SelectionExpired(id) => write!(f, "selection expired: {id}"),
            Self::SelectionEmpty(id) => write!(f, "selection holds no resource to fetch: {id}"),
            Self::NotFound(id) => write!(f, "not found: {id}"),
            Self::Internal(err) => write!(f, "internal error: {err}"),
        }
    }
}

impl std::error::Error for AttemptError {}

impl From<rusqlite::Error> for AttemptError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Internal(err.to_string())
    }
}

fn lookup_existing_attempt(
    conn: &Connection,
    request_id: &str,
    selection_id: &str,
) -> Result<Option<AttemptOutcome>, AttemptError> {
    let existing: Option<(String, String, i64, i64)> = query_opt(
        conn,
        "SELECT attempt_id, selection_id, posts, resources
             FROM pawchive_attempts WHERE request_id = ?1",
        params![request_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let Some((attempt_id, existing_sel, posts, resources)) = existing else {
        return Ok(None);
    };
    if existing_sel != selection_id {
        return Err(AttemptError::RequestConflict(request_id.to_string()));
    }
    Ok(Some(AttemptOutcome {
        attempt_id,
        selection_id: existing_sel,
        request_id: request_id.to_string(),
        posts: posts.max(0) as usize,
        resources: resources.max(0) as usize,
        no_direct_resources: Vec::new(),
    }))
}

pub fn create_attempt(
    conn: &Connection,
    request_id: &str,
    selection_id: &str,
) -> Result<AttemptOutcome, AttemptError> {
    let selection: Option<(String, String, i64)> = query_opt(
        conn,
        "SELECT request_id, expires_at, resources FROM pawchive_selections WHERE selection_id = ?1",
        params![selection_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let Some((stored_request, expires_at, resource_count)) = selection else {
        return Err(AttemptError::NotFound(selection_id.to_string()));
    };
    let request_id = if request_id.trim().is_empty() {
        stored_request
    } else {
        request_id.trim().to_string()
    };
    // Existing attempt is returned regardless of selection TTL so interrupted runs can resume.
    if let Some(outcome) = lookup_existing_attempt(conn, &request_id, selection_id)? {
        return Ok(outcome);
    }
    if Utc::now().to_rfc3339() > expires_at {
        return Err(AttemptError::SelectionExpired(selection_id.to_string()));
    }

    let post_count: usize = conn.query_row(
        "SELECT COUNT(DISTINCT post_id) FROM pawchive_selection_members WHERE selection_id = ?1",
        params![selection_id],
        |r| r.get::<_, i64>(0),
    )? as usize;
    if post_count == 0 {
        return Err(AttemptError::SelectionEmpty(selection_id.to_string()));
    }

    let now = Utc::now().to_rfc3339();
    let attempt_id = ledger_digest("att", &[selection_id, &request_id, &now]);
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let inserted = tx.execute(
        "INSERT INTO pawchive_attempts
             (attempt_id, selection_id, request_id, intent, state, posts, resources,
              created_at, updated_at)
         VALUES (?1, ?2, ?3, 'manual', 'queued', ?4, ?5, ?6, ?6)
         ON CONFLICT(request_id) DO NOTHING",
        params![
            attempt_id,
            selection_id,
            request_id,
            post_count as i64,
            resource_count,
            now
        ],
    )?;
    if inserted == 0 {
        let winner = lookup_existing_attempt(&tx, &request_id, selection_id)?;
        drop(tx);
        return winner.ok_or(AttemptError::NotFound(request_id));
    }
    tx.prepare_cached(
        "INSERT INTO pawchive_attempt_posts
             (attempt_id, post_id, work_id, state, fetched, error, updated_at)
         SELECT ?1, post_id, COALESCE(MIN(work_id), ''), 'queued', 0, '', ?2
         FROM pawchive_selection_members
         WHERE selection_id = ?3
         GROUP BY post_id
         ON CONFLICT(attempt_id, post_id) DO NOTHING",
    )?
    .execute(params![attempt_id, now, selection_id])?;
    tx.commit()?;

    Ok(AttemptOutcome {
        attempt_id,
        selection_id: selection_id.to_string(),
        request_id,
        posts: post_count,
        resources: resource_count.max(0) as usize,
        no_direct_resources: Vec::new(),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostAttemptSummary {
    pub attempt_id: String,
    pub intent: String,
    pub state: String,
    pub fetched: i64,
    pub error: String,
}

pub fn list_post_attempts(conn: &Connection, post_db_id: i64) -> Result<Vec<PostAttemptSummary>> {
    query_vec(
        conn,
        "SELECT a.attempt_id, a.intent, p.state, p.fetched, p.error
         FROM pawchive_attempt_posts p
         JOIN pawchive_attempts a ON a.attempt_id = p.attempt_id
         WHERE p.post_id = ?1 ORDER BY a.created_at DESC, a.attempt_id DESC",
        params![post_db_id],
        |r| {
            Ok(PostAttemptSummary {
                attempt_id: r.get(0)?,
                intent: r.get(1)?,
                state: r.get(2)?,
                fetched: r.get(3)?,
                error: r.get(4)?,
            })
        },
    )
}

pub async fn run_manual_attempt(
    pool: &Arc<DbPool>,
    client: &reqwest::Client,
    roots: &MediaRoots,
    attempt_id: &str,
) -> Result<usize> {
    run_manual_attempt_inner(pool, client, roots, attempt_id, None).await
}

#[derive(Clone)]
enum OwnedDownloadPolicy {
    Automatic,
    Manual {
        attempt_id: String,
        force_file_ids: Vec<i64>,
    },
}

impl OwnedDownloadPolicy {
    fn from_borrowed(policy: DownloadPostPolicy<'_>) -> Self {
        match policy {
            DownloadPostPolicy::Automatic => Self::Automatic,
            DownloadPostPolicy::Manual {
                attempt_id,
                force_file_ids,
            } => Self::Manual {
                attempt_id: attempt_id.to_string(),
                force_file_ids: force_file_ids.to_vec(),
            },
        }
    }

    fn as_borrowed(&self) -> DownloadPostPolicy<'_> {
        match self {
            Self::Automatic => DownloadPostPolicy::Automatic,
            Self::Manual {
                attempt_id,
                force_file_ids,
            } => DownloadPostPolicy::Manual {
                attempt_id,
                force_file_ids,
            },
        }
    }
}

async fn run_manual_attempt_inner(
    pool: &Arc<DbPool>,
    client: &reqwest::Client,
    roots: &MediaRoots,
    attempt_id: &str,
    file_base: Option<&str>,
) -> Result<usize> {
    struct ManualAttemptSetup {
        settings: PawchiveSettings,
        selection_id: String,
        posts: Vec<(i64, String, String)>,
    }
    let attempt_id_owned = attempt_id.to_string();
    let setup: Option<ManualAttemptSetup> = with_pool_blocking(pool, move |conn| {
        let settings = get_pawchive_settings(conn)?;
        let attempt: Option<(String, String)> = query_opt(
            conn,
            "SELECT selection_id, state FROM pawchive_attempts WHERE attempt_id = ?1",
            params![attempt_id_owned],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let Some((selection_id, state)) = attempt else {
            return Err(anyhow!("unknown attempt: {attempt_id_owned}"));
        };
        if matches!(state.as_str(), "done" | "cancelled")
            || !claim_attempt_for_run(conn, &attempt_id_owned)?
        {
            return Ok(None);
        }
        conn.execute(
            "UPDATE pawchive_attempt_posts
             SET state = 'failed',
                 error = CASE WHEN error = '' THEN '作品记录已不存在' ELSE error END,
                 updated_at = ?1
             WHERE attempt_id = ?2 AND state NOT IN ('done', 'cancelled')
               AND NOT EXISTS (
                   SELECT 1 FROM kemono_posts p
                   JOIN kemono_subscriptions s ON s.id = p.subscription_id
                   WHERE p.id = pawchive_attempt_posts.post_id)",
            params![Utc::now().to_rfc3339(), attempt_id_owned],
        )?;
        let posts: Vec<(i64, String, String)> = query_vec(
            conn,
            "SELECT ap.post_id, ap.work_id, s.target_dir
                 FROM pawchive_attempt_posts ap
                 JOIN kemono_posts p ON p.id = ap.post_id
                 JOIN kemono_subscriptions s ON s.id = p.subscription_id
                 WHERE ap.attempt_id = ?1 AND ap.state NOT IN ('done', 'cancelled')
                 ORDER BY ap.post_id ASC",
            params![attempt_id_owned],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if posts.is_empty() {
            mark_attempt_done(conn, &attempt_id_owned, "done", None)?;
            return Ok(None);
        }
        Ok(Some(ManualAttemptSetup {
            settings,
            selection_id,
            posts,
        }))
    })
    .await?;
    let Some(ManualAttemptSetup {
        settings,
        selection_id,
        posts,
    }) = setup
    else {
        return Ok(0);
    };

    enum PreparePostStep {
        Break,
        Continue,
        Download {
            file_ids: Vec<i64>,
            already_delivered: usize,
            missing_resources: Vec<String>,
        },
    }

    let mut fetched_total = 0usize;
    for (post_db_id, _work_id, target_dir) in posts {
        let step_attempt_id = attempt_id.to_string();
        let step_selection_id = selection_id.clone();
        let step = with_pool_blocking(pool, move |conn| {
            if attempt_state(conn, &step_attempt_id)?.as_deref() == Some("cancelled")
                || crate::pawchive_throttle::pawchive_throttle().rate_limited()
            {
                return Ok(PreparePostStep::Break);
            }
            let claimed = conn.execute(
                "UPDATE pawchive_attempt_posts SET state = 'running', updated_at = ?1
                 WHERE attempt_id = ?2 AND post_id = ?3 AND state != 'cancelled'",
                params![Utc::now().to_rfc3339(), step_attempt_id, post_db_id],
            )?;
            if claimed == 0 {
                return Ok(PreparePostStep::Continue);
            }
            let divergence: Option<(i64, i64)> = query_opt(conn, "SELECT m.manifest_version, p.manifest_version
                     FROM pawchive_selection_members m
                     JOIN kemono_posts p ON p.id = m.post_id
                     WHERE m.selection_id = ?1 AND m.post_id = ?2
                     ORDER BY m.resource_key LIMIT 1",
                    params![step_selection_id, post_db_id],
                    |r| Ok((r.get(0)?, r.get(1)?)))?;
            let Some((reviewed_version, current_version)) = divergence else {
                mark_attempt_post(
                    conn,
                    &step_attempt_id,
                    post_db_id,
                    "failed",
                    0,
                    "selection no longer names this post",
                )?;
                return Ok(PreparePostStep::Continue);
            };
            if reviewed_version != current_version {
                mark_attempt_post(
                    conn,
                    &step_attempt_id,
                    post_db_id,
                    "conflict",
                    0,
                    &format!("清单已从 v{reviewed_version} 变为 v{current_version}"),
                )?;
                return Ok(PreparePostStep::Continue);
            }

            let (resource_rows, missing_resources) =
                attempt_resource_rows(conn, &step_selection_id, post_db_id)?;
            let remote_post_id: String = conn.query_row(
                "SELECT post_id FROM kemono_posts WHERE id = ?1",
                params![post_db_id],
                |r| r.get(0),
            )?;
            let mut pending_rows = Vec::with_capacity(resource_rows.len());
            let mut already_delivered = 0usize;
            for (file_id, resource_key, source_identity) in resource_rows {
                if attempt_already_published(
                    conn,
                    &remote_post_id,
                    file_id,
                    &step_attempt_id,
                    reviewed_version,
                    &source_identity,
                    &resource_key,
                )? {
                    already_delivered += 1;
                } else {
                    pending_rows.push((file_id, resource_key));
                }
            }
            let file_ids: Vec<i64> = pending_rows.iter().map(|(id, _)| *id).collect();
            if file_ids.is_empty() {
                let (st, msg) = if missing_resources.is_empty() {
                    ("done", String::new())
                } else {
                    (
                        "failed",
                        format!("{} 个资源的记录已不存在", missing_resources.len()),
                    )
                };
                mark_attempt_post(
                    conn,
                    &step_attempt_id,
                    post_db_id,
                    st,
                    already_delivered as i64,
                    &msg,
                )?;
                return Ok(PreparePostStep::Continue);
            }
            if !missing_resources.is_empty() {
                record_pawchive_event(
                    conn,
                    "warn",
                    "attempt",
                    None,
                    "",
                    "选区资源记录缺失",
                    &format!(
                        "{post_db_id}: {} 个资源在库中已不存在",
                        missing_resources.len()
                    ),
                );
            }

            // Re-arm non-done rows without disturbing rows another live pass holds.
            let lease_cutoff =
                (Utc::now() - Duration::minutes(DOWNLOAD_CLAIM_LEASE_MINUTES)).to_rfc3339();
            let same_attempt_pattern = format!("dl:{step_attempt_id}:%");
            for (file_id, resource_key) in &pending_rows {
                conn.execute(
                    "UPDATE kemono_files
                     SET status = CASE WHEN status IN ('done', 'failed') THEN status ELSE 'pending' END,
                         next_attempt_at = NULL, updated_at = ?1
                     WHERE id = ?2 AND remote_path = ?3
                       AND (claimed_by IS NULL OR claimed_by = ''
                            OR claimed_at IS NULL OR claimed_at < ?4
                            OR claimed_by LIKE ?5)",
                    params![
                        Utc::now().to_rfc3339(),
                        file_id,
                        resource_key,
                        lease_cutoff,
                        same_attempt_pattern
                    ],
                )?;
            }
            Ok(PreparePostStep::Download {
                file_ids,
                already_delivered,
                missing_resources,
            })
        })
        .await?;
        let PreparePostStep::Download {
            file_ids,
            already_delivered,
            missing_resources,
        } = step
        else {
            if matches!(step, PreparePostStep::Break) {
                break;
            }
            continue;
        };

        let policy = DownloadPostPolicy::Manual {
            attempt_id,
            force_file_ids: &file_ids,
        };
        let artist_dir = PathBuf::from(&target_dir);
        let (state, delivered_count, note) = match download_post_files_scoped_inner(
            pool,
            client,
            post_db_id,
            &artist_dir,
            roots,
            &settings,
            policy,
            file_base,
        )
        .await
        {
            Ok(report) => {
                fetched_total += report.fetched;
                let (state, note) = if report.cancelled {
                    ("cancelled", "手动下载任务已取消".to_string())
                } else if !missing_resources.is_empty() {
                    (
                        "failed",
                        format!("{} 个资源的记录已不存在", missing_resources.len()),
                    )
                } else if report.stopped_by_rate_limit {
                    ("failed", "源站限流，投递中断，待下次尝试恢复".to_string())
                } else if report.live_claim_skips > 0 {
                    (
                        "failed",
                        format!("{} 个资源正由进行中的下载接收", report.live_claim_skips),
                    )
                } else if report.failed_files > 0 {
                    (
                        "failed",
                        format!("{} 个资源下载或发布失败", report.failed_files),
                    )
                } else {
                    ("done", String::new())
                };
                (state, (already_delivered + report.fetched) as i64, note)
            }
            Err(error) => ("failed", 0, error.to_string()),
        };
        let settle_attempt_id = attempt_id.to_string();
        with_pool_blocking(pool, move |conn| {
            mark_attempt_post(
                conn,
                &settle_attempt_id,
                post_db_id,
                state,
                delivered_count,
                &note,
            )
        })
        .await?;
    }

    let final_attempt_id = attempt_id.to_string();
    with_pool_blocking(pool, move |conn| {
        if attempt_state(conn, &final_attempt_id)?.as_deref() == Some("cancelled") {
            return Ok(());
        }
        let outstanding: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pawchive_attempt_posts
             WHERE attempt_id = ?1 AND state IN ('queued', 'failed', 'conflict', 'running')",
            params![final_attempt_id],
            |r| r.get(0),
        )?;
        let state = if outstanding > 0 { "failed" } else { "done" };
        mark_attempt_done(conn, &final_attempt_id, state, None)
    })
    .await?;
    Ok(fetched_total)
}

pub(super) fn mark_attempt_post(
    conn: &Connection,
    attempt_id: &str,
    post_db_id: i64,
    state: &str,
    fetched: i64,
    error: &str,
) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "UPDATE pawchive_attempt_posts
         SET state = ?1, fetched = ?2, error = ?3, updated_at = ?4
         WHERE attempt_id = ?5 AND post_id = ?6 AND state != 'cancelled'",
        params![state, fetched, error, now, attempt_id, post_db_id],
    )?;
    conn.execute(
        "UPDATE pawchive_attempts SET updated_at = ?1 WHERE attempt_id = ?2",
        params![now, attempt_id],
    )?;
    Ok(())
}

const ATTEMPT_STALE_RUNNING_HOURS: i64 = 6;

pub(super) fn claim_attempt_for_run(conn: &Connection, attempt_id: &str) -> Result<bool> {
    let now = Utc::now().to_rfc3339();
    let stale_cutoff = (Utc::now() - Duration::hours(ATTEMPT_STALE_RUNNING_HOURS)).to_rfc3339();
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let claimed = tx.execute(
        "UPDATE pawchive_attempts SET state = 'running', updated_at = ?1
         WHERE attempt_id = ?2
           AND (state IN ('queued', 'failed') OR (state = 'running' AND updated_at < ?3))",
        params![now, attempt_id, stale_cutoff],
    )?;
    if claimed > 0 {
        tx.execute(
            "UPDATE pawchive_attempt_posts SET state = 'queued', updated_at = ?1
             WHERE attempt_id = ?2 AND state = 'running'",
            params![now, attempt_id],
        )?;
    }
    tx.commit()?;
    Ok(claimed > 0)
}

pub(super) fn mark_attempt_done(
    conn: &Connection,
    attempt_id: &str,
    state: &str,
    error: Option<&str>,
) -> Result<()> {
    conn.execute(
        "UPDATE pawchive_attempts SET state = ?1, updated_at = ?2
         WHERE attempt_id = ?3 AND state != 'cancelled'",
        params![state, Utc::now().to_rfc3339(), attempt_id],
    )?;
    if let Some(error) = error {
        conn.execute(
            "UPDATE pawchive_attempt_posts SET error = ?1 WHERE attempt_id = ?2",
            params![error, attempt_id],
        )?;
    }
    Ok(())
}

fn attempt_already_published(
    conn: &Connection,
    remote_post_id: &str,
    file_id: i64,
    attempt_id: &str,
    manifest_version: i64,
    source_identity: &str,
    remote_path: &str,
) -> Result<bool> {
    let source_job_id = format!("{remote_post_id}:{file_id}:{attempt_id}");
    let row: Option<(String, String)> = match conn
        .query_row(
            "SELECT stage, target_path FROM download_publish_jobs
             WHERE engine = 'pawchive' AND source_job_id = ?1 AND manifest_version = ?2
               AND (source_identity = ?3 OR source_identity = ?4)
             ORDER BY CASE WHEN source_identity = ?3 THEN 0 ELSE 1 END, id DESC LIMIT 1",
            params![
                source_job_id,
                manifest_version,
                source_identity,
                remote_path
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
    {
        Ok(row) => row,
        Err(rusqlite::Error::SqliteFailure(_, Some(ref msg))) if msg.contains("no such table") => {
            return Ok(false);
        }
        Err(err) => return Err(err.into()),
    };
    Ok(row.is_some_and(|(stage, target_path)| {
        stage == "ingested"
            || (stage == "published"
                && !target_path.trim().is_empty()
                && Path::new(&target_path).is_file())
    }))
}

type AttemptResourceSplit = (Vec<(i64, String, String)>, Vec<String>);

fn attempt_resource_rows(
    conn: &Connection,
    selection_id: &str,
    post_db_id: i64,
) -> Result<AttemptResourceSplit> {
    let rows = query_vec(
        conn,
        "SELECT m.resource_key, f.id, COALESCE(NULLIF(f.source_identity, ''), m.resource_key)
         FROM pawchive_selection_members m
         LEFT JOIN kemono_files f ON f.post_id = m.post_id AND f.remote_path = m.resource_key
         WHERE m.selection_id = ?1 AND m.post_id = ?2
         ORDER BY m.resource_key",
        params![selection_id, post_db_id],
        |r| {
            Ok((
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, String>(0)?,
                r.get::<_, String>(2)?,
            ))
        },
    )?;
    let (mut found, mut missing) = (Vec::new(), Vec::new());
    for (file_id, resource_key, source_identity) in rows {
        match file_id {
            Some(id) => found.push((id, resource_key, source_identity)),
            None => missing.push(resource_key),
        }
    }
    Ok((found, missing))
}

pub(super) fn pass_admission_settings(
    conn: &Connection,
    post_db_id: i64,
    settings: &PawchiveSettings,
    policy: &DownloadPostPolicy<'_>,
) -> Result<Option<PawchiveSettings>> {
    if policy.is_manual() {
        return Ok(Some(settings.clone()));
    }
    Ok(claim_scope(conn, post_db_id)?
        .filter(|claim| claim.enabled && claim.in_range)
        .map(|claim| claim.settings))
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ScopedDownloadReport {
    pub fetched: usize,
    pub stopped_by_rate_limit: bool,
    pub live_claim_skips: usize,
    pub cancelled: bool,
    pub failed_files: usize,
}

fn build_file_url_for_base(file_base: Option<&str>, path: &str, filename: Option<&str>) -> String {
    let url = build_file_url(path, filename);
    match file_base {
        Some(base) => url.replacen(PAWCHIVE_FILE_BASE, base.trim_end_matches('/'), 1),
        None => url,
    }
}

struct PostDownloadPrep {
    subscription_id: i64,
    post_id: String,
    service: String,
    creator_id: String,
    user: String,
    title: Option<String>,
    published_at: Option<String>,
    manifest_version: i64,
    post_dir: PathBuf,
}

impl PostDownloadPrep {
    fn naming(&self) -> PostNamingContext<'_> {
        PostNamingContext::new(
            &self.user,
            self.published_at.as_deref(),
            self.title.as_deref(),
            &self.post_id,
            Some(&self.service),
        )
        .with_identity(&self.creator_id, &self.service)
    }
}

struct PreparedFile {
    file_id: i64,
    remote_path: String,
    file_name: String,
    publish_identity: String,
    was_done: bool,
    claim_token: i64,
    target_file_path: PathBuf,
    part_path: PathBuf,
    resume: Option<ResumeValidator>,
    site_expected_blake3: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn fail_claimed_file(
    conn: &Connection,
    file_id: i64,
    claim: &DownloadClaim,
    claim_token: i64,
    keep_done: bool,
    prep: &PostDownloadPrep,
    event_title: &str,
    stored_error: String,
    raw_message: &str,
    honor_retry_after: bool,
) -> Result<DeliveryErrorClass> {
    let class = classify_download_error(raw_message);
    let attempt = current_attempt(conn, file_id)?;
    let backoff = if honor_retry_after {
        backoff_minutes_for(raw_message, class, attempt)
    } else {
        class.backoff_minutes(attempt)
    };
    let now = Utc::now();
    let updated_now = now.to_rfc3339();
    if keep_done {
        settle_claimed_file(
            conn,
            file_id,
            claim,
            claim_token,
            "error_message = ?, error_class = ?, updated_at = ?",
            vec![
                stored_error.into(),
                class.as_str().to_string().into(),
                updated_now.into(),
            ],
        )?;
    } else {
        let next_attempt = (now + Duration::minutes(backoff)).to_rfc3339();
        settle_claimed_file(
            conn,
            file_id,
            claim,
            claim_token,
            "status = 'failed', error_message = ?, error_class = ?, next_attempt_at = ?, updated_at = ?",
            vec![
                stored_error.into(),
                class.as_str().to_string().into(),
                next_attempt.into(),
                updated_now.into(),
            ],
        )?;
    }
    record_pawchive_event(
        conn,
        "error",
        "download",
        Some(prep.subscription_id),
        &prep.user,
        event_title,
        &format!("{}: {raw_message}", class.as_str()),
    );
    Ok(class)
}

fn track_callback_task(
    tasks: &Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    handle: tokio::task::JoinHandle<()>,
) {
    let mut list = tasks.lock().unwrap_or_else(|e| e.into_inner());
    list.retain(|h| !h.is_finished());
    list.push(handle);
}

pub(crate) async fn download_post_files_scoped(
    pool: &Arc<DbPool>,
    client: &reqwest::Client,
    post_db_id: i64,
    artist_dir: &Path,
    roots: &MediaRoots,
    settings: &PawchiveSettings,
    policy: DownloadPostPolicy<'_>,
) -> Result<ScopedDownloadReport> {
    download_post_files_scoped_inner(
        pool, client, post_db_id, artist_dir, roots, settings, policy, None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn download_post_files_scoped_inner(
    pool: &Arc<DbPool>,
    client: &reqwest::Client,
    post_db_id: i64,
    artist_dir: &Path,
    roots: &MediaRoots,
    settings: &PawchiveSettings,
    policy: DownloadPostPolicy<'_>,
    file_base: Option<&str>,
) -> Result<ScopedDownloadReport> {
    let owned_policy = OwnedDownloadPolicy::from_borrowed(policy);
    let prep_result: Option<(Arc<PostDownloadPrep>, Vec<PostFileRow>)> = {
        let prep_pool = Arc::clone(pool);
        let prep_artist_dir = artist_dir.to_path_buf();
        let prep_roots = roots.clone();
        let prep_settings = settings.clone();
        let prep_policy = owned_policy.clone();
        tokio::task::spawn_blocking(
            move || -> Result<Option<(Arc<PostDownloadPrep>, Vec<PostFileRow>)>> {
                let (prep, content, files, verified_dir) = {
                    let conn = prep_pool.get()?;
                    let (mut prep, content) = conn.query_row(
                    "SELECT p.subscription_id, p.post_id, s.service, s.user_id, a.name, p.title,
                            p.published_at, p.content, p.manifest_version
                     FROM kemono_posts p
                     JOIN kemono_subscriptions s ON s.id = p.subscription_id
                     LEFT JOIN artists a ON a.id = s.artist_id
                     WHERE p.id = ?1",
                    params![post_db_id],
                    |r| {
                        let creator_id: String = r.get(3)?;
                        let artist_name: Option<String> = r.get(4)?;
                        let prep = PostDownloadPrep {
                            subscription_id: r.get(0)?,
                            post_id: r.get(1)?,
                            service: r.get(2)?,
                            user: artist_name.unwrap_or_else(|| creator_id.clone()),
                            creator_id,
                            title: r.get(5)?,
                            published_at: r.get(6)?,
                            manifest_version: r.get(8)?,
                            post_dir: PathBuf::new(),
                        };
                        Ok((prep, r.get::<_, Option<String>>(7)?))
                    },
                )?;
                    let files = list_post_files(&conn, post_db_id)?;
                    let verified = crate::pawchive_groups::verified_location_for_post(
                        &conn,
                        post_db_id,
                        &prep_roots,
                    )?;
                    if let Some(reason) = verified.ambiguous_reason() {
                        return Err(anyhow!(reason));
                    }
                    let folder_rel = prep
                        .naming()
                        .format_folder_path_with_template(&prep_settings.folder_template);
                    let verified_dir = verified.path();
                    prep.post_dir = verified_dir
                        .clone()
                        .unwrap_or_else(|| prep_artist_dir.join(&folder_rel));
                    (prep, content, files, verified_dir)
                };

                let naming = prep.naming();
                let derived = derived_text_names(&naming);
                let resolved = resolve_post_folder_with_verified(
                    prep_artist_dir.to_str().unwrap_or(""),
                    &naming,
                    &prep_settings.folder_template,
                    &naming.date,
                    &derived,
                    verified_dir.as_deref(),
                );
                let observation = observation_after_search(resolved.observation, &resolved);
                let policy_ref = prep_policy.as_borrowed();
                let (admission_settings, text_dir) = {
                    let conn = prep_pool.get()?;
                    record_folder_observation(&conn, post_db_id, observation, resolved.source)?;
                    if policy_ref.honours_assessment() {
                        if matches!(observation.state, OBSERVED_UNREADABLE | OBSERVED_AMBIGUOUS) {
                            return Ok(None);
                        }
                        if observation.state == OBSERVED_CONTENT
                            && !reassess_post(&conn, post_db_id, &prep_settings)?
                                .state
                                .is_claimable()
                        {
                            return Ok(None);
                        }
                    }
                    let Some(admission_settings) =
                        pass_admission_settings(&conn, post_db_id, &prep_settings, &policy_ref)?
                    else {
                        return Ok(None);
                    };
                    let text_dir = reserved_media_dir(&conn, post_db_id, &prep_artist_dir)?
                        .unwrap_or_else(|| prep.post_dir.clone());
                    (admission_settings, text_dir)
                };

                if admission_settings.download_content || admission_settings.download_links {
                    let dummy_post = PawchivePost {
                        id: prep.post_id.clone(),
                        user: prep.creator_id.clone(),
                        service: prep.service.clone(),
                        title: prep.title.clone(),
                        content,
                        published: prep.published_at.clone(),
                        attachments_present: true,
                        file_present: true,
                        content_present: true,
                        ..PawchivePost::default()
                    };
                    let _ = publish_post_text_files(
                        &text_dir,
                        &dummy_post,
                        &naming,
                        &prep_roots,
                        admission_settings.download_content,
                        admission_settings.download_links,
                    );
                }
                Ok(Some((Arc::new(prep), files)))
            },
        )
        .await
        .map_err(|err| anyhow!("pawchive post preparation task failed: {err}"))??
    };
    let Some((prep, files)) = prep_result else {
        return Ok(ScopedDownloadReport::default());
    };

    let mut report = ScopedDownloadReport::default();
    let claim = DownloadClaim::new(policy.attempt_id());

    enum PrepareFileStep {
        BreakCancelled,
        BreakAdmit,
        Continue(usize, usize, usize),
        Download(Box<PreparedFile>),
    }

    for (file_idx, file) in files.into_iter().enumerate() {
        let step_pool = Arc::clone(pool);
        let step_roots = roots.clone();
        let step_policy = owned_policy.clone();
        let step_settings = settings.clone();
        let step_claim = claim.clone();
        let step_prep = Arc::clone(&prep);
        let step = tokio::task::spawn_blocking(move || -> Result<PrepareFileStep> {
            let policy_ref = step_policy.as_borrowed();
            if let Some(attempt_id) = policy_ref.attempt_id() {
                if attempt_state(&*step_pool.get()?, attempt_id)?.as_deref() == Some("cancelled") {
                    return Ok(PrepareFileStep::BreakCancelled);
                }
            }
            let was_done = file.status == "done";
            if !file.present_in_manifest
                || policy_ref.excludes_file(file.id)
                || (!policy_ref.is_manual() && file.status != "pending" && file.status != "failed")
                || file
                    .next_attempt_at
                    .as_deref()
                    .is_some_and(|next| next > Utc::now().to_rfc3339().as_str())
            {
                return Ok(PrepareFileStep::Continue(0, 0, 0));
            }
            let PostFileRow {
                id: file_id,
                remote_path,
                file_name,
                file_type,
                expected_blake3,
                source_identity,
                hash_source,
                target_path: reserved_path,
                ..
            } = file;
            let publish_identity = if source_identity.trim().is_empty() {
                remote_path.clone()
            } else {
                source_identity
            };
            let Some(current_settings) =
                pass_admission_settings(&*step_pool.get()?, post_db_id, &step_settings, &policy_ref)?
            else {
                return Ok(PrepareFileStep::BreakAdmit);
            };
            if !policy_ref.is_manual() && !wants_type(&current_settings, &file_type) {
                return Ok(PrepareFileStep::Continue(0, 0, 0));
            }

            let target_file_path = if reserved_path.trim().is_empty() {
                let naming = step_prep.naming();
                let target_filename = if file_type == "image" {
                    let ext = Path::new(&file_name)
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("png");
                    naming.format_image_filename_with_name(
                        file_idx,
                        ext,
                        &file_name,
                        &step_settings.image_template,
                    )
                } else {
                    naming.format_attachment_filename_with_index(
                        &file_name,
                        file_idx,
                        &step_settings.attachment_template,
                    )
                };
                reserve_target_path(
                    &*step_pool.get()?,
                    file_id,
                    &step_prep.post_dir.join(target_filename),
                )?
            } else {
                PathBuf::from(&reserved_path)
            };
            let target_file_path = if policy_ref.is_manual() && target_file_path.exists() {
                with_stable_suffix(
                    &target_file_path,
                    &attempt_target_suffix(post_db_id, file_id, policy_ref),
                )
            } else {
                target_file_path
            };

            let target_exists = target_file_path.exists();
            let part_path = staging_path_for(&target_file_path);
            let staging_authorized = path_under_authorized_roots(&part_path, &step_roots);

            let (claim_token, resume) = {
                let conn = step_pool.get()?;
                let Some(claim_token) = step_claim.claim(&conn, file_id)? else {
                    let exists = query_opt(&conn, "SELECT 1 FROM kemono_files WHERE id = ?1",
                            params![file_id],
                            |r| r.get::<_, i64>(0))?
                        .is_some();
                    return Ok(PrepareFileStep::Continue(
                        0,
                        usize::from(exists),
                        usize::from(!exists),
                    ));
                };
                if target_exists && !policy_ref.is_manual() {
                    let settled = settle_claimed_file(
                        &conn,
                        file_id,
                        &step_claim,
                        claim_token,
                        "status = 'done',
                         delivery_source = CASE WHEN delivery_source = 'download' THEN 'download' ELSE 'present' END,
                         error_message = NULL, error_class = '', next_attempt_at = NULL, updated_at = ?",
                        vec![Utc::now().to_rfc3339().into()],
                    )?;
                    return Ok(PrepareFileStep::Continue(
                        usize::from(settled),
                        0,
                        usize::from(!settled),
                    ));
                }
                if !staging_authorized {
                    let message =
                        format!("staging path is outside authorized media roots: {part_path:?}");
                    fail_claimed_file(
                        &conn,
                        file_id,
                        &step_claim,
                        claim_token,
                        policy_ref.is_manual() && was_done,
                        &step_prep,
                        "文件下载失败",
                        message.clone(),
                        &message,
                        true,
                    )?;
                    return Ok(PrepareFileStep::Continue(0, 0, 1));
                }
                (claim_token, load_resume_validator(&conn, file_id)?)
            };

            let site_expected_blake3 = expected_blake3
                .as_deref()
                .map(str::trim)
                .filter(|h| !h.is_empty() && hash_source == HASH_SOURCE_SITE)
                .map(str::to_string);

            Ok(PrepareFileStep::Download(Box::new(PreparedFile {
                file_id,
                remote_path,
                file_name,
                publish_identity,
                was_done,
                claim_token,
                target_file_path,
                part_path,
                resume,
                site_expected_blake3,
            })))
        })
        .await
        .map_err(|err| anyhow!("pawchive file preparation task failed: {err}"))??;

        let prepared = match step {
            PrepareFileStep::BreakCancelled => {
                report.cancelled = true;
                break;
            }
            PrepareFileStep::BreakAdmit => break,
            PrepareFileStep::Continue(dl, skips, failed) => {
                report.fetched += dl;
                report.live_claim_skips += skips;
                report.failed_files += failed;
                continue;
            }
            PrepareFileStep::Download(f) => f,
        };

        let remote_url =
            build_file_url_for_base(file_base, &prepared.remote_path, Some(&prepared.file_name));
        let callback_tasks: Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let spawn_cb = |tasks: &Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
                        pool: &Arc<DbPool>,
                        work: Box<dyn FnOnce(&Connection) + Send>| {
            let pool = Arc::clone(pool);
            track_callback_task(
                tasks,
                tokio::task::spawn_blocking(move || {
                    if let Ok(conn) = pool.get() {
                        work(&conn);
                    }
                }),
            );
        };

        let (fid, tok) = (prepared.file_id, prepared.claim_token);
        let owner_s = claim.owner().to_string();
        let attempt_s = policy.attempt_id().map(str::to_string);
        let mut on_validator = |validator: &ResumeValidator| {
            let (owner, encoded, total_len) = (
                owner_s.clone(),
                validator.encode(),
                validator.total_length as i64,
            );
            spawn_cb(
                &callback_tasks,
                pool,
                Box::new(move |conn| {
                    let _ = conn.execute(
                        "UPDATE kemono_files
                         SET resume_validator = ?1, expected_length = ?2, updated_at = ?3
                         WHERE id = ?4 AND claimed_by = ?5 AND claim_token = ?6",
                        params![encoded, total_len, Utc::now().to_rfc3339(), fid, owner, tok],
                    );
                }),
            );
        };
        let mut on_lease = || {
            let (owner, attempt_id) = (owner_s.clone(), attempt_s.clone());
            spawn_cb(
                &callback_tasks,
                pool,
                Box::new(move |conn| {
                    let now = Utc::now().to_rfc3339();
                    let _ = conn.execute(
                        "UPDATE kemono_files SET claimed_at = ?1, updated_at = ?1
                         WHERE id = ?2 AND claimed_by = ?3 AND claim_token = ?4",
                        params![now, fid, owner, tok],
                    );
                    if let Some(attempt_id) = attempt_id.as_deref() {
                        let _ = conn.execute(
                            "UPDATE pawchive_attempts SET updated_at = ?1 WHERE attempt_id = ?2",
                            params![now, attempt_id],
                        );
                    }
                }),
            );
        };

        let outcome = download_resumable_stream(
            client,
            &remote_url,
            &prepared.part_path,
            roots,
            prepared.site_expected_blake3.as_deref(),
            prepared.resume.as_ref(),
            &mut on_validator,
            &mut on_lease,
        )
        .await;
        let pending =
            std::mem::take(&mut *callback_tasks.lock().unwrap_or_else(|e| e.into_inner()));
        for handle in pending {
            let _ = handle.await;
        }

        let settle_roots = roots.clone();
        let settle_claim = claim.clone();
        let settle_policy = owned_policy.clone();
        let settle_prep = Arc::clone(&prep);
        let (file_downloaded, file_failed, file_rate_limited) =
            with_pool_blocking(pool, move |conn| -> Result<(usize, usize, bool)> {
                let updated_now = Utc::now().to_rfc3339();
                let policy_ref = settle_policy.as_borrowed();
                let keep_done = policy_ref.is_manual() && prepared.was_done;
                match outcome {
                    Ok(res) => {
                        if let Some(validator) = res.validator.as_ref() {
                            conn.execute(
                                "UPDATE kemono_files SET resume_validator = ?1
                                 WHERE id = ?2 AND claimed_by = ?3 AND claim_token = ?4",
                                params![
                                    validator.encode(),
                                    prepared.file_id,
                                    settle_claim.owner(),
                                    prepared.claim_token
                                ],
                            )?;
                        }
                        if !still_claimed(
                            conn,
                            prepared.file_id,
                            &settle_claim,
                            prepared.claim_token,
                        )? {
                            record_pawchive_event(
                                conn,
                                "info",
                                "download",
                                Some(settle_prep.subscription_id),
                                &settle_prep.user,
                                "跳过已失效的认领",
                                &format!("{}: 认领已被回收，本次不再发布", prepared.remote_path),
                            );
                            return Ok((0, 1, false));
                        }
                        let source_job_id =
                            policy_ref.job_scope(&settle_prep.post_id, prepared.file_id);
                        let publish = crate::ingest_publish::publish_completed_file(
                            conn,
                            &crate::ingest_publish::IngestPublishRequest {
                                engine: "pawchive",
                                source_job_id: &source_job_id,
                                manifest_version: settle_prep.manifest_version,
                                source_identity: &prepared.publish_identity,
                                source_path: &res.staged_path,
                                expected_length: res.bytes_written,
                                expected_blake3: &res.blake3_hash,
                                target_path: &prepared.target_file_path,
                            },
                            &settle_roots,
                        );
                        match publish {
                            Ok(published) => {
                                let _ = std::fs::remove_file(&res.staged_path);
                                let settled = settle_claimed_file(
                                    conn,
                                    prepared.file_id,
                                    &settle_claim,
                                    prepared.claim_token,
                                    "status = 'done', delivery_source = 'download',
                                     expected_length = ?, expected_blake3 = ?, local_hash = ?,
                                     integrity = 'verified', hash_source = 'local',
                                     verified_at = ?, publish_job_id = ?, target_path = ?,
                                     error_message = NULL, error_class = '',
                                     next_attempt_at = NULL, resume_validator = '', updated_at = ?",
                                    vec![
                                        (res.bytes_written as i64).into(),
                                        res.blake3_hash.clone().into(),
                                        res.blake3_hash.into(),
                                        updated_now.clone().into(),
                                        published.job_id.into(),
                                        prepared
                                            .target_file_path
                                            .to_string_lossy()
                                            .to_string()
                                            .into(),
                                        updated_now.into(),
                                    ],
                                )?;
                                Ok((usize::from(settled), usize::from(!settled), false))
                            }
                            Err(err) => {
                                let message = err.to_string();
                                fail_claimed_file(
                                    conn,
                                    prepared.file_id,
                                    &settle_claim,
                                    prepared.claim_token,
                                    keep_done,
                                    &settle_prep,
                                    "文件发布失败",
                                    format!("publish failed: {message}"),
                                    &message,
                                    false,
                                )?;
                                Ok((0, 1, false))
                            }
                        }
                    }
                    Err(err) => {
                        let message = err.to_string();
                        let class = fail_claimed_file(
                            conn,
                            prepared.file_id,
                            &settle_claim,
                            prepared.claim_token,
                            keep_done,
                            &settle_prep,
                            "文件下载失败",
                            message.clone(),
                            &message,
                            true,
                        )?;
                        let rate_limited = class == DeliveryErrorClass::RateLimited
                            || crate::pawchive_throttle::pawchive_throttle().rate_limited();
                        Ok((0, 1, rate_limited))
                    }
                }
            })
            .await?;

        report.fetched += file_downloaded;
        report.failed_files += file_failed;
        if file_rate_limited {
            report.stopped_by_rate_limit = true;
            break;
        }
    }

    let final_settings = settings.clone();
    let final_prep = Arc::clone(&prep);
    let downloaded_count = report.fetched;
    with_pool_blocking(pool, move |conn| {
        let assessment = reassess_post(conn, post_db_id, &final_settings)?;
        if let Ok(subscription_id) = conn.query_row(
            "SELECT subscription_id FROM kemono_posts WHERE id = ?1",
            params![post_db_id],
            |r| r.get::<_, i64>(0),
        ) {
            let _ = refresh_subscription_coverage(conn, subscription_id);
            if assessment.state.is_settled() && downloaded_count > 0 {
                let naming = final_prep.naming();
                record_pawchive_event(
                    conn,
                    "info",
                    "download",
                    Some(subscription_id),
                    naming.user,
                    "作品下载完成",
                    &format!("{downloaded_count} 个文件 {}", naming.title),
                );
            }
        }
        Ok(())
    })
    .await?;

    Ok(report)
}

pub fn build_post_url(service: &str, user_id: &str, post_id: &str) -> String {
    format!("https://pawchive.pw/{service}/user/{user_id}/post/{post_id}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostDecisionAction {
    Confirm,
    Ignore,
    Revoke,
}

impl PostDecisionAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confirm => "confirm",
            Self::Ignore => "ignore",
            Self::Revoke => "revoke",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "confirm" => Some(Self::Confirm),
            "ignore" => Some(Self::Ignore),
            "revoke" => Some(Self::Revoke),
            _ => None,
        }
    }
}

pub enum DecisionOutcome {
    Applied(PostAssessment),
    Conflict { current_manifest_version: i64 },
    NotFound,
}

pub fn record_post_decision(
    conn: &Connection,
    post_db_id: i64,
    action: PostDecisionAction,
    reason: &str,
    bound_path: &str,
    expected_manifest_version: Option<i64>,
) -> Result<DecisionOutcome> {
    let Some((manifest_version, subscription_id)): Option<(i64, i64)> = query_opt(
        conn,
        "SELECT manifest_version, subscription_id FROM kemono_posts WHERE id = ?1",
        params![post_db_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?
    else {
        return Ok(DecisionOutcome::NotFound);
    };
    if expected_manifest_version.is_some_and(|expected| expected != manifest_version) {
        return Ok(DecisionOutcome::Conflict {
            current_manifest_version: manifest_version,
        });
    }
    conn.execute(
        "INSERT INTO pawchive_post_decisions
             (post_id, manifest_version, action, reason, bound_path, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            post_db_id,
            manifest_version,
            action.as_str(),
            reason,
            bound_path,
            Utc::now().to_rfc3339()
        ],
    )?;
    record_decision_on_ledger(conn, post_db_id, conn.last_insert_rowid())?;
    let settings = get_pawchive_settings(conn)?;
    let assessment = reassess_post(conn, post_db_id, &settings)?;
    let _ = refresh_subscription_coverage(conn, subscription_id);
    let verb = match action {
        PostDecisionAction::Confirm => "已确认",
        PostDecisionAction::Ignore => "已忽略",
        PostDecisionAction::Revoke => "已撤销",
    };
    record_pawchive_event(
        conn,
        "info",
        "decision",
        Some(subscription_id),
        "",
        &format!("{verb} 1 篇作品"),
        reason,
    );
    Ok(DecisionOutcome::Applied(assessment))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyScopeOutcome {
    Accepted { covered: usize },
    Covered,
    NotFound,
}

pub fn accept_legacy_scope(
    conn: &Connection,
    post_db_id: i64,
    reason: &str,
    bound_path: &str,
) -> Result<LegacyScopeOutcome> {
    let existing: Option<String> = query_opt(
        conn,
        "SELECT d.scope_kind FROM kemono_files f
         JOIN kemono_posts p ON p.id = f.post_id
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         JOIN pawchive_remote_works w
              ON w.site_id = s.site_id AND w.service = s.service
             AND w.creator_id = s.user_id AND w.post_id = p.post_id
         JOIN pawchive_user_decisions d ON d.work_id = w.work_id AND d.revoked_by = ''
         WHERE f.post_id = ?1 AND d.action = 'confirm'
         ORDER BY d.created_at DESC, d.decision_id DESC LIMIT 1",
        params![post_db_id],
        |r| r.get(0),
    )?;
    if existing.as_deref() == Some("exact") {
        return Ok(LegacyScopeOutcome::Covered);
    }
    let Some(subscription_id): Option<i64> = query_opt(
        conn,
        "SELECT subscription_id FROM kemono_posts WHERE id = ?1",
        params![post_db_id],
        |r| r.get(0),
    )?
    else {
        return Ok(LegacyScopeOutcome::NotFound);
    };
    if matches!(
        record_post_decision(
            conn,
            post_db_id,
            PostDecisionAction::Confirm,
            reason,
            bound_path,
            None,
        )?,
        DecisionOutcome::NotFound
    ) {
        return Ok(LegacyScopeOutcome::NotFound);
    }
    let covered: i64 = conn.query_row(
        "SELECT (SELECT COUNT(*) FROM pawchive_decision_members m WHERE m.decision_id = d.decision_id)
         FROM pawchive_user_decisions d
         JOIN pawchive_remote_works w ON w.work_id = d.work_id
         JOIN kemono_subscriptions s ON s.id = ?1
              AND s.service = w.service AND s.user_id = w.creator_id
         WHERE w.post_id = (SELECT post_id FROM kemono_posts WHERE id = ?2)
           AND d.action = 'confirm' AND d.revoked_by = ''
         ORDER BY d.created_at DESC, d.decision_id DESC LIMIT 1",
        params![subscription_id, post_db_id],
        |r| r.get(0),
    )?;
    let _ = refresh_subscription_coverage(conn, subscription_id);
    Ok(LegacyScopeOutcome::Accepted {
        covered: covered.max(0) as usize,
    })
}

fn record_decision_on_ledger(
    conn: &Connection,
    post_db_id: i64,
    working_decision_id: i64,
) -> Result<()> {
    let Some(work_id) = materialize_work_ledger(conn, post_db_id)? else {
        return Ok(());
    };
    let decision_id = decision_id_for(&work_id, working_decision_id);
    let Some(manifest_id): Option<String> = query_opt(
        conn,
        "SELECT manifest_id FROM pawchive_work_manifests WHERE work_id = ?1 AND is_current = 1",
        params![work_id],
        |r| r.get(0),
    )?
    else {
        return Ok(());
    };
    let members = conn.execute(
        "INSERT INTO pawchive_decision_members (decision_id, resource_version_id)
         SELECT ?1, resource_version_id FROM pawchive_manifest_members WHERE manifest_id = ?2
         ON CONFLICT DO NOTHING",
        params![decision_id, manifest_id],
    )?;
    if members > 0 {
        conn.execute(
            "UPDATE pawchive_user_decisions
             SET scope_kind = 'exact', manifest_id = ?2
             WHERE decision_id = ?1 AND scope_kind = 'legacy_unknown'",
            params![decision_id, manifest_id],
        )?;
    }
    Ok(())
}

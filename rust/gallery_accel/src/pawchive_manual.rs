//! Manual post selection, acquisition attempts, scoped file download, and post decisions.

use super::*;

/// One working-ledger resource the selected post still holds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManualResourcePlan {
    pub file_id: i64,
    pub post_id: i64,
    pub resource_key: String,
    pub file_type: String,
    /// A resource the work still needs, or one that is already covered. The
    /// distinction is what the panel shows and what a manual request can choose
    /// to override.
    pub planned_state: String,
    pub target_path: String,
}

/// What a selectable post looks like before a request is built from it.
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
    /// The post has no direct resource this side may fetch — an external-only
    /// work. A manual request against it answers with this reason instead of
    /// reporting a run that fetched zero files.
    pub no_direct_resources: bool,
}

/// A frozen selection of works and resources.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionOutcome {
    pub selection_id: String,
    pub request_id: String,
    /// True when this request id had already been recorded with the same body,
    /// so the caller is being answered with the task it already has.
    pub reused: bool,
    pub posts: usize,
    pub resources: usize,
    pub expires_at: String,
    pub plans: Vec<ManualPostPlan>,
}

/// Why an explicit selection could not be recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionError {
    /// The same request id was already used for a different request body.
    RequestConflict,
    /// The selection named no post this ledger knows.
    UnknownPosts(Vec<i64>),
    /// A frozen selection is a short-lived object; the caller has to re-read and
    /// re-review rather than have an old one applied silently.
    ExpiredSelection(String),
    NotFound(String),
    /// Internal/database error distinct from missing rows or client input errors.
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

/// What the user said about one work, and when.
///
/// A manual request is a decision the user just made, so it is not filtered by
/// the automatic admission rules (master switch, subscription switch, mode,
/// start date, derived assessment). It still obeys the read-only mode, the
/// authorized-root check and the no-overwrite publish rule — those are the
/// safety boundary, not a scheduling policy.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DownloadPostPolicy<'a> {
    /// A round claims what the evaluator says is still open, under the
    /// admission rules that read the switches as they stand now.
    Automatic,
    /// An explicit request: only these resources, whatever the switches or the
    /// derived state say. `attempt_id` names the task the work belongs to so
    /// the publish ledger keys the job on this attempt rather than on the post.
    Manual {
        attempt_id: &'a str,
        force_file_ids: &'a [i64],
    },
}

impl DownloadPostPolicy<'_> {
    /// Whether the derived assessment may stop the pass before any file runs.
    pub(super) fn honours_assessment(&self) -> bool {
        matches!(self, Self::Automatic)
    }

    pub(super) fn is_manual(&self) -> bool {
        matches!(self, Self::Manual { .. })
    }

    /// The explicit request this pass belongs to, if any.
    ///
    /// A cancel is a property of that request, so only a manual pass can observe
    /// one: an automatic round has no task row for a user to cancel.
    pub(super) fn attempt_id(&self) -> Option<&str> {
        match self {
            Self::Automatic => None,
            Self::Manual { attempt_id, .. } => Some(attempt_id),
        }
    }

    /// Whether a file id is outside this pass's scope.
    pub(super) fn excludes_file(&self, file_id: i64) -> bool {
        match self {
            Self::Automatic => false,
            Self::Manual { force_file_ids, .. } => {
                !force_file_ids.is_empty() && !force_file_ids.contains(&file_id)
            }
        }
    }

    /// The task key the publish ledger records this delivery under.
    ///
    /// Automatic rounds keep the post-scoped key they always had. A manual
    /// attempt gets its own key, which is what makes a genuine re-fetch a new
    /// job instead of a hit on the previous delivery's ledger row.
    pub(super) fn job_scope(&self, post_id: &str, file_id: i64) -> String {
        match self {
            Self::Automatic => format!("{post_id}:{file_id}"),
            Self::Manual { attempt_id, .. } => format!("{post_id}:{file_id}:{attempt_id}"),
        }
    }
}

/// The stable suffix a manual re-fetch wears when its natural name is taken.
///
/// Stable per attempt and resource: the retry of the same attempt lands on the
/// same target, so an interrupted receive is resumed into its own part file
/// instead of multiplying copies, while a later attempt gets its own name.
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

/// How long a frozen selection stays applicable.
///
/// Long enough to review a large result and press download, short enough that a
/// manifest which moved on is re-read rather than applied from a stale snapshot.
pub const PAWCHIVE_SELECTION_TTL_MINUTES: i64 = 30;

/// The most works one filter-shaped selection request may freeze.
///
/// "全选当前筛选" is answered by the server resolving the filter, so the request
/// body stays one filter however many works it stands for. The freeze itself is
/// not free — every work is planned and its members written — so the read is
/// capped and the response says when the filter held more. A filter matching
/// more than this is still walkable: the panel asks for the remainder with a
/// second request rather than one unbounded one.
pub const PAWCHIVE_FILTER_SELECTION_MAX_POSTS: usize = 5000;

/// Plan one post for the manual list: every resource it currently asks for, and
/// whether this side already holds proof of it.
///
/// The plan is built from the same facts the evaluator uses — the current
/// manifest and the strong acquisition events — so the panel and the queue
/// cannot disagree about what "already fetched" means.
pub fn plan_manual_post(
    conn: &Connection,
    post_db_id: i64,
    settings: &PawchiveSettings,
) -> Result<Option<ManualPostPlan>> {
    let source_date = post_source_date_column(conn);
    plan_manual_post_with_source_date(conn, post_db_id, settings, source_date)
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
            "SELECT p.subscription_id, p.post_id, p.title,
                    {post_day},
                    p.manifest_version, p.assessment_state
             FROM kemono_posts p WHERE p.id = ?1"
        ))?
        .query_row(params![post_db_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .optional()?;
    let Some((subscription_id, post_id_value, title, day, manifest_version, state)) = post else {
        return Ok(None);
    };
    let work_id = work_id_for_post(conn, post_db_id)?.unwrap_or_default();
    // Gate ledger materialization on both the manifest revision and whether
    // every verified delivery on `kemono_files` is already reflected in
    // `pawchive_acquisition_events` (a post can receive a delivery without
    // bumping `manifest_version`).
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
                         WHERE f.post_id = ?1
                           AND f.delivery_source = 'download'
                           AND f.integrity = 'verified'
                           AND f.publish_job_id IS NOT NULL
                           AND NOT EXISTS (
                               SELECT 1 FROM pawchive_acquisition_events e
                               WHERE e.work_id = ?2
                                 AND e.evidence_strength = 'strong'
                                 AND e.publish_job_id = f.publish_job_id
                           )
                     )",
                )
                .and_then(|mut stmt| {
                    stmt.query_row(params![post_db_id, work_id], |r| r.get::<_, bool>(0))
                })
                .unwrap_or(true);
        if !up_to_date {
            let _ = materialize_work_ledger(conn, post_db_id);
        }
    }

    // Strong evidence for this work, from the long-term ledger. Presence alone
    // is not proof, so it is not part of this set.
    let mut acquired: HashSet<String> = HashSet::new();
    if !work_id.is_empty() {
        let mut stmt = conn.prepare_cached(
            "SELECT resource_version_id FROM pawchive_acquisition_events
             WHERE work_id = ?1 AND evidence_strength = 'strong'",
        )?;
        let rows = stmt.query_map(params![work_id], |row| row.get::<_, String>(0))?;
        for row in rows {
            acquired.insert(row?);
        }
    }

    let files = list_post_files(conn, post_db_id)?;
    let mut resources = Vec::new();
    for file in files {
        // A resource the source withdrew is not part of what the work asks for.
        if !file.present_in_manifest {
            continue;
        }
        // The type selection is applied at the plan, so the panel shows what
        // this install would actually fetch. A type switched off is visible as
        // absent, not as a silent no-op.
        if !wants_type(settings, &file.file_type) {
            continue;
        }
        // A delivered resource is recorded by the ledger at the identity the
        // source gave it and the version the evidence supports — the same two
        // derivations `materialize_work_ledger_inner` uses when it writes the
        // acquisition events. Looking the plan's answer up under the path with
        // a hardcoded `unknown` version missed every resource the source names
        // by id (its events are keyed by that id), so a delivered attachment
        // read as "fetch" and a manual re-request duplicated it.
        let (version_key, _) = resource_version_evidence(
            file.expected_blake3.as_deref().unwrap_or(""),
            &file.hash_source,
            &file.resume_validator,
            file.expected_length,
        );
        let resource_version_id =
            resource_version_id_for(&work_id, &file.source_identity, &version_key);
        let covered = acquired.contains(&resource_version_id);
        resources.push(ManualResourcePlan {
            file_id: file.id,
            post_id: post_db_id,
            resource_key: file.remote_path.clone(),
            file_type: file.file_type.clone(),
            planned_state: if covered { "covered" } else { "fetch" }.to_string(),
            target_path: file.target_path.clone(),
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

/// The request body of one explicit selection, as a stable fingerprint.
fn selection_fingerprint(post_ids: &[i64], file_ids: &[i64]) -> String {
    let mut posts: Vec<String> = post_ids.iter().map(|id| id.to_string()).collect();
    posts.sort();
    posts.dedup();
    let mut files: Vec<String> = file_ids.iter().map(|id| id.to_string()).collect();
    files.sort();
    files.dedup();
    let mut parts: Vec<&str> = vec!["selection", "v1"];
    parts.extend(posts.iter().map(String::as_str));
    parts.push("|");
    parts.extend(files.iter().map(String::as_str));
    ledger_digest("sel", &parts)
}

/// What a filter-shaped selection request resolved to.
#[derive(Debug, Clone)]
pub struct FilterSelectionOutcome {
    pub outcome: SelectionOutcome,
    /// How many works the filter matched inside the cap this request froze.
    /// The cap is the durability boundary, so a truncated request reports the
    /// frozen count, not the whole match — the panel asks again for the rest.
    pub matched: usize,
    /// The filter matched more works than this request may freeze, so the
    /// selection holds the first `PAWCHIVE_FILTER_SELECTION_MAX_POSTS` of them.
    pub truncated: bool,
}

/// Freeze a selection from a filter instead of an id list.
///
/// The panel's "全选当前筛选" cannot post the ids it stands for: a creator with a
/// hundred thousand works would put the whole review into one request body. It
/// posts the filter it is displaying, and this is the server-side half — the ids
/// are resolved against the same columns the manual list filters on, then frozen
/// by [`record_selection`] exactly as an explicit list would be.
///
/// The cap is a durability boundary, not a UI limit: a frozen selection is
/// materialised per work and per resource, so the request that may freeze at once
/// is bounded and the caller is told when the filter holds more.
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
    .map_err(|error| SelectionError::Internal(error.to_string()))?;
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

/// The selection a request id already froze, when it froze one.
///
/// Shared by the read path and by the INSERT's constraint fallback: a double
/// click that races itself must answer as the reuse the second request is,
/// not as the 400 a raw constraint error used to become.
fn reuse_frozen_selection(
    conn: &Connection,
    request_id: &str,
    fingerprint: &str,
) -> Result<Option<SelectionOutcome>, SelectionError> {
    let existing: Option<(String, String)> = conn
        .query_row(
            "SELECT selection_id, request_fingerprint FROM pawchive_selections
             WHERE request_id = ?1",
            params![request_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| SelectionError::Internal(error.to_string()))?;
    let Some((selection_id, stored_fingerprint)) = existing else {
        return Ok(None);
    };
    if stored_fingerprint != fingerprint {
        return Err(SelectionError::RequestConflict);
    }
    let (posts, resources, expires_at) = conn
        .query_row(
            "SELECT posts, resources, expires_at FROM pawchive_selections
             WHERE selection_id = ?1",
            params![selection_id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)? as usize,
                    row.get::<_, i64>(1)? as usize,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .map_err(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => SelectionError::NotFound(selection_id.clone()),
            other => SelectionError::Internal(other.to_string()),
        })?;
    Ok(Some(SelectionOutcome {
        selection_id,
        request_id: request_id.to_string(),
        reused: true,
        posts,
        resources,
        expires_at,
        plans: Vec::new(),
    }))
}

/// Freeze what the user selected, once per request id.
///
/// The selection is stored as rows rather than as one blob: the panel's "全选"
/// can name thousands of works, and materialising that as a single JSON value
/// would put the whole review into one write. Re-sending the same request id
/// with the same body answers with the same selection; re-sending it with a
/// different body is a conflict, because the id is the caller's promise that it
/// is the same request.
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
    let mut wanted_posts: Vec<i64> = post_ids.to_vec();
    wanted_posts.sort();
    wanted_posts.dedup();
    if wanted_posts.is_empty() {
        return Err(SelectionError::UnknownPosts(Vec::new()));
    }
    let fingerprint = selection_fingerprint(&wanted_posts, file_ids);

    if let Some(outcome) = reuse_frozen_selection(conn, request_id, &fingerprint)? {
        return Ok(outcome);
    }

    // Every named post has to exist: a selection that silently drops one is a
    // request the user cannot verify.
    let source_date = post_source_date_column(conn);
    let mut missing = Vec::new();
    let mut plans = Vec::with_capacity(wanted_posts.len());
    for post_id in &wanted_posts {
        match plan_manual_post_with_source_date(conn, *post_id, settings, source_date) {
            Ok(Some(plan)) => plans.push(plan),
            Ok(None) => missing.push(*post_id),
            Err(error) => return Err(SelectionError::Internal(error.to_string())),
        }
    }
    if !missing.is_empty() {
        return Err(SelectionError::UnknownPosts(missing));
    }

    // An explicit resource list narrows each post to those resources. A file id
    // that belongs to another post is not silently accepted.
    let requested_files: HashSet<i64> = file_ids.iter().copied().collect();
    if !requested_files.is_empty() {
        for plan in &mut plans {
            plan.resources
                .retain(|resource| requested_files.contains(&resource.file_id));
            plan.no_direct_resources = plan.resources.is_empty();
        }
    }

    let now = Utc::now();
    let created_at = now.to_rfc3339();
    let expires_at = (now + Duration::minutes(PAWCHIVE_SELECTION_TTL_MINUTES)).to_rfc3339();
    let selection_id = ledger_digest("selid", &[request_id, &fingerprint, &created_at]);
    let resource_count: usize = plans.iter().map(|plan| plan.resources.len()).sum();

    let tx = conn
        .unchecked_transaction()
        .map_err(|error| SelectionError::Internal(error.to_string()))?;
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
        Ok(inserted) => inserted,
        Err(error) => {
            // A concurrent freeze with the same request id won the race: the
            // unique request id refused this INSERT. The losing request is the
            // reuse the winner already answered — unless it named a different
            // body, which is the same conflict the read path reports. Any
            // other constraint is a real error.
            if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
                let _ = tx.rollback();
                if let Some(outcome) = reuse_frozen_selection(conn, request_id, &fingerprint)? {
                    return Ok(outcome);
                }
            }
            return Err(SelectionError::Internal(error.to_string()));
        }
    };
    debug_assert!(inserted == 1, "a fresh selection insert changes one row");
    {
        let mut member_stmt = tx
            .prepare_cached(
                "INSERT INTO pawchive_selection_members
                     (selection_id, post_id, work_id, manifest_version, resource_key,
                      resource_version_id, target_path, planned_state)
                 VALUES (?1, ?2, ?3, ?4, ?5, '', ?6, ?7)
                 ON CONFLICT(selection_id, post_id, resource_key) DO NOTHING",
            )
            .map_err(|error| SelectionError::Internal(error.to_string()))?;
        for plan in &plans {
            for resource in &plan.resources {
                member_stmt
                    .execute(params![
                        selection_id,
                        plan.post_id,
                        plan.work_id,
                        plan.manifest_version,
                        resource.resource_key,
                        resource.target_path,
                        resource.planned_state
                    ])
                    .map_err(|error| SelectionError::Internal(error.to_string()))?;
            }
        }
    }
    tx.commit()
        .map_err(|error| SelectionError::Internal(error.to_string()))?;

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

/// What an explicit selection became: one task per post, or none when the
/// request described nothing fetchable.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttemptOutcome {
    pub attempt_id: String,
    pub selection_id: String,
    pub request_id: String,
    pub posts: usize,
    pub resources: usize,
    /// Posts whose resources are all external. The caller reports this reason
    /// instead of a run that fetched zero files.
    pub no_direct_resources: Vec<i64>,
}

/// Why an explicit attempt could not be created or run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptError {
    /// The same request id was already bound to a different selection.
    RequestConflict(String),
    SelectionExpired(String),
    SelectionEmpty(String),
    NotFound(String),
    /// Internal/database error distinct from a missing selection row.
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

/// Create the task a selection was made for.
///
/// Keyed on the request id, so a repeated click or a retried request returns
/// the same attempt instead of starting a second fetch of the same thing. The
/// attempt is immutable once created: it names the manifest versions that were
/// reviewed, so a request cannot have new resources joined to it afterwards.
pub fn create_attempt(
    conn: &Connection,
    request_id: &str,
    selection_id: &str,
) -> Result<AttemptOutcome, AttemptError> {
    let selection: Option<(String, String, i64)> = conn
        .query_row(
            "SELECT request_id, expires_at, resources FROM pawchive_selections
             WHERE selection_id = ?1",
            params![selection_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|error| AttemptError::Internal(error.to_string()))?;
    let Some((stored_request, expires_at, resource_count)) = selection else {
        return Err(AttemptError::NotFound(selection_id.to_string()));
    };
    // The session request id is the authority for "this is the same request":
    // an attempt created under a different id is a different task.
    let request_id = if request_id.trim().is_empty() {
        stored_request
    } else {
        request_id.trim().to_string()
    };
    // An attempt that already exists under this request id is returned
    // whatever the selection's age, provided it belongs to the same selection.
    // The freeze it was planned under is the one the attempt carries, and it is
    // the recovery path for an attempt a rate-limit answer interrupted mid-run:
    // cutting it at the TTL forced a fresh attempt, whose manual policy
    // re-fetches every delivered resource into suffixed copies. The expiry
    // below only guards planning a *new* attempt from a selection the panel may
    // no longer be showing.
    let existing_attempt: Option<(String, String, i64, i64)> = conn
        .query_row(
            "SELECT attempt_id, selection_id, posts, resources
             FROM pawchive_attempts WHERE request_id = ?1",
            params![request_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|error| AttemptError::Internal(error.to_string()))?;
    if let Some((attempt_id, existing_selection_id, posts, resources)) = existing_attempt {
        if existing_selection_id != selection_id {
            return Err(AttemptError::RequestConflict(request_id));
        }
        return Ok(AttemptOutcome {
            attempt_id,
            selection_id: existing_selection_id,
            request_id,
            posts: posts.max(0) as usize,
            resources: resources.max(0) as usize,
            no_direct_resources: Vec::new(),
        });
    }
    if Utc::now().to_rfc3339() > expires_at {
        return Err(AttemptError::SelectionExpired(selection_id.to_string()));
    }

    // The posts this selection names, and how many resources each holds.
    // A selection holding nothing fetchable is refused rather than run and
    // reported as "downloaded 0 files".
    let mut stmt = conn
        .prepare(
            "SELECT post_id, COUNT(*) FROM pawchive_selection_members
             WHERE selection_id = ?1 GROUP BY post_id ORDER BY post_id",
        )
        .map_err(|error| AttemptError::Internal(error.to_string()))?;
    let rows = stmt
        .query_map(params![selection_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|error| AttemptError::Internal(error.to_string()))?
        .collect::<rusqlite::Result<Vec<(i64, i64)>>>()
        .map_err(|error| AttemptError::Internal(error.to_string()))?;
    if rows.is_empty() {
        return Err(AttemptError::SelectionEmpty(selection_id.to_string()));
    }

    // The attempt id names this creation, but the request id is the identity
    // the caller promised: a concurrent create with the same request id makes
    // the INSERT below a no-op, and the loser must return the winning attempt
    // (or reject on selection mismatch) without writing its own posts into the
    // winner's `pawchive_attempt_posts`. Immediate, not deferred, so the two
    // statements below cannot be split by another writer's commit.
    let now = Utc::now().to_rfc3339();
    let attempt_id = ledger_digest("att", &[selection_id, &request_id, &now]);
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| AttemptError::Internal(error.to_string()))?;
    let inserted = tx
        .execute(
            "INSERT INTO pawchive_attempts
                 (attempt_id, selection_id, request_id, intent, state, posts, resources,
                  created_at, updated_at)
             VALUES (?1, ?2, ?3, 'manual', 'queued', ?4, ?5, ?6, ?6)
             ON CONFLICT(request_id) DO NOTHING",
            params![
                attempt_id,
                selection_id,
                request_id,
                rows.len() as i64,
                resource_count,
                now
            ],
        )
        .map_err(|error| AttemptError::Internal(error.to_string()))?;
    if inserted == 0 {
        let (winner_id, winner_selection_id, posts, resources): (String, String, i64, i64) = tx
            .query_row(
                "SELECT attempt_id, selection_id, posts, resources
                 FROM pawchive_attempts WHERE request_id = ?1",
                params![request_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .map_err(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => AttemptError::NotFound(request_id.clone()),
                other => AttemptError::Internal(other.to_string()),
            })?;
        drop(tx);
        if winner_selection_id != selection_id {
            return Err(AttemptError::RequestConflict(request_id));
        }
        return Ok(AttemptOutcome {
            attempt_id: winner_id,
            selection_id: winner_selection_id,
            request_id,
            posts: posts.max(0) as usize,
            resources: resources.max(0) as usize,
            no_direct_resources: Vec::new(),
        });
    }
    tx.prepare_cached(
        "INSERT INTO pawchive_attempt_posts
             (attempt_id, post_id, work_id, state, fetched, error, updated_at)
         SELECT ?1, post_id, COALESCE(MIN(work_id), ''), 'queued', 0, '', ?2
         FROM pawchive_selection_members
         WHERE selection_id = ?3
         GROUP BY post_id
         ON CONFLICT(attempt_id, post_id) DO NOTHING",
    )
    .map_err(|error| AttemptError::Internal(error.to_string()))?
    .execute(params![attempt_id, now, selection_id])
    .map_err(|error| AttemptError::Internal(error.to_string()))?;
    tx.commit()
        .map_err(|error| AttemptError::Internal(error.to_string()))?;

    Ok(AttemptOutcome {
        attempt_id,
        selection_id: selection_id.to_string(),
        request_id,
        posts: rows.len(),
        resources: resource_count.max(0) as usize,
        no_direct_resources: Vec::new(),
    })
}

/// The attempts a post has, newest first, for the panel's history line.
///
/// `fetched` and `error` are per post, not per attempt: the attempt's own
/// `resources` column is the whole request's count, and reporting it on every row
/// told the panel that a work with nothing delivered had "fetched 40". What the
/// row knows is what this attempt delivered *for this work* and why it did not.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostAttemptSummary {
    pub attempt_id: String,
    pub intent: String,
    pub state: String,
    pub fetched: i64,
    pub error: String,
}

pub fn list_post_attempts(conn: &Connection, post_db_id: i64) -> Result<Vec<PostAttemptSummary>> {
    let mut stmt = conn.prepare(
        "SELECT a.attempt_id, a.intent, p.state, p.fetched, p.error
         FROM pawchive_attempt_posts p
         JOIN pawchive_attempts a ON a.attempt_id = p.attempt_id
         WHERE p.post_id = ?1 ORDER BY a.created_at DESC, a.attempt_id DESC",
    )?;
    let rows = stmt
        .query_map(params![post_db_id], |row| {
            Ok(PostAttemptSummary {
                attempt_id: row.get(0)?,
                intent: row.get(1)?,
                state: row.get(2)?,
                fetched: row.get(3)?,
                error: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Run one explicit attempt.
///
/// What the attempt names is what is fetched: the resources the selection
/// reviewed, at the manifest versions it reviewed them at. A post whose manifest
/// has moved on is not silently widened or narrowed — the request is refused
/// for that post and the attempt reports the divergence, because the snapshot
/// the user approved no longer describes the work.
///
/// The explicit request is not filtered by the automatic admission rules:
/// disabled subscriptions, manual mode, auto start dates and a derived state
/// that says "already covered" all belong to the round's policy, not to the
/// button the user just pressed. The read-only capability and the authorized
/// root checks are applied by the caller and by the publish step.
pub async fn run_manual_attempt(
    pool: &Arc<DbPool>,
    client: &reqwest::Client,
    roots: &MediaRoots,
    attempt_id: &str,
) -> Result<usize> {
    run_manual_attempt_inner(pool, client, roots, attempt_id, None).await
}

/// Offload blocking SQLite work off Tokio's async worker threads so pool waits
/// and `busy_timeout` contention never stall HTTP request handling.
async fn with_pool_blocking<T, F>(pool: &Arc<DbPool>, f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> Result<T> + Send + 'static,
{
    let pool = Arc::clone(pool);
    tokio::task::spawn_blocking(move || {
        let conn = pool.get()?;
        f(&conn)
    })
    .await
    .map_err(|err| anyhow!("pawchive manual blocking task failed: {err}"))?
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
                attempt_id: attempt_id.as_str(),
                force_file_ids: force_file_ids.as_slice(),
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
        let attempt: Option<(String, String, String)> = conn
            .query_row(
                "SELECT selection_id, state, request_id FROM pawchive_attempts WHERE attempt_id = ?1",
                params![attempt_id_owned],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((selection_id, state, _request_id)) = attempt else {
            return Err(anyhow!("unknown attempt: {attempt_id_owned}"));
        };
        if state == "done" || state == "cancelled" {
            return Ok(None);
        }
        // One runner at a time (see `claim_attempt_for_run`).
        if !claim_attempt_for_run(conn, &attempt_id_owned)? {
            return Ok(None);
        }
        // A post (or its subscription) deleted mid-attempt leaves its
        // attempt_posts row behind. The JOIN walk below skips it, while the
        // settle count still reads it as outstanding — the attempt then
        // settled `failed` on every resume without doing anything, and only
        // a manual cancel could end it. Marking the dangling row failed
        // records the reason and makes both sides agree.
        conn.execute(
            "UPDATE pawchive_attempt_posts
             SET state = 'failed',
                 error = CASE WHEN error = '' THEN '作品记录已不存在' ELSE error END,
                 updated_at = ?1
             WHERE attempt_id = ?2
               AND state NOT IN ('done', 'cancelled')
               AND NOT EXISTS (
                   SELECT 1 FROM kemono_posts p
                   JOIN kemono_subscriptions s ON s.id = p.subscription_id
                   WHERE p.id = pawchive_attempt_posts.post_id)",
            params![Utc::now().to_rfc3339(), attempt_id_owned],
        )?;
        let posts: Vec<(i64, String, String)> = {
            let mut stmt = conn.prepare(
                "SELECT ap.post_id, ap.work_id, s.target_dir
                 FROM pawchive_attempt_posts ap
                 JOIN kemono_posts p ON p.id = ap.post_id
                 JOIN kemono_subscriptions s ON s.id = p.subscription_id
                 WHERE ap.attempt_id = ?1 AND ap.state NOT IN ('done', 'cancelled')
                 ORDER BY ap.post_id ASC",
            )?;
            let rows = stmt
                .query_map(params![attempt_id_owned], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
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
            // A cancel takes effect between works: the resource already receiving is
            // allowed to reach its own safe point, and nothing new is claimed.
            // Anything already published stays where it is.
            if attempt_state(conn, &step_attempt_id)?.as_deref() == Some("cancelled") {
                return Ok(PreparePostStep::Break);
            }
            // A rate-limit answer covers this attempt too: the remaining works stay
            // unclaimed, so the next attempt resumes instead of collecting refusals.
            if crate::pawchive_throttle::pawchive_throttle().rate_limited() {
                return Ok(PreparePostStep::Break);
            }
            // Claim the post as running before touching it. Cancel marks queued
            // posts between works, and without this marker it would also cancel the
            // post this pass has just entered. A claim that changes no row means
            // cancel won the race for this post — cancelled is terminal there, so
            // the pass skips it and the next loop check stops the attempt.
            let claimed = conn.execute(
                "UPDATE pawchive_attempt_posts SET state = 'running', updated_at = ?1
                 WHERE attempt_id = ?2 AND post_id = ?3 AND state != 'cancelled'",
                params![Utc::now().to_rfc3339(), step_attempt_id, post_db_id],
            )?;
            if claimed == 0 {
                return Ok(PreparePostStep::Continue);
            }
            // The reviewed manifest against the one that stands now. A change means
            // the resource set the user approved is no longer the work's set.
            let divergence: Option<(String, i64, i64)> = conn
                .query_row(
                    "SELECT m.resource_key, m.manifest_version, p.manifest_version
                     FROM pawchive_selection_members m
                     JOIN kemono_posts p ON p.id = m.post_id
                     WHERE m.selection_id = ?1 AND m.post_id = ?2
                     ORDER BY m.resource_key
                     LIMIT 1",
                    params![step_selection_id, post_db_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let Some((_, reviewed_version, current_version)) = divergence else {
                // The selection no longer names this post: it was recorded, so a
                // mismatch here means the row was removed, not that the request
                // changed.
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
                |row| row.get(0),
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
                // Nothing left to fetch in this attempt: only mark `done` when no
                // reviewed selection member lost its working row.
                if missing_resources.is_empty() {
                    mark_attempt_post(
                        conn,
                        &step_attempt_id,
                        post_db_id,
                        "done",
                        already_delivered as i64,
                        "",
                    )?;
                } else {
                    mark_attempt_post(
                        conn,
                        &step_attempt_id,
                        post_db_id,
                        "failed",
                        already_delivered as i64,
                        &format!("{} 个资源的记录已不存在", missing_resources.len()),
                    )?;
                }
                return Ok(PreparePostStep::Continue);
            }
            if !missing_resources.is_empty() {
                // Reviewed resources whose working rows are gone cannot be fetched
                // and cannot be skipped silently either: one event says which post
                // and how many, and the post settles as failed below with the same
                // count in its error.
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

            // The attempt names the resources; the download pass writes the rows.
            // A manual attempt re-fetches what it names, so non-done rows it is
            // about to fetch are put back in flight here, while already-`done` rows
            // keep `status = 'done'` (preserving `'download'` provenance if this
            // manual re-fetch fails or is cancelled), and already-published members
            // of this same attempt and rows outside scope are left untouched.
            //
            // A row another live pass is receiving is not reset: flipping it to
            // `pending` and claiming it below used to point two passes at the same
            // part file, and with no source-published digest nothing downstream
            // would have caught the interleaved bytes. This attempt's own earlier
            // pass is dead (the run claim refuses a second live pass), so its
            // leases are reclaimable without waiting out the window.
            let lease_cutoff =
                (Utc::now() - Duration::minutes(DOWNLOAD_CLAIM_LEASE_MINUTES)).to_rfc3339();
            let same_attempt_pattern = format!("dl:{step_attempt_id}:%");
            for (file_id, resource_key) in &pending_rows {
                conn.execute(
                    "UPDATE kemono_files
                     SET status = CASE WHEN status IN ('done', 'failed') THEN status ELSE 'pending' END,
                         next_attempt_at = NULL,
                         updated_at = ?1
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
        let (file_ids, already_delivered, missing_resources) = match step {
            PreparePostStep::Break => break,
            PreparePostStep::Continue => continue,
            PreparePostStep::Download {
                file_ids,
                already_delivered,
                missing_resources,
            } => (file_ids, already_delivered, missing_resources),
        };

        let policy = DownloadPostPolicy::Manual {
            attempt_id,
            force_file_ids: &file_ids,
        };
        let artist_dir = PathBuf::from(&target_dir);
        let download_res = download_post_files_scoped_inner(
            pool,
            client,
            post_db_id,
            &artist_dir,
            roots,
            &settings,
            policy,
            file_base,
        )
        .await;
        match download_res {
            Ok(report) => {
                fetched_total += report.fetched;
                // A post whose selection lost rows, cancelled mid-post, stopped
                // on rate limit, skipped live claims, or failed a file download/
                // publish must never settle as `done` (stranding undelivered work).
                let (state, note) = if report.cancelled {
                    ("cancelled", "手动下载任务已取消".to_string())
                } else if !missing_resources.is_empty() {
                    (
                        "failed",
                        format!("{} 个资源的记录已不存在", missing_resources.len()),
                    )
                } else if report.stopped_by_rate_limit {
                    // The pass stopped mid-post on a rate-limit stand-down.
                    // Marking it `done` here used to strand its undelivered
                    // files: the resume walk revisits only posts that are not
                    // done, and for a `manual` subscription no automatic
                    // round ever picks them up. Keeping it failed is what
                    // makes "resumes on the next attempt" true.
                    ("failed", "源站限流，投递中断，待下次尝试恢复".to_string())
                } else if report.live_claim_skips > 0 {
                    // Another live pass is receiving these right now; this
                    // attempt delivered only what it did. A later attempt
                    // re-walks the post if the other pass did not finish.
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
                let settle_attempt_id = attempt_id.to_string();
                let delivered_count = (already_delivered + report.fetched) as i64;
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
            Err(error) => {
                let settle_attempt_id = attempt_id.to_string();
                let error_msg = error.to_string();
                with_pool_blocking(pool, move |conn| {
                    mark_attempt_post(
                        conn,
                        &settle_attempt_id,
                        post_db_id,
                        "failed",
                        0,
                        &error_msg,
                    )
                })
                .await?;
            }
        }
    }

    let final_attempt_id = attempt_id.to_string();
    with_pool_blocking(pool, move |conn| {
        // A cancelled request keeps its state. The works it never reached were
        // marked cancelled by the cancel itself, so counting them as outstanding
        // would settle the task as done or failed and report a request the user
        // stopped as one that finished.
        if attempt_state(conn, &final_attempt_id)?.as_deref() == Some("cancelled") {
            return Ok(());
        }
        let outstanding: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pawchive_attempt_posts
             WHERE attempt_id = ?1 AND state IN ('queued', 'failed', 'conflict', 'running')",
            params![final_attempt_id],
            |row| row.get(0),
        )?;
        let state = if outstanding > 0 { "failed" } else { "done" };
        mark_attempt_done(conn, &final_attempt_id, state, None)?;
        Ok(())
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
    // Cancelled is terminal for a post, as it is for the attempt itself: a
    // cancel between works marks the not-yet-started posts, and a pass that
    // was inside its own post may still settle that one (it is `running`, not
    // `cancelled`), but nothing may overwrite the rows cancel decided.
    conn.execute(
        "UPDATE pawchive_attempt_posts
         SET state = ?1, fetched = ?2, error = ?3, updated_at = ?4
         WHERE attempt_id = ?5 AND post_id = ?6 AND state != 'cancelled'",
        params![
            state,
            fetched,
            error,
            Utc::now().to_rfc3339(),
            attempt_id,
            post_db_id
        ],
    )?;
    conn.execute(
        "UPDATE pawchive_attempts SET updated_at = ?1 WHERE attempt_id = ?2",
        params![Utc::now().to_rfc3339(), attempt_id],
    )?;
    Ok(())
}

/// How long an attempt that is `running` but silent may be before a resend may
/// reclaim it. A live pass touches the attempt row between works, and the
/// per-file lease heartbeat touches it during a receive, so the threshold only
/// needs to outlast one renewal gap — not one post's whole download.
const ATTEMPT_STALE_RUNNING_HOURS: i64 = 6;

/// Take exclusive ownership of an attempt for one run.
///
/// The route spawns a run on every accepted request, and a resend that arrives
/// while the attempt is still going must not start a second pass over the same
/// resources: row fencing stops a double settle, not a double download — the
/// second pass finds every target already published and writes suffixed copies
/// beside them. The claim is the state transition itself, so of two racing
/// passes exactly one sees it succeed. A pass that died mid-run leaves
/// `running` behind; a resend may reclaim it once the attempt has been quiet
/// long enough that no live pass still plausibly owns it.
pub(super) fn claim_attempt_for_run(conn: &Connection, attempt_id: &str) -> Result<bool> {
    let now = Utc::now().to_rfc3339();
    let stale_cutoff = (Utc::now() - Duration::hours(ATTEMPT_STALE_RUNNING_HOURS)).to_rfc3339();
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let claimed = tx.execute(
        "UPDATE pawchive_attempts SET state = 'running', updated_at = ?1
         WHERE attempt_id = ?2
           AND (state IN ('queued', 'failed')
                OR (state = 'running' AND updated_at < ?3))",
        params![now, attempt_id, stale_cutoff],
    )?;
    if claimed > 0 {
        // Any post row still marked `running` belongs to a dead pass because
        // this claim grants exclusive ownership. Resetting it back to `queued`
        // prevents a crash-abandoned post from lingering or being dropped if
        // this resumed run exits early (e.g. on rate limit).
        tx.execute(
            "UPDATE pawchive_attempt_posts
             SET state = 'queued', updated_at = ?1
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
    // Cancellation is terminal. Without this a pass that was stopped would settle
    // itself afterwards and the panel would show a request the user cancelled as
    // one that completed.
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

/// Whether this manual `attempt_id` already published `source_identity` (or its
/// legacy `remote_path`) in an earlier run whose delivered artifact is still
/// present on disk (or ingested).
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
             WHERE engine = 'pawchive' AND source_job_id = ?1
               AND manifest_version = ?2
               AND (source_identity = ?3 OR source_identity = ?4)
             ORDER BY CASE WHEN source_identity = ?3 THEN 0 ELSE 1 END, id DESC
             LIMIT 1",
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
    let Some((stage, target_path)) = row else {
        return Ok(false);
    };
    Ok(stage == "ingested"
        || (stage == "published"
            && !target_path.trim().is_empty()
            && Path::new(&target_path).is_file()))
}

/// The file rows one selection names for a post, as
/// `(file_id, resource_key, source_identity)`, plus the resource keys whose
/// working row no longer exists.
///
/// The selection stores the resource key it reviewed; the working row is looked
/// up by that key, so a file whose row was re-created by a re-discovery is
/// still the same resource rather than a new one. A key with no row is
/// reported instead of dropped: an INNER JOIN here used to make the resource
/// vanish from the attempt, the post still settled as `done`, and nothing
/// anywhere recorded that a reviewed resource was skipped.
type AttemptResourceSplit = (Vec<(i64, String, String)>, Vec<String>);

fn attempt_resource_rows(
    conn: &Connection,
    selection_id: &str,
    post_db_id: i64,
) -> Result<AttemptResourceSplit> {
    let mut stmt = conn.prepare(
        "SELECT m.resource_key, f.id, COALESCE(NULLIF(f.source_identity, ''), m.resource_key)
         FROM pawchive_selection_members m
         LEFT JOIN kemono_files f ON f.post_id = m.post_id
                             AND f.remote_path = m.resource_key
         WHERE m.selection_id = ?1 AND m.post_id = ?2
         ORDER BY m.resource_key",
    )?;
    let rows = stmt
        .query_map(params![selection_id, post_db_id], |row| {
            Ok((
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, String>(0)?,
                row.get::<_, String>(2)?,
            ))
        })?
        // Propagated, not filtered: a row-level failure used to disappear,
        // which dropped that resource from `force_file_ids` and from the rows
        // the pass walks — so the resource was skipped and the post was still
        // marked done as if it had been fetched.
        .collect::<rusqlite::Result<Vec<(Option<i64>, String, String)>>>()?;
    let mut found = Vec::new();
    let mut missing = Vec::new();
    for (file_id, resource_key, source_identity) in rows {
        match file_id {
            Some(file_id) => found.push((file_id, resource_key, source_identity)),
            None => missing.push(resource_key),
        }
    }
    Ok((found, missing))
}

/// The settings one pass may claim under, or `None` when the pass stops here.
///
/// An automatic pass is admitted only while the master switch, the
/// subscription switch, the mode and the start date all still say yes —
/// `claim_scope` reads them at the moment of the claim, because a round can
/// sit queued for hours and the switches it started under are not the ones
/// the user has now.
///
/// An explicit request is not filtered by any of that: it is the user's own
/// decision, and those switches are the round's policy, not the button the
/// user just pressed (`DownloadPostPolicy`'s contract, `run_manual_attempt`'s
/// doc, and the attempt route all three say so). The pass used to apply the
/// automatic gate to manual requests too, and the attempt came back "done"
/// with zero files whenever a switch said no. The type selection was applied
/// when the selection was planned (`plan_manual_post`), so the settings the
/// caller passes are the ones the per-file type check has to answer to.
pub(super) fn pass_admission_settings(
    conn: &Connection,
    post_db_id: i64,
    settings: &PawchiveSettings,
    policy: &DownloadPostPolicy<'_>,
) -> Result<Option<PawchiveSettings>> {
    if policy.is_manual() {
        return Ok(Some(settings.clone()));
    }
    match claim_scope(conn, post_db_id)? {
        Some(claim) if claim.enabled && claim.in_range => Ok(Some(claim.settings)),
        // Already-published files stay where they are; only new claims stop.
        _ => Ok(None),
    }
}

/// Download the resources this pass may fetch, with specific settings.
///
/// Every resource is judged on its own: it is downloaded, or it is already at
/// its own reserved target, or it failed — and only the first two produce
/// evidence. Per-resource judgement decides what this pass fetches; it does not
/// decide whether the pass runs at all.
///
/// An automatic pass stops before the network when the work's folder already
/// holds content, because the date-level admission treats that as had. What that
/// costs is deliberate and documented on `resolve_post_folder`: a second work on
/// the same day, or an attachment added after the day's folder was filled, is
/// settled by that folder too. A manual attempt is not filtered by admission
/// (`pass_admission_settings`), so the same partial delivery can still be
/// supplemented by hand, under the authorized-root and no-overwrite rules.
///
/// The pooled connection is checked out per database phase and released before
/// each network await. Borrowing a checked-out guard across an await would make
/// this future `!Send` (a `rusqlite::Connection` is `Send` but not `Sync`), and
/// holding it for a whole download would occupy a pool slot for minutes.
/// What one scoped download pass delivered, and how it ended.
///
/// The pass breaks its file loop when the source stands the process down
/// (429 / repeated 403) and skips a resource whose row another live pass is
/// receiving. Callers that settle per-post state must not read a plain count
/// as completion: an interrupted post has undelivered files, and only the
/// report says so.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ScopedDownloadReport {
    pub fetched: usize,
    /// The pass stopped mid-post on a rate-limit stand-down. The files it
    /// never reached are still owed, and the resume walk revisits only posts
    /// that are not `done`.
    pub stopped_by_rate_limit: bool,
    /// Resources the pass skipped because a live claim held them — someone
    /// else is receiving them right now, so this pass did not deliver.
    pub live_claim_skips: usize,
    /// True when a manual attempt stopped mid-post because the attempt was
    /// cancelled.
    pub cancelled: bool,
    /// Resources in scope that failed download/publish, lost their lease, or
    /// could not be settled cleanly.
    pub failed_files: usize,
}

fn build_file_url_for_base(file_base: Option<&str>, path: &str, filename: Option<&str>) -> String {
    let Some(base) = file_base else {
        return build_file_url(path, filename);
    };
    let clean_base = base.trim_end_matches('/');
    let clean_path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    if let Some(name) = filename {
        let encoded_name =
            url::form_urlencoded::byte_serialize(name.as_bytes()).collect::<String>();
        format!("{clean_base}{clean_path}?f={encoded_name}")
    } else {
        format!("{clean_base}{clean_path}")
    }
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
    // Query post and subscription info plus every file row, so the `{index}`
    // token stays the row's position in the post even when only some rows are
    // retried.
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
        files: Vec<PostFileRow>,
    }

    let owned_policy = OwnedDownloadPolicy::from_borrowed(policy);
    let prep: Option<PostDownloadPrep> = {
        let prep_pool = Arc::clone(pool);
        let prep_artist_dir = artist_dir.to_path_buf();
        let prep_roots = roots.clone();
        let prep_settings = settings.clone();
        let prep_policy = owned_policy.clone();
        tokio::task::spawn_blocking(move || -> Result<Option<PostDownloadPrep>> {
            struct PostQueryRow {
                subscription_id: i64,
                post_id: String,
                service: String,
                user_id: String,
                artist_name: Option<String>,
                title: Option<String>,
                published_at: Option<String>,
                content: Option<String>,
                manifest_version: i64,
            }
            let (row, files, verified_dir) = {
                let conn = prep_pool.get()?;
                let row = conn.query_row(
                    "SELECT p.subscription_id, p.post_id, s.service, s.user_id, a.name, p.title,
                            p.published_at, p.content, p.manifest_version
                     FROM kemono_posts p
                     JOIN kemono_subscriptions s ON s.id = p.subscription_id
                     LEFT JOIN artists a ON a.id = s.artist_id
                     WHERE p.id = ?1",
                    params![post_db_id],
                    |row| {
                        Ok(PostQueryRow {
                            subscription_id: row.get(0)?,
                            post_id: row.get(1)?,
                            service: row.get(2)?,
                            user_id: row.get(3)?,
                            artist_name: row.get(4)?,
                            title: row.get(5)?,
                            published_at: row.get(6)?,
                            content: row.get(7)?,
                            manifest_version: row.get(8)?,
                        })
                    },
                )?;
                let files = list_post_files(&conn, post_db_id)?;
                // Where a new resource of this work belongs.
                //
                // The plan's order is: this attempt's already-reserved path (per file, below)
                // → the group's verified current location → the shared render rules, which
                // are for a *new* work. Rendering the template unconditionally is what split
                // one work across two directories: the user renames the folder, and the next
                // attachment of the same work lands in a freshly rendered one, because the
                // template still says the old name. The ledger's location is the only source
                // here that is *verified* rather than guessed from the disk.
                let verified = crate::pawchive_groups::verified_location_for_post(
                    &conn,
                    post_db_id,
                    &prep_roots,
                )?;
                // A work split across several groups has no single destination. The
                // plan asks for `location_ambiguous` here rather than a guess: picking
                // one group, or the longest common parent, is a claim about content
                // nobody made. Refusing is the whole point of the third outcome.
                if let Some(reason) = verified.ambiguous_reason() {
                    return Err(anyhow::anyhow!(reason));
                }
                (row, files, verified.path())
            };
            let PostQueryRow {
                subscription_id,
                post_id,
                service,
                user_id,
                artist_name,
                title,
                published_at,
                content,
                manifest_version,
            } = row;

            // The creator id must survive the display-name fallback below so
            // `{userID}` / `{user_id}` keep rendering the real id.
            let creator_id = user_id.clone();
            let user = artist_name.unwrap_or(user_id);
            let naming = PostNamingContext::new(
                &user,
                published_at.as_deref(),
                title.as_deref(),
                &post_id,
                Some(&service),
            )
            .with_identity(&creator_id, &service);

            let folder_rel =
                naming.format_folder_path_with_template(&prep_settings.folder_template);
            let template_post_dir = prep_artist_dir.join(&folder_rel);
            let post_dir = verified_dir
                .clone()
                .unwrap_or_else(|| template_post_dir.clone());

            let derived = derived_text_names(&naming);
            // Release the pooled DB connection while walking the artist folder on disk.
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
                    // Unknown before absent. The search could not read a directory it
                    // needed, so it has not shown the work is missing — and a pass that
                    // fetches on that basis is the one that duplicates a library sitting on
                    // an unmounted share. The other two answers are decisions this side can
                    // actually make: content on the day is the user's skip policy, and
                    // anything else falls through to the resource-level judgement below.
                    if matches!(observation.state, OBSERVED_UNREADABLE | OBSERVED_AMBIGUOUS) {
                        return Ok(None);
                    }
                    // The folder holds files, and this side has no receipt for any of them,
                    // so there is nothing here it can prove or improve by fetching.
                    // Claiming the post anyway is what re-downloaded a JDownloader library;
                    // treating the fetch as complete is what hid a real gap. Neither: the
                    // observation and the assessment above are what the UI reports, and an
                    // automatic pass stops here without claiming. A manual attempt ignores
                    // this gate.
                    if observation.state == OBSERVED_CONTENT {
                        let assessment = reassess_post(&conn, post_db_id, &prep_settings)?;
                        if !assessment.state.is_claimable() {
                            return Ok(None);
                        }
                    }
                }
                // Admit the post before publishing text or claiming media. Text must use
                // the same current toggles as media, not the round's stale snapshot.
                // Recheck switches again before each resource: a single post can take hours.
                // Folder presence is assessed only above, so this pass's first output does
                // not make it skip the remaining attachments of the same work.
                let Some(admission_settings) =
                    pass_admission_settings(&conn, post_db_id, &prep_settings, &policy_ref)?
                else {
                    return Ok(None);
                };
                // The generated documents go beside the work's media, which is where a
                // reserved resource path already points; the rendered folder is the answer
                // only for a work that has not reserved anything yet.
                let text_dir = reserved_media_dir(&conn, post_db_id, &prep_artist_dir)?
                    .unwrap_or_else(|| post_dir.clone());
                (admission_settings, text_dir)
            };

            // Publish content and links text files off the pool connection.
            // These are metadata *about* the post, never evidence that its media
            // arrived: counting them is exactly how a post with no media at all
            // used to read as downloaded.
            if admission_settings.download_content || admission_settings.download_links {
                let dummy_post = PawchivePost {
                    id: post_id.clone(),
                    user: creator_id.clone(),
                    service: service.clone(),
                    title: title.clone(),
                    content: content.clone(),
                    published: published_at.clone(),
                    added: None,
                    edited: None,
                    file: None,
                    attachments: Vec::new(),
                    attachments_present: true,
                    file_present: true,
                    content_present: true,
                    has_full: None,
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

            Ok(Some(PostDownloadPrep {
                subscription_id,
                post_id,
                service,
                creator_id,
                user,
                title,
                published_at,
                manifest_version,
                post_dir,
                files,
            }))
        })
        .await
        .map_err(|err| anyhow!("pawchive post preparation task failed: {err}"))??
    };
    let Some(PostDownloadPrep {
        subscription_id,
        post_id,
        service,
        creator_id,
        user,
        title,
        published_at,
        manifest_version,
        post_dir,
        files,
    }) = prep
    else {
        return Ok(ScopedDownloadReport::default());
    };

    let mut downloaded_count = 0;
    let mut stopped_by_rate_limit = false;
    let mut live_claim_skips = 0usize;
    let mut cancelled = false;
    let mut failed_files = 0usize;

    // One owner for the whole pass: the lease is per row, but the pass is what a
    // reclaim supersedes, so one token revokes every claim it holds.
    let claim = DownloadClaim::new(policy.attempt_id());

    enum PrepareFileStep {
        BreakCancelled,
        BreakAdmit,
        Continue {
            downloaded: usize,
            live_claim_skips: usize,
            failed_files: usize,
        },
        Download {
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
        },
    }

    for (file_idx, file) in files.into_iter().enumerate() {
        let step_pool = Arc::clone(pool);
        let step_roots = roots.clone();
        let step_policy = owned_policy.clone();
        let step_settings = settings.clone();
        let step_claim = claim.clone();
        let step_post_dir = post_dir.clone();
        let step_user = user.clone();
        let step_creator_id = creator_id.clone();
        let step_service = service.clone();
        let step_post_id = post_id.clone();
        let step_published_at = published_at.clone();
        let step_title = title.clone();
        let step = tokio::task::spawn_blocking(move || -> Result<PrepareFileStep> {
            let policy_ref = step_policy.as_borrowed();
            // A cancelled request stops claiming here, at the next resource. The
            // receive already in flight reaches its own safe point, and anything
            // already published stays where it is.
            if let Some(attempt_id) = policy_ref.attempt_id() {
                let conn = step_pool.get()?;
                if attempt_state(&conn, attempt_id)?.as_deref() == Some("cancelled") {
                    return Ok(PrepareFileStep::BreakCancelled);
                }
            }
            // `file_idx` is the position in the post's full file list, taken before
            // any row is skipped, so a retried file keeps the name it first used.
            // A resource the source has withdrawn keeps its position too, and is
            // simply not fetched.
            if !file.present_in_manifest {
                return Ok(PrepareFileStep::Continue {
                    downloaded: 0,
                    live_claim_skips: 0,
                    failed_files: 0,
                });
            }
            // An explicit request names its resources. A file outside that list is
            // not part of this pass, however open the assessment says it is.
            if policy_ref.excludes_file(file.id) {
                return Ok(PrepareFileStep::Continue {
                    downloaded: 0,
                    live_claim_skips: 0,
                    failed_files: 0,
                });
            }
            // The automatic pass only works on rows that are still open. A manual
            // request is the user naming the resource, which is the one case where
            // re-fetching an already-delivered file is the point: the row stays
            // `done` and this pass gives it a new, non-overwriting target.
            let was_done = file.status == "done";
            if !policy_ref.is_manual() && file.status != "pending" && file.status != "failed" {
                return Ok(PrepareFileStep::Continue {
                    downloaded: 0,
                    live_claim_skips: 0,
                    failed_files: 0,
                });
            }
            // Held back by the retry rules: claimed again only once its own wait
            // has elapsed, not on every round.
            if file
                .next_attempt_at
                .as_deref()
                .map(|next| next > Utc::now().to_rfc3339().as_str())
                .unwrap_or(false)
            {
                return Ok(PrepareFileStep::Continue {
                    downloaded: 0,
                    live_claim_skips: 0,
                    failed_files: 0,
                });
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
                source_identity.clone()
            };
            // Manual selections retain their frozen types. Automatic work observes
            // the current switches/range before claiming the next file. Naming and
            // already-reserved paths keep their snapshot independently.
            let current_settings = {
                let conn = step_pool.get()?;
                pass_admission_settings(&conn, post_db_id, &step_settings, &policy_ref)?
            };
            let Some(current_settings) = current_settings else {
                return Ok(PrepareFileStep::BreakAdmit);
            };
            if !policy_ref.is_manual() && !wants_type(&current_settings, &file_type) {
                return Ok(PrepareFileStep::Continue {
                    downloaded: 0,
                    live_claim_skips: 0,
                    failed_files: 0,
                });
            }

            // The path is reserved once and reused: a retry must not renumber the
            // resource onto whatever the current template would render today.
            let target_file_path = if reserved_path.trim().is_empty() {
                let naming = PostNamingContext::new(
                    &step_user,
                    step_published_at.as_deref(),
                    step_title.as_deref(),
                    &step_post_id,
                    Some(&step_service),
                )
                .with_identity(&step_creator_id, &step_service);
                let target_filename = if file_type == "image" {
                    let ext = std::path::Path::new(&file_name)
                        .extension()
                        .and_then(|ext| ext.to_str())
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
                let desired = step_post_dir.join(&target_filename);
                let conn = step_pool.get()?;
                reserve_target_path(&conn, file_id, &desired)?
            } else {
                PathBuf::from(&reserved_path)
            };
            // A manual re-fetch must not land on the file the earlier delivery
            // published: the publish rule is create-if-absent, so writing to the
            // same name would fail — which is the correct refusal, but it would
            // make "download this again" impossible. The attempt gets a stable
            // suffixed target instead, so the user's arranged copy is kept and the
            // new attempt has a name of its own to prove itself at.
            let target_file_path = if policy_ref.is_manual() && target_file_path.exists() {
                with_stable_suffix(
                    &target_file_path,
                    &attempt_target_suffix(post_db_id, file_id, policy_ref),
                )
            } else {
                target_file_path
            };

            // Check presence and staging authorization off the DB connection, then
            // claim + settle any immediate fast-path (already present / unauthorized
            // root) on one connection checkout so no transient `downloading` state
            // is exposed to concurrent readers on immediate failures.
            let target_exists = target_file_path.exists();
            let part_path = staging_path_for(&target_file_path);
            let staging_authorized = path_under_authorized_roots(&part_path, &step_roots);

            // Take the row for this pass. The claim records who holds it and returns
            // the fencing token that every write below is conditional on, so a
            // reclaim can revoke this pass without having to know whether it is
            // still running.
            let (claim_token, resume) = {
                let conn = step_pool.get()?;
                let claim_token = match step_claim.claim(&conn, file_id)? {
                    Some(token) => token,
                    // The claim refuses a row a different scope is actively
                    // receiving, and cannot tell that from the row having
                    // disappeared — classify so the attempt can report the
                    // resource as not delivered by this pass.
                    None => {
                        let exists: Option<i64> = conn
                            .query_row(
                                "SELECT 1 FROM kemono_files WHERE id = ?1",
                                params![file_id],
                                |row| row.get(0),
                            )
                            .optional()?;
                        return Ok(PrepareFileStep::Continue {
                            downloaded: 0,
                            live_claim_skips: usize::from(exists.is_some()),
                            failed_files: usize::from(exists.is_none()),
                        });
                    }
                };

                // The file is already at its own target: a previous run, JDownloader,
                // or the user's own extraction put it there. That is worth recording,
                // but it is presence, not proof — the downloader refuses to overwrite
                // (correctly), so recording the refusal as a failure left the row
                // retried and re-failed every round and the post could never close.
                if target_exists && !policy_ref.is_manual() {
                    let settled = settle_claimed_file(
                        &conn,
                        file_id,
                        &step_claim,
                        claim_token,
                        "status = 'done',
                         delivery_source = CASE WHEN delivery_source = 'download' THEN 'download' ELSE 'present' END,
                         error_message = NULL,
                         error_class = '', next_attempt_at = NULL, updated_at = ?",
                        vec![Utc::now().to_rfc3339().into()],
                    )?;
                    return Ok(PrepareFileStep::Continue {
                        downloaded: usize::from(settled),
                        live_claim_skips: 0,
                        failed_files: usize::from(!settled),
                    });
                }

                if !staging_authorized {
                    let message =
                        format!("staging path is outside authorized media roots: {part_path:?}");
                    let class = classify_download_error(&message);
                    let attempt = current_attempt(&conn, file_id)?;
                    let updated_now = Utc::now().to_rfc3339();
                    let next_attempt = (Utc::now()
                        + Duration::minutes(backoff_minutes_for(&message, class, attempt)))
                    .to_rfc3339();
                    let event_message = format!("{}: {}", class.as_str(), message);
                    if policy_ref.is_manual() && was_done {
                        settle_claimed_file(
                            &conn,
                            file_id,
                            &step_claim,
                            claim_token,
                            "error_message = ?, error_class = ?, updated_at = ?",
                            vec![
                                message.into(),
                                class.as_str().to_string().into(),
                                updated_now.into(),
                            ],
                        )?;
                    } else {
                        settle_claimed_file(
                            &conn,
                            file_id,
                            &step_claim,
                            claim_token,
                            "status = 'failed', error_message = ?, error_class = ?,
                             next_attempt_at = ?, updated_at = ?",
                            vec![
                                message.into(),
                                class.as_str().to_string().into(),
                                next_attempt.into(),
                                updated_now.into(),
                            ],
                        )?;
                    }
                    record_pawchive_event(
                        &conn,
                        "error",
                        "download",
                        Some(subscription_id),
                        &step_user,
                        "文件下载失败",
                        &event_message,
                    );
                    return Ok(PrepareFileStep::Continue {
                        downloaded: 0,
                        live_claim_skips: 0,
                        failed_files: 1,
                    });
                }

                let resume = load_resume_validator(&conn, file_id)?;
                (claim_token, resume)
            };
            // Only source-published digests (`HASH_SOURCE_SITE`) pin upstream
            // integrity across retries; a locally computed checksum from a prior
            // delivery (`hash_source = 'local'`) must not block fetching an
            // upstream replacement.
            let site_expected_blake3 = expected_blake3
                .as_deref()
                .map(str::trim)
                .filter(|hash| !hash.is_empty() && hash_source == HASH_SOURCE_SITE)
                .map(str::to_string);

            Ok(PrepareFileStep::Download {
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
            })
        })
        .await
        .map_err(|err| anyhow!("pawchive file preparation task failed: {err}"))??;

        let (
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
        ) = match step {
            PrepareFileStep::BreakCancelled => {
                cancelled = true;
                break;
            }
            PrepareFileStep::BreakAdmit => break,
            PrepareFileStep::Continue {
                downloaded,
                live_claim_skips: skips,
                failed_files: failed,
            } => {
                downloaded_count += downloaded;
                live_claim_skips += skips;
                failed_files += failed;
                continue;
            }
            PrepareFileStep::Download {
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
            } => (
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
            ),
        };

        let remote_url = build_file_url_for_base(file_base, &remote_path, Some(&file_name));

        // Both callbacks are invoked synchronously from `download_resumable_stream`
        // on a Tokio worker thread. Offload their SQLite writes via `spawn_blocking`
        // and await all spawned handles right after the stream returns so we neither
        // block the async runtime nor race with post-stream settlement.
        let callback_tasks: Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));

        // The validator is written the moment the response headers are read, not
        // when the transfer ends. A first response that drops mid-body then
        // still leaves a resumable part instead of a file the next round has to
        // fetch from zero.
        let validator_pool = Arc::clone(pool);
        let validator_owner = claim.owner().to_string();
        let validator_tasks = Arc::clone(&callback_tasks);
        let mut on_validator = move |validator: &ResumeValidator| {
            let pool = Arc::clone(&validator_pool);
            let owner = validator_owner.clone();
            let encoded = validator.encode();
            let total_length = validator.total_length as i64;
            let handle = tokio::task::spawn_blocking(move || {
                if let Ok(conn) = pool.get() {
                    let _ = conn.execute(
                        "UPDATE kemono_files
                         SET resume_validator = ?1, expected_length = ?2, updated_at = ?3
                         WHERE id = ?4 AND claimed_by = ?5 AND claim_token = ?6",
                        params![
                            encoded,
                            total_length,
                            Utc::now().to_rfc3339(),
                            file_id,
                            owner.as_str(),
                            claim_token
                        ],
                    );
                }
            });
            let mut list = validator_tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            list.retain(|h| !h.is_finished());
            list.push(handle);
        };
        // The lease is renewed while the body streams: a slow receive of a
        // large file can outlive the reclaim window, and a mid-write reclaim
        // pointed a second pass at the same part file. The renewal is fenced on
        // the claim, so it stops the moment this pass no longer owns the row.
        let lease_pool = Arc::clone(pool);
        let lease_owner = claim.owner().to_string();
        let lease_attempt_id = policy.attempt_id().map(str::to_string);
        let lease_tasks = Arc::clone(&callback_tasks);
        let mut on_lease = move || {
            let pool = Arc::clone(&lease_pool);
            let owner = lease_owner.clone();
            let attempt_id = lease_attempt_id.clone();
            let handle = tokio::task::spawn_blocking(move || {
                if let Ok(conn) = pool.get() {
                    let now = Utc::now().to_rfc3339();
                    let _ = conn.execute(
                        "UPDATE kemono_files
                         SET claimed_at = ?1, updated_at = ?1
                         WHERE id = ?2 AND claimed_by = ?3 AND claim_token = ?4",
                        params![now, file_id, owner.as_str(), claim_token],
                    );
                    // The attempt row's `updated_at` is what stops a resend from
                    // reclaiming a `running` attempt, and it is only written
                    // between works. A single post that receives for hours used
                    // to leave the row silent past the stale threshold, so a
                    // resend started a second pass over the same resources. The
                    // file lease fires every few minutes; touching the attempt
                    // row here keeps a live pass alive for its whole duration.
                    if let Some(attempt_id) = attempt_id.as_deref() {
                        let _ = conn.execute(
                            "UPDATE pawchive_attempts SET updated_at = ?1 WHERE attempt_id = ?2",
                            params![now, attempt_id],
                        );
                    }
                }
            });
            let mut list = lease_tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            list.retain(|h| !h.is_finished());
            list.push(handle);
        };
        let outcome = download_resumable_stream(
            client,
            &remote_url,
            &part_path,
            roots,
            site_expected_blake3.as_deref(),
            resume.as_ref(),
            &mut on_validator,
            &mut on_lease,
        )
        .await;
        // Wait for any in-flight validator/lease SQLite updates before settling
        // the row so mid-stream failures always observe the persisted validator.
        let pending_callbacks = {
            let mut list = callback_tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *list)
        };
        for handle in pending_callbacks {
            let _ = handle.await;
        }

        let settle_pool = Arc::clone(pool);
        let settle_roots = roots.clone();
        let settle_claim = claim.clone();
        let settle_policy = owned_policy.clone();
        let settle_user = user.clone();
        let settle_post_id = post_id.clone();
        let (file_downloaded, file_failed, file_rate_limited) =
            tokio::task::spawn_blocking(move || -> Result<(usize, usize, bool)> {
                let updated_now = Utc::now().to_rfc3339();
                let policy_ref = settle_policy.as_borrowed();
                let conn = settle_pool.get()?;
                match outcome {
                    Ok(res) => {
                        if let Some(validator) = res.validator.as_ref() {
                            conn.execute(
                                "UPDATE kemono_files SET resume_validator = ?1
                                 WHERE id = ?2 AND claimed_by = ?3 AND claim_token = ?4",
                                params![
                                    validator.encode(),
                                    file_id,
                                    settle_claim.owner(),
                                    claim_token
                                ],
                            )?;
                        }
                        // The check the plan names, and the last one before the file is
                        // named. A reclaim took the row past this pass's token, so the
                        // bytes on disk belong to a resource somebody else now owns:
                        // stop rather than publish a file the row no longer points at.
                        // The staged part is left alone for the new owner to resume.
                        if !still_claimed(&conn, file_id, &settle_claim, claim_token)? {
                            record_pawchive_event(
                                &conn,
                                "info",
                                "download",
                                Some(subscription_id),
                                &settle_user,
                                "跳过已失效的认领",
                                &format!("{remote_path}: 认领已被回收，本次不再发布"),
                            );
                            return Ok((0, 1, false));
                        }
                        // Publishing is the only step that names the final file, and it
                        // is what writes the publish ledger row this resource points at.
                        let source_job_id = policy_ref.job_scope(&settle_post_id, file_id);
                        let publish = crate::ingest_publish::publish_completed_file(
                            &conn,
                            &crate::ingest_publish::IngestPublishRequest {
                                engine: "pawchive",
                                source_job_id: &source_job_id,
                                manifest_version,
                                source_identity: &publish_identity,
                                source_path: &res.staged_path,
                                expected_length: res.bytes_written,
                                expected_blake3: &res.blake3_hash,
                                target_path: &target_file_path,
                            },
                            &settle_roots,
                        );
                        match publish {
                            Ok(published) => {
                                // The staged part has served its purpose: the bytes are
                                // under their final name now, so leaving it behind would
                                // accumulate one `.gallery_pawchive_*.part` per delivered
                                // file in the media folder. A failed publish keeps it for
                                // the retry (the error arm below does not reach here).
                                let _ = std::fs::remove_file(&res.staged_path);
                                // Guarded as well: the check above and this write are not
                                // one step, and a reclaim landing between them must not
                                // let this pass settle the row its successor owns.
                                let settled = settle_claimed_file(
                                    &conn,
                                    file_id,
                                    &settle_claim,
                                    claim_token,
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
                                        target_file_path.to_string_lossy().to_string().into(),
                                        updated_now.into(),
                                    ],
                                )?;
                                Ok((usize::from(settled), usize::from(!settled), false))
                            }
                            Err(err) => {
                                // The bytes arrived but could not be published: a
                                // stranger holds the target, or the destination cannot
                                // be published to safely. Keep the staged file so the
                                // retry does not re-fetch it.
                                let message = err.to_string();
                                let class = classify_download_error(&message);
                                let attempt = current_attempt(&conn, file_id)?;
                                let next_attempt = (Utc::now()
                                    + Duration::minutes(class.backoff_minutes(attempt)))
                                .to_rfc3339();
                                if policy_ref.is_manual() && was_done {
                                    // Keep already-delivered rows `done` with their
                                    // existing `'download'` provenance when a manual
                                    // re-fetch fails.
                                    settle_claimed_file(
                                        &conn,
                                        file_id,
                                        &settle_claim,
                                        claim_token,
                                        "error_message = ?, error_class = ?, updated_at = ?",
                                        vec![
                                            format!("publish failed: {message}").into(),
                                            class.as_str().to_string().into(),
                                            updated_now.clone().into(),
                                        ],
                                    )?;
                                } else {
                                    settle_claimed_file(
                                        &conn,
                                        file_id,
                                        &settle_claim,
                                        claim_token,
                                        "status = 'failed', error_message = ?, error_class = ?,
                                         next_attempt_at = ?, updated_at = ?",
                                        vec![
                                            format!("publish failed: {message}").into(),
                                            class.as_str().to_string().into(),
                                            next_attempt.into(),
                                            updated_now.clone().into(),
                                        ],
                                    )?;
                                }
                                record_pawchive_event(
                                    &conn,
                                    "error",
                                    "download",
                                    Some(subscription_id),
                                    &settle_user,
                                    "文件发布失败",
                                    &format!("{}: {}", class.as_str(), message),
                                );
                                Ok((0, 1, false))
                            }
                        }
                    }
                    Err(err) => {
                        let message = err.to_string();
                        let class = classify_download_error(&message);
                        let attempt = current_attempt(&conn, file_id)?;
                        let next_attempt = (Utc::now()
                            + Duration::minutes(backoff_minutes_for(&message, class, attempt)))
                        .to_rfc3339();
                        // Built before the settle because the settle consumes `message`.
                        let event_message = format!("{}: {}", class.as_str(), message);
                        if policy_ref.is_manual() && was_done {
                            // Keep already-delivered rows `done` with their existing
                            // `'download'` provenance when a manual re-fetch fails.
                            settle_claimed_file(
                                &conn,
                                file_id,
                                &settle_claim,
                                claim_token,
                                "error_message = ?, error_class = ?, updated_at = ?",
                                vec![
                                    message.clone().into(),
                                    class.as_str().to_string().into(),
                                    updated_now.clone().into(),
                                ],
                            )?;
                        } else {
                            settle_claimed_file(
                                &conn,
                                file_id,
                                &settle_claim,
                                claim_token,
                                "status = 'failed', error_message = ?, error_class = ?,
                                 next_attempt_at = ?, updated_at = ?",
                                vec![
                                    message.clone().into(),
                                    class.as_str().to_string().into(),
                                    next_attempt.into(),
                                    updated_now.clone().into(),
                                ],
                            )?;
                        }
                        // One line per failed file, not per success: a single post can
                        // carry dozens of files and the retry loop would flood the
                        // panel list. Failures are the rare, actionable case.
                        record_pawchive_event(
                            &conn,
                            "error",
                            "download",
                            Some(subscription_id),
                            &settle_user,
                            "文件下载失败",
                            &event_message,
                        );
                        let rate_limited = class == DeliveryErrorClass::RateLimited
                            || crate::pawchive_throttle::pawchive_throttle().rate_limited();
                        Ok((0, 1, rate_limited))
                    }
                }
            })
            .await
            .map_err(|err| anyhow!("pawchive file settlement task failed: {err}"))??;

        downloaded_count += file_downloaded;
        failed_files += file_failed;
        if file_rate_limited {
            // The source asked this process to wait (via 429 or repeated 403),
            // and that wait covers the rest of the queue: asking for the next file
            // would only be refused, which is how a wait becomes a ban.
            // The caller has to know the post was left mid-way — reading
            // the delivered count as completion used to strand the
            // remaining files for every later resume.
            stopped_by_rate_limit = true;
            break;
        }
    }

    // Re-derive the post from what is now proven. No branch here writes a
    // completion state directly: the evaluator is the only writer of it, so a
    // post cannot be settled by a step that did not check the whole manifest.
    let final_settings = settings.clone();
    let final_user = user;
    let final_title = title;
    let final_post_id = post_id;
    let final_service = service;
    let final_published_at = published_at;
    let final_creator_id = creator_id;
    with_pool_blocking(pool, move |conn| {
        let assessment = reassess_post(conn, post_db_id, &final_settings)?;
        if let Ok(subscription_id) = conn.query_row(
            "SELECT subscription_id FROM kemono_posts WHERE id = ?1",
            params![post_db_id],
            |row| row.get::<_, i64>(0),
        ) {
            let _ = refresh_subscription_coverage(conn, subscription_id);
            if assessment.state.is_settled() && downloaded_count > 0 {
                let naming = PostNamingContext::new(
                    &final_user,
                    final_published_at.as_deref(),
                    final_title.as_deref(),
                    &final_post_id,
                    Some(&final_service),
                )
                .with_identity(&final_creator_id, &final_service);
                record_pawchive_event(
                    conn,
                    "info",
                    "download",
                    Some(subscription_id),
                    naming.user,
                    "作品下载完成",
                    &format!("{} 个文件 {}", downloaded_count, naming.title),
                );
            }
        }
        Ok(())
    })
    .await?;

    Ok(ScopedDownloadReport {
        fetched: downloaded_count,
        stopped_by_rate_limit,
        live_claim_skips,
        cancelled,
        failed_files,
    })
}

/// Public post page for one discovered work.
pub fn build_post_url(service: &str, user_id: &str, post_id: &str) -> String {
    format!("https://pawchive.pw/{service}/user/{user_id}/post/{post_id}")
}

/// A reversible user decision about one post manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostDecisionAction {
    /// The user states the current manifest is already in their library.
    Confirm,
    /// The user states this post is not wanted. Not a download of it.
    Ignore,
    /// Withdraw an earlier decision and go back to the evidence.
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

/// Result of recording a decision.
pub enum DecisionOutcome {
    Applied(PostAssessment),
    /// The post's manifest changed since the request was prepared, so the
    /// decision would have been about a list the user never saw.
    Conflict {
        current_manifest_version: i64,
    },
    NotFound,
}

/// Record a user decision and re-derive the post from it.
///
/// The decision is stored, never applied to the delivery evidence: revoking it
/// must put the post back exactly where the evidence says it stands, which is
/// impossible if the decision overwrote the evidence on the way in.
pub fn record_post_decision(
    conn: &Connection,
    post_db_id: i64,
    action: PostDecisionAction,
    reason: &str,
    bound_path: &str,
    expected_manifest_version: Option<i64>,
) -> Result<DecisionOutcome> {
    let current: Option<(i64, i64)> = conn
        .query_row(
            "SELECT manifest_version, subscription_id FROM kemono_posts WHERE id = ?1",
            params![post_db_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((manifest_version, subscription_id)) = current else {
        return Ok(DecisionOutcome::NotFound);
    };
    if let Some(expected) = expected_manifest_version {
        if expected != manifest_version {
            return Ok(DecisionOutcome::Conflict {
                current_manifest_version: manifest_version,
            });
        }
    }
    let now = Utc::now().to_rfc3339();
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
            now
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

/// The user accepted a local content group as this work's copy.
///
/// This is the write half of the pairing preview: `preview_day_pairing` can only
/// ever *offer* a same-day association, and this is the act that turns an offer
/// into a policy. What it records is a decision, not evidence: the resource
/// versions named here become the work's covered scope, so an automatic round
/// stops asking for them, while the acquisition ledger stays untouched — the
/// plan is explicit that accepting an old library is not a download and must not
/// be written as one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyScopeOutcome {
    /// Recorded: the current manifest's members are now the covered scope.
    Accepted {
        covered: usize,
    },
    /// The work already carries an exact decision, so there is nothing to
    /// accept and the existing scope is left alone.
    Covered,
    NotFound,
}

pub fn accept_legacy_scope(
    conn: &Connection,
    post_db_id: i64,
    reason: &str,
    bound_path: &str,
) -> Result<LegacyScopeOutcome> {
    // An exact decision already answers for this work. Re-accepting would move
    // the covered set to today's manifest, which is the opposite of freezing the
    // range the user actually looked at.
    let existing: Option<String> = conn
        .query_row(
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
            |row| row.get(0),
        )
        .optional()?;
    if existing.as_deref() == Some("exact") {
        return Ok(LegacyScopeOutcome::Covered);
    }
    let subscription_id: Option<i64> = conn
        .query_row(
            "SELECT subscription_id FROM kemono_posts WHERE id = ?1",
            params![post_db_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(subscription_id) = subscription_id else {
        return Ok(LegacyScopeOutcome::NotFound);
    };
    // The decision itself is the ordinary working-ledger decision, so the person
    // who accepted the range sees it the same way as any other confirmation.
    let outcome = record_post_decision(
        conn,
        post_db_id,
        PostDecisionAction::Confirm,
        reason,
        bound_path,
        None,
    )?;
    if matches!(outcome, DecisionOutcome::NotFound) {
        return Ok(LegacyScopeOutcome::NotFound);
    }
    let covered: i64 = conn.query_row(
        "SELECT (SELECT COUNT(*) FROM pawchive_decision_members m
                  WHERE m.decision_id = d.decision_id)
         FROM pawchive_user_decisions d
         JOIN pawchive_remote_works w ON w.work_id = d.work_id
         JOIN kemono_subscriptions s ON s.id = ?1
              AND s.service = w.service AND s.user_id = w.creator_id
         WHERE w.post_id = (SELECT post_id FROM kemono_posts WHERE id = ?2)
           AND d.action = 'confirm' AND d.revoked_by = ''
         ORDER BY d.created_at DESC, d.decision_id DESC LIMIT 1",
        params![subscription_id, post_db_id],
        |row| row.get(0),
    )?;
    let _ = refresh_subscription_coverage(conn, subscription_id);
    Ok(LegacyScopeOutcome::Accepted {
        covered: covered.max(0) as usize,
    })
}

/// Record one decision on the long-term ledger, at the moment it is made.
///
/// The backfill copies decisions when a post is re-discovered and when the
/// ledger is walked at startup, so a decision made in between would live only in
/// the working ledger — and a decision is exactly what dropping a subscription
/// must not take with it. Writing it here closes that window.
/// the working ledger — and a decision is exactly what dropping a subscription
/// must not take with it. Writing it here closes that window.
///
/// What the backfill cannot say, and this call can, is what the decision
/// covered: the manifest that was current when the user made it. The working row
/// has no scope column, so the copy the backfill makes is `legacy_unknown` and
/// names no members; this call records the same decision id with the set it
/// actually decided about, and a later backfill leaves that row as it found it.
fn record_decision_on_ledger(
    conn: &Connection,
    post_db_id: i64,
    working_decision_id: i64,
) -> Result<()> {
    let Some(work_id) = materialize_work_ledger(conn, post_db_id)? else {
        return Ok(());
    };
    let decision_id = decision_id_for(&work_id, working_decision_id);
    let current: Option<String> = conn
        .query_row(
            "SELECT manifest_id FROM pawchive_work_manifests
             WHERE work_id = ?1 AND is_current = 1",
            params![work_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(manifest_id) = current else {
        return Ok(());
    };
    // Members first: a scope that names a set must never exist without it.
    let members = conn.execute(
        "INSERT INTO pawchive_decision_members (decision_id, resource_version_id)
         SELECT ?1, resource_version_id FROM pawchive_manifest_members WHERE manifest_id = ?2
         ON CONFLICT DO NOTHING",
        params![decision_id, manifest_id],
    )?;
    if members == 0 {
        // A manifest that requires nothing is not a set anyone decided about,
        // and an empty scope reads the same as an unknown one. Leave it unknown
        // rather than record a scope that cannot be told from no answer.
        return Ok(());
    }
    conn.execute(
        "UPDATE pawchive_user_decisions
         SET scope_kind = 'exact', manifest_id = ?2
         WHERE decision_id = ?1 AND scope_kind = 'legacy_unknown'",
        params![decision_id, manifest_id],
    )?;
    Ok(())
}

//! Pawchive post completeness assessment, candidate discovery, verification, and external receipts.

use super::*;

/// What the evaluator concluded about one post.
///
/// This is a *derived* value. Nothing may treat it as the source of truth: it
/// is recomputed from the manifest, the current selection settings, the
/// delivery evidence and the user's decisions, and a post can move back to
/// `Pending` when the source adds a resource to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostState {
    /// Every required resource of the current selection has valid evidence.
    Verified,
    /// The user confirmed this post's manifest and that decision still applies.
    Confirmed,
    /// The user decided this post is not wanted. A reversible decision, not a
    /// download of it.
    Ignored,
    /// Some required resources are proven, others are missing or deferred.
    Partial,
    /// Required resources exist and are claimable, none of them is proven.
    Pending,
    /// Something is on disk, but no receipt proves what it is.
    Unverified,
    /// Required resources failed with a class that is being retried later.
    Unavailable,
    /// Nothing to fetch directly; the post carries external links only.
    External,
    /// The current selection requires nothing from this post.
    NotRequired,
}

impl PostState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Confirmed => "confirmed",
            Self::Ignored => "ignored",
            Self::Partial => "partial",
            Self::Pending => "pending",
            Self::Unverified => "unverified",
            Self::Unavailable => "unavailable",
            Self::External => "external",
            Self::NotRequired => "not_required",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "verified" => Some(Self::Verified),
            "confirmed" => Some(Self::Confirmed),
            "ignored" => Some(Self::Ignored),
            "partial" => Some(Self::Partial),
            "pending" => Some(Self::Pending),
            "unverified" => Some(Self::Unverified),
            "unavailable" => Some(Self::Unavailable),
            "external" => Some(Self::External),
            "not_required" => Some(Self::NotRequired),
            _ => None,
        }
    }

    /// Whether this counts towards a day reading "已齐". `External` does not:
    /// nothing has proven the external download finished.
    pub fn is_settled(self) -> bool {
        matches!(
            self,
            Self::Verified | Self::Confirmed | Self::Ignored | Self::NotRequired
        )
    }

    /// Whether a user decision, rather than a receipt, settled this post.
    pub fn is_manual(self) -> bool {
        matches!(self, Self::Confirmed | Self::Ignored)
    }

    /// Whether the download queue may claim this post's remaining resources.
    pub fn is_claimable(self) -> bool {
        matches!(self, Self::Pending | Self::Partial)
    }
}

/// The evaluator's verdict for one post.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostAssessment {
    pub state: PostState,
    pub reason: String,
    /// Whether this post is treated as satisfied by the date-based folder coverage rule.
    #[serde(default)]
    pub date_skipped: bool,
    /// Resources the current selection requires from this post.
    pub required_assets: usize,
    /// Required resources with a receipt this install produced.
    pub proven_assets: usize,
    /// Required resources present on disk without a receipt.
    pub unverified_assets: usize,
    /// Required resources that are neither proven nor deferred.
    pub missing_assets: usize,
    /// Required resources deferred to a later attempt by the retry rules.
    pub deferred_assets: usize,
    /// Required resources whose recorded content no longer matches. They are
    /// neither proof nor a gap to refill on its own.
    #[serde(default)]
    pub integrity_failed_assets: usize,
    /// Whether the post also carries external links that nothing has delivered.
    #[serde(default)]
    pub external_pending: bool,
}

/// Per-post evidence counts, read in one grouped query.
pub(super) struct PostEvidence {
    pub(super) post_db_id: i64,
    pub(super) required_assets: i64,
    pub(super) proven_assets: i64,
    pub(super) unverified_assets: i64,
    pub(super) deferred_assets: i64,
    pub(super) has_external_links: bool,
    /// Whether the post falls inside the subscription's start date. Outside it
    /// the post is out of scope, exactly as it is for coverage.
    pub(super) in_range: bool,
    /// A completed external-downloader receipt covers this post's manifest.
    pub(super) external_delivered: bool,
    /// The post's folder held files that could be its media, last time it was
    /// read. A candidate, never a receipt.
    pub(super) observed_content: bool,
    /// The folder could not be read, so its contents are unknown.
    pub(super) observed_unreadable: bool,
    /// Required resources whose recorded content no longer matches.
    pub(super) integrity_failed_assets: i64,
    /// Latest user decision that still covers this post's manifest version.
    pub(super) latest_decision: Option<String>,
    /// How the folder that was read was chosen — see `FOLDER_FROM_DAY` and
    /// `FOLDER_FROM_SIBLING_DAY`.
    ///
    /// The folder's *state* says whether content is there; this says whether the
    /// folder that was read could have been the post's at all. The two are not
    /// the same question, and only the second one separates a work filed under a
    /// name this side cannot predict from a work that was never delivered.
    pub(super) observed_source: String,
}

/// Whether a resource's recorded local hash matches the one the source gave.
///
/// A file found in place is only presence, unless the source supplied a hash of
/// its own and the local copy matches it: then the content is the resource, not
/// merely a file with a plausible name.
pub(super) const MATCHING_HASH_SQL: &str = "f.local_hash != '' AND f.expected_blake3 IS NOT NULL \
                                 AND f.expected_blake3 != '' AND f.local_hash = f.expected_blake3";

/// A resource whose content is known not to be the source's any more — or is
/// known to be gone. It is not proof, and it is deliberately not re-downloaded:
/// the user's own edit or extraction is a local change to report, not a gap to
/// silently refill. Only an explicit re-fetch may replace it.
pub(super) const INTEGRITY_FAILED_SQL: &str =
    "f.integrity IN ('mismatched', 'missing', 'unreadable')";

/// A resource whose content has not been contradicted by a check.
pub(super) const INTEGRITY_OK_SQL: &str =
    "(f.integrity IS NULL OR f.integrity NOT IN ('mismatched', 'missing', 'unreadable'))";

/// The day a post belongs to, for every day-scoped read.
///
/// One expression, used by the coverage calendar, the post list, the evidence
/// query and the queue, because the day a work is counted on has to be the day
/// its folder is named after. `published_local_date` is that date, derived once
/// on write by `normalize_post_date` — the same call the naming context makes.
///
/// The fallbacks keep older rows readable before the backfill reaches them: an
/// un-migrated row has an empty `published_local_date`, and falling back to the
/// raw `published_at` is at worst the previous behaviour rather than a blank
/// day. `created_at` is the last resort, as it was before.
///
/// `alias` is the `kemono_posts` alias in the calling query, so the same text
/// serves a plain join and a correlated subquery.
pub(super) fn post_day_sql(alias: &str, source_date: &str) -> String {
    format!(
        "COALESCE(NULLIF(substr({alias}.published_local_date, 1, 10), ''), \
                  NULLIF(substr(COALESCE(NULLIF({alias}.{source_date}, ''), {alias}.created_at, ''), 1, 10), ''), \
                  '')"
    )
}

/// The undated source stamp the derived day falls back to.
///
/// A database old enough to predate `published_at` has no such column at all,
/// and SQLite rejects the *whole statement* for naming a column that does not
/// exist — it does not stop at the `NULLIF`. So both the reader above and the
/// backfill that fills `published_local_date` substitute a constant `''` for a
/// missing column, and a test that migrates a deliberately stripped schema
/// exercises exactly that path.
pub(super) const POST_SOURCE_DATE_COLUMN: &str = "published_at";

/// Which of the two date columns a statement may safely name.
///
/// `published_local_date` is added by `ensure_columns`, so it is always present
/// once the schema has been ensured; the source stamp is the one that legacy
/// databases may have lost.
pub(super) fn post_source_date_column(conn: &Connection) -> &'static str {
    if column_present(conn, "kemono_posts", POST_SOURCE_DATE_COLUMN) {
        POST_SOURCE_DATE_COLUMN
    } else {
        "''"
    }
}

/// Does this work carry netdisk links? One definition, several readers.
///
/// The same question is asked in three places — the evidence read that decides
/// whether a work still owes an external delivery, the manual list's row badge,
/// and the `有网盘` filter that claims to show what that badge shows. Two
/// spellings used to answer it:
///
/// ```text
/// TRIM(COALESCE(external_links, '')) NOT IN ('', '[]')
/// json_valid(external_links) = 1 AND json_array_length(external_links) > 0
/// ```
///
/// They disagree in both directions. `'[ ]'` and `'  [  ]  '` are a non-empty
/// string but an empty array, so the first says "has links" and the second says
/// "none"; `'null'`, `'{}'`, `'0'` and non-JSON rubbish are a non-empty string
/// that is not an array at all, so the first says "has links" and the second
/// says "none". The first spelling let the evidence read call such a work
/// `external` while the list showed no `含网盘资源` badge and the filter matched
/// nothing — a row the UI describes one way and the query selects another.
///
/// The array reading is the one that survives: `external_links` is written by
/// `extract_external_links` and re-derived by `backfill_external_links`, both of
/// which produce a JSON array and normalize blank to `[]`. Asking
/// `json_array_length` is therefore both the stricter parse and the answer the
/// badge already gives, since the row reader decodes the array in Rust and
/// counts its elements. A malformed value is "no links", which is what the
/// badge shows, and this keeps the predicate and the badge one fact.
///
/// `alias` is the `kemono_posts` alias in the calling query, so the same text
/// serves the evidence join, the list query and the selection handler.
pub fn has_external_links_sql(alias: &str) -> String {
    format!(
        "CASE WHEN json_valid({alias}.external_links) = 1 \
              AND json_array_length({alias}.external_links) > 0 \
         THEN 1 ELSE 0 END"
    )
}

/// Does `table` already have `column`?
///
/// Shared by the day readers, which must agree with `ensure_columns`: adding a
/// column and reading it back with a different name is how a migration turns
/// into a startup crash.
pub(super) fn column_present(conn: &Connection, table: &str, column: &str) -> bool {
    let sql = format!("PRAGMA table_info({table})");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };
    stmt.query_map([], |row| row.get::<_, String>(1))
        .is_ok_and(|rows| {
            rows.filter_map(std::result::Result::ok)
                .any(|name| name == column)
        })
}

/// What counts as a delivered resource: this install's own verified fetch, or
/// content the source's own hash identifies. Either way the integrity check has
/// the last word — a delivery whose file was later replaced is not proof.
pub(super) fn proven_asset_sql() -> String {
    format!("{INTEGRITY_OK_SQL} AND (f.delivery_source = 'download' OR ({MATCHING_HASH_SQL}))")
}

/// The `file_type IN (...)` half of the evidence query, built from the current
/// selection, restricted to the resources the source still lists.
///
/// Deselecting a type removes it from *this* query only: the asset rows stay in
/// the ledger, so re-enabling the type needs no re-discovery. An attachment the
/// source has withdrawn leaves the current requirement the same way — its row
/// and its delivered file stay, but it no longer counts towards what the work
/// needs, and it no longer holds a day open.
pub(super) fn enabled_type_predicate(settings: &PawchiveSettings) -> String {
    let enabled = enabled_types(settings);
    if enabled.is_empty() {
        // No type selected: nothing is required, and an empty IN list would be
        // a syntax error.
        return "0".to_string();
    }
    let list = enabled
        .iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("f.present_in_manifest = 1 AND f.file_type IN ({list})")
}

/// The resource types the current selection asks for.
///
/// One list, read by both the evidence query and the per-claim admission
/// check: a switch must not mean one thing to the evaluator and another to the
/// queue that fetches what the evaluator found.
pub(super) fn enabled_types(settings: &PawchiveSettings) -> Vec<&'static str> {
    let mut enabled = Vec::new();
    if settings.download_images {
        enabled.push("image");
    }
    if settings.download_videos {
        enabled.push("video");
    }
    if settings.download_audio {
        enabled.push("audio");
    }
    if settings.download_archives {
        enabled.push("archive");
    }
    if settings.download_others {
        enabled.push("other");
    }
    enabled
}

/// Whether the current selection still asks for this resource type.
pub(super) fn wants_type(settings: &PawchiveSettings, file_type: &str) -> bool {
    enabled_types(settings).contains(&file_type)
}

/// Read the evidence counts for the posts of one subscription (or one post).
///
/// One grouped statement, so a subscription with hundreds of posts and
/// thousands of resources does not run a query per post. The rule set lives in
/// `derive_assessment`; this only counts.
pub(super) fn load_post_evidence(
    conn: &Connection,
    subscription_id: Option<i64>,
    post_db_id: Option<i64>,
    settings: &PawchiveSettings,
) -> Result<Vec<PostEvidence>> {
    let enabled = enabled_type_predicate(settings);
    let proven = proven_asset_sql();
    let source_date = post_source_date_column(conn);
    let post_day = post_day_sql("p", source_date);
    let has_external_links = has_external_links_sql("p");
    let scope = if post_db_id.is_some() {
        "p.id = ?1"
    } else {
        "p.subscription_id = ?1"
    };
    let scope_value: i64 = post_db_id.or(subscription_id).unwrap_or(0);
    let sql = format!(
        "SELECT p.id,
                SUM(CASE WHEN f.id IS NOT NULL AND {enabled} THEN 1 ELSE 0 END),
                SUM(CASE WHEN f.id IS NOT NULL AND {enabled}
                              AND ({proven})
                         THEN 1 ELSE 0 END),
                SUM(CASE WHEN f.id IS NOT NULL AND {enabled}
                              AND NOT ({proven}) AND f.delivery_source != ''
                         THEN 1 ELSE 0 END),
                SUM(CASE WHEN f.id IS NOT NULL AND {enabled}
                              AND NOT ({proven}) AND f.delivery_source = ''
                              AND f.next_attempt_at IS NOT NULL AND f.next_attempt_at > ?2
                         THEN 1 ELSE 0 END),
                {has_external_links},
                CASE WHEN sub.since_date IS NULL OR sub.since_date = ''
                          OR {post_day} >= sub.since_date
                     THEN 1 ELSE 0 END,
                CASE WHEN p.external_delivered_at IS NOT NULL
                          AND p.external_manifest_version >= p.manifest_version
                     THEN 1 ELSE 0 END,
                CASE WHEN p.observed_state = '{OBSERVED_CONTENT}' AND p.observed_files > 0
                     THEN 1 ELSE 0 END,
                CASE WHEN p.observed_state = '{OBSERVED_UNREADABLE}' THEN 1 ELSE 0 END,
                (SELECT d.action FROM pawchive_post_decisions d
                  WHERE d.post_id = p.id AND d.manifest_version >= p.manifest_version
                  ORDER BY d.id DESC LIMIT 1),
                SUM(CASE WHEN f.id IS NOT NULL AND {enabled} AND {INTEGRITY_FAILED_SQL}
                         THEN 1 ELSE 0 END),
                p.observed_source
         FROM kemono_posts p
         JOIN kemono_subscriptions sub ON sub.id = p.subscription_id
         LEFT JOIN kemono_files f ON f.post_id = p.id
         WHERE {scope}
         GROUP BY p.id"
    );
    let now = Utc::now().to_rfc3339();
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt
        .query_map(params![scope_value, now], |row| {
            Ok(PostEvidence {
                post_db_id: row.get(0)?,
                required_assets: row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                proven_assets: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                unverified_assets: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                deferred_assets: row.get::<_, Option<i64>>(4)?.unwrap_or(0),
                has_external_links: row.get::<_, Option<i64>>(5)?.unwrap_or(0) == 1,
                in_range: row.get::<_, Option<i64>>(6)?.unwrap_or(1) == 1,
                external_delivered: row.get::<_, Option<i64>>(7)?.unwrap_or(0) == 1,
                observed_content: row.get::<_, Option<i64>>(8)?.unwrap_or(0) == 1,
                observed_unreadable: row.get::<_, Option<i64>>(9)?.unwrap_or(0) == 1,
                latest_decision: row.get(10)?,
                integrity_failed_assets: row.get::<_, Option<i64>>(11)?.unwrap_or(0),
                observed_source: row.get::<_, Option<String>>(12)?.unwrap_or_default(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Batched counterpart of [`load_post_evidence`] scoped to an explicit page of
/// post IDs so paginated endpoints avoid both full-subscription scans and
/// per-row N+1 queries.
pub(super) fn load_post_evidence_for_ids(
    conn: &Connection,
    post_ids: &[i64],
    settings: &PawchiveSettings,
) -> Result<Vec<PostEvidence>> {
    if post_ids.is_empty() {
        return Ok(Vec::new());
    }
    let enabled = enabled_type_predicate(settings);
    let proven = proven_asset_sql();
    let source_date = post_source_date_column(conn);
    let post_day = post_day_sql("p", source_date);
    let has_external_links = has_external_links_sql("p");
    let now = Utc::now().to_rfc3339();
    let mut out = Vec::with_capacity(post_ids.len());
    for chunk in post_ids.chunks(200) {
        let placeholders = (0..chunk.len())
            .map(|idx| format!("?{}", idx + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT p.id,
                    SUM(CASE WHEN f.id IS NOT NULL AND {enabled} THEN 1 ELSE 0 END),
                    SUM(CASE WHEN f.id IS NOT NULL AND {enabled}
                                  AND ({proven})
                             THEN 1 ELSE 0 END),
                    SUM(CASE WHEN f.id IS NOT NULL AND {enabled}
                                  AND NOT ({proven}) AND f.delivery_source != ''
                             THEN 1 ELSE 0 END),
                    SUM(CASE WHEN f.id IS NOT NULL AND {enabled}
                                  AND NOT ({proven}) AND f.delivery_source = ''
                                  AND f.next_attempt_at IS NOT NULL AND f.next_attempt_at > ?1
                             THEN 1 ELSE 0 END),
                    {has_external_links},
                    CASE WHEN sub.since_date IS NULL OR sub.since_date = ''
                              OR {post_day} >= sub.since_date
                         THEN 1 ELSE 0 END,
                    CASE WHEN p.external_delivered_at IS NOT NULL
                              AND p.external_manifest_version >= p.manifest_version
                         THEN 1 ELSE 0 END,
                    CASE WHEN p.observed_state = '{OBSERVED_CONTENT}' AND p.observed_files > 0
                         THEN 1 ELSE 0 END,
                    CASE WHEN p.observed_state = '{OBSERVED_UNREADABLE}' THEN 1 ELSE 0 END,
                    (SELECT d.action FROM pawchive_post_decisions d
                      WHERE d.post_id = p.id AND d.manifest_version >= p.manifest_version
                      ORDER BY d.id DESC LIMIT 1),
                    SUM(CASE WHEN f.id IS NOT NULL AND {enabled} AND {INTEGRITY_FAILED_SQL}
                             THEN 1 ELSE 0 END),
                    p.observed_source
             FROM kemono_posts p
             JOIN kemono_subscriptions sub ON sub.id = p.subscription_id
             LEFT JOIN kemono_files f ON f.post_id = p.id
             WHERE p.id IN ({placeholders})
             GROUP BY p.id"
        );
        let mut params_vec: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
        params_vec.push(rusqlite::types::Value::Text(now.clone()));
        for &id in chunk {
            params_vec.push(rusqlite::types::Value::Integer(id));
        }
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params_vec.iter()), |row| {
            Ok(PostEvidence {
                post_db_id: row.get(0)?,
                required_assets: row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                proven_assets: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                unverified_assets: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                deferred_assets: row.get::<_, Option<i64>>(4)?.unwrap_or(0),
                has_external_links: row.get::<_, Option<i64>>(5)?.unwrap_or(0) == 1,
                in_range: row.get::<_, Option<i64>>(6)?.unwrap_or(1) == 1,
                external_delivered: row.get::<_, Option<i64>>(7)?.unwrap_or(0) == 1,
                observed_content: row.get::<_, Option<i64>>(8)?.unwrap_or(0) == 1,
                observed_unreadable: row.get::<_, Option<i64>>(9)?.unwrap_or(0) == 1,
                latest_decision: row.get(10)?,
                integrity_failed_assets: row.get::<_, Option<i64>>(11)?.unwrap_or(0),
                observed_source: row.get::<_, Option<String>>(12)?.unwrap_or_default(),
            })
        })?;
        for row in rows {
            out.push(row?);
        }
    }
    Ok(out)
}

/// The rule set: evidence counts in, one state and reason out.
///
/// Kept as a pure function of its input so coverage, the post list and the
/// download queue cannot drift into three different definitions of "已有".
pub(super) fn derive_assessment(evidence: &PostEvidence) -> PostAssessment {
    let required = evidence.required_assets.max(0) as usize;
    let proven = evidence.proven_assets.max(0) as usize;
    let unverified = evidence.unverified_assets.max(0) as usize;
    let deferred = evidence.deferred_assets.max(0) as usize;
    let integrity_failed = evidence.integrity_failed_assets.max(0) as usize;
    let settled = proven + unverified;
    let claimable = required.saturating_sub(settled + deferred);
    let date_folder_present = evidence.observed_content && !evidence.observed_unreadable;
    let day_folder_belongs_to_another = evidence.observed_source == FOLDER_FROM_SIBLING_DAY;
    let external_pending = evidence.has_external_links && !evidence.external_delivered;
    let mut assessment = PostAssessment {
        state: PostState::Pending,
        reason: String::new(),
        date_skipped: false,
        required_assets: required,
        proven_assets: proven,
        unverified_assets: unverified,
        missing_assets: claimable,
        deferred_assets: deferred,
        integrity_failed_assets: integrity_failed,
        external_pending,
    };

    if evidence.latest_decision.as_deref() == Some("confirm") {
        assessment.state = PostState::Confirmed;
        assessment.reason = "已人工确认此作品的清单".to_string();
        return assessment;
    }
    if evidence.latest_decision.as_deref() == Some("ignore") {
        assessment.state = PostState::Ignored;
        assessment.reason = "已人工忽略此作品".to_string();
        return assessment;
    }

    if !evidence.in_range {
        assessment.reason = "超出订阅起始日期".to_string();
        assessment.state = PostState::NotRequired;
        return assessment;
    }

    // Date-based coverage policy confirmed by the user:
    // When the artist's date folder holds actual content on disk, this date is
    // treated as satisfied for automatic scheduling and coverage.
    if date_folder_present {
        assessment.reason = DAY_FOLDER_REASON.to_string();
        assessment.state = PostState::Verified;
        assessment.date_skipped = true;
        return assessment;
    }

    // Residual cases when no date content is present on disk:
    assessment.state = if day_folder_belongs_to_another {
        assessment.reason = SIBLING_FOLDER_REASON.to_string();
        PostState::Unverified
    } else if evidence.observed_source == FOLDER_SHARED_TEMPLATE {
        assessment.reason = "共享目录的内容归属未核验，暂停自动下载".to_string();
        PostState::Unverified
    } else if evidence.observed_unreadable {
        assessment.reason = "目录暂时无法读取，无法核验".to_string();
        PostState::Unverified
    } else if integrity_failed > 0 {
        assessment.reason = format!("{integrity_failed} 个文件与来源不一致，需重新获取");
        PostState::Unverified
    } else if required == 0 {
        if external_pending {
            assessment.reason = "仅有外部链接，等待下载器交付".to_string();
            PostState::External
        } else {
            assessment.reason = if evidence.external_delivered {
                "外部下载器已回执".to_string()
            } else {
                "当前范围不需要下载".to_string()
            };
            PostState::NotRequired
        }
    } else if claimable > 0 {
        assessment.reason = format!("缺 {claimable} 个文件");
        if settled == 0 {
            PostState::Pending
        } else {
            PostState::Partial
        }
    } else if deferred > 0 {
        assessment.reason = format!("{deferred} 个文件暂时取不到，稍后重试");
        if settled == 0 {
            PostState::Unavailable
        } else {
            PostState::Partial
        }
    } else if external_pending {
        assessment.reason = "直连文件已齐，外部链接尚未交付".to_string();
        PostState::External
    } else if unverified > 0 {
        assessment.reason = "本地有内容，但缺少完成凭据".to_string();
        PostState::Unverified
    } else {
        assessment.reason = "当前范围的文件已核验".to_string();
        PostState::Verified
    };
    assessment
}

/// Evaluate one post without touching the network or the filesystem.
pub fn assess_post(
    conn: &Connection,
    post_db_id: i64,
    settings: &PawchiveSettings,
) -> Result<PostAssessment> {
    let evidence = load_post_evidence(conn, None, Some(post_db_id), settings)?;
    Ok(evidence.first().map(derive_assessment).unwrap_or_else(|| {
        derive_assessment(&PostEvidence {
            post_db_id,
            required_assets: 0,
            proven_assets: 0,
            unverified_assets: 0,
            deferred_assets: 0,
            has_external_links: false,
            in_range: true,
            external_delivered: false,
            observed_content: false,
            observed_unreadable: false,
            integrity_failed_assets: 0,
            latest_decision: None,
            observed_source: String::new(),
        })
    }))
}

/// What the long-term ledger knows about one work's resources.
///
/// This is the read half of the ledger work: it answers the acquisition
/// questions from `pawchive_acquisition_events`, `pawchive_work_manifests` and
/// `pawchive_user_decisions` alone, without consulting `kemono_posts` or
/// `kemono_files`. That matters because the working ledger's rows are reachable
/// from a subscription, and the whole point of the long-term ledger is to hold
/// the acquisition facts after the subscription that discovered them is gone.
///
/// It deliberately does not read `PawchiveSettings`. The requirement set here is
/// the work's whole current manifest; the caller intersects it with the selected
/// types when it computes automatic demand. Keeping the switches out is what
/// makes it structurally impossible to widen a legacy decision with today's
/// selection — the mistake the plan forbids by name.
///
/// Read-only: every statement is a `SELECT`, so a GET may call it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerAssessment {
    pub work_id: String,
    /// The manifest the work is currently assessed against; empty when the
    /// ledger has no observation for it.
    pub manifest_id: String,
    /// How much of the resource set that observation saw.
    pub completeness: ManifestCompleteness,
    /// Whether the current manifest observed the whole set. When this is false
    /// `requires_fetch` is a lower bound, not the work's requirement: a summary
    /// that omitted `attachments` says nothing about the attachments.
    pub manifest_complete: bool,
    pub manifest_members: usize,
    /// Members a strong event proves this install fetched. Damage or deletion
    /// later does not remove them: acquisition is history, and integrity is a
    /// separate question asked about a located original.
    pub acquired_resource_versions: Vec<String>,
    /// Members seen only on disk, or inherited from the retired directory rule.
    /// Presence is not proof, and these may not satisfy an automatic demand.
    pub unproven_resource_versions: Vec<String>,
    /// Members the latest standing decision speaks for, when its scope is
    /// exact. Confirming and ignoring both land here: the demand set is
    /// `R − A − U − I`, so an ignored resource is subtracted for the opposite
    /// reason a fetched one is. Which of the two it was is the decision's
    /// `action`, not this list.
    pub covered_resource_versions: Vec<String>,
    /// Whether a decision stands but its scope is unknown. Nothing may be
    /// inferred from it, so its members are neither covered nor fetched.
    pub decision_scope_unknown: bool,
    /// Current members that are neither acquired nor covered by an exact
    /// decision.
    pub requires_fetch: Vec<String>,
    /// The work's old scope must be re-checked before it is used. A decision was
    /// inherited from the era when the covered set was not recorded, and its
    /// scope cannot be rebuilt from today's settings; the work's old range is
    /// frozen until a user looks at it.
    pub needs_confirmation: bool,
    /// Stable codes explaining the verdict, for logs and tests. Wording for a
    /// human belongs to the caller.
    pub reason_codes: Vec<String>,
}

/// The verdict that the ledger has no work with this identity.
///
/// Separate from "a work with no manifest": the first means nothing is known,
/// the second means the identity is established and its resources are not.
pub const LEDGER_REASON_UNKNOWN_WORK: &str = "unknown_work";
pub const LEDGER_REASON_NO_MANIFEST: &str = "no_manifest";
pub const LEDGER_REASON_MANIFEST_INCOMPLETE: &str = "manifest_incomplete";
pub const LEDGER_REASON_DECISION_SCOPE_UNKNOWN: &str = "decision_scope_unknown";
pub const LEDGER_REASON_UNPROVEN_PRESENCE: &str = "unproven_presence";
pub const LEDGER_REASON_REQUIRES_FETCH: &str = "requires_fetch";
/// Nothing in the current manifest is outstanding — whether because it was
/// fetched or because a standing decision covers it. The two are not the same
/// fact, which is why the counts above carry the distinction and this code only
/// says the work is not a gap.
pub const LEDGER_REASON_NOTHING_OUTSTANDING: &str = "nothing_outstanding";

/// Read the ledger's view of one work.
///
/// `Ok(None)` when the ledger has never seen the identity. That is not the same
/// answer as an empty assessment: "this work is not in the ledger" and "this
/// work is in the ledger and nothing has been fetched" are different facts, and
/// only the second may be treated as a gap.
/// The standing user decision for one work, with its member scope resolved.
///
/// Both `assess_work_from_ledger` and `demand_set_for_work` need "what did the
/// user last say, and which resources did that cover". They used to carry
/// byte-identical queries for both halves, which is how a change to the
/// ordering (or to what counts as `exact`) could silently apply to only one of
/// them and leave the two answers disagreeing about the same work.
pub(super) struct UserDecisionScope {
    pub(super) action: String,
    /// Resources an exact-scope decision covers. Always empty for a revocation:
    /// revoking says the user withdrew a claim, so it covers nothing.
    pub(super) covered: Vec<String>,
    /// The decision was recorded under a scope this build cannot honour, so its
    /// coverage is unknown rather than empty. Only `assess_work_from_ledger`
    /// acts on this; `demand_set_for_work` subtracts only what it can name.
    pub(super) scope_unknown: bool,
}

/// Read the latest standing decision for `work_id` and, when its scope is
/// exact, the resources it covers.
///
/// Ordering matches the working ledger's own: by the row id a legacy decision
/// was keyed on, so both ledgers pick the same decision for the same work
/// instead of disagreeing about which of several is "latest".
pub(super) fn latest_user_decision_scope(
    conn: &Connection,
    work_id: &str,
) -> Result<Option<UserDecisionScope>> {
    let decision: Option<(String, String, String)> = conn
        .query_row(
            "SELECT decision_id, action, scope_kind FROM pawchive_user_decisions
             WHERE work_id = ?1 AND revoked_by = ''
             ORDER BY COALESCE(legacy_decision_id, 0) DESC, created_at DESC, decision_id DESC
             LIMIT 1",
            params![work_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;

    let Some((decision_id, action, scope_kind)) = decision else {
        return Ok(None);
    };

    let mut covered: Vec<String> = Vec::new();
    let mut scope_unknown = false;
    // A revocation is a decision too, and it covers nothing.
    if scope_kind == "exact" && action != PostDecisionAction::Revoke.as_str() {
        let mut stmt = conn.prepare(
            "SELECT resource_version_id FROM pawchive_decision_members
             WHERE decision_id = ?1 ORDER BY resource_version_id",
        )?;
        let rows = stmt.query_map(params![decision_id], |row| row.get::<_, String>(0))?;
        covered = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    } else if scope_kind != "exact" {
        scope_unknown = true;
    }

    Ok(Some(UserDecisionScope {
        action,
        covered,
        scope_unknown,
    }))
}

pub fn assess_work_from_ledger(
    conn: &Connection,
    work_id: &str,
) -> Result<Option<LedgerAssessment>> {
    Ok(assess_work_from_ledger_with_scope(conn, work_id)?.map(|(assessment, _)| assessment))
}

fn assess_work_from_ledger_with_scope(
    conn: &Connection,
    work_id: &str,
) -> Result<Option<(LedgerAssessment, Option<UserDecisionScope>)>> {
    let known = conn
        .prepare_cached("SELECT 1 FROM pawchive_remote_works WHERE work_id = ?1")?
        .query_row(params![work_id], |_| Ok(()))
        .optional()?;
    if known.is_none() {
        return Ok(None);
    }

    let current: Option<(String, String)> = conn
        .prepare_cached(
            "SELECT manifest_id, completeness FROM pawchive_work_manifests
             WHERE work_id = ?1 AND is_current = 1",
        )?
        .query_row(params![work_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let (manifest_id, completeness) = match current {
        Some((manifest_id, stored)) => (manifest_id, ManifestCompleteness::parse(&stored)),
        None => (String::new(), ManifestCompleteness::Unknown),
    };

    let members = if manifest_id.is_empty() {
        Vec::new()
    } else {
        let mut stmt = conn.prepare_cached(
            "SELECT resource_version_id FROM pawchive_manifest_members
             WHERE manifest_id = ?1 ORDER BY resource_version_id",
        )?;
        let rows = stmt.query_map(params![manifest_id], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    // Strong evidence is a fetch; everything else is presence. They are kept
    // apart so "曾经下过" is never answered by "目录里有东西", and a member with
    // both is reported once, as acquired.
    let mut strong: HashSet<String> = HashSet::new();
    let mut weak: HashSet<String> = HashSet::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT resource_version_id, evidence_strength FROM pawchive_acquisition_events
             WHERE work_id = ?1",
        )?;
        let rows = stmt.query_map(params![work_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (resource_version_id, strength) = row?;
            if strength == "strong" {
                strong.insert(resource_version_id);
            } else {
                weak.insert(resource_version_id);
            }
        }
    }
    weak.retain(|id| !strong.contains(id));

    // The latest standing decision, plus the resources it covers when its scope
    // is exact. `legacy_decision_id` is the working row id the decision was
    // keyed on, so the trailing keys only make the order total.
    let decision_scope = latest_user_decision_scope(conn, work_id)?;
    let mut covered: Vec<String> = Vec::new();
    let mut decision_scope_unknown = false;
    let mut decision_action = String::new();
    if let Some(scope) = decision_scope.as_ref() {
        decision_action = scope.action.clone();
        covered = scope.covered.clone();
        decision_scope_unknown = scope.scope_unknown;
    }
    let covered_set: HashSet<&String> = covered.iter().collect();

    // A member is a requirement unless something already answers for it. A
    // legacy decision answers for nothing, so it cannot subtract anything here —
    // it only freezes the work for review.
    let mut requires_fetch = Vec::new();
    for member in &members {
        if strong.contains(member) || covered_set.contains(member) {
            continue;
        }
        requires_fetch.push(member.clone());
    }

    let mut reason_codes = Vec::new();
    if manifest_id.is_empty() {
        reason_codes.push(LEDGER_REASON_NO_MANIFEST.to_string());
    } else if !completeness.may_replace_current() {
        reason_codes.push(LEDGER_REASON_MANIFEST_INCOMPLETE.to_string());
    }
    if decision_scope_unknown {
        reason_codes.push(LEDGER_REASON_DECISION_SCOPE_UNKNOWN.to_string());
    }
    if !weak.is_empty() {
        reason_codes.push(LEDGER_REASON_UNPROVEN_PRESENCE.to_string());
    }
    if !requires_fetch.is_empty() {
        reason_codes.push(LEDGER_REASON_REQUIRES_FETCH.to_string());
    } else if !members.is_empty() {
        reason_codes.push(LEDGER_REASON_NOTHING_OUTSTANDING.to_string());
    }

    let mut acquired_resource_versions: Vec<String> = strong.into_iter().collect();
    acquired_resource_versions.sort();
    let mut unproven_resource_versions: Vec<String> = weak.into_iter().collect();
    unproven_resource_versions.sort();

    Ok(Some((
        LedgerAssessment {
            work_id: work_id.to_string(),
            manifest_id,
            completeness,
            manifest_complete: completeness.may_replace_current(),
            manifest_members: members.len(),
            acquired_resource_versions,
            unproven_resource_versions,
            covered_resource_versions: covered,
            decision_scope_unknown,
            // An unknown scope only freezes a work that has something to re-check,
            // and only when the user had said they *had* the work. An inherited
            // confirmation claims a library the install may not be able to show; an
            // inherited ignore claims nothing, so there is no scope to protect and
            // no reason to stop the work. Freezing every work with an old decision
            // would halt the library over decisions that are not in question.
            needs_confirmation: decision_scope_unknown
                && decision_action == PostDecisionAction::Confirm.as_str()
                && (!requires_fetch.is_empty() || !completeness.may_replace_current()),
            requires_fetch,
            reason_codes,
        },
        decision_scope,
    )))
}

/// The computed demand set for one work under an exact baseline and user type selection.
///
/// Formula: `Demand = R − A − U − I`
/// - R: Current manifest members intersecting the user's selected types (images, videos, etc.)
/// - A: Resource versions with proven acquisition events (strong evidence)
/// - U: User confirmed resources (accepted legacy scope or exact confirm decisions)
/// - I: User ignored / excluded resources (exact ignore decisions or baseline exclusions)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DemandSet {
    pub work_id: String,
    pub manifest_id: String,
    pub requested_resources: Vec<String>,
    pub acquired_resources: Vec<String>,
    pub user_confirmed_resources: Vec<String>,
    pub user_ignored_resources: Vec<String>,
    pub required_resources: Vec<String>,
    pub blocked_by_ambiguity: bool,
    pub blocked_reason: Option<String>,
}

impl DemandSet {
    pub fn is_claimable(&self) -> bool {
        !self.blocked_by_ambiguity && !self.required_resources.is_empty()
    }
}

pub fn demand_set(
    conn: &Connection,
    post_db_id: i64,
    settings: &PawchiveSettings,
) -> Result<Option<DemandSet>> {
    let work_id = crate::pawchive_pairing_write::work_of_post(conn, post_db_id)?;
    let Some((work_id, _)) = work_id else {
        return Ok(None);
    };
    if let Some(set) = demand_set_for_work(conn, &work_id, settings)? {
        Ok(Some(set))
    } else {
        Ok(Some(DemandSet {
            work_id,
            manifest_id: String::new(),
            requested_resources: Vec::new(),
            acquired_resources: Vec::new(),
            user_confirmed_resources: Vec::new(),
            user_ignored_resources: Vec::new(),
            required_resources: Vec::new(),
            blocked_by_ambiguity: false,
            blocked_reason: None,
        }))
    }
}

pub fn demand_set_for_work(
    conn: &Connection,
    work_id: &str,
    settings: &PawchiveSettings,
) -> Result<Option<DemandSet>> {
    let Some((assessment, decision_scope)) = assess_work_from_ledger_with_scope(conn, work_id)?
    else {
        return Ok(None);
    };

    if assessment.manifest_id.is_empty() {
        return Ok(Some(DemandSet {
            work_id: work_id.to_string(),
            manifest_id: String::new(),
            requested_resources: Vec::new(),
            acquired_resources: Vec::new(),
            user_confirmed_resources: Vec::new(),
            user_ignored_resources: Vec::new(),
            required_resources: Vec::new(),
            blocked_by_ambiguity: false,
            blocked_reason: None,
        }));
    }

    let mut stmt = conn.prepare_cached(
        "SELECT m.resource_version_id, v.file_type
         FROM pawchive_manifest_members m
         JOIN pawchive_resource_versions v ON v.resource_version_id = m.resource_version_id
         WHERE m.manifest_id = ?1
         ORDER BY m.resource_version_id",
    )?;
    let member_rows = stmt.query_map(params![assessment.manifest_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;

    let mut requested = Vec::new();
    for row in member_rows {
        let (version_id, file_type) = row?;
        let effective_type = if file_type.is_empty() {
            "other"
        } else {
            &file_type
        };
        if wants_type(settings, effective_type) {
            requested.push(version_id);
        }
    }

    let acquired_set: HashSet<&str> = assessment
        .acquired_resource_versions
        .iter()
        .map(|s| s.as_str())
        .collect();
    let acquired: Vec<String> = requested
        .iter()
        .filter(|r| acquired_set.contains(r.as_str()))
        .cloned()
        .collect();

    let mut user_confirmed = Vec::new();
    let mut user_ignored = Vec::new();
    if let Some(scope) = decision_scope {
        let member_set: HashSet<&str> = scope.covered.iter().map(|s| s.as_str()).collect();

        if scope.action == PostDecisionAction::Confirm.as_str() {
            user_confirmed = requested
                .iter()
                .filter(|r| member_set.contains(r.as_str()))
                .cloned()
                .collect();
        } else if scope.action == PostDecisionAction::Ignore.as_str() {
            user_ignored = requested
                .iter()
                .filter(|r| member_set.contains(r.as_str()))
                .cloned()
                .collect();
        }
    }

    let mut blocked_by_ambiguity = false;
    let mut blocked_reason = None;

    if assessment.needs_confirmation {
        blocked_by_ambiguity = true;
        blocked_reason = Some("legacy_scope_needs_confirmation".to_string());
    } else {
        let has_groups_table = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='content_groups'",
                [],
                |_| Ok(()),
            )
            .optional()?
            .is_some();

        let source_date = post_source_date_column(conn);
        if has_groups_table {
            let post_meta: Option<(i64, String, Option<String>, i64)> = conn
                .query_row(
                    &format!(
                        "SELECT p.id, {post_day}, p.published_at, p.subscription_id
                         FROM pawchive_remote_works w
                         JOIN kemono_posts p ON p.post_id = w.post_id
                         JOIN kemono_subscriptions s ON s.id = p.subscription_id
                         WHERE w.work_id = ?1
                           AND w.site_id = s.site_id
                           AND w.service = s.service
                           AND w.creator_id = s.user_id
                         LIMIT 1",
                        post_day = post_day_sql("p", source_date)
                    ),
                    params![work_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;

            if let Some((post_id, day, _published_at, sub_id)) = post_meta {
                let paired_links =
                    crate::pawchive_pairing_write::list_work_group_links(conn, post_id)?;
                if paired_links.is_empty() {
                    // The group's own `date` is a folder date, so it is compared
                    // against the post's folder day, not the source's raw date.
                    if !day.is_empty() {
                        let mut stmt = conn.prepare(
                            "SELECT group_id, generation FROM content_groups
                                 WHERE date = ?1
                                   -- A tombstoned group keeps its date column but
                                   -- no longer holds any content; counting it (the
                                   -- sibling read in verified_location_for_post was
                                   -- fixed for the same reason) froze every post on
                                   -- the calendar date behind an ambiguity that has
                                   -- nothing on disk to protect.
                                   AND state != 'gone'
                                   AND artist_scope_id = (SELECT printf('artist:%d', artist_id) FROM kemono_subscriptions WHERE id = ?2)",
                        )?;
                        let rows = stmt.query_map(params![day, sub_id], |row| {
                            Ok((row.get(0)?, row.get(1)?))
                        })?;
                        let groups: Vec<(String, i64)> = rows
                            .collect::<rusqlite::Result<Vec<_>>>()
                            .unwrap_or_default();

                        for (gid, gen) in groups {
                            let is_excluded =
                                crate::pawchive_pairing_write::group_is_excluded(conn, &gid, gen)
                                    .unwrap_or(false);
                            if !is_excluded {
                                blocked_by_ambiguity = true;
                                blocked_reason =
                                    Some("unresolved_same_day_group_candidate".to_string());
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    let confirmed_set: HashSet<&str> = user_confirmed.iter().map(|s| s.as_str()).collect();
    let ignored_set: HashSet<&str> = user_ignored.iter().map(|s| s.as_str()).collect();
    let mut required: Vec<String> = Vec::new();
    for r in &requested {
        if acquired_set.contains(r.as_str())
            || confirmed_set.contains(r.as_str())
            || ignored_set.contains(r.as_str())
        {
            continue;
        }
        required.push(r.clone());
    }

    Ok(Some(DemandSet {
        work_id: work_id.to_string(),
        manifest_id: assessment.manifest_id,
        requested_resources: requested,
        acquired_resources: acquired,
        user_confirmed_resources: user_confirmed,
        user_ignored_resources: user_ignored,
        required_resources: required,
        blocked_by_ambiguity,
        blocked_reason,
    }))
}

pub fn required_resources(
    conn: &Connection,
    post_db_id: i64,
    settings: &PawchiveSettings,
) -> Result<Vec<String>> {
    let Some(ds) = demand_set(conn, post_db_id, settings)? else {
        return Ok(Vec::new());
    };
    if ds.blocked_by_ambiguity {
        return Ok(Vec::new());
    }
    Ok(ds.required_resources)
}

/// Re-evaluate a scope and persist the derived state.
///
/// Returns how many posts changed state. Only the derived columns are written:
/// the task ledger, the evidence and the user's decisions are untouched.
pub(super) fn reassess_scope(
    conn: &Connection,
    subscription_id: Option<i64>,
    post_db_id: Option<i64>,
    settings: &PawchiveSettings,
) -> Result<usize> {
    let evidence = load_post_evidence(conn, subscription_id, post_db_id, settings)?;
    if evidence.is_empty() {
        return Ok(0);
    }
    let now = Utc::now().to_rfc3339();
    let tx = conn.unchecked_transaction()?;
    let mut changed = 0;
    {
        let mut stmt = tx.prepare_cached(
            "UPDATE kemono_posts
             SET assessment_state = ?1, assessment_reason = ?2, assessment_at = ?3
             WHERE id = ?4 AND (assessment_state != ?1 OR assessment_reason != ?2)",
        )?;
        for row in &evidence {
            let assessment = derive_assessment(row);
            let updated = stmt.execute(params![
                assessment.state.as_str(),
                assessment.reason,
                now,
                row.post_db_id
            ])?;
            changed += updated;
        }
    }
    tx.commit()?;
    Ok(changed)
}

/// Re-evaluate every post of one subscription.
pub fn reassess_subscription(
    conn: &Connection,
    subscription_id: i64,
    settings: &PawchiveSettings,
) -> Result<usize> {
    reassess_scope(conn, Some(subscription_id), None, settings)
}

/// Re-evaluate one post.
pub fn reassess_post(
    conn: &Connection,
    post_db_id: i64,
    settings: &PawchiveSettings,
) -> Result<PostAssessment> {
    let assessment = assess_post(conn, post_db_id, settings)?;
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "UPDATE kemono_posts
         SET assessment_state = ?1, assessment_reason = ?2, assessment_at = ?3
         WHERE id = ?4",
        params![
            assessment.state.as_str(),
            assessment.reason,
            now,
            post_db_id
        ],
    )?;
    Ok(assessment)
}

/// What a full re-evaluation found, for the migration and settings preview.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssessmentDigest {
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
}

impl AssessmentDigest {
    fn record(&mut self, state: PostState) {
        self.posts += 1;
        match state {
            PostState::Verified => self.verified += 1,
            PostState::Confirmed => self.confirmed += 1,
            PostState::Ignored => self.ignored += 1,
            PostState::Partial => self.partial += 1,
            PostState::Pending => self.pending += 1,
            PostState::Unverified => self.unverified += 1,
            PostState::Unavailable => self.unavailable += 1,
            PostState::External => self.external += 1,
            PostState::NotRequired => self.not_required += 1,
        }
    }

    /// Posts the download queue could still claim something for.
    pub fn claimable(&self) -> usize {
        self.pending + self.partial
    }
}

/// Evaluate every subscription and persist the results, reporting the totals.
///
/// Runs at startup after the evidence migration and whenever the selection
/// settings change, because a type switch changes what every post requires.
pub fn reassess_all_posts(conn: &Connection) -> Result<AssessmentDigest> {
    reassess_posts(conn, None)
}

/// Re-evaluate one subscription's posts and report its totals.
///
/// The per-subscription 核对本地 answers about one artist, so its digest has to
/// cover that subscription's posts only: a library-wide digest would report the
/// other subscriptions' counts as this one's result.
pub fn reassess_subscription_posts(
    conn: &Connection,
    subscription_id: i64,
) -> Result<AssessmentDigest> {
    reassess_posts(conn, Some(subscription_id))
}

pub(super) fn reassess_posts(
    conn: &Connection,
    only_subscription: Option<i64>,
) -> Result<AssessmentDigest> {
    let settings = get_pawchive_settings(conn)?;
    let mut scope =
        conn.prepare("SELECT id FROM kemono_subscriptions WHERE ?1 IS NULL OR id = ?1")?;
    let subscription_ids: Vec<i64> = scope
        .query_map(params![only_subscription], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut digest = AssessmentDigest::default();
    // This runs whenever the selection settings change and at startup, and it
    // writes one row per post. Without a transaction that was one commit per
    // post — a type switch on a 300k-post library was 300k WAL commits inside a
    // request handler — and a failure part-way left half the library assessed
    // against the old settings with no marker saying so.
    //
    // IMMEDIATE, not deferred: the pass reads each post's evidence inside the
    // transaction before writing its row, and a concurrent writer (a discovery
    // page or a manual attempt) committing between the read and the write
    // aborts a deferred transaction with SQLITE_BUSY_SNAPSHOT — which ignores
    // `busy_timeout` and surfaced as "database is locked".
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    {
        // Prepared once: the loop below runs it per post, and `conn.execute`
        // re-prepares on every call.
        let mut update = tx.prepare_cached(
            "UPDATE kemono_posts
             SET assessment_state = ?1, assessment_reason = ?2, assessment_at = ?3
             WHERE id = ?4",
        )?;
        for subscription_id in subscription_ids {
            let evidence = load_post_evidence(&tx, Some(subscription_id), None, &settings)?;
            let now = Utc::now().to_rfc3339();
            for row in &evidence {
                let assessment = derive_assessment(row);
                update.execute(params![
                    assessment.state.as_str(),
                    assessment.reason,
                    now,
                    row.post_db_id
                ])?;
                digest.record(assessment.state);
            }
        }
    }
    tx.commit()?;
    Ok(digest)
}

/// One library item that may already hold a post's content.
///
/// Candidates come from the existing media index rather than a walk of the
/// artist's directory: the index already knows every file, its size, its date
/// and its hash, so listing candidates is a query and not a scan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PawchiveCandidate {
    pub item_id: i64,
    pub file_path: String,
    pub file_name: String,
    pub file_size: i64,
    pub content_hash: String,
    /// Which rule matched: the post's own folder, or the same artist and day.
    pub reason: String,
}

/// Candidate items for one post, strongest evidence first.
pub fn list_post_candidates(
    conn: &Connection,
    post_db_id: i64,
    limit: Option<i64>,
) -> Result<Vec<PawchiveCandidate>> {
    let has_items = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'items'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .is_some();
    if !has_items {
        return Ok(Vec::new());
    }
    let limit = limit
        .unwrap_or(crate::DEFAULT_ITEM_PAGE_LIMIT)
        .clamp(1, crate::MAX_ITEM_PAGE_LIMIT);
    // The scope carries the rendered prefix, the day and the title, because the
    // "is this the post's own folder" decision cannot be made in SQL: it has to
    // tolerate the older naming rules, which SQL cannot express. So the query
    // selects the raw fields and the classification happens below.
    let scope = post_folder_prefix(conn, post_db_id)?;
    let folder_prefix = if scope.rendered_prefix.is_empty() {
        String::new()
    } else {
        format!("{}/", scope.rendered_prefix.trim_end_matches('/'))
    };
    let mut stmt = conn.prepare(
        "SELECT i.id, i.file_path, i.file_name, i.file_size, i.content_hash
         FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         JOIN items i ON i.artist_id = s.artist_id AND i.missing = 0
         WHERE p.id = ?1
           AND (
                (?2 != '' AND substr(replace(i.file_path, '\\', '/'), 1, length(?2)) = ?2)
             OR (
                  COALESCE(NULLIF(i.manual_date, ''), NULLIF(i.detected_date, ''), i.date) != ''
              AND abs(julianday(COALESCE(NULLIF(i.manual_date, ''), NULLIF(i.detected_date, ''), i.date))
                    - julianday(substr(COALESCE(NULLIF(p.published_at, ''), p.created_at), 1, 10))) <= 3
             )
           )
         ORDER BY i.id ASC
         LIMIT ?3",
    )?;
    let mut rows = stmt
        .query_map(params![post_db_id, folder_prefix, limit], |row| {
            // A NULL in any of these must not silently drop a candidate: the
            // library's own columns are NOT NULL, but this query is also read
            // against older or hand-built databases.
            Ok(PawchiveCandidate {
                item_id: row.get::<_, Option<i64>>(0)?.unwrap_or(0),
                file_path: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                file_name: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                file_size: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                content_hash: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                reason: String::new(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for candidate in &mut rows {
        candidate.reason = scope.classify(&candidate.file_path).to_string();
    }
    // The post's own folder ranks above a same-day neighbour. Sorting in Rust
    // rather than SQL because the rank now depends on the tolerant match.
    rows.sort_by_key(|candidate| (u8::from(candidate.reason != "folder"), candidate.item_id));
    Ok(rows)
}

/// Whether a directory name belongs to a post, tolerating how the naming rules
/// have changed over time.
///
/// The template is user-editable and its output has changed across releases, so
/// a folder written by an older rule must still be recognised as this work's.
/// A literal prefix comparison does not survive that: the historical name
/// `2026-07-21 17-302026／7／21 木偶2 8P 差分` carries a `HH-MM` segment the
/// current `{date}` never produces, and its title keeps a full-width `／` that
/// `sanitize_path_component` rewrites to `-`. Comparing those two strings
/// rejects a folder that is plainly the same work, which sends a downloaded
/// post back to the download queue.
///
/// So the comparison is deliberately narrow, not loose:
/// - the day must match — the folder is named after the post's day, and this is
///   the one part both rules agree on;
/// - the titles must match after normalisation.
///
/// What is *not* relaxed is the title itself. Numbers, sequence markers and
/// version words stay significant, so `維琳娜2 9P` never matches `維琳娜3 9P`:
/// two works by one artist can share a day, and the folder name is the only
/// thing that tells them apart.
/// Returns date representation variants for a given `YYYY-MM-DD` day string,
/// covering hyphens, underscores, dots, compact 8-digit format, unpadded months/days,
/// and Chinese date characters.
/// Strip a date prefix matching `day` or its variants from `folder_name`.
///
/// Supports bracketed dates `[2026-04-21]` or `(2026-04-21)`, and various date delimiters.
/// Returns the remainder of `folder_name` after the date prefix if matched.
pub(super) fn strip_day_prefix<'a>(folder_name: &'a str, day: &str) -> Option<&'a str> {
    if folder_name.is_empty() || day.is_empty() {
        return None;
    }
    let trimmed = folder_name.trim();
    let (prefix_bracket, inner) = if let Some(rest) = trimmed.strip_prefix('[') {
        (Some(']'), rest)
    } else if let Some(rest) = trimmed.strip_prefix('(') {
        (Some(')'), rest)
    } else {
        (None, trimmed)
    };

    let validate_tail = |rest: &'a str| -> Option<&'a str> {
        let after_bracket = if let Some(closing) = prefix_bracket {
            rest.strip_prefix(closing)?
        } else {
            rest
        };
        match after_bracket.chars().next() {
            None => Some(""),
            Some(first) if first.is_ascii_digit() || first.is_ascii_alphabetic() => None,
            Some(_) => Some(after_bracket),
        }
    };

    let mut parts = day.split('-');
    if let (Some(y), Some(m), Some(d), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    {
        let after_y = inner.strip_prefix(y)?;
        let m_unpadded = m.trim_start_matches('0');
        let m_unpadded = if m_unpadded.is_empty() {
            "0"
        } else {
            m_unpadded
        };
        let d_unpadded = d.trim_start_matches('0');
        let d_unpadded = if d_unpadded.is_empty() {
            "0"
        } else {
            d_unpadded
        };

        let strip_num = |s: &'a str, padded: &str, unpadded: &str| -> Option<&'a str> {
            s.strip_prefix(padded).or_else(|| {
                (unpadded != padded)
                    .then(|| s.strip_prefix(unpadded))
                    .flatten()
            })
        };

        if let Some(rest) = after_y.strip_prefix("年") {
            if let Some(after_m) = strip_num(rest, m, m_unpadded) {
                if let Some(after_mo_sep) = after_m.strip_prefix("月") {
                    if let Some(after_d) = strip_num(after_mo_sep, d, d_unpadded) {
                        if let Some(after_ri) = after_d.strip_prefix("日") {
                            if let Some(out) = validate_tail(after_ri) {
                                return Some(out);
                            }
                        }
                        if let Some(out) = validate_tail(after_d) {
                            return Some(out);
                        }
                    }
                }
            }
        } else if let Some(sep) = ['-', '_', '.']
            .into_iter()
            .find(|&ch| after_y.starts_with(ch))
        {
            if let Some(after_sep1) = after_y.strip_prefix(sep) {
                if let Some(after_m) = strip_num(after_sep1, m, m_unpadded) {
                    if let Some(after_sep2) = after_m.strip_prefix(sep) {
                        if let Some(after_d) = strip_num(after_sep2, d, d_unpadded) {
                            if let Some(out) = validate_tail(after_d) {
                                return Some(out);
                            }
                        }
                    }
                }
            }
        } else if let Some(after_m) = after_y.strip_prefix(m) {
            if let Some(after_d) = after_m.strip_prefix(d) {
                if let Some(out) = validate_tail(after_d) {
                    return Some(out);
                }
            }
        }
        return None;
    }

    inner.strip_prefix(day).and_then(validate_tail)
}

/// Whether `folder_name` contains the post's unique ID bounded by non-alphanumeric characters.
pub(super) fn folder_name_matches_post_id(folder_name: &str, post_id: &str) -> bool {
    let pid = post_id.trim();
    if pid.len() < 4 {
        return false;
    }
    for (pos, _) in folder_name.match_indices(pid) {
        // The boundary test is Unicode, not ASCII: a CJK character adjacent to
        // the id (`第1234話`) is a letter, and a letter next to the digits
        // means the id is embedded in other text, not standing on its own.
        // The ASCII test used to read every non-ASCII character as a
        // separator, so another work's titled folder could satisfy this
        // post's match.
        let before_ok = folder_name[..pos]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let after_idx = pos + pid.len();
        let after_ok = folder_name[after_idx..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

pub(super) fn folder_name_matches_post(folder_name: &str, day: &str, title: &str) -> bool {
    if folder_name.is_empty() || day.is_empty() {
        return false;
    }
    let Some(after_day) = strip_day_prefix(folder_name, day) else {
        return false;
    };
    if !after_day.is_empty() {
        let first = after_day.chars().next().unwrap_or(' ');
        if first.is_alphanumeric() {
            return false;
        }
    }
    let want = normalize_folder_title(title);
    let found = normalize_folder_title(after_day);
    if want.is_empty() {
        // A post with no usable title is settled by its day alone; the day
        // prefix already carried the whole comparison.
        return true;
    }
    found == want
}

/// The title compared between a post and a directory name.
///
/// Both sides are reduced to a comparable title with the naming artifacts of
/// every rule this install has used removed:
/// - the leading `HH-MM` the historical `{date} {HH-MM}{title}` rule inserted
///   after the day, which the current `{date} {title}` rule never writes;
/// - the date prefix the source title likes to carry (`2026／7／21 木偶2`), which
///   the folder name may or may not have kept, in whatever width and separator
///   the rule that wrote it used (`2026-7-21`, `2026/07/21`, `20260914`);
/// - full-width `／` and half-width `-`, which the two rules disagree on.
///
/// `pawchive_pairing::normalize_title_for_pairing` already folds case, collapses
/// whitespace and strips a leading date, so this only adds the `HH-MM` segment
/// and the separator fold, then lets that shared normaliser do the rest. The
/// shared function is deliberately reused rather than reimplemented: the pairing
/// rules and the folder rules must agree on what "the same title" means.
pub(super) fn normalize_folder_title(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_time = strip_leading_clock_segment(trimmed);
    // Full-width separators are folded before anything looks for a date: the
    // source titles write `2026／7／21`, and `sanitize_path_component` turns that
    // into `2026-7-21` in one rule and leaves it alone in another.
    let folded: String = without_time
        .chars()
        .map(|ch| match ch {
            '／' | '⁄' | '∕' => '/',
            _ => ch,
        })
        .collect();
    // The leading date is a naming artifact on both sides, and it is not always
    // there on both; `normalize_title_for_pairing` removes whichever one remains.
    crate::pawchive_pairing::normalize_title_for_pairing(&folded)
}

/// Drop a leading `HH-MM` / `HH:MM` clock segment.
///
/// Only the shape the historical naming rule produced is removed. The rule wrote
/// `{date} {HH-MM}{title}` with no separator between the clock and the title, so
/// `17-30` followed by `木偶2` or by the title's own `2026／7／21` are both the
/// clock. A title that genuinely begins with a number keeps it only when it is
/// not shaped like a clock: `4K 修正版` has no `HH-MM` boundary, so nothing is
/// cut. No separator is required after the clock, because the historical rule
/// never wrote one.
pub(super) fn strip_leading_clock_segment(value: &str) -> &str {
    let bytes = value.as_bytes();
    if bytes.len() < 5 {
        return value;
    }
    let digits = |range: std::ops::Range<usize>| {
        range.end <= bytes.len() && bytes[range].iter().all(|byte| byte.is_ascii_digit())
    };
    if !(digits(0..2) && (bytes[2] == b'-' || bytes[2] == b':') && digits(3..5)) {
        return value;
    }
    let rest = &value[5..];
    // `17-302026／…` is the clock then the title's own date; `17-30 木偶2` is the
    // clock then a separated title. Both drop the clock. `17302` has no
    // separator at index 2 and was already refused above.
    rest.trim_start_matches([' ', '-', '_', '.'])
}

/// Whether `child` is this post's folder, read from the artist directory.
///
/// Shared by the observation read and the candidate lookup so both agree on
/// which directory is the post's own; a disagreement is what made a folder
/// that exists read as missing.
pub(super) fn folder_entry_matches_post(
    folder_name: &str,
    day: &str,
    title: &str,
    post_id: Option<&str>,
    derived_names: &[String],
) -> bool {
    // A name that is exactly one of this post's generated text files is not a
    // folder at all.
    if derived_names.iter().any(|derived| derived == folder_name) {
        return false;
    }
    if let Some(pid) = post_id {
        if folder_name_matches_post_id(folder_name, pid) {
            return true;
        }
    }
    folder_name_matches_post(folder_name, day, title)
}

/// What a candidate path is compared against: the post's rendered folder, its
/// day and its title.
pub(super) struct PostFolderScope {
    /// The exact prefix the current template renders. A path under it is the
    /// post's own folder beyond doubt.
    pub(super) rendered_prefix: String,
    /// The subscription's own directory, which is where a post's folder lives —
    /// possibly one `{user}` level deeper, because the saved template starts
    /// with `{user}/` and `target_dir` already ends with the artist name.
    pub(super) artist_dir: String,
    pub(super) day: String,
    pub(super) title: String,
    pub(super) post_id: Option<String>,
    pub(super) derived: Vec<String>,
}

impl PostFolderScope {
    /// How this item relates to the post.
    ///
    /// `folder` is the post's own directory — the rendered prefix, or a
    /// directory under the artist that is the same work under an older naming
    /// rule. `same_day` is a candidate only: it may be this work's file, and the
    /// evaluator must not read it as a receipt.
    pub(super) fn classify(&self, file_path: &str) -> &'static str {
        let normalized = file_path.replace('\\', "/");
        if !self.rendered_prefix.is_empty()
            && normalized.starts_with(&format!("{}/", self.rendered_prefix.trim_end_matches('/')))
        {
            return "folder";
        }
        // A folder name is what an older naming rule is recognised by, so every
        // directory between the artist and the file is offered for comparison.
        // `target_dir` already ends with the artist name while the saved
        // template starts with `{user}/`, so how many levels sit between the two
        // depends on whether this install's library has that extra layer — the
        // measured one has it for the fanbox artist and not for the patreon
        // artist, and both are legitimate.
        for name in self.folder_names_of(&normalized) {
            if folder_entry_matches_post(
                name,
                &self.day,
                &self.title,
                self.post_id.as_deref(),
                &self.derived,
            ) {
                return "folder";
            }
        }
        "same_day"
    }

    /// Every directory name between the artist directory and this path, nearest
    /// the file last.
    pub(super) fn folder_names_of<'a>(&'a self, normalized_path: &'a str) -> Vec<&'a str> {
        if self.artist_dir.is_empty() {
            return Vec::new();
        }
        let Some(rest) = normalized_path.strip_prefix(&self.artist_dir) else {
            return Vec::new();
        };
        let rest = rest.trim_start_matches('/');
        // The file itself is the last segment and is not a folder name.
        let mut parts: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();
        parts.pop();
        parts
    }
}

/// The folder this post's files live in, as the saved template renders it,
/// together with what a candidate is classified against.
pub(super) fn post_folder_prefix(conn: &Connection, post_db_id: i64) -> Result<PostFolderScope> {
    let template = get_pawchive_settings(conn)
        .map(|stored| stored.folder_template)
        .unwrap_or_default();
    let (post_id, service, user_id, artist_name, title, published_at, target_dir): (
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
    ) = conn.query_row(
        "SELECT p.post_id, s.service, s.user_id, a.name, p.title, p.published_at, s.target_dir
         FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         LEFT JOIN artists a ON a.id = s.artist_id
         WHERE p.id = ?1",
        params![post_db_id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        },
    )?;
    let user = artist_name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(&user_id);
    let naming = PostNamingContext::new(
        user,
        published_at.as_deref(),
        title.as_deref(),
        &post_id,
        Some(&service),
    )
    .with_identity(&user_id, &service);
    let folder = naming.format_folder_path_with_template(&template);
    let derived = derived_text_names(&naming);
    Ok(PostFolderScope {
        rendered_prefix: PathBuf::from(&target_dir)
            .join(folder)
            .to_string_lossy()
            .replace('\\', "/"),
        artist_dir: target_dir.trim_end_matches('/').to_string(),
        day: naming.date.clone(),
        title: naming.title.to_string(),
        post_id: Some(post_id),
        derived,
    })
}

/// Verify a delivered file against the hash the source published.
///
/// Only a comparable hash proves anything: hashing a file this side computed no
/// expectation for would record what is on disk, not what it should be. A match
/// turns evidence that was merely "found in place" into proof of that resource;
/// a mismatch keeps the resource unproven and reports it.
/// Compare one delivered resource with the digest recorded for it.
///
/// The verdict is written down, not just returned: a file whose content is no
/// longer the resource's must stop counting as proof, and the evaluator reads
/// that from the row. The delivery itself is not erased — the record that this
/// install fetched the work stays — so a mismatch reports a local change
/// instead of queueing the file again.
pub fn verify_file_hash(conn: &Connection, file_id: i64) -> Result<Option<bool>> {
    let row: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT target_path, expected_blake3 FROM kemono_files WHERE id = ?1",
            params![file_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((target_path, expected)) = row else {
        return Ok(None);
    };
    if target_path.trim().is_empty() {
        return Ok(None);
    }
    let Some(expected) = expected.filter(|value| !value.trim().is_empty()) else {
        // Nothing to compare against: the resource is left unjudged rather
        // than reported as verified.
        return Ok(None);
    };
    let now = Utc::now().to_rfc3339();
    // A file that has since gone, become a directory, turned into a symlink or
    // become unreadable is not the resource either. It used to make the whole
    // pass fail and leave the old proof standing.
    let local = match read_file_digest(Path::new(&target_path)) {
        Ok(digest) => digest,
        Err(error) => {
            let verdict = if Path::new(&target_path).symlink_metadata().is_err() {
                "missing"
            } else {
                "unreadable"
            };
            conn.execute(
                "UPDATE kemono_files SET integrity = ?1, verified_at = ?2, updated_at = ?2
                 WHERE id = ?3",
                params![verdict, now, file_id],
            )?;
            let _ = error;
            return Ok(Some(false));
        }
    };
    let matches = local.eq_ignore_ascii_case(expected.trim());
    conn.execute(
        "UPDATE kemono_files
         SET local_hash = ?1, integrity = ?2, verified_at = ?3, updated_at = ?3
         WHERE id = ?4",
        params![
            local,
            if matches { "verified" } else { "mismatched" },
            now,
            file_id
        ],
    )?;
    Ok(Some(matches))
}

/// The BLAKE3 digest of a regular file, rejecting anything that is not one.
pub(super) fn read_file_digest(path: &Path) -> Result<String> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("cannot read delivered file metadata: {}", path.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(anyhow!("delivered file is a symlink: {}", path.display()));
    }
    if !metadata.is_file() {
        return Err(anyhow!("delivered path is not a file: {}", path.display()));
    }
    let mut file = File::open(path)
        .with_context(|| format!("cannot open delivered file: {}", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// What a verification pass over one post found.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VerifyReport {
    /// Resources that could be compared with the source's own hash.
    pub checked: usize,
    /// Of those, how many matched.
    pub matched: usize,
    /// Resources with no source hash or no target path: nothing to compare.
    pub skipped: usize,
    /// Resources whose recorded content is not the source's.
    pub mismatched: usize,
}

/// Hash every resource of a post that can be compared with its source hash.
///
/// Records the result on each resource, so a match upgrades evidence that was
/// only "found in place" to proof. A resource that cannot be compared is counted
/// as skipped, never as verified.
pub fn verify_post_files(conn: &Connection, post_db_id: i64) -> Result<VerifyReport> {
    let file_ids: Vec<i64> = {
        let mut stmt = conn.prepare(
            "SELECT id FROM kemono_files WHERE post_id = ?1 AND target_path != '' ORDER BY id ASC",
        )?;
        let collected: Vec<i64> = stmt
            .query_map(params![post_db_id], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        collected
    };
    let mut report = VerifyReport::default();
    for file_id in file_ids {
        match verify_file_hash(conn, file_id)? {
            Some(true) => {
                report.checked += 1;
                report.matched += 1;
            }
            Some(false) => {
                report.checked += 1;
                report.mismatched += 1;
            }
            None => report.skipped += 1,
        }
    }
    let settings = get_pawchive_settings(conn)?;
    reassess_post(conn, post_db_id, &settings)?;
    Ok(report)
}

/// What an external downloader reports about one delivered bundle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalReceipt {
    pub post_id: i64,
    /// The manifest the delivery was made for.
    pub manifest_version: i64,
    /// The downloader's own task id. Required: a receipt with no task cannot be
    /// matched to anything or de-duplicated.
    pub task_id: String,
    /// `completed` or `failed`.
    pub result: String,
    #[serde(default)]
    pub output_paths: Vec<String>,
    #[serde(default)]
    pub note: String,
    /// The bridge that produced this report. Empty means the caller is not a
    /// paired bridge, and the receipt then settles nothing.
    #[serde(default)]
    pub bridge_id: String,
}

/// A paired downloader bridge.
///
/// Settlement requires one. While no bridge is paired the receipt route records
/// history and settles nothing: a caller that merely names a file inside the
/// media roots must not be able to declare a work delivered.
#[derive(Debug, Clone)]
pub struct ExternalBridge {
    pub bridge_id: String,
}

/// Result of recording an external receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiptOutcome {
    /// The delivery was recorded for the first time.
    Recorded,
    /// The same task reported the same version again; nothing changed.
    Duplicate,
    /// The receipt describes a manifest the post has moved past.
    Stale,
    /// Kept as a fact, but it settled nothing. The reason is carried so the
    /// caller can explain the refusal instead of reporting a silent success.
    Rejected(String),
    NotFound,
}

/// Why a `completed` receipt may not settle its post.
///
/// `None` means every condition holds. The list is ordered from the cheapest
/// check to the filesystem ones.
pub(super) fn completed_receipt_rejection(
    receipt: &ExternalReceipt,
    bridge: Option<&ExternalBridge>,
) -> Option<String> {
    let Some(bridge) = bridge else {
        return Some("下载器桥尚未配对，回执只作记录".to_string());
    };
    if receipt.bridge_id.trim().is_empty() || receipt.bridge_id.trim() != bridge.bridge_id.trim() {
        return Some("回执来源与已配对的下载器桥不一致".to_string());
    }
    if receipt.output_paths.is_empty() {
        return Some("回执未列出任何输出文件".to_string());
    }
    for path in &receipt.output_paths {
        let candidate = PathBuf::from(path);
        match fs::symlink_metadata(&candidate) {
            Err(error) => return Some(format!("回执列出的输出无法读取：{path}（{error}）")),
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Some(format!("回执列出的输出是符号链接：{path}"))
            }
            Ok(metadata) if !metadata.is_file() => {
                return Some(format!("回执列出的输出不是普通文件：{path}"))
            }
            Ok(metadata) if metadata.len() == 0 => {
                return Some(format!("回执列出的输出是空文件：{path}"))
            }
            Ok(_) => {}
        }
    }
    None
}

/// The digest of what one report said.
///
/// Deliberately order-preserving and not de-duplicating: a receipt that lists
/// the same path twice said something different from one that lists it once.
pub(super) fn receipt_fingerprint(receipt: &ExternalReceipt) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(receipt.result.as_bytes());
    hasher.update(b"\n");
    hasher.update(receipt.bridge_id.as_bytes());
    hasher.update(b"\n");
    hasher.update(receipt.note.as_bytes());
    hasher.update(b"\n");
    for path in &receipt.output_paths {
        hasher.update(path.as_bytes());
        hasher.update(b"\n");
    }
    hasher.finalize().to_hex().to_string()
}

/// Update the working row that carries a settled delivery.
///
/// Kept separate from the ledger half because a receipt whose work has no
/// long-term identity — a post with no subscription row to take one from —
/// still has a working row to mark.
pub(super) fn mark_external_post_settled(
    conn: &Connection,
    receipt: &ExternalReceipt,
    now: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE kemono_posts
         SET external_task_id = ?1, external_delivered_at = ?2, external_manifest_version = ?3
         WHERE id = ?4",
        params![
            receipt.task_id,
            now,
            receipt.manifest_version,
            receipt.post_id
        ],
    )?;
    Ok(())
}

/// Write the settlement this post's manifest is covered by.
///
/// The working-row update and the acquisition events commit together: a crash
/// between them would either lose the proven delivery or leave the ledger
/// claiming one the working row never recorded.
pub(super) fn settle_external_post(
    conn: &Connection,
    work_id: &str,
    receipt: &ExternalReceipt,
    covered: &[(String, String)],
    now: &str,
) -> Result<()> {
    mark_external_post_settled(conn, receipt, now)?;
    record_external_receipt_acquisition(conn, work_id, receipt, covered, true, now)?;
    Ok(())
}

/// The verdict for a stored receipt row.
///
/// A `failed` report is a fact, never a refusal: the distinction matters because
/// a refusal has to be shown to the caller as "kept, settled nothing".
pub(super) fn receipt_outcome(
    stale: bool,
    settles: bool,
    repeated: bool,
    is_failed: bool,
    reason: &str,
) -> ReceiptOutcome {
    if stale {
        ReceiptOutcome::Stale
    } else if settles || is_failed {
        if repeated {
            ReceiptOutcome::Duplicate
        } else {
            ReceiptOutcome::Recorded
        }
    } else {
        ReceiptOutcome::Rejected(reason.to_string())
    }
}

/// Transaction guard for [`record_external_receipt`].
///
/// Standalone HTTP callers enter with autocommit enabled and take an
/// `IMMEDIATE` transaction; callers already inside an `IMMEDIATE` transaction
/// (such as Netdisk bridge exchange settlement) get a SQLite savepoint so the
/// whole exchange commits or rolls back atomically without nested-tx errors.
enum ReceiptTxInner<'a> {
    Tx(rusqlite::Transaction<'a>),
    Savepoint(&'a Connection),
}

struct ReceiptTx<'a>(Option<ReceiptTxInner<'a>>);

impl<'a> ReceiptTx<'a> {
    fn begin(conn: &'a Connection) -> Result<Self> {
        if conn.is_autocommit() {
            Ok(Self(Some(ReceiptTxInner::Tx(
                rusqlite::Transaction::new_unchecked(
                    conn,
                    rusqlite::TransactionBehavior::Immediate,
                )?,
            ))))
        } else {
            conn.execute_batch("SAVEPOINT sp_record_external_receipt")?;
            Ok(Self(Some(ReceiptTxInner::Savepoint(conn))))
        }
    }

    fn commit(mut self) -> Result<()> {
        match self.0.take() {
            Some(ReceiptTxInner::Tx(tx)) => tx.commit().map_err(Into::into),
            Some(ReceiptTxInner::Savepoint(conn)) => {
                conn.execute_batch("RELEASE SAVEPOINT sp_record_external_receipt")?;
                Ok(())
            }
            None => Ok(()),
        }
    }
}

impl std::ops::Deref for ReceiptTx<'_> {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        match self.0.as_ref().expect("active receipt tx") {
            ReceiptTxInner::Tx(tx) => tx,
            ReceiptTxInner::Savepoint(conn) => conn,
        }
    }
}

impl Drop for ReceiptTx<'_> {
    fn drop(&mut self) {
        if let Some(ReceiptTxInner::Savepoint(conn)) = self.0.take() {
            let _ = conn.execute_batch(
                "ROLLBACK TO SAVEPOINT sp_record_external_receipt; RELEASE SAVEPOINT sp_record_external_receipt",
            );
        }
    }
}

/// Record what an external downloader reported, once per task and version.
///
/// The row is keyed by the manifest the *report* was made for, never by the
/// post's current version: an older receipt used to take the current version's
/// key, so the valid receipt that arrived afterwards was de-duplicated away.
/// Recording and settling share one transaction, so a crash cannot leave a
/// receipt that claims to have settled without having done it.
///
/// Only a `completed` result reported by a paired bridge, listing files that
/// exist as non-empty regular files inside the media roots or the paired
/// Netdisk task's authorized staging directory, settles anything.
/// A `failed` report is a fact worth keeping and never a settlement, and a
/// later `completed` report for the same task and version replaces it.
pub fn record_external_receipt(
    conn: &Connection,
    receipt: &ExternalReceipt,
    roots: &MediaRoots,
    bridge: Option<&ExternalBridge>,
) -> Result<ReceiptOutcome> {
    let is_adhoc_task = receipt.post_id == 0;
    let (current_version, adhoc_work_id): (i64, Option<String>) = if is_adhoc_task {
        let adhoc_row: Option<(i64, String)> = conn
            .query_row(
                "SELECT manifest_version, work_id FROM netdisk_bridge_tasks WHERE task_id = ?1 AND post_id = 0",
                params![receipt.task_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        let Some((ver, wid)) = adhoc_row else {
            return Ok(ReceiptOutcome::NotFound);
        };
        (ver, Some(wid))
    } else {
        let current: Option<i64> = conn
            .query_row(
                "SELECT manifest_version FROM kemono_posts WHERE id = ?1",
                params![receipt.post_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(ver) = current else {
            return Ok(ReceiptOutcome::NotFound);
        };
        (ver, None)
    };
    if receipt.task_id.trim().is_empty() {
        return Err(anyhow!("an external receipt must carry a task id"));
    }
    if receipt.result != "completed" && receipt.result != "failed" {
        return Err(anyhow!("unsupported receipt result: {}", receipt.result));
    }
    // Paths are still checked even though the caller is internal: this is the
    // boundary where a downloader could otherwise name any file on the host.
    // Unpaired `/api/pawchive/receipts` (`bridge.is_none()`) remain strictly
    // inside `MediaRoots`, whereas paired Netdisk bridge tasks may also settle
    // non-symlink regular files inside their configured/submitted staging dir.
    for path in &receipt.output_paths {
        let candidate = PathBuf::from(path);
        let in_task_staging = match bridge {
            Some(b) => crate::netdisk::path_in_task_staging_dir(
                conn,
                &receipt.task_id,
                Some(b.bridge_id.as_str()),
                &candidate,
            )?,
            None => false,
        };
        if !in_task_staging && !path_under_authorized_roots(&candidate, roots) {
            return Err(anyhow!(
                "output path is outside authorized media roots: {path}"
            ));
        }
    }

    // A receipt for a manifest the post has moved past never settles, whatever
    // it says. It is still stored under its own version as history.
    let stale = receipt.manifest_version < current_version;
    let rejection = if receipt.result != "completed" || stale {
        None
    } else {
        completed_receipt_rejection(receipt, bridge)
    };
    let settles = receipt.result == "completed" && !stale && rejection.is_none();
    let reason = if stale {
        "回执针对的清单版本已过期".to_string()
    } else {
        rejection.unwrap_or_default()
    };

    let fingerprint = receipt_fingerprint(receipt);
    let now = Utc::now().to_rfc3339();
    let output_paths = receipt.output_paths.join("\n");
    // The long-term identity of the work this receipt is about. It is resolved
    // before the transaction, and an unresolvable one leaves the working row
    // update as the whole of the settlement: a receipt whose work has no
    // subscription identity has no ledger row to attach a fact to.
    let work_id = if is_adhoc_task {
        None
    } else {
        work_id_for_post(conn, receipt.post_id)?
    };
    let covered = match work_id.as_deref() {
        Some(work_id) => {
            receipt_covered_resources(conn, work_id, receipt.post_id, receipt, settles)?
        }
        None => Vec::new(),
    };
    let work_id_str = adhoc_work_id
        .as_deref()
        .or(work_id.as_deref())
        .unwrap_or("");
    // IMMEDIATE (or caller SAVEPOINT): the receipt row is read inside the
    // transaction before the insert/update, and a discovery page committing in
    // between used to abort the deferred transaction with SQLITE_BUSY_SNAPSHOT.
    let tx = ReceiptTx::begin(conn)?;
    let existing: Option<(String, i64, String)> = tx
        .query_row(
            "SELECT result, settled, content_fingerprint FROM pawchive_external_receipts
             WHERE ((work_id != '' AND work_id = ?1) OR post_id = ?2)
               AND manifest_version = ?3 AND task_id = ?4",
            params![
                work_id_str,
                receipt.post_id,
                receipt.manifest_version,
                receipt.task_id
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;

    let is_failed = receipt.result != "completed";
    let outcome = match existing {
        Some((stored_result, stored_settled, stored_fingerprint)) => {
            if stored_result == receipt.result && stored_fingerprint == fingerprint {
                if settles && stored_settled == 0 {
                    // The same report, re-sent after whatever blocked it has
                    // been resolved: settle it now instead of leaving the work
                    // permanently unclaimed.
                    if !is_adhoc_task {
                        if let Some(work_id) = work_id.as_deref() {
                            settle_external_post(&tx, work_id, receipt, &covered, &now)?;
                        } else {
                            mark_external_post_settled(&tx, receipt, &now)?;
                        }
                    }
                    tx.execute(
                        "UPDATE pawchive_external_receipts
                         SET settled = 1, rejected_reason = '', recorded_at = ?1,
                             work_id = CASE WHEN work_id = '' THEN ?2 ELSE work_id END,
                             post_id = ?3
                         WHERE ((work_id != '' AND work_id = ?2) OR post_id = ?3)
                           AND manifest_version = ?4 AND task_id = ?5",
                        params![
                            now,
                            work_id_str,
                            receipt.post_id,
                            receipt.manifest_version,
                            receipt.task_id
                        ],
                    )?;
                    ReceiptOutcome::Recorded
                } else {
                    receipt_outcome(stale, settles, true, is_failed, &reason)
                }
            } else if stored_result == "completed" && is_failed {
                // A completed delivery is never downgraded by a later failure
                // report about the same attempt.
                ReceiptOutcome::Duplicate
            } else if stored_settled == 1 && !settles {
                // A settled delivery is never downgraded to `settled = 0` by a
                // later non-settling (e.g. unpaired or stale) completed report.
                ReceiptOutcome::Duplicate
            } else {
                // A corrected report, or a failure that has since completed:
                // the newer fact replaces the older one for this attempt.
                tx.execute(
                    "UPDATE pawchive_external_receipts
                     SET result = ?1, output_paths = ?2, note = ?3, bridge_id = ?4,
                         content_fingerprint = ?5, settled = ?6, rejected_reason = ?7,
                         recorded_at = ?8,
                         work_id = CASE WHEN work_id = '' THEN ?9 ELSE work_id END,
                         post_id = ?10
                     WHERE ((work_id != '' AND work_id = ?9) OR post_id = ?10)
                       AND manifest_version = ?11 AND task_id = ?12",
                    params![
                        receipt.result,
                        output_paths,
                        receipt.note,
                        receipt.bridge_id,
                        fingerprint,
                        settles as i64,
                        reason,
                        now,
                        work_id_str,
                        receipt.post_id,
                        receipt.manifest_version,
                        receipt.task_id,
                    ],
                )?;
                if settles && !is_adhoc_task {
                    match work_id.as_deref() {
                        Some(work_id) => {
                            settle_external_post(&tx, work_id, receipt, &covered, &now)?
                        }
                        None => mark_external_post_settled(&tx, receipt, &now)?,
                    }
                }
                receipt_outcome(stale, settles, false, is_failed, &reason)
            }
        }
        None => {
            tx.execute(
                "INSERT INTO pawchive_external_receipts
                     (post_id, manifest_version, task_id, result, output_paths, note, bridge_id,
                      content_fingerprint, settled, rejected_reason, recorded_at, work_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    receipt.post_id,
                    receipt.manifest_version,
                    receipt.task_id,
                    receipt.result,
                    output_paths,
                    receipt.note,
                    receipt.bridge_id,
                    fingerprint,
                    settles as i64,
                    reason,
                    now,
                    work_id_str,
                ],
            )?;
            if settles && !is_adhoc_task {
                match work_id.as_deref() {
                    Some(work_id) => settle_external_post(&tx, work_id, receipt, &covered, &now)?,
                    None => mark_external_post_settled(&tx, receipt, &now)?,
                }
            }
            receipt_outcome(stale, settles, false, is_failed, &reason)
        }
    };
    if !is_adhoc_task {
        let settings = get_pawchive_settings(&tx)?;
        reassess_post(&tx, receipt.post_id, &settings)?;
    }
    tx.commit()?;

    Ok(outcome)
}

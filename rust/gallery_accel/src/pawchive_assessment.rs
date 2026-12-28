//! Pawchive post completeness assessment, candidate discovery, verification, and external receipts.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostState {
    Verified,
    Confirmed,
    Ignored,
    Partial,
    Pending,
    Unverified,
    Unavailable,
    External,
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

    pub fn is_settled(self) -> bool {
        matches!(
            self,
            Self::Verified | Self::Confirmed | Self::Ignored | Self::NotRequired
        )
    }

    pub fn is_manual(self) -> bool {
        matches!(self, Self::Confirmed | Self::Ignored)
    }

    pub fn is_claimable(self) -> bool {
        matches!(self, Self::Pending | Self::Partial)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostAssessment {
    pub state: PostState,
    pub reason: String,
    #[serde(default)]
    pub date_skipped: bool,
    pub required_assets: usize,
    pub proven_assets: usize,
    pub unverified_assets: usize,
    pub missing_assets: usize,
    pub deferred_assets: usize,
    #[serde(default)]
    pub integrity_failed_assets: usize,
    #[serde(default)]
    pub external_pending: bool,
}

pub(super) struct PostEvidence {
    pub(super) post_db_id: i64,
    pub(super) required_assets: i64,
    pub(super) proven_assets: i64,
    pub(super) unverified_assets: i64,
    pub(super) deferred_assets: i64,
    pub(super) has_external_links: bool,
    pub(super) in_range: bool,
    pub(super) external_delivered: bool,
    pub(super) observed_content: bool,
    pub(super) observed_unreadable: bool,
    pub(super) integrity_failed_assets: i64,
    pub(super) latest_decision: Option<String>,
    pub(super) observed_source: String,
}

pub(super) const MATCHING_HASH_SQL: &str = "f.local_hash != '' AND f.expected_blake3 IS NOT NULL \
                                 AND f.expected_blake3 != '' AND f.local_hash = f.expected_blake3";
pub(super) const INTEGRITY_FAILED_SQL: &str =
    "f.integrity IN ('mismatched', 'missing', 'unreadable')";
pub(super) const INTEGRITY_OK_SQL: &str =
    "(f.integrity IS NULL OR f.integrity NOT IN ('mismatched', 'missing', 'unreadable'))";

pub(super) fn post_day_sql(alias: &str, source_date: &str) -> String {
    format!(
        "COALESCE(NULLIF(substr({alias}.published_local_date, 1, 10), ''), \
                  NULLIF(substr(COALESCE(NULLIF({alias}.{source_date}, ''), {alias}.created_at, ''), 1, 10), ''), \
                  '')"
    )
}

pub(super) const POST_SOURCE_DATE_COLUMN: &str = "published_at";

pub(super) fn post_source_date_column(conn: &Connection) -> &'static str {
    if column_present(conn, "kemono_posts", POST_SOURCE_DATE_COLUMN) {
        POST_SOURCE_DATE_COLUMN
    } else {
        "''"
    }
}

pub fn has_external_links_sql(alias: &str) -> String {
    format!(
        "CASE WHEN json_valid({alias}.external_links) = 1 \
              AND json_array_length({alias}.external_links) > 0 \
         THEN 1 ELSE 0 END"
    )
}

pub(super) fn proven_asset_sql() -> String {
    format!("{INTEGRITY_OK_SQL} AND (f.delivery_source = 'download' OR ({MATCHING_HASH_SQL}))")
}

pub(super) fn enabled_type_predicate(settings: &PawchiveSettings) -> String {
    let enabled = enabled_types(settings);
    if enabled.is_empty() {
        return "0".to_string();
    }
    let list = enabled
        .iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("f.present_in_manifest = 1 AND f.file_type IN ({list})")
}

pub(super) fn enabled_types(settings: &PawchiveSettings) -> Vec<&'static str> {
    [
        (settings.download_images, "image"),
        (settings.download_videos, "video"),
        (settings.download_audio, "audio"),
        (settings.download_archives, "archive"),
        (settings.download_others, "other"),
    ]
    .into_iter()
    .filter_map(|(on, name)| on.then_some(name))
    .collect()
}

pub(super) fn wants_type(settings: &PawchiveSettings, file_type: &str) -> bool {
    enabled_types(settings).contains(&file_type)
}

fn post_evidence_sql(
    conn: &Connection,
    settings: &PawchiveSettings,
    now_param: &str,
    where_clause: &str,
) -> String {
    let enabled = enabled_type_predicate(settings);
    let proven = proven_asset_sql();
    let post_day = post_day_sql("p", post_source_date_column(conn));
    let has_external_links = has_external_links_sql("p");
    format!(
        "SELECT p.id,
                SUM(CASE WHEN f.id IS NOT NULL AND {enabled} THEN 1 ELSE 0 END),
                SUM(CASE WHEN f.id IS NOT NULL AND {enabled} AND ({proven}) THEN 1 ELSE 0 END),
                SUM(CASE WHEN f.id IS NOT NULL AND {enabled} AND NOT ({proven}) AND f.delivery_source != '' THEN 1 ELSE 0 END),
                SUM(CASE WHEN f.id IS NOT NULL AND {enabled} AND NOT ({proven}) AND f.delivery_source = ''
                              AND f.next_attempt_at IS NOT NULL AND f.next_attempt_at > {now_param} THEN 1 ELSE 0 END),
                {has_external_links},
                CASE WHEN sub.since_date IS NULL OR sub.since_date = '' OR {post_day} >= sub.since_date THEN 1 ELSE 0 END,
                CASE WHEN p.external_delivered_at IS NOT NULL AND p.external_manifest_version >= p.manifest_version THEN 1 ELSE 0 END,
                CASE WHEN p.observed_state = '{OBSERVED_CONTENT}' AND p.observed_files > 0 THEN 1 ELSE 0 END,
                CASE WHEN p.observed_state = '{OBSERVED_UNREADABLE}' THEN 1 ELSE 0 END,
                (SELECT d.action FROM pawchive_post_decisions d
                  WHERE d.post_id = p.id AND d.manifest_version >= p.manifest_version
                  ORDER BY d.id DESC LIMIT 1),
                SUM(CASE WHEN f.id IS NOT NULL AND {enabled} AND {INTEGRITY_FAILED_SQL} THEN 1 ELSE 0 END),
                p.observed_source
         FROM kemono_posts p
         JOIN kemono_subscriptions sub ON sub.id = p.subscription_id
         LEFT JOIN kemono_files f ON f.post_id = p.id
         WHERE {where_clause}
         GROUP BY p.id"
    )
}

fn map_post_evidence_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PostEvidence> {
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
}

pub(super) fn load_post_evidence(
    conn: &Connection,
    subscription_id: Option<i64>,
    post_db_id: Option<i64>,
    settings: &PawchiveSettings,
) -> Result<Vec<PostEvidence>> {
    let scope = if post_db_id.is_some() {
        "p.id = ?1"
    } else {
        "p.subscription_id = ?1"
    };
    let scope_value = post_db_id.or(subscription_id).unwrap_or(0);
    let sql = post_evidence_sql(conn, settings, "?2", scope);
    let rows = conn
        .prepare_cached(&sql)?
        .query_map(
            params![scope_value, Utc::now().to_rfc3339()],
            map_post_evidence_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(super) fn load_post_evidence_for_ids(
    conn: &Connection,
    post_ids: &[i64],
    settings: &PawchiveSettings,
) -> Result<Vec<PostEvidence>> {
    if post_ids.is_empty() {
        return Ok(Vec::new());
    }
    let now = Utc::now().to_rfc3339();
    let mut out = Vec::with_capacity(post_ids.len());
    for chunk in post_ids.chunks(200) {
        let placeholders = (0..chunk.len())
            .map(|idx| format!("?{}", idx + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = post_evidence_sql(conn, settings, "?1", &format!("p.id IN ({placeholders})"));
        let mut params_vec = Vec::with_capacity(chunk.len() + 1);
        params_vec.push(rusqlite::types::Value::Text(now.clone()));
        params_vec.extend(chunk.iter().map(|&id| rusqlite::types::Value::Integer(id)));
        let mut stmt = conn.prepare(&sql)?;
        for row in stmt.query_map(
            rusqlite::params_from_iter(params_vec.iter()),
            map_post_evidence_row,
        )? {
            out.push(row?);
        }
    }
    Ok(out)
}

pub(super) fn derive_assessment(evidence: &PostEvidence) -> PostAssessment {
    let required = evidence.required_assets.max(0) as usize;
    let proven = evidence.proven_assets.max(0) as usize;
    let unverified = evidence.unverified_assets.max(0) as usize;
    let deferred = evidence.deferred_assets.max(0) as usize;
    let integrity_failed = evidence.integrity_failed_assets.max(0) as usize;
    let settled = proven + unverified;
    let claimable = required.saturating_sub(settled + deferred);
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

    if let Some((state, reason, date_skipped)) = match evidence.latest_decision.as_deref() {
        Some("confirm") => Some((PostState::Confirmed, "已人工确认此作品的清单", false)),
        Some("ignore") => Some((PostState::Ignored, "已人工忽略此作品", false)),
        _ if !evidence.in_range => Some((PostState::NotRequired, "超出订阅起始日期", false)),
        _ if evidence.observed_content && !evidence.observed_unreadable => {
            Some((PostState::Verified, DAY_FOLDER_REASON, true))
        }
        _ => None,
    } {
        assessment.state = state;
        assessment.reason = reason.to_string();
        assessment.date_skipped = date_skipped;
        return assessment;
    }

    let (state, reason) = if evidence.observed_source == FOLDER_FROM_SIBLING_DAY {
        (PostState::Unverified, SIBLING_FOLDER_REASON.to_string())
    } else if evidence.observed_source == FOLDER_SHARED_TEMPLATE {
        (
            PostState::Unverified,
            "共享目录的内容归属未核验，暂停自动下载".to_string(),
        )
    } else if evidence.observed_unreadable {
        (
            PostState::Unverified,
            "目录暂时无法读取，无法核验".to_string(),
        )
    } else if integrity_failed > 0 {
        (
            PostState::Unverified,
            format!("{integrity_failed} 个文件与来源不一致，需重新获取"),
        )
    } else if required == 0 {
        if external_pending {
            (
                PostState::External,
                "仅有外部链接，等待下载器交付".to_string(),
            )
        } else {
            let r = if evidence.external_delivered {
                "外部下载器已回执"
            } else {
                "当前范围不需要下载"
            };
            (PostState::NotRequired, r.to_string())
        }
    } else if claimable > 0 {
        let s = if settled == 0 {
            PostState::Pending
        } else {
            PostState::Partial
        };
        (s, format!("缺 {claimable} 个文件"))
    } else if deferred > 0 {
        let s = if settled == 0 {
            PostState::Unavailable
        } else {
            PostState::Partial
        };
        (s, format!("{deferred} 个文件暂时取不到，稍后重试"))
    } else if external_pending {
        (
            PostState::External,
            "直连文件已齐，外部链接尚未交付".to_string(),
        )
    } else if unverified > 0 {
        (
            PostState::Unverified,
            "本地有内容，但缺少完成凭据".to_string(),
        )
    } else {
        (PostState::Verified, "当前范围的文件已核验".to_string())
    };
    assessment.state = state;
    assessment.reason = reason;
    assessment
}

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerAssessment {
    pub work_id: String,
    pub manifest_id: String,
    pub completeness: ManifestCompleteness,
    pub manifest_complete: bool,
    pub manifest_members: usize,
    pub acquired_resource_versions: Vec<String>,
    pub unproven_resource_versions: Vec<String>,
    pub covered_resource_versions: Vec<String>,
    pub decision_scope_unknown: bool,
    pub requires_fetch: Vec<String>,
    pub needs_confirmation: bool,
    pub reason_codes: Vec<String>,
}

pub const LEDGER_REASON_UNKNOWN_WORK: &str = "unknown_work";
pub const LEDGER_REASON_NO_MANIFEST: &str = "no_manifest";
pub const LEDGER_REASON_MANIFEST_INCOMPLETE: &str = "manifest_incomplete";
pub const LEDGER_REASON_DECISION_SCOPE_UNKNOWN: &str = "decision_scope_unknown";
pub const LEDGER_REASON_UNPROVEN_PRESENCE: &str = "unproven_presence";
pub const LEDGER_REASON_REQUIRES_FETCH: &str = "requires_fetch";
pub const LEDGER_REASON_NOTHING_OUTSTANDING: &str = "nothing_outstanding";

pub(super) struct UserDecisionScope {
    pub(super) action: String,
    pub(super) covered: Vec<String>,
    pub(super) scope_unknown: bool,
}

pub(super) fn latest_user_decision_scope(
    conn: &Connection,
    work_id: &str,
) -> Result<Option<UserDecisionScope>> {
    let decision: Option<(String, String, String)> = query_opt(
        conn,
        "SELECT decision_id, action, scope_kind FROM pawchive_user_decisions
             WHERE work_id = ?1 AND revoked_by = ''
             ORDER BY COALESCE(legacy_decision_id, 0) DESC, created_at DESC, decision_id DESC
             LIMIT 1",
        params![work_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let Some((decision_id, action, scope_kind)) = decision else {
        return Ok(None);
    };
    let mut covered = Vec::new();
    let mut scope_unknown = false;
    if scope_kind == "exact" && action != PostDecisionAction::Revoke.as_str() {
        covered = query_vec(
            conn,
            "SELECT resource_version_id FROM pawchive_decision_members
                 WHERE decision_id = ?1 ORDER BY resource_version_id",
            params![decision_id],
            |r| r.get::<_, String>(0),
        )?;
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
    Ok(assess_work_from_ledger_with_scope(conn, work_id)?.map(|(a, _)| a))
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
        .query_row(params![work_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let (manifest_id, completeness) = match current {
        Some((id, stored)) => (id, ManifestCompleteness::parse(&stored)),
        None => (String::new(), ManifestCompleteness::Unknown),
    };

    let members = if manifest_id.is_empty() {
        Vec::new()
    } else {
        conn.prepare_cached(
            "SELECT resource_version_id FROM pawchive_manifest_members
             WHERE manifest_id = ?1 ORDER BY resource_version_id",
        )?
        .query_map(params![manifest_id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };

    let (mut strong, mut weak) = (HashSet::new(), HashSet::new());
    {
        let mut stmt = conn.prepare_cached(
            "SELECT resource_version_id, evidence_strength FROM pawchive_acquisition_events
             WHERE work_id = ?1",
        )?;
        for row in stmt.query_map(params![work_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })? {
            let (rvid, strength) = row?;
            if strength == "strong" {
                strong.insert(rvid);
            } else {
                weak.insert(rvid);
            }
        }
    }
    weak.retain(|id| !strong.contains(id));

    let decision_scope = latest_user_decision_scope(conn, work_id)?;
    let (decision_action, covered, decision_scope_unknown) = decision_scope.as_ref().map_or_else(
        || (String::new(), Vec::new(), false),
        |s| (s.action.clone(), s.covered.clone(), s.scope_unknown),
    );
    let covered_set: HashSet<&String> = covered.iter().collect();

    let requires_fetch: Vec<String> = members
        .iter()
        .filter(|m| !strong.contains(*m) && !covered_set.contains(*m))
        .cloned()
        .collect();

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
            needs_confirmation: decision_scope_unknown
                && decision_action == PostDecisionAction::Confirm.as_str()
                && (!requires_fetch.is_empty() || !completeness.may_replace_current()),
            requires_fetch,
            reason_codes,
        },
        decision_scope,
    )))
}

/// Demand = R - A - U - I (requested minus acquired, confirmed, ignored).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    fn empty(work_id: String) -> Self {
        Self {
            work_id,
            ..Self::default()
        }
    }

    pub fn is_claimable(&self) -> bool {
        !self.blocked_by_ambiguity && !self.required_resources.is_empty()
    }
}

pub fn demand_set(
    conn: &Connection,
    post_db_id: i64,
    settings: &PawchiveSettings,
) -> Result<Option<DemandSet>> {
    let Some((work_id, _)) = crate::pawchive_pairing_write::work_of_post(conn, post_db_id)? else {
        return Ok(None);
    };
    Ok(Some(
        demand_set_for_work(conn, &work_id, settings)?.unwrap_or_else(|| DemandSet::empty(work_id)),
    ))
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
        return Ok(Some(DemandSet::empty(work_id.to_string())));
    }

    let mut requested = Vec::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT m.resource_version_id, v.file_type
             FROM pawchive_manifest_members m
             JOIN pawchive_resource_versions v ON v.resource_version_id = m.resource_version_id
             WHERE m.manifest_id = ?1 ORDER BY m.resource_version_id",
        )?;
        for row in stmt.query_map(params![assessment.manifest_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })? {
            let (version_id, file_type) = row?;
            let effective = if file_type.is_empty() {
                "other"
            } else {
                &file_type
            };
            if wants_type(settings, effective) {
                requested.push(version_id);
            }
        }
    }

    let acquired_set: HashSet<&str> = assessment
        .acquired_resource_versions
        .iter()
        .map(String::as_str)
        .collect();
    let acquired: Vec<String> = requested
        .iter()
        .filter(|r| acquired_set.contains(r.as_str()))
        .cloned()
        .collect();

    let (mut user_confirmed, mut user_ignored) = (Vec::new(), Vec::new());
    if let Some(scope) = decision_scope {
        let member_set: HashSet<&str> = scope.covered.iter().map(String::as_str).collect();
        let matched = || {
            requested
                .iter()
                .filter(|r| member_set.contains(r.as_str()))
                .cloned()
                .collect()
        };
        if scope.action == PostDecisionAction::Confirm.as_str() {
            user_confirmed = matched();
        } else if scope.action == PostDecisionAction::Ignore.as_str() {
            user_ignored = matched();
        }
    }

    let mut blocked_by_ambiguity = false;
    let mut blocked_reason = None;
    if assessment.needs_confirmation {
        blocked_by_ambiguity = true;
        blocked_reason = Some("legacy_scope_needs_confirmation".to_string());
    } else if table_exists(conn, "content_groups")? {
        let post_day = post_day_sql("p", post_source_date_column(conn));
        let post_meta: Option<(i64, String, i64)> = query_opt(
            conn,
            &format!(
                "SELECT p.id, {post_day}, p.subscription_id
                     FROM pawchive_remote_works w
                     JOIN kemono_posts p ON p.post_id = w.post_id
                     JOIN kemono_subscriptions s ON s.id = p.subscription_id
                     WHERE w.work_id = ?1 AND w.site_id = s.site_id
                       AND w.service = s.service AND w.creator_id = s.user_id LIMIT 1"
            ),
            params![work_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if let Some((post_id, day, sub_id)) = post_meta {
            if !day.is_empty()
                && crate::pawchive_pairing_write::list_work_group_links(conn, post_id)?.is_empty()
            {
                let groups: Vec<(String, i64)> = conn
                    .prepare(
                        "SELECT group_id, generation FROM content_groups
                         WHERE date = ?1 AND state != 'gone'
                           AND artist_scope_id = (SELECT printf('artist:%d', artist_id) FROM kemono_subscriptions WHERE id = ?2)",
                    )?
                    .query_map(params![day, sub_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()
                    .unwrap_or_default();
                if groups.iter().any(|(gid, gen)| {
                    !crate::pawchive_pairing_write::group_is_excluded(conn, gid, *gen)
                        .unwrap_or(false)
                }) {
                    blocked_by_ambiguity = true;
                    blocked_reason = Some("unresolved_same_day_group_candidate".to_string());
                }
            }
        }
    }

    let confirmed_set: HashSet<&str> = user_confirmed.iter().map(String::as_str).collect();
    let ignored_set: HashSet<&str> = user_ignored.iter().map(String::as_str).collect();
    let required: Vec<String> = requested
        .iter()
        .filter(|r| {
            !acquired_set.contains(r.as_str())
                && !confirmed_set.contains(r.as_str())
                && !ignored_set.contains(r.as_str())
        })
        .cloned()
        .collect();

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
    Ok(demand_set(conn, post_db_id, settings)?
        .filter(|ds| !ds.blocked_by_ambiguity)
        .map(|ds| ds.required_resources)
        .unwrap_or_default())
}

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
    let tx = crate::db::begin_immediate_tx(conn)?;
    let mut changed = 0;
    {
        let mut stmt = tx.prepare_cached(
            "UPDATE kemono_posts
             SET assessment_state = ?1, assessment_reason = ?2, assessment_at = ?3
             WHERE id = ?4 AND (assessment_state != ?1 OR assessment_reason != ?2)",
        )?;
        for row in &evidence {
            let a = derive_assessment(row);
            changed += stmt.execute(params![a.state.as_str(), a.reason, now, row.post_db_id])?;
        }
    }
    tx.commit()?;
    Ok(changed)
}

pub fn reassess_subscription(
    conn: &Connection,
    subscription_id: i64,
    settings: &PawchiveSettings,
) -> Result<usize> {
    reassess_scope(conn, Some(subscription_id), None, settings)
}

pub fn reassess_post(
    conn: &Connection,
    post_db_id: i64,
    settings: &PawchiveSettings,
) -> Result<PostAssessment> {
    let assessment = assess_post(conn, post_db_id, settings)?;
    conn.execute(
        "UPDATE kemono_posts SET assessment_state = ?1, assessment_reason = ?2, assessment_at = ?3
         WHERE id = ?4",
        params![
            assessment.state.as_str(),
            assessment.reason,
            Utc::now().to_rfc3339(),
            post_db_id
        ],
    )?;
    Ok(assessment)
}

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

    pub fn claimable(&self) -> usize {
        self.pending + self.partial
    }
}

pub fn reassess_all_posts(conn: &Connection) -> Result<AssessmentDigest> {
    reassess_posts(conn, None)
}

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
    let subscription_ids: Vec<i64> = query_vec(
        conn,
        "SELECT id FROM kemono_subscriptions WHERE ?1 IS NULL OR id = ?1",
        params![only_subscription],
        |r| r.get(0),
    )?;
    let mut digest = AssessmentDigest::default();
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    {
        let mut update = tx.prepare_cached(
            "UPDATE kemono_posts SET assessment_state = ?1, assessment_reason = ?2, assessment_at = ?3
             WHERE id = ?4",
        )?;
        for subscription_id in subscription_ids {
            let evidence = load_post_evidence(&tx, Some(subscription_id), None, &settings)?;
            let now = Utc::now().to_rfc3339();
            for row in &evidence {
                let a = derive_assessment(row);
                update.execute(params![a.state.as_str(), a.reason, now, row.post_db_id])?;
                digest.record(a.state);
            }
        }
    }
    tx.commit()?;
    Ok(digest)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PawchiveCandidate {
    pub item_id: i64,
    pub file_path: String,
    pub file_name: String,
    pub file_size: i64,
    pub content_hash: String,
    pub reason: String,
}

pub fn list_post_candidates(
    conn: &Connection,
    post_db_id: i64,
    limit: Option<i64>,
) -> Result<Vec<PawchiveCandidate>> {
    if !table_exists(conn, "items")? {
        return Ok(Vec::new());
    }
    let limit = limit
        .unwrap_or(crate::DEFAULT_ITEM_PAGE_LIMIT)
        .clamp(1, crate::MAX_ITEM_PAGE_LIMIT);
    let scope = post_folder_prefix(conn, post_db_id)?;
    let folder_prefix = if scope.rendered_prefix.is_empty() {
        String::new()
    } else {
        format!("{}/", scope.rendered_prefix.trim_end_matches('/'))
    };
    let mut rows = query_vec(conn, "SELECT i.id, i.file_path, i.file_name, i.file_size, i.content_hash
             FROM kemono_posts p
             JOIN kemono_subscriptions s ON s.id = p.subscription_id
             JOIN items i ON i.artist_id = s.artist_id AND i.missing = 0
             WHERE p.id = ?1
               AND ((?2 != '' AND substr(replace(i.file_path, '\\', '/'), 1, length(?2)) = ?2)
                 OR (COALESCE(NULLIF(i.manual_date, ''), NULLIF(i.detected_date, ''), i.date) != ''
                     AND abs(julianday(COALESCE(NULLIF(i.manual_date, ''), NULLIF(i.detected_date, ''), i.date))
                           - julianday(substr(COALESCE(NULLIF(p.published_at, ''), p.created_at), 1, 10))) <= 3))
             ORDER BY i.id ASC LIMIT ?3", params![post_db_id, folder_prefix, limit], |r| {
            Ok(PawchiveCandidate {
                item_id: r.get::<_, Option<i64>>(0)?.unwrap_or(0),
                file_path: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                file_name: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                file_size: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                content_hash: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                reason: String::new(),
            })
        })?;
    for c in &mut rows {
        c.reason = scope.classify(&c.file_path).to_string();
    }
    rows.sort_by_key(|c| (u8::from(c.reason != "folder"), c.item_id));
    Ok(rows)
}

pub(super) fn strip_day_prefix<'a>(folder_name: &'a str, day: &str) -> Option<&'a str> {
    if folder_name.is_empty() || day.is_empty() {
        return None;
    }
    let trimmed = folder_name.trim();
    let (closing_bracket, inner) = if let Some(rest) = trimmed.strip_prefix('[') {
        (Some(']'), rest)
    } else if let Some(rest) = trimmed.strip_prefix('(') {
        (Some(')'), rest)
    } else {
        (None, trimmed)
    };
    let validate_tail = |rest: &'a str| -> Option<&'a str> {
        let after = match closing_bracket {
            Some(ch) => rest.strip_prefix(ch)?,
            None => rest,
        };
        match after.chars().next() {
            None => Some(""),
            Some(c) if c.is_ascii_alphanumeric() => None,
            Some(_) => Some(after),
        }
    };
    let mut parts = day.split('-');
    if let (Some(y), Some(m), Some(d), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    {
        let after_y = inner.strip_prefix(y)?;
        fn unpad(s: &str) -> &str {
            let u = s.trim_start_matches('0');
            if u.is_empty() {
                "0"
            } else {
                u
            }
        }
        let (mu, du) = (unpad(m), unpad(d));
        let strip_num = |s: &'a str, padded: &str, unpadded: &str| -> Option<&'a str> {
            s.strip_prefix(padded).or_else(|| {
                (unpadded != padded)
                    .then(|| s.strip_prefix(unpadded))
                    .flatten()
            })
        };
        if let Some(rest) = after_y.strip_prefix('年') {
            let after_d = strip_num(rest, m, mu)?
                .strip_prefix('月')
                .and_then(|s| strip_num(s, d, du))?;
            return after_d
                .strip_prefix('日')
                .and_then(validate_tail)
                .or_else(|| validate_tail(after_d));
        }
        if let Some(sep) = ['-', '_', '.']
            .into_iter()
            .find(|&ch| after_y.starts_with(ch))
        {
            let after_d = after_y
                .strip_prefix(sep)
                .and_then(|s| strip_num(s, m, mu))
                .and_then(|s| s.strip_prefix(sep))
                .and_then(|s| strip_num(s, d, du))?;
            return validate_tail(after_d);
        }
        return after_y
            .strip_prefix(m)
            .and_then(|s| s.strip_prefix(d))
            .and_then(validate_tail);
    }
    inner.strip_prefix(day).and_then(validate_tail)
}

pub(super) fn folder_name_matches_post_id(folder_name: &str, post_id: &str) -> bool {
    let pid = post_id.trim();
    if pid.len() < 4 {
        return false;
    }
    folder_name.match_indices(pid).any(|(pos, _)| {
        folder_name[..pos]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric())
            && folder_name[pos + pid.len()..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric())
    })
}

pub(super) fn folder_name_matches_post(folder_name: &str, day: &str, title: &str) -> bool {
    let Some(after_day) = strip_day_prefix(folder_name, day) else {
        return false;
    };
    if after_day.chars().next().is_some_and(char::is_alphanumeric) {
        return false;
    }
    let want = normalize_folder_title(title);
    want.is_empty() || normalize_folder_title(after_day) == want
}

pub(super) fn normalize_folder_title(raw: &str) -> String {
    let folded: String = strip_leading_clock_segment(raw.trim())
        .chars()
        .map(|ch| {
            if matches!(ch, '／' | '⁄' | '∕') {
                '/'
            } else {
                ch
            }
        })
        .collect();
    crate::pawchive_pairing::normalize_title_for_pairing(&folded)
}

pub(super) fn strip_leading_clock_segment(value: &str) -> &str {
    let b = value.as_bytes();
    if b.len() >= 5
        && b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && matches!(b[2], b'-' | b':')
        && b[3].is_ascii_digit()
        && b[4].is_ascii_digit()
    {
        value[5..].trim_start_matches([' ', '-', '_', '.'])
    } else {
        value
    }
}

pub(super) fn folder_entry_matches_post(
    folder_name: &str,
    day: &str,
    title: &str,
    post_id: Option<&str>,
    derived_names: &[String],
) -> bool {
    if derived_names.iter().any(|d| d == folder_name) {
        return false;
    }
    post_id.is_some_and(|pid| folder_name_matches_post_id(folder_name, pid))
        || folder_name_matches_post(folder_name, day, title)
}

pub(super) struct PostFolderScope {
    pub(super) rendered_prefix: String,
    pub(super) artist_dir: String,
    pub(super) day: String,
    pub(super) title: String,
    pub(super) post_id: Option<String>,
    pub(super) derived: Vec<String>,
}

impl PostFolderScope {
    pub(super) fn classify(&self, file_path: &str) -> &'static str {
        let normalized = file_path.replace('\\', "/");
        if (!self.rendered_prefix.is_empty()
            && normalized.starts_with(&format!("{}/", self.rendered_prefix.trim_end_matches('/'))))
            || self.folder_names_of(&normalized).into_iter().any(|name| {
                folder_entry_matches_post(
                    name,
                    &self.day,
                    &self.title,
                    self.post_id.as_deref(),
                    &self.derived,
                )
            })
        {
            "folder"
        } else {
            "same_day"
        }
    }

    pub(super) fn folder_names_of<'a>(&'a self, normalized_path: &'a str) -> Vec<&'a str> {
        if self.artist_dir.is_empty() {
            return Vec::new();
        }
        let Some(rest) = normalized_path.strip_prefix(&self.artist_dir) else {
            return Vec::new();
        };
        let mut parts: Vec<&str> = rest
            .trim_start_matches('/')
            .split('/')
            .filter(|p| !p.is_empty())
            .collect();
        parts.pop();
        parts
    }
}

pub(super) fn post_folder_prefix(conn: &Connection, post_db_id: i64) -> Result<PostFolderScope> {
    let template = get_pawchive_settings(conn)
        .map(|s| s.folder_template)
        .unwrap_or_default();
    Ok(conn.query_row(
        "SELECT p.post_id, s.service, s.user_id, a.name, p.title, p.published_at, s.target_dir
         FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         LEFT JOIN artists a ON a.id = s.artist_id
         WHERE p.id = ?1",
        params![post_db_id],
        |r| {
            let (post_id, service, user_id, target_dir): (String, String, String, String) =
                (r.get(0)?, r.get(1)?, r.get(2)?, r.get(6)?);
            let (artist_name, title, published_at): (
                Option<String>,
                Option<String>,
                Option<String>,
            ) = (r.get(3)?, r.get(4)?, r.get(5)?);
            let user = artist_name
                .as_deref()
                .filter(|n| !n.trim().is_empty())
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
        },
    )?)
}

pub fn verify_file_hash(conn: &Connection, file_id: i64) -> Result<Option<bool>> {
    let row: Option<(String, Option<String>)> = query_opt(
        conn,
        "SELECT target_path, expected_blake3 FROM kemono_files WHERE id = ?1",
        params![file_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let Some((target_path, Some(expected))) = row else {
        return Ok(None);
    };
    if target_path.trim().is_empty() || expected.trim().is_empty() {
        return Ok(None);
    }
    let now = Utc::now().to_rfc3339();
    let local = match read_file_digest(Path::new(&target_path)) {
        Ok(digest) => digest,
        Err(_) => {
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
            return Ok(Some(false));
        }
    };
    let matches = local.eq_ignore_ascii_case(expected.trim());
    conn.execute(
        "UPDATE kemono_files SET local_hash = ?1, integrity = ?2, verified_at = ?3, updated_at = ?3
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

pub(super) fn read_file_digest(path: &Path) -> Result<String> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("cannot read delivered file metadata: {}", path.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(anyhow!("delivered file is a symlink: {}", path.display()));
    }
    if !metadata.is_file() {
        return Err(anyhow!("delivered path is not a file: {}", path.display()));
    }
    crate::netdisk::blake3_file(path)
        .with_context(|| format!("cannot open delivered file: {}", path.display()))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VerifyReport {
    pub checked: usize,
    pub matched: usize,
    pub skipped: usize,
    pub mismatched: usize,
}

pub fn verify_post_files(conn: &Connection, post_db_id: i64) -> Result<VerifyReport> {
    let file_ids: Vec<i64> = query_vec(
        conn,
        "SELECT id FROM kemono_files WHERE post_id = ?1 AND target_path != '' ORDER BY id ASC",
        params![post_db_id],
        |r| r.get(0),
    )?;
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalReceipt {
    pub post_id: i64,
    pub manifest_version: i64,
    pub task_id: String,
    pub result: String,
    #[serde(default)]
    pub output_paths: Vec<String>,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub bridge_id: String,
}

#[derive(Debug, Clone)]
pub struct ExternalBridge {
    pub bridge_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiptOutcome {
    Recorded,
    Duplicate,
    Stale,
    Rejected(String),
    NotFound,
}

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
        match fs::symlink_metadata(path) {
            Err(error) => return Some(format!("回执列出的输出无法读取：{path}（{error}）")),
            Ok(m) if m.file_type().is_symlink() => {
                return Some(format!("回执列出的输出是符号链接：{path}"))
            }
            Ok(m) if !m.is_file() => return Some(format!("回执列出的输出不是普通文件：{path}")),
            Ok(m) if m.len() == 0 => return Some(format!("回执列出的输出是空文件：{path}")),
            Ok(_) => {}
        }
    }
    None
}

pub(super) fn receipt_fingerprint(receipt: &ExternalReceipt) -> String {
    let mut hasher = blake3::Hasher::new();
    for s in [&receipt.result, &receipt.bridge_id, &receipt.note] {
        hasher.update(s.as_bytes());
        hasher.update(b"\n");
    }
    for path in &receipt.output_paths {
        hasher.update(path.as_bytes());
        hasher.update(b"\n");
    }
    hasher.finalize().to_hex().to_string()
}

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

enum ReceiptTx<'a> {
    Tx(rusqlite::Transaction<'a>),
    Savepoint(SavepointGuard<'a>),
}

impl<'a> ReceiptTx<'a> {
    fn begin(conn: &'a Connection) -> Result<Self> {
        if conn.is_autocommit() {
            Ok(Self::Tx(rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?))
        } else {
            Ok(Self::Savepoint(SavepointGuard::begin(
                conn,
                "sp_record_external_receipt",
            )?))
        }
    }

    fn conn(&self) -> &Connection {
        match self {
            Self::Tx(tx) => tx,
            Self::Savepoint(sp) => sp.conn,
        }
    }

    fn commit(self) -> Result<()> {
        match self {
            Self::Tx(tx) => tx.commit().map_err(Into::into),
            Self::Savepoint(sp) => sp.release(),
        }
    }
}

pub fn record_external_receipt(
    conn: &Connection,
    receipt: &ExternalReceipt,
    roots: &MediaRoots,
    bridge: Option<&ExternalBridge>,
) -> Result<ReceiptOutcome> {
    let is_adhoc_task = receipt.post_id == 0;
    let (current_version, adhoc_work_id): (i64, Option<String>) = if is_adhoc_task {
        let Some((ver, wid)) = query_opt(
            conn,
            "SELECT manifest_version, work_id FROM netdisk_bridge_tasks WHERE task_id = ?1 AND post_id = 0",
            params![receipt.task_id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )
        .ok()
        .flatten() else {
            return Ok(ReceiptOutcome::NotFound);
        };
        (ver, Some(wid))
    } else {
        let Some(ver) = query_opt(
            conn,
            "SELECT manifest_version FROM kemono_posts WHERE id = ?1",
            params![receipt.post_id],
            |r| r.get::<_, i64>(0),
        )?
        else {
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
    let work_id = if is_adhoc_task {
        None
    } else {
        work_id_for_post(conn, receipt.post_id)?
    };
    let covered = match work_id.as_deref() {
        Some(wid) => receipt_covered_resources(conn, wid, receipt.post_id, receipt, settles)?,
        None => Vec::new(),
    };
    let work_id_str = adhoc_work_id
        .as_deref()
        .or(work_id.as_deref())
        .unwrap_or("");
    let apply_settlement = |c: &Connection| -> Result<()> {
        if settles && !is_adhoc_task {
            match work_id.as_deref() {
                Some(wid) => settle_external_post(c, wid, receipt, &covered, &now)?,
                None => mark_external_post_settled(c, receipt, &now)?,
            }
        }
        Ok(())
    };

    let tx = ReceiptTx::begin(conn)?;
    let txc = tx.conn();
    let existing: Option<(String, i64, String)> = query_opt(
        txc,
        "SELECT result, settled, content_fingerprint FROM pawchive_external_receipts
             WHERE ((work_id != '' AND work_id = ?1) OR post_id = ?2)
               AND manifest_version = ?3 AND task_id = ?4",
        params![
            work_id_str,
            receipt.post_id,
            receipt.manifest_version,
            receipt.task_id
        ],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;

    let is_failed = receipt.result != "completed";
    let outcome = match existing {
        Some((stored_result, stored_settled, stored_fp)) => {
            if stored_result == receipt.result && stored_fp == fingerprint {
                if settles && stored_settled == 0 {
                    apply_settlement(txc)?;
                    txc.execute(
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
            } else if (stored_result == "completed" && is_failed)
                || (stored_settled == 1 && !settles)
            {
                ReceiptOutcome::Duplicate
            } else {
                txc.execute(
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
                apply_settlement(txc)?;
                receipt_outcome(stale, settles, false, is_failed, &reason)
            }
        }
        None => {
            txc.execute(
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
            apply_settlement(txc)?;
            receipt_outcome(stale, settles, false, is_failed, &reason)
        }
    };
    if !is_adhoc_task {
        let settings = get_pawchive_settings(txc)?;
        reassess_post(txc, receipt.post_id, &settings)?;
    }
    tx.commit()?;
    Ok(outcome)
}

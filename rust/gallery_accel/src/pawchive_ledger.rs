//! Pawchive durable acquisition ledger, subscriptions, settings, and evidence linking.

use super::*;

pub(super) const PAWCHIVE_LEDGER_VERSION: &str = "1";
pub(super) const PAWCHIVE_LEDGER_BATCH: i64 = 500;
pub(super) const PAWCHIVE_LEDGER_BATCHES_PER_CALL: usize = 16;
pub(super) const LEDGER_SEP: char = '\u{1f}';

pub(super) const HASH_SOURCE_SITE: &str = "source";
pub(super) const UNKNOWN_VERSION: &str = "unknown";
pub(super) const IDENTITY_BASIS_SOURCE_ID: &str = "source_id";
pub(super) const IDENTITY_BASIS_PATH: &str = "path";

pub(super) const VERSION_BASIS_SOURCE_DIGEST: &str = "source_digest";
pub(super) const VERSION_BASIS_STRONG_VALIDATOR: &str = "strong_validator";
pub(super) const VERSION_BASIS_WEAK_VALIDATOR: &str = "weak_validator";
pub(super) const VERSION_BASIS_LENGTH_ONLY: &str = "length_only";
pub(super) const VERSION_BASIS_UNKNOWN: &str = "unknown";

/// Length-prefixed digest of opaque key parts so embedded separators cannot collide.
pub(super) fn ledger_digest(prefix: &str, parts: &[&str]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&(parts.len() as u64).to_le_bytes());
    for part in parts {
        hasher.update(&(part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    format!("{prefix}_{}", hasher.finalize().to_hex())
}

pub fn work_id_for(site_id: &str, service: &str, creator_id: &str, post_id: &str) -> String {
    ledger_digest("w", &[site_id, service, creator_id, post_id])
}

pub fn resource_version_id_for(work_id: &str, resource_key: &str, version_key: &str) -> String {
    ledger_digest("rv", &[work_id, resource_key, version_key])
}

pub(super) fn is_weak_validator(value: &str) -> bool {
    value.len() >= 2 && value.as_bytes()[..2].eq_ignore_ascii_case(b"W/")
}

/// Derive `(version_key, version_basis)`. Only site-published digests or strong
/// validators become version keys; weak validators and lengths stay `"unknown"`.
pub(super) fn resource_version_evidence(
    expected_blake3: &str,
    hash_source: &str,
    resume_validator: &str,
    expected_length: Option<i64>,
) -> (String, &'static str) {
    let digest = expected_blake3.trim();
    if !digest.is_empty() && hash_source == HASH_SOURCE_SITE {
        return (digest.to_ascii_lowercase(), VERSION_BASIS_SOURCE_DIGEST);
    }
    if let Some(validator) = ResumeValidator::decode(resume_validator) {
        let value = validator.value.trim();
        if !value.is_empty() {
            if is_weak_validator(value) {
                return (UNKNOWN_VERSION.to_string(), VERSION_BASIS_WEAK_VALIDATOR);
            }
            if ResumeValidator::is_usable_value(value) {
                return (value.to_string(), VERSION_BASIS_STRONG_VALIDATOR);
            }
        }
        if validator.total_length > 0 {
            return (UNKNOWN_VERSION.to_string(), VERSION_BASIS_LENGTH_ONLY);
        }
    }
    if expected_length.unwrap_or(0) > 0 {
        return (UNKNOWN_VERSION.to_string(), VERSION_BASIS_LENGTH_ONLY);
    }
    (UNKNOWN_VERSION.to_string(), VERSION_BASIS_UNKNOWN)
}

pub(super) fn resource_identity_basis(source_identity: &str, remote_path: &str) -> &'static str {
    if source_identity == remote_path || source_identity == normalize_remote_path(remote_path) {
        IDENTITY_BASIS_PATH
    } else {
        IDENTITY_BASIS_SOURCE_ID
    }
}

pub(super) fn manifest_id_for(
    work_id: &str,
    fingerprint: &str,
    completeness: &str,
    source_revision: &str,
) -> String {
    ledger_digest("m", &[work_id, fingerprint, completeness, source_revision])
}

pub(super) fn acquisition_event_id_for(idempotency_key: &str) -> String {
    ledger_digest("e", &[idempotency_key])
}

pub(super) fn acquisition_idempotency_key(
    resource_version_id: &str,
    evidence_source: &str,
    publish_job_id: Option<i64>,
) -> String {
    let job = publish_job_id.map(|id| id.to_string()).unwrap_or_default();
    format!("{resource_version_id}{LEDGER_SEP}{evidence_source}{LEDGER_SEP}{job}")
}

pub(super) fn decision_id_for(work_id: &str, working_decision_id: i64) -> String {
    ledger_digest("d", &[work_id, "legacy", &working_decision_id.to_string()])
}

pub(super) fn ledger_fingerprint(members: &mut Vec<String>) -> String {
    members.sort();
    members.dedup();
    let borrowed: Vec<&str> = members.iter().map(String::as_str).collect();
    ledger_digest("mf", &borrowed)
}

pub(super) fn external_receipt_idempotency_key(resource_version_id: &str, task_id: &str) -> String {
    ledger_digest("acq", &["external_receipt", resource_version_id, task_id])
}

#[allow(clippy::too_many_arguments)]
pub(super) fn insert_acquisition_event(
    conn: &Connection,
    idempotency_key: &str,
    work_id: &str,
    resource_version_id: &str,
    attempt_id: &str,
    source: EvidenceSource,
    publish_job_id: Option<i64>,
    acquired_at: &str,
    historical_path: &str,
    now: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO pawchive_acquisition_events
             (event_id, idempotency_key, work_id, resource_version_id, attempt_id,
              evidence_source, evidence_strength, publish_job_id, acquired_at,
              historical_path, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(idempotency_key) DO UPDATE SET acquired_at = excluded.acquired_at",
        params![
            acquisition_event_id_for(idempotency_key),
            idempotency_key,
            work_id,
            resource_version_id,
            attempt_id,
            source.as_str(),
            if source.is_strong() {
                "strong"
            } else {
                "unproven"
            },
            publish_job_id,
            acquired_at,
            historical_path,
            now,
        ],
    )?;
    Ok(())
}

pub(super) fn record_external_receipt_acquisition(
    conn: &Connection,
    work_id: &str,
    receipt: &ExternalReceipt,
    covered: &[(String, String)],
    settles: bool,
    now: &str,
) -> Result<usize> {
    let source = if settles {
        EvidenceSource::ExternalReceipt
    } else {
        EvidenceSource::ObservedOnDisk
    };
    if covered.is_empty() {
        let marker = resource_version_id_for(work_id, "external_receipt", &receipt.task_id);
        insert_acquisition_event(
            conn,
            &external_receipt_idempotency_key(&marker, &receipt.task_id),
            work_id,
            &marker,
            "",
            source,
            None,
            now,
            "",
            now,
        )?;
        return Ok(1);
    }
    for (rvid, path) in covered {
        insert_acquisition_event(
            conn,
            &external_receipt_idempotency_key(rvid, &receipt.task_id),
            work_id,
            rvid,
            "",
            source,
            None,
            now,
            path,
            now,
        )?;
    }
    Ok(covered.len())
}

pub(super) fn receipt_covered_resources(
    conn: &Connection,
    work_id: &str,
    post_db_id: i64,
    receipt: &ExternalReceipt,
    settlements: bool,
) -> Result<Vec<(String, String)>> {
    let mut covered = Vec::new();
    if !settlements {
        return Ok(covered);
    }
    for path in &receipt.output_paths {
        let resource: Option<(String, String, String, String, Option<i64>)> = query_opt(
            conn,
            "SELECT source_identity, COALESCE(expected_blake3, ''), hash_source,
                        resume_validator, expected_length
                 FROM kemono_files
                 WHERE post_id = ?1 AND target_path = ?2 AND present_in_manifest = 1
                 ORDER BY id LIMIT 1",
            params![post_db_id, path],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        if let Some((resource_key, digest, hash_source, validator, length)) = resource {
            let (version_key, _) =
                resource_version_evidence(&digest, &hash_source, &validator, length);
            covered.push((
                resource_version_id_for(work_id, &resource_key, &version_key),
                path.clone(),
            ));
        }
    }
    let mut links: Vec<String> = query_opt(
        conn,
        "SELECT external_links FROM kemono_posts WHERE id = ?1",
        params![post_db_id],
        |r| r.get::<_, Option<String>>(0),
    )?
    .flatten()
    .as_deref()
    .and_then(|j| serde_json::from_str::<Vec<String>>(j).ok())
    .unwrap_or_default();
    if table_exists(conn, "netdisk_bridge_tasks")? {
        let selected: Option<String> = query_opt(
            conn,
            "SELECT links FROM netdisk_bridge_tasks
                 WHERE task_id=?1 AND bridge_id=?2 AND post_id=?3 AND manifest_version=?4",
            params![
                receipt.task_id,
                receipt.bridge_id,
                post_db_id,
                receipt.manifest_version
            ],
            |r| r.get(0),
        )?;
        match selected {
            Some(sel) => {
                let selected: Vec<String> = serde_json::from_str(&sel)?;
                links.retain(|l| selected.contains(l));
            }
            None => links.clear(),
        }
    }
    for link in links {
        let rvid = resource_version_id_for(work_id, &format!("external:{link}"), UNKNOWN_VERSION);
        covered.push((rvid, String::new()));
    }
    Ok(covered)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestCompleteness {
    Complete,
    Partial,
    Unknown,
    LegacyUnknown,
}

impl ManifestCompleteness {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Unknown => "unknown",
            Self::LegacyUnknown => "legacy_unknown",
        }
    }

    pub fn parse(stored: &str) -> Self {
        match stored {
            "complete" => Self::Complete,
            "partial" => Self::Partial,
            "legacy_unknown" => Self::LegacyUnknown,
            _ => Self::Unknown,
        }
    }

    pub fn may_replace_current(self) -> bool {
        matches!(self, Self::Complete)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceSource {
    PublishLedger,
    ReconcileRestore,
    ExternalReceipt,
    ObservedOnDisk,
    LegacyDirectoryRule,
}

impl EvidenceSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PublishLedger => "publish_ledger",
            Self::ReconcileRestore => "reconcile_restore",
            Self::ExternalReceipt => "external_receipt",
            Self::ObservedOnDisk => "observed_on_disk",
            Self::LegacyDirectoryRule => "legacy_directory_rule",
        }
    }

    pub fn is_strong(self) -> bool {
        matches!(
            self,
            Self::PublishLedger | Self::ReconcileRestore | Self::ExternalReceipt
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerMigrationProgress {
    pub posts_migrated: usize,
    pub works_high_water_mark: i64,
    pub works_ready: bool,
    pub decisions_high_water_mark: i64,
    pub decisions_ready: bool,
}

impl LedgerMigrationProgress {
    pub fn is_ready(&self) -> bool {
        self.works_ready && self.decisions_ready
    }
}

pub(super) struct LedgerMarker {
    pub(super) version: String,
    pub(super) high_water_mark: i64,
    pub(super) status: String,
}

pub(super) fn read_ledger_marker(conn: &Connection, name: &str) -> Result<Option<LedgerMarker>> {
    Ok(query_opt(
        conn,
        "SELECT version, high_water_mark, status FROM pawchive_ledger_migration WHERE name = ?1",
        params![name],
        |r| {
            Ok(LedgerMarker {
                version: r.get(0)?,
                high_water_mark: r.get(1)?,
                status: r.get(2)?,
            })
        },
    )?)
}

pub(super) fn write_ledger_marker(
    conn: &Connection,
    name: &str,
    high_water_mark: i64,
    status: &str,
    now: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO pawchive_ledger_migration
             (name, version, high_water_mark, status, note, updated_at)
         VALUES (?1, ?2, ?3, ?4, '', ?5)
         ON CONFLICT(name) DO UPDATE SET
             version = excluded.version, high_water_mark = excluded.high_water_mark,
             status = excluded.status, updated_at = excluded.updated_at",
        params![name, PAWCHIVE_LEDGER_VERSION, high_water_mark, status, now],
    )?;
    Ok(())
}

pub(super) fn work_id_for_post(conn: &Connection, post_db_id: i64) -> Result<Option<String>> {
    let row: Option<(String, String, String, String)> = query_opt(
        conn,
        "SELECT s.site_id, s.service, s.user_id, p.post_id
             FROM kemono_posts p
             JOIN kemono_subscriptions s ON s.id = p.subscription_id
             WHERE p.id = ?1",
        params![post_db_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    Ok(row.map(|(site, svc, creator, post)| work_id_for(&site, &svc, &creator, &post)))
}

pub(super) struct LedgerFileRow {
    pub(super) id: i64,
    pub(super) source_identity: String,
    pub(super) remote_path: String,
    pub(super) file_type: String,
    pub(super) expected_length: Option<i64>,
    pub(super) expected_blake3: String,
    pub(super) hash_source: String,
    pub(super) delivery_source: String,
    pub(super) integrity: String,
    pub(super) target_path: String,
    pub(super) publish_job_id: Option<i64>,
    pub(super) present_in_manifest: bool,
    pub(super) resume_validator: String,
    pub(super) acquired_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityMove {
    Moved { from: String, to: String },
    Unchanged,
    Conflict { occupied_by: i64 },
    NotFound,
}

pub(super) fn identity_move_allowed(
    conn: &Connection,
    file_id: i64,
    remote_path: &str,
    new_identity: &str,
) -> Result<Result<(), IdentityMove>> {
    let row: Option<(String, String)> = query_opt(
        conn,
        "SELECT source_identity, remote_path FROM kemono_files WHERE id = ?1",
        params![file_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let Some((source_identity, stored_path)) = row else {
        return Ok(Err(IdentityMove::NotFound));
    };
    let normalized = normalize_remote_path(remote_path);
    if source_identity != normalized
        || stored_path != normalized
        || new_identity.is_empty()
        || new_identity == normalized
    {
        return Ok(Err(IdentityMove::Unchanged));
    }
    let occupant: Option<i64> = query_opt(
        conn,
        "SELECT id FROM kemono_files
             WHERE post_id = (SELECT post_id FROM kemono_files WHERE id = ?1)
               AND source_identity = ?2",
        params![file_id, new_identity],
        |r| r.get(0),
    )?;
    if let Some(occupied_by) = occupant {
        return Ok(Err(IdentityMove::Conflict { occupied_by }));
    }
    Ok(Ok(()))
}

/// Shared helper to migrate one `resource_version_id` across versions, manifests,
/// decisions, optional selection members, and acquisition events (recomputing
/// idempotency keys and dropping duplicates).
fn rekey_resource_version(
    conn: &Connection,
    old_rvid: &str,
    new_rvid: &str,
    new_key: &str,
    identity_basis: Option<&str>,
    update_selection_members: bool,
) -> Result<()> {
    let dest_exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pawchive_resource_versions WHERE resource_version_id = ?1",
        params![new_rvid],
        |r| r.get(0),
    )?;
    if dest_exists == 0 {
        if let Some(basis) = identity_basis {
            conn.execute(
                "UPDATE pawchive_resource_versions
                 SET resource_version_id = ?1, resource_key = ?2, identity_basis = ?3
                 WHERE resource_version_id = ?4",
                params![new_rvid, new_key, basis, old_rvid],
            )?;
        } else {
            conn.execute(
                "UPDATE pawchive_resource_versions
                 SET resource_version_id = ?1, resource_key = ?2, raw_ref = ?2
                 WHERE resource_version_id = ?3",
                params![new_rvid, new_key, old_rvid],
            )?;
        }
    } else {
        conn.execute(
            "DELETE FROM pawchive_resource_versions WHERE resource_version_id = ?1",
            params![old_rvid],
        )?;
    }
    if old_rvid == new_rvid {
        return Ok(());
    }
    for table in ["pawchive_manifest_members", "pawchive_decision_members"] {
        conn.execute(
            &format!(
                "UPDATE OR IGNORE {table} SET resource_version_id = ?1 WHERE resource_version_id = ?2"
            ),
            params![new_rvid, old_rvid],
        )?;
        conn.execute(
            &format!("DELETE FROM {table} WHERE resource_version_id = ?1"),
            params![old_rvid],
        )?;
    }
    if update_selection_members {
        let _ = conn.execute(
            "UPDATE pawchive_selection_members SET resource_version_id = ?1 WHERE resource_version_id = ?2",
            params![new_rvid, old_rvid],
        );
    }
    let events = query_vec(
        conn,
        "SELECT event_id, evidence_source, publish_job_id
         FROM pawchive_acquisition_events WHERE resource_version_id = ?1",
        params![old_rvid],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        },
    )?;
    for (event_id, evidence_source, publish_job_id) in events {
        let new_idem = acquisition_idempotency_key(new_rvid, &evidence_source, publish_job_id);
        let dup: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pawchive_acquisition_events WHERE idempotency_key = ?1",
            params![new_idem],
            |r| r.get(0),
        )?;
        if dup > 0 {
            conn.execute(
                "DELETE FROM pawchive_acquisition_events WHERE event_id = ?1",
                params![event_id],
            )?;
        } else {
            conn.execute(
                "UPDATE pawchive_acquisition_events
                 SET resource_version_id = ?1, idempotency_key = ?2 WHERE event_id = ?3",
                params![new_rvid, new_idem, event_id],
            )?;
        }
    }
    Ok(())
}

pub(super) fn move_resource_identity_exec(
    conn: &Connection,
    file_id: i64,
    remote_path: &str,
    new_identity: &str,
) -> Result<IdentityMove> {
    if let Err(outcome) = identity_move_allowed(conn, file_id, remote_path, new_identity)? {
        return Ok(outcome);
    }
    let normalized = normalize_remote_path(remote_path);
    let work_id: Option<String> = query_opt(
        conn,
        "SELECT w.work_id FROM kemono_files f
         JOIN kemono_posts p ON p.id = f.post_id
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         JOIN pawchive_remote_works w
              ON w.site_id = s.site_id AND w.service = s.service
             AND w.creator_id = s.user_id AND w.post_id = p.post_id
         WHERE f.id = ?1",
        params![file_id],
        |r| r.get(0),
    )?;
    conn.execute(
        "UPDATE kemono_files SET source_identity = ?1, identity_basis = ?2, updated_at = ?3
         WHERE id = ?4",
        params![
            new_identity,
            IDENTITY_BASIS_SOURCE_ID,
            Utc::now().to_rfc3339(),
            file_id
        ],
    )?;
    if let Some(work_id) = work_id {
        let (blake3, hash_src, validator, length): (String, String, String, Option<i64>) = conn
            .query_row(
                "SELECT COALESCE(expected_blake3, ''), COALESCE(hash_source, ''),
                        COALESCE(resume_validator, ''), expected_length
                 FROM kemono_files WHERE id = ?1",
                params![file_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
        let (version_key, _) = resource_version_evidence(&blake3, &hash_src, &validator, length);
        let old_version = resource_version_id_for(&work_id, &normalized, &version_key);
        let new_version = resource_version_id_for(&work_id, new_identity, &version_key);
        rekey_resource_version(
            conn,
            &old_version,
            &new_version,
            new_identity,
            Some(IDENTITY_BASIS_SOURCE_ID),
            false,
        )?;
    }
    Ok(IdentityMove::Moved {
        from: normalized,
        to: new_identity.to_string(),
    })
}

pub fn move_resource_identity(
    conn: &Connection,
    file_id: i64,
    remote_path: &str,
    new_identity: &str,
) -> Result<IdentityMove> {
    if conn.is_autocommit() {
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        let res = move_resource_identity_exec(&tx, file_id, remote_path, new_identity)?;
        tx.commit()?;
        Ok(res)
    } else {
        move_resource_identity_exec(conn, file_id, remote_path, new_identity)
    }
}

pub fn materialize_work_ledger(conn: &Connection, post_db_id: i64) -> Result<Option<String>> {
    materialize_work_ledger_inner(conn, post_db_id, ManifestCompleteness::LegacyUnknown, false)
}

pub fn record_work_observation(
    conn: &Connection,
    post_db_id: i64,
    completeness: ManifestCompleteness,
) -> Result<Option<String>> {
    materialize_work_ledger_inner(conn, post_db_id, completeness, true)
}

pub(super) fn ledger_holds_observation(
    conn: &Connection,
    subscription_id: i64,
    work_id: &str,
    source_revision: &str,
    observation: Option<ManifestCompleteness>,
) -> Result<bool> {
    let bound: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pawchive_subscription_works
         WHERE subscription_id = ?1 AND work_id = ?2",
        params![subscription_id, work_id],
        |r| r.get(0),
    )?;
    if bound == 0 {
        return Ok(false);
    }
    let current: Option<(String, String)> = query_opt(
        conn,
        "SELECT source_revision, completeness FROM pawchive_work_manifests
             WHERE work_id = ?1 AND is_current = 1",
        params![work_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(current.is_some_and(|(rev, comp)| {
        rev == source_revision && observation.is_none_or(|w| comp == w.as_str())
    }))
}

pub(super) struct PostManifestSourceRow {
    pub(super) subscription_id: i64,
    pub(super) site_id: String,
    pub(super) service: String,
    pub(super) creator_id: String,
    pub(super) post_id: String,
    pub(super) title: Option<String>,
    pub(super) published_at: Option<String>,
    pub(super) edited_at: Option<String>,
    pub(super) content: Option<String>,
    pub(super) manifest_version: i64,
    pub(super) _stored_fingerprint: String,
    pub(super) external_links: Option<String>,
}

pub(super) fn materialize_work_ledger_inner(
    conn: &Connection,
    post_db_id: i64,
    completeness: ManifestCompleteness,
    gated: bool,
) -> Result<Option<String>> {
    let post: Option<PostManifestSourceRow> = conn
        .prepare_cached(
            "SELECT p.subscription_id, s.site_id, s.service, s.user_id, p.post_id, p.title,
                    p.published_at, p.edited_at, p.content, p.manifest_version,
                    p.manifest_fingerprint, p.external_links
             FROM kemono_posts p
             JOIN kemono_subscriptions s ON s.id = p.subscription_id
             WHERE p.id = ?1",
        )?
        .query_row(params![post_db_id], |r| {
            Ok(PostManifestSourceRow {
                subscription_id: r.get(0)?,
                site_id: r.get(1)?,
                service: r.get(2)?,
                creator_id: r.get(3)?,
                post_id: r.get(4)?,
                title: r.get(5)?,
                published_at: r.get(6)?,
                edited_at: r.get(7)?,
                content: r.get(8)?,
                manifest_version: r.get(9)?,
                _stored_fingerprint: r.get(10)?,
                external_links: r.get(11)?,
            })
        })
        .optional()?;
    let Some(p) = post else {
        return Ok(None);
    };
    let now = Utc::now().to_rfc3339();
    let work_id = work_id_for(&p.site_id, &p.service, &p.creator_id, &p.post_id);
    if gated
        && ledger_holds_observation(
            conn,
            p.subscription_id,
            &work_id,
            &p.manifest_version.to_string(),
            Some(completeness),
        )?
    {
        return Ok(Some(work_id));
    }

    let raw_metadata = serde_json::json!({
        "post_id": p.post_id,
        "title": p.title,
        "published_at": p.published_at,
        "edited_at": p.edited_at,
        "content": p.content,
    })
    .to_string();
    let stored: Option<(String, i64)> = query_opt(
        conn,
        "SELECT raw_metadata, metadata_revision FROM pawchive_remote_works WHERE work_id = ?1",
        params![work_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    match stored {
        None => {
            conn.execute(
                "INSERT INTO pawchive_remote_works
                     (work_id, site_id, service, creator_id, post_id, raw_metadata,
                      metadata_revision, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?7)",
                params![
                    work_id,
                    p.site_id,
                    p.service,
                    p.creator_id,
                    p.post_id,
                    raw_metadata,
                    now
                ],
            )?;
        }
        Some((prev, rev)) if prev != raw_metadata => {
            conn.execute(
                "UPDATE pawchive_remote_works
                 SET raw_metadata = ?1, metadata_revision = ?2, updated_at = ?3 WHERE work_id = ?4",
                params![raw_metadata, rev + 1, now, work_id],
            )?;
        }
        Some(_) => {}
    }

    conn.execute(
        "INSERT INTO pawchive_subscription_works
             (subscription_id, work_id, discovery_state, created_at, updated_at)
         VALUES (?1, ?2, 'discovered', ?3, ?3)
         ON CONFLICT(subscription_id, work_id) DO UPDATE SET updated_at = excluded.updated_at",
        params![p.subscription_id, work_id, now],
    )?;

    let files: Vec<LedgerFileRow> = conn
        .prepare_cached(
            "SELECT id, source_identity, remote_path, file_type, expected_length,
                    COALESCE(expected_blake3, ''), hash_source, delivery_source, integrity,
                    target_path, publish_job_id, present_in_manifest, resume_validator,
                    COALESCE(NULLIF(verified_at, ''), updated_at)
             FROM kemono_files WHERE post_id = ?1 ORDER BY id",
        )?
        .query_map(params![post_db_id], |r| {
            Ok(LedgerFileRow {
                id: r.get(0)?,
                source_identity: r.get(1)?,
                remote_path: r.get(2)?,
                file_type: r.get(3)?,
                expected_length: r.get(4)?,
                expected_blake3: r.get(5)?,
                hash_source: r.get(6)?,
                delivery_source: r.get(7)?,
                integrity: r.get(8)?,
                target_path: r.get(9)?,
                publish_job_id: r.get(10)?,
                present_in_manifest: r.get::<_, i64>(11)? != 0,
                resume_validator: r.get(12)?,
                acquired_at: r.get(13)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut members = Vec::new();
    {
        let mut rv_stmt = conn.prepare_cached(
            "INSERT INTO pawchive_resource_versions
                 (resource_version_id, work_id, resource_key, version_key, identity_basis,
                  version_basis, raw_ref, file_type, digest, digest_source, length,
                  validator, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(work_id, resource_key, version_key) DO UPDATE SET
                 raw_ref = excluded.raw_ref, file_type = excluded.file_type,
                 length = COALESCE(excluded.length, pawchive_resource_versions.length),
                 validator = CASE WHEN excluded.validator != '' THEN excluded.validator
                                  ELSE pawchive_resource_versions.validator END,
                 digest = CASE WHEN pawchive_resource_versions.digest = '' THEN excluded.digest
                               ELSE pawchive_resource_versions.digest END,
                 digest_source = CASE WHEN pawchive_resource_versions.digest_source = ''
                                      THEN excluded.digest_source
                                      ELSE pawchive_resource_versions.digest_source END",
        )?;
        let mut acq_stmt = conn.prepare_cached(
            "INSERT INTO pawchive_acquisition_events
                 (event_id, idempotency_key, work_id, resource_version_id, attempt_id,
                  evidence_source, evidence_strength, publish_job_id, acquired_at,
                  historical_path, created_at)
             VALUES (?1, ?2, ?3, ?4, '', ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(idempotency_key) DO NOTHING",
        )?;
        for file in &files {
            let identity_basis = resource_identity_basis(&file.source_identity, &file.remote_path);
            let (version_key, version_basis) = resource_version_evidence(
                &file.expected_blake3,
                &file.hash_source,
                &file.resume_validator,
                file.expected_length,
            );
            let rvid = resource_version_id_for(&work_id, &file.source_identity, &version_key);
            rv_stmt.execute(params![
                rvid,
                work_id,
                file.source_identity,
                version_key,
                identity_basis,
                version_basis,
                file.remote_path,
                file.file_type,
                file.expected_blake3,
                file.hash_source,
                file.expected_length,
                file.resume_validator,
                now
            ])?;
            let evidence = match file.delivery_source.as_str() {
                "download" if file.integrity == "verified" && file.publish_job_id.is_some() => {
                    Some(EvidenceSource::PublishLedger)
                }
                "download" if file.integrity == "verified" => Some(EvidenceSource::ObservedOnDisk),
                "present" => Some(EvidenceSource::ObservedOnDisk),
                "legacy" => Some(EvidenceSource::LegacyDirectoryRule),
                _ => None,
            };
            if let Some(ev) = evidence {
                let key = acquisition_idempotency_key(&rvid, ev.as_str(), file.publish_job_id);
                acq_stmt.execute(params![
                    acquisition_event_id_for(&key),
                    key,
                    work_id,
                    rvid,
                    ev.as_str(),
                    if ev.is_strong() { "strong" } else { "unproven" },
                    file.publish_job_id,
                    file.acquired_at,
                    file.target_path,
                    now
                ])?;
            }
            if file.present_in_manifest {
                members.push(format!("{rvid}{LEDGER_SEP}direct"));
            }
            let _ = file.id;
        }
    }

    let links: Vec<String> = p
        .external_links
        .as_deref()
        .and_then(|j| serde_json::from_str::<Vec<String>>(j).ok())
        .unwrap_or_default();
    if !links.is_empty() {
        let mut ext_stmt = conn.prepare_cached(
            "INSERT INTO pawchive_resource_versions
                 (resource_version_id, work_id, resource_key, version_key, identity_basis,
                  version_basis, raw_ref, file_type, digest, digest_source, length,
                  validator, created_at)
             VALUES (?1, ?2, ?3, 'unknown', 'external_link', 'unknown', ?3, 'external',
                     '', '', NULL, '', ?4)
             ON CONFLICT(work_id, resource_key, version_key) DO UPDATE SET raw_ref = excluded.raw_ref",
        )?;
        for link in links {
            let key = format!("external:{link}");
            let rvid = resource_version_id_for(&work_id, &key, "unknown");
            ext_stmt.execute(params![rvid, work_id, key, now])?;
            members.push(format!("{rvid}{LEDGER_SEP}external"));
        }
    }

    let fingerprint = ledger_fingerprint(&mut members);
    let manifest_id = manifest_id_for(
        &work_id,
        &fingerprint,
        completeness.as_str(),
        &p.manifest_version.to_string(),
    );
    conn.prepare_cached(
        "INSERT INTO pawchive_work_manifests
             (manifest_id, work_id, member_fingerprint, completeness, source_revision,
              observed_at, is_current)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)
         ON CONFLICT(manifest_id) DO UPDATE SET observed_at = excluded.observed_at",
    )?
    .execute(params![
        manifest_id,
        work_id,
        fingerprint,
        completeness.as_str(),
        p.manifest_version.to_string(),
        now
    ])?;
    {
        let mut mem_stmt = conn.prepare_cached(
            "INSERT INTO pawchive_manifest_members (manifest_id, resource_version_id, required_role)
             VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
        )?;
        for member in &members {
            let (rvid, role) = member.split_once(LEDGER_SEP).unwrap_or((member, "direct"));
            mem_stmt.execute(params![manifest_id, rvid, role])?;
        }
    }
    set_current_manifest(conn, &work_id, &manifest_id, completeness)?;
    materialize_legacy_decisions(conn, post_db_id, &work_id)?;
    Ok(Some(work_id))
}

pub(super) fn set_current_manifest(
    conn: &Connection,
    work_id: &str,
    manifest_id: &str,
    completeness: ManifestCompleteness,
) -> Result<()> {
    let current_is_complete: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pawchive_work_manifests
         WHERE work_id = ?1 AND is_current = 1 AND completeness = 'complete'",
        params![work_id],
        |r| r.get(0),
    )?;
    if current_is_complete > 0 && !completeness.may_replace_current() {
        return Ok(());
    }
    conn.execute(
        "UPDATE pawchive_work_manifests SET is_current = 0
         WHERE work_id = ?1 AND is_current = 1 AND manifest_id != ?2",
        params![work_id, manifest_id],
    )?;
    conn.execute(
        "UPDATE pawchive_work_manifests SET is_current = 1 WHERE manifest_id = ?1",
        params![manifest_id],
    )?;
    Ok(())
}

pub(super) fn materialize_legacy_decisions(
    conn: &Connection,
    post_db_id: i64,
    work_id: &str,
) -> Result<usize> {
    if !table_exists(conn, "pawchive_post_decisions")? {
        return Ok(0);
    }
    let rows: Vec<(i64, i64, String, String, String, String)> = query_vec(
        conn,
        "SELECT id, manifest_version, action, reason, bound_path, created_at
             FROM pawchive_post_decisions WHERE post_id = ?1 ORDER BY id",
        params![post_db_id],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        },
    )?;
    let mut copied = 0;
    for (legacy_id, manifest_version, action, reason, bound_path, created_at) in rows {
        copied += conn.execute(
            "INSERT INTO pawchive_user_decisions
                 (decision_id, work_id, action, scope_kind, manifest_id, manifest_version,
                  reason, bound_path, legacy_post_id, legacy_decision_id, created_at, revoked_by)
             VALUES (?1, ?2, ?3, 'legacy_unknown', '', ?4, ?5, ?6, ?7, ?8, ?9, '')
             ON CONFLICT DO NOTHING",
            params![
                decision_id_for(work_id, legacy_id),
                work_id,
                action,
                manifest_version,
                reason,
                bound_path,
                post_db_id,
                legacy_id,
                created_at
            ],
        )?;
    }
    Ok(copied)
}

fn advance_ledger_watermark<T>(
    conn: &Connection,
    name: &str,
    table: &str,
    now: &str,
    mut fetch_batch: impl FnMut(&Connection, i64) -> Result<Vec<T>>,
    id_of: impl Fn(&T) -> i64,
    mut apply_item: impl FnMut(&Connection, &T) -> Result<()>,
) -> Result<(i64, bool, usize)> {
    let stored = read_ledger_marker(conn, name)?;
    let mut mark = stored.as_ref().map_or(0, |m| m.high_water_mark);
    let mut processed = 0usize;
    for _ in 0..PAWCHIVE_LEDGER_BATCHES_PER_CALL {
        let batch = fetch_batch(conn, mark)?;
        let Some(last_id) = batch.last().map(&id_of) else {
            break;
        };
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        for item in &batch {
            apply_item(&tx, item)?;
        }
        processed += batch.len();
        mark = last_id;
        write_ledger_marker(&tx, name, mark, "running", now)?;
        tx.commit()?;
    }
    let ready = conn.query_row(
        &format!("SELECT COUNT(*) FROM {table} WHERE id > ?1"),
        params![mark],
        |r| r.get::<_, i64>(0),
    )? == 0;
    let status = if ready { "ready" } else { "running" };
    let unchanged = stored.as_ref().is_some_and(|m| {
        m.version == PAWCHIVE_LEDGER_VERSION && m.high_water_mark == mark && m.status == status
    });
    if !unchanged {
        write_ledger_marker(conn, name, mark, status, now)?;
    }
    Ok((mark, ready, processed))
}

pub fn migrate_pawchive_ledger(conn: &Connection) -> Result<LedgerMigrationProgress> {
    let now = Utc::now().to_rfc3339();
    let (works_high_water_mark, works_ready, posts_migrated) = advance_ledger_watermark(
        conn,
        "works",
        "kemono_posts",
        &now,
        |c, mark| {
            let mut stmt =
                c.prepare_cached("SELECT id FROM kemono_posts WHERE id > ?1 ORDER BY id LIMIT ?2")?;
            let ids = stmt
                .query_map(params![mark, PAWCHIVE_LEDGER_BATCH], |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(ids)
        },
        |&id| id,
        |tx, &id| {
            materialize_work_ledger(tx, id)?;
            Ok(())
        },
    )?;
    let (decisions_high_water_mark, decisions_ready, _) = advance_ledger_watermark(
        conn,
        "decisions",
        "pawchive_post_decisions",
        &now,
        |c, mark| {
            let mut stmt = c.prepare_cached(
                "SELECT id, post_id FROM pawchive_post_decisions WHERE id > ?1 ORDER BY id LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![mark, PAWCHIVE_LEDGER_BATCH], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        },
        |&(id, _)| id,
        |tx, &(_, post_db_id)| {
            if let Some(work_id) = work_id_for_post(tx, post_db_id)? {
                materialize_legacy_decisions(tx, post_db_id, &work_id)?;
            }
            Ok(())
        },
    )?;
    Ok(LedgerMigrationProgress {
        posts_migrated,
        works_high_water_mark,
        works_ready,
        decisions_high_water_mark,
        decisions_ready,
    })
}

pub(super) const PAWCHIVE_PATH_NORM_MIGRATION_KEY: &str = "pawchive_path_normalization_migration";
pub(super) const PAWCHIVE_PATH_NORM_MIGRATION_VERSION: &str = "1";

pub fn migrate_resource_versions_for_path_normalization(conn: &Connection) -> Result<usize> {
    let has_settings = table_exists(conn, "app_settings")?;
    if has_settings
        && get_app_setting(conn, PAWCHIVE_PATH_NORM_MIGRATION_KEY)?.as_deref()
            == Some(PAWCHIVE_PATH_NORM_MIGRATION_VERSION)
    {
        return Ok(0);
    }

    let mut checked_rows = 0usize;
    let unnorm_rvs: Vec<(String, String, String, String)> = query_vec(
        conn,
        "SELECT resource_version_id, work_id, resource_key, version_key
             FROM pawchive_resource_versions WHERE identity_basis = 'path'",
        [],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        },
    )?
    .into_iter()
    .inspect(|_| checked_rows += 1)
    .filter(|(_, _, k, _)| normalize_remote_path(k) != *k)
    .collect();

    let unnorm_files: Vec<(i64, String, String, String)> = query_vec(
        conn,
        "SELECT id, source_identity, remote_path, identity_basis FROM kemono_files",
        [],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        },
    )?
    .into_iter()
    .inspect(|_| checked_rows += 1)
    .filter(|(_, src, rem, basis)| {
        normalize_remote_path(rem) != *rem
            || (basis == "path" && normalize_remote_path(src) != *src)
    })
    .collect();

    if unnorm_rvs.is_empty() && unnorm_files.is_empty() {
        if checked_rows > 0 && has_settings && !conn.is_readonly(rusqlite::MAIN_DB).unwrap_or(false)
        {
            set_app_setting(
                conn,
                PAWCHIVE_PATH_NORM_MIGRATION_KEY,
                PAWCHIVE_PATH_NORM_MIGRATION_VERSION,
            )?;
        }
        return Ok(0);
    }

    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let mut migrated = 0;
    for (old_rvid, work_id, resource_key, version_key) in unnorm_rvs {
        let norm_key = normalize_remote_path(&resource_key);
        let new_rvid = resource_version_id_for(&work_id, &norm_key, &version_key);
        if new_rvid == old_rvid {
            continue;
        }
        rekey_resource_version(&tx, &old_rvid, &new_rvid, &norm_key, None, true)?;
        migrated += 1;
    }
    for (file_id, source_identity, remote_path, identity_basis) in unnorm_files {
        let norm_remote = normalize_remote_path(&remote_path);
        let norm_source = if identity_basis == "path" {
            normalize_remote_path(&source_identity)
        } else {
            source_identity
        };
        let dup: Option<i64> = query_opt(
            &tx,
            "SELECT id FROM kemono_files
                 WHERE post_id = (SELECT post_id FROM kemono_files WHERE id = ?1)
                   AND source_identity = ?2 AND id != ?1",
            params![file_id, norm_source],
            |r| r.get(0),
        )?;
        if dup.is_some() {
            tx.execute("DELETE FROM kemono_files WHERE id = ?1", params![file_id])?;
        } else {
            tx.execute(
                "UPDATE kemono_files SET remote_path = ?1, source_identity = ?2 WHERE id = ?3",
                params![norm_remote, norm_source, file_id],
            )?;
        }
        migrated += 1;
    }
    if has_settings {
        set_app_setting(
            &tx,
            PAWCHIVE_PATH_NORM_MIGRATION_KEY,
            PAWCHIVE_PATH_NORM_MIGRATION_VERSION,
        )?;
    }
    tx.commit()?;
    Ok(migrated)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DayCoverage {
    pub day: String,
    pub total_posts: usize,
    pub downloaded_posts: usize,
    pub confirmed_posts: usize,
    pub not_required_posts: usize,
}

impl DayCoverage {
    pub fn missing_posts(&self) -> usize {
        self.total_posts
            .saturating_sub(self.downloaded_posts + self.not_required_posts)
    }

    pub fn complete(&self) -> bool {
        self.total_posts > 0 && self.missing_posts() == 0
    }
}

pub(super) fn backfill_subscription_profile_links(conn: &Connection) -> Result<()> {
    if !table_exists(conn, "artist_profile_links")? {
        return Ok(());
    }
    let rows = query_vec(
        conn,
        "SELECT artist_id, service, service || '/user/' || user_id
         FROM kemono_subscriptions WHERE artist_id IS NOT NULL",
        [],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        },
    )?;
    for (artist_id, service, creator_path) in rows {
        let _ = crate::artist_profile_links::create_artist_profile_link(
            conn,
            artist_id,
            "subscription",
            &service,
            &format!("https://pawchive.pw/{creator_path}"),
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionMode {
    Manual,
    Auto,
}

impl SubscriptionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
        }
    }

    pub fn is_auto(self) -> bool {
        matches!(self, Self::Auto)
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            _ => Self::Manual,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubscriptionRecord {
    pub id: i64,
    pub site_id: String,
    pub service: String,
    pub user_id: String,
    pub artist_id: Option<i64>,
    pub artist_name: Option<String>,
    pub target_dir: String,
    pub enabled: bool,
    #[serde(default = "default_subscription_mode")]
    pub mode: SubscriptionMode,
    pub since_date: Option<String>,
    pub check_interval_hours: i64,
    pub discovery_offset: i64,
    #[serde(default)]
    pub discovery_complete: bool,
    pub last_discovery_at: Option<String>,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub coverage: Vec<DayCoverage>,
}

pub(super) fn default_subscription_mode() -> SubscriptionMode {
    SubscriptionMode::Manual
}

const SUBSCRIPTION_SELECT_SQL: &str =
    "SELECT s.id, s.site_id, s.service, s.user_id, s.artist_id, a.name, s.target_dir, s.enabled,
            s.mode, s.since_date, s.check_interval_hours, s.discovery_offset,
            s.discovery_complete, s.last_discovery_at, s.last_error, s.created_at, s.updated_at
     FROM kemono_subscriptions s
     LEFT JOIN artists a ON a.id = s.artist_id";

fn map_subscription_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SubscriptionRecord> {
    Ok(SubscriptionRecord {
        id: r.get(0)?,
        site_id: r.get(1)?,
        service: r.get(2)?,
        user_id: r.get(3)?,
        artist_id: r.get(4)?,
        artist_name: r.get(5)?,
        target_dir: r.get(6)?,
        enabled: r.get::<_, i64>(7)? != 0,
        mode: SubscriptionMode::parse(&r.get::<_, String>(8)?),
        since_date: r.get(9)?,
        check_interval_hours: r.get(10)?,
        discovery_offset: r.get(11)?,
        discovery_complete: r.get::<_, i64>(12)? != 0,
        last_discovery_at: r.get(13)?,
        last_error: r.get(14)?,
        created_at: r.get(15)?,
        updated_at: r.get(16)?,
        coverage: Vec::new(),
    })
}

pub(super) fn read_subscription_coverage(
    conn: &Connection,
    subscription_id: i64,
) -> Result<Vec<DayCoverage>> {
    let post_day = post_day_sql("p", post_source_date_column(conn));
    query_vec(
        conn,
        &format!(
            "SELECT {post_day} AS day,
                    COUNT(p.id),
                    SUM(CASE WHEN p.assessment_state IN ('verified', 'confirmed', 'ignored') THEN 1 ELSE 0 END),
                    SUM(CASE WHEN p.assessment_state IN ('confirmed', 'ignored') THEN 1 ELSE 0 END),
                    SUM(CASE WHEN p.assessment_state = 'not_required' THEN 1 ELSE 0 END)
             FROM kemono_posts p
             JOIN kemono_subscriptions s ON s.id = p.subscription_id
             WHERE p.subscription_id = ?1
               AND (s.since_date IS NULL OR s.since_date = '' OR {post_day} >= s.since_date)
             GROUP BY day ORDER BY day DESC"
        ),
        params![subscription_id],
        |r| {
            Ok(DayCoverage {
                day: r.get(0)?,
                total_posts: r.get::<_, i64>(1)? as usize,
                downloaded_posts: r.get::<_, Option<i64>>(2)?.unwrap_or(0) as usize,
                confirmed_posts: r.get::<_, Option<i64>>(3)?.unwrap_or(0) as usize,
                not_required_posts: r.get::<_, Option<i64>>(4)?.unwrap_or(0) as usize,
            })
        },
    )
}

pub(super) fn refresh_subscription_coverage(
    conn: &Connection,
    subscription_id: i64,
) -> Result<Vec<DayCoverage>> {
    let rows = read_subscription_coverage(conn, subscription_id)?;
    if rows.is_empty() {
        return Ok(rows);
    }
    let now = Utc::now().to_rfc3339();
    let tx = crate::db::begin_immediate_tx(conn)?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO kemono_download_coverage (subscription_id, day, status, checked_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(subscription_id, day) DO UPDATE SET
                 status = excluded.status, checked_at = excluded.checked_at
             WHERE kemono_download_coverage.status != excluded.status",
        )?;
        for cov in &rows {
            let status = if cov.complete() {
                "complete"
            } else {
                "pending"
            };
            stmt.execute(params![subscription_id, cov.day, status, now])?;
        }
    }
    tx.commit()?;
    Ok(rows)
}

pub fn pending_coverage_days(conn: &Connection, subscription_id: i64) -> Result<Vec<DayCoverage>> {
    let mut coverage = read_subscription_coverage(conn, subscription_id)?;
    coverage.retain(|d| !d.complete());
    coverage.reverse();
    Ok(coverage)
}

pub fn pending_coverage_day_count(conn: &Connection, subscription_id: i64) -> Result<usize> {
    let post_day = post_day_sql("p", post_source_date_column(conn));
    let count: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM (
                 SELECT {post_day} AS day,
                        COUNT(p.id) AS total_posts,
                        SUM(CASE WHEN p.assessment_state IN ('verified', 'confirmed', 'ignored', 'not_required')
                                 THEN 1 ELSE 0 END) AS resolved_posts
                 FROM kemono_posts p
                 JOIN kemono_subscriptions s ON s.id = p.subscription_id
                 WHERE p.subscription_id = ?1
                   AND (s.since_date IS NULL OR s.since_date = '' OR {post_day} >= s.since_date)
                 GROUP BY day
                 HAVING total_posts > 0 AND COALESCE(resolved_posts, 0) < total_posts
             )"
        ),
        params![subscription_id],
        |r| r.get(0),
    )?;
    Ok(count.max(0) as usize)
}

pub const PAWCHIVE_EVENT_PAGE: i64 = 50;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PawchiveEvent {
    pub id: i64,
    pub created_at: String,
    pub level: String,
    pub kind: String,
    pub subscription_id: Option<i64>,
    pub artist_name: String,
    pub message: String,
    pub detail: String,
}

pub fn record_pawchive_event(
    conn: &Connection,
    level: &str,
    kind: &str,
    subscription_id: Option<i64>,
    artist_name: &str,
    message: &str,
    detail: &str,
) {
    let _ = conn.execute(
        "INSERT INTO pawchive_events
             (created_at, level, kind, subscription_id, artist_name, message, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            Utc::now().to_rfc3339(),
            level,
            kind,
            subscription_id,
            artist_name,
            message,
            detail
        ],
    );
    let who = if artist_name.is_empty() {
        String::new()
    } else {
        format!(" {artist_name}")
    };
    let why = if detail.is_empty() {
        String::new()
    } else {
        format!(" ({detail})")
    };
    let line = format!("pawchive[{kind}]{who}: {message}{why}");
    let log_level = if level.eq_ignore_ascii_case("error")
        && kind == "download"
        && detail.starts_with("not_found:")
    {
        "WARN".to_string()
    } else {
        match level {
            "error" | "ERROR" => "ERROR".to_string(),
            "warn" | "WARN" | "warning" | "WARNING" => "WARN".to_string(),
            "info" | "INFO" => "INFO".to_string(),
            other => other.to_ascii_uppercase(),
        }
    };
    crate::logging::log_event(&log_level, &line);
}

pub fn list_pawchive_events(conn: &Connection, limit: Option<i64>) -> Result<Vec<PawchiveEvent>> {
    query_vec(
        conn,
        "SELECT id, created_at, level, kind, subscription_id, artist_name, message, detail
         FROM pawchive_events ORDER BY id DESC LIMIT ?1",
        params![limit.unwrap_or(PAWCHIVE_EVENT_PAGE).max(1)],
        |r| {
            Ok(PawchiveEvent {
                id: r.get(0)?,
                created_at: r.get(1)?,
                level: r.get(2)?,
                kind: r.get(3)?,
                subscription_id: r.get(4)?,
                artist_name: r.get(5)?,
                message: r.get(6)?,
                detail: r.get(7)?,
            })
        },
    )
}

pub fn coverage_gap_summary(days: &[DayCoverage]) -> String {
    days.iter()
        .rev()
        .filter(|d| !d.day.trim().is_empty())
        .take(3)
        .map(|d| format!("{} 缺 {} 个", d.day, d.missing_posts()))
        .collect::<Vec<_>>()
        .join("，")
}

pub fn upsert_subscription(
    conn: &Connection,
    service: &str,
    user_id: &str,
    artist_id: Option<i64>,
    target_dir: &str,
    since_date: Option<&str>,
) -> Result<i64> {
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO kemono_subscriptions (
            site_id, service, user_id, artist_id, target_dir, enabled,
            since_date, check_interval_hours, created_at, updated_at
        ) VALUES ('pawchive', ?1, ?2, ?3, ?4, 0, ?5, 6, ?6, ?6)
        ON CONFLICT(site_id, service, user_id) DO UPDATE SET
            artist_id = excluded.artist_id, target_dir = excluded.target_dir,
            since_date = excluded.since_date, updated_at = excluded.updated_at;",
        params![service, user_id, artist_id, target_dir, since_date, now],
    )?;
    Ok(conn.query_row(
        "SELECT id FROM kemono_subscriptions WHERE site_id='pawchive' AND service=?1 AND user_id=?2",
        params![service, user_id],
        |r| r.get(0),
    )?)
}

pub fn get_subscription(conn: &Connection, id: i64) -> Result<Option<SubscriptionRecord>> {
    let Some(mut record) = query_opt(
        conn,
        &format!("{SUBSCRIPTION_SELECT_SQL} WHERE s.id = ?1"),
        params![id],
        map_subscription_row,
    )?
    else {
        return Ok(None);
    };
    record.coverage = read_subscription_coverage(conn, record.id).unwrap_or_default();
    Ok(Some(record))
}

pub fn list_subscriptions(conn: &Connection) -> Result<Vec<SubscriptionRecord>> {
    let mut rows = query_vec(
        conn,
        &format!("{SUBSCRIPTION_SELECT_SQL} ORDER BY s.id ASC"),
        [],
        map_subscription_row,
    )?;
    for record in &mut rows {
        record.coverage = read_subscription_coverage(conn, record.id).unwrap_or_default();
    }
    Ok(rows)
}

pub fn delete_subscription(conn: &Connection, id: i64) -> Result<bool> {
    let Some(creator): Option<(Option<i64>, String, String)> = query_opt(
        conn,
        "SELECT artist_id, service, service || '/user/' || user_id
             FROM kemono_subscriptions WHERE id = ?1",
        params![id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?
    else {
        return Ok(false);
    };
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let mut last_post_id = 0i64;
    loop {
        let batch: Vec<i64> = tx
            .prepare(
                "SELECT id FROM kemono_posts WHERE subscription_id = ?1 AND id > ?2 ORDER BY id ASC LIMIT 500",
            )?
            .query_map(params![id, last_post_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let Some(&last_id) = batch.last() else {
            break;
        };
        for post_db_id in &batch {
            materialize_work_ledger(&tx, *post_db_id)?;
        }
        last_post_id = last_id;
    }
    tx.execute(
        "UPDATE pawchive_external_receipts
         SET work_id = (
             SELECT w.work_id FROM kemono_posts p
             JOIN kemono_subscriptions s ON s.id = p.subscription_id
             JOIN pawchive_remote_works w
               ON w.site_id = s.site_id AND w.service = s.service
              AND w.creator_id = s.user_id AND w.post_id = p.post_id
             WHERE p.id = pawchive_external_receipts.post_id
         )
         WHERE post_id IN (SELECT id FROM kemono_posts WHERE subscription_id = ?1) AND work_id = ''",
        params![id],
    )?;
    tx.execute(
        "DELETE FROM pawchive_subscription_works WHERE subscription_id = ?1",
        params![id],
    )?;
    let rows = tx.execute(
        "DELETE FROM kemono_subscriptions WHERE id = ?1",
        params![id],
    )?;
    if rows > 0 {
        if let (Some(artist_id), service, creator_path) = creator {
            let _ = tx.execute(
                "DELETE FROM artist_profile_links
                 WHERE artist_id = ?1 AND kind = 'subscription'
                   AND (instr(url, ?2) > 0 OR platform = ?3)",
                params![artist_id, creator_path, service],
            );
        }
    }
    tx.commit()?;
    Ok(rows > 0)
}

pub fn toggle_subscription(conn: &Connection, id: i64, enabled: bool) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE kemono_subscriptions SET enabled = ?1, updated_at = ?2 WHERE id = ?3",
        params![enabled as i64, Utc::now().to_rfc3339(), id],
    )? > 0)
}

pub fn set_subscription_mode(conn: &Connection, id: i64, mode: SubscriptionMode) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE kemono_subscriptions SET mode = ?1, updated_at = ?2 WHERE id = ?3",
        params![mode.as_str(), Utc::now().to_rfc3339(), id],
    )? > 0)
}

pub const PAWCHIVE_SETTINGS_KEY: &str = "pawchive_settings_v1";

pub(super) const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PawchiveSettings {
    pub enabled: bool,
    #[serde(alias = "jdownloader_watch")]
    pub auto_netdisk: bool,
    pub auto_ingest: bool,
    pub interval_hours: u32,
    pub download_images: bool,
    pub download_videos: bool,
    pub download_audio: bool,
    pub download_archives: bool,
    pub download_others: bool,
    #[serde(default = "default_true")]
    pub download_content: bool,
    #[serde(default = "default_true")]
    pub download_links: bool,
    pub folder_template: String,
    pub image_template: String,
    pub attachment_template: String,
}

impl Default for PawchiveSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_netdisk: true,
            auto_ingest: false,
            interval_hours: 6,
            download_images: true,
            download_videos: true,
            download_audio: true,
            download_archives: false,
            download_others: false,
            download_content: true,
            download_links: true,
            folder_template: "{user}/{date} {title}/".to_string(),
            image_template: "{date} {index}.{ext}".to_string(),
            attachment_template: "{date} {name}".to_string(),
        }
    }
}

pub fn get_pawchive_settings(conn: &Connection) -> Result<PawchiveSettings> {
    load_json_setting(conn, PAWCHIVE_SETTINGS_KEY)
}

pub fn save_pawchive_settings(conn: &Connection, settings: &PawchiveSettings) -> Result<()> {
    save_json_setting(conn, PAWCHIVE_SETTINGS_KEY, settings)?;
    let _ = reassess_all_posts(conn);
    Ok(())
}

fn resolve_subscription_path(raw: &str, roots: &MediaRoots, label: &str) -> Result<String> {
    let trimmed = raw.trim();
    let p = PathBuf::from(trimmed);
    let addressed = p.is_absolute() || trimmed.starts_with('/') || trimmed.starts_with('\\');
    if addressed {
        if trimmed.split(['/', '\\']).any(|part| part == "..") {
            return Err(anyhow!("invalid {label}: {raw}"));
        }
        Ok(trimmed.to_string())
    } else {
        if !p
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return Err(anyhow!("invalid {label}: {raw}"));
        }
        Ok(roots
            .real_paths
            .first()
            .or(roots.roots.first())
            .map(|r| {
                PathBuf::from(r)
                    .join(trimmed)
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .unwrap_or_else(|| trimmed.to_string()))
    }
}

pub fn add_subscription_from_url(
    conn: &Connection,
    url: &str,
    target_dir: Option<&str>,
    since_date: Option<&str>,
    roots: &MediaRoots,
) -> Result<SubscriptionRecord> {
    add_subscription_from_url_with_parent(conn, url, target_dir, None, since_date, roots)
}

pub fn add_subscription_from_url_with_parent(
    conn: &Connection,
    url: &str,
    target_dir: Option<&str>,
    parent_dir: Option<&str>,
    since_date: Option<&str>,
    roots: &MediaRoots,
) -> Result<SubscriptionRecord> {
    let (service, user_id) = parse_creator_url(url)?;
    let resolved_target = if let Some(td) = target_dir.filter(|t| !t.trim().is_empty()) {
        resolve_subscription_path(td, roots, "folder name")?
    } else if let Some(pd) = parent_dir.filter(|p| !p.trim().is_empty()) {
        let base = resolve_subscription_path(pd, roots, "parent directory")?;
        PathBuf::from(base)
            .join(&user_id)
            .to_string_lossy()
            .replace('\\', "/")
    } else if let Some(first_root) = roots.real_paths.first().or(roots.roots.first()) {
        PathBuf::from(first_root)
            .join(&user_id)
            .to_string_lossy()
            .replace('\\', "/")
    } else {
        user_id.clone()
    };

    let artist_id: Option<i64> = match query_opt(
        conn,
        "SELECT id FROM artists WHERE path = ?1 OR name = ?2 LIMIT 1",
        params![resolved_target, user_id],
        |r| r.get(0),
    )? {
        Some(id) => Some(id),
        None => roots
            .map_to_real(&resolved_target)
            .ok()
            .filter(|real| {
                path_under_authorized_roots(real, roots)
                    && real.parent().is_some_and(|p| p.is_dir())
            })
            .and_then(|real| {
                let _ = fs::create_dir_all(&real);
                crate::scan::ensure_artist_for_folder(conn, roots, &resolved_target, &user_id)
                    .ok()
                    .flatten()
                    .map(|(id, _)| id)
            }),
    };

    let id = upsert_subscription(
        conn,
        &service,
        &user_id,
        artist_id,
        &resolved_target,
        since_date,
    )?;
    if let Some(aid) = artist_id {
        let _ = crate::artist_profile_links::create_artist_profile_link(
            conn,
            aid,
            "subscription",
            &service,
            url.trim(),
        );
    }
    get_subscription(conn, id)?.ok_or_else(|| anyhow!("failed to retrieve added subscription"))
}

pub(super) fn manifest_fingerprint(keys: &mut Vec<String>) -> String {
    keys.sort();
    keys.dedup();
    let mut hasher = blake3::Hasher::new();
    hasher.update(&(keys.len() as u64).to_le_bytes());
    for key in keys.iter() {
        hasher.update(key.as_bytes());
        hasher.update(b"\n");
    }
    hasher.finalize().to_hex().to_string()
}

pub fn record_discovered_posts(
    conn: &Connection,
    sub_id: i64,
    posts: &[PawchivePost],
    since_date: Option<&str>,
) -> Result<usize> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let count = record_discovered_posts_in(&tx, sub_id, posts, since_date)?;
    tx.commit()?;
    Ok(count)
}

pub(super) fn record_discovered_posts_in(
    tx: &Connection,
    sub_id: i64,
    posts: &[PawchivePost],
    since_date: Option<&str>,
) -> Result<usize> {
    let now = Utc::now().to_rfc3339();
    let mut new_posts_count = 0;
    let sub_artist_id: Option<i64> = tx
        .query_row(
            "SELECT artist_id FROM kemono_subscriptions WHERE id = ?1",
            [sub_id],
            |r| r.get::<_, Option<i64>>(0),
        )
        .optional()
        .ok()
        .flatten()
        .flatten()
        .filter(|&aid| aid > 0);

    for post in posts {
        let published_local_date =
            normalize_post_date(post.published.as_deref(), Some(post.service.as_str()));
        if let Some(since) = since_date {
            let since_day = since.split(['T', ' ']).next().unwrap_or(since);
            if !published_local_date.is_empty() && published_local_date.as_str() < since_day {
                continue;
            }
        }
        let ext_links = post
            .content
            .as_deref()
            .map(extract_external_links)
            .unwrap_or_default();
        let ext_links_json = serde_json::to_string(&ext_links)?;
        let completeness = post.manifest_completeness();
        let already_stored = query_opt(
            tx,
            "SELECT 1 FROM kemono_posts WHERE subscription_id = ?1 AND post_id = ?2",
            params![sub_id, post.id],
            |_| Ok(()),
        )?
        .is_some();

        tx.execute(
            "INSERT INTO kemono_posts (
                subscription_id, post_id, title, published_at, published_local_date, edited_at,
                content, external_links, status, created_at, updated_at,
                manifest_version, manifest_fingerprint
            ) VALUES (?1, ?2, ?3, ?4, ?10, ?5, ?6, ?7, 'pending', ?8, ?8, 1, '')
            ON CONFLICT(subscription_id, post_id) DO UPDATE SET
                title = COALESCE(excluded.title, kemono_posts.title),
                published_at = COALESCE(excluded.published_at, kemono_posts.published_at),
                published_local_date = CASE
                    WHEN COALESCE(excluded.published_at, kemono_posts.published_at) = excluded.published_at
                    THEN excluded.published_local_date ELSE kemono_posts.published_local_date END,
                edited_at = COALESCE(excluded.edited_at, kemono_posts.edited_at),
                content = COALESCE(excluded.content, kemono_posts.content),
                external_links = CASE WHEN ?9 THEN excluded.external_links ELSE kemono_posts.external_links END,
                updated_at = excluded.updated_at;",
            params![
                sub_id,
                post.id,
                post.title.as_deref(),
                post.published.as_deref(),
                post.edited.as_deref(),
                post.content.as_deref(),
                ext_links_json,
                now,
                post.content_present,
                published_local_date,
            ],
        )?;
        if !already_stored {
            new_posts_count += 1;
        }
        if let (Some(aid), Some(content)) = (sub_artist_id, post.content.as_deref()) {
            for pwd in extract_archive_passwords(content) {
                crate::archive_ops::seed_artist_archive_password(tx, aid, &pwd);
            }
        }

        let post_db_id: i64 = tx.query_row(
            "SELECT id FROM kemono_posts WHERE subscription_id=?1 AND post_id=?2",
            params![sub_id, post.id],
            |r| r.get(0),
        )?;

        if let Some(work_id) = work_id_for_post(tx, post_db_id)? {
            tx.execute(
                "UPDATE pawchive_external_receipts SET post_id = ?1
                 WHERE work_id = ?2 AND (post_id IS NULL OR post_id != ?1)",
                params![post_db_id, work_id],
            )?;
            if let Some((task_id, recorded_at, m_ver)) = query_opt(
                tx,
                "SELECT task_id, recorded_at, manifest_version FROM pawchive_external_receipts
                     WHERE work_id = ?1 AND settled = 1 ORDER BY id DESC LIMIT 1",
                params![work_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )? {
                tx.execute(
                    "UPDATE kemono_posts
                     SET external_task_id = ?1, external_delivered_at = ?2, external_manifest_version = ?3
                     WHERE id = ?4 AND external_delivered_at IS NULL",
                    params![task_id, recorded_at, m_ver, post_db_id],
                )?;
            }
        }

        let mut manifest_keys = Vec::new();
        let mut current_identities = Vec::new();
        for fref in post.resource_refs() {
            let Some(remote_path) = fref.path.as_deref().filter(|p| !p.is_empty()) else {
                continue;
            };
            let file_name = fref
                .name
                .as_deref()
                .unwrap_or_else(|| remote_path.rsplit('/').next().unwrap_or("unnamed"));
            let category = FileCategory::from_filename(file_name);
            let normalized_path = normalize_remote_path(remote_path);
            let (raw_id, identity_basis) = fref.resource_identity();
            let source_identity = if raw_id.is_empty() {
                normalized_path.clone()
            } else {
                raw_id
            };
            if fref.preview_only == Some(true) {
                let _ = tx.execute(
                    "UPDATE kemono_files SET present_in_manifest = 0, updated_at = ?1
                     WHERE post_id = ?2 AND (source_identity = ?3 OR remote_path = ?4)",
                    params![now, post_db_id, source_identity, normalized_path],
                );
                continue;
            }
            manifest_keys.push(source_identity.clone());
            current_identities.push(source_identity.clone());

            if identity_basis == IDENTITY_BASIS_SOURCE_ID {
                if let Some(existing_file_id) = query_opt(
                    tx,
                    "SELECT id FROM kemono_files
                         WHERE post_id = ?1 AND remote_path = ?2 AND identity_basis = ?3",
                    params![post_db_id, normalized_path, IDENTITY_BASIS_PATH],
                    |r| r.get::<_, i64>(0),
                )? {
                    move_resource_identity(
                        tx,
                        existing_file_id,
                        &normalized_path,
                        &source_identity,
                    )?;
                    continue;
                }
            }
            tx.execute(
                "INSERT INTO kemono_files (
                    post_id, source_identity, remote_path, file_name,
                    file_type, status, created_at, updated_at, identity_basis
                ) VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?6, ?7)
                ON CONFLICT(post_id, source_identity) DO NOTHING;",
                params![
                    post_db_id,
                    source_identity,
                    normalized_path,
                    file_name,
                    category.as_str(),
                    now,
                    identity_basis,
                ],
            )?;
        }

        if post.attachments_present && post.file_present {
            if current_identities.is_empty() {
                tx.execute(
                    "UPDATE kemono_files SET present_in_manifest = 0, retired_at = ?1, updated_at = ?1
                     WHERE post_id = ?2 AND present_in_manifest = 1",
                    params![now, post_db_id],
                )?;
            } else {
                let placeholders = vec!["?"; current_identities.len()].join(", ");
                let mut values: Vec<rusqlite::types::Value> = vec![
                    rusqlite::types::Value::Text(now.clone()),
                    rusqlite::types::Value::Integer(post_db_id),
                ];
                values.extend(
                    current_identities
                        .iter()
                        .cloned()
                        .map(rusqlite::types::Value::Text),
                );
                tx.execute(
                    &format!(
                        "UPDATE kemono_files SET present_in_manifest = 0, retired_at = ?1, updated_at = ?1
                         WHERE post_id = ?2 AND present_in_manifest = 1
                           AND source_identity NOT IN ({placeholders})"
                    ),
                    rusqlite::params_from_iter(values.iter()),
                )?;
                tx.execute(
                    &format!(
                        "UPDATE kemono_files SET present_in_manifest = 1, retired_at = NULL, updated_at = ?1
                         WHERE post_id = ?2 AND present_in_manifest = 0
                           AND source_identity IN ({placeholders})"
                    ),
                    rusqlite::params_from_iter(values.iter()),
                )?;
            }
            manifest_keys.extend(ext_links.iter().map(|l| format!("external:{l}")));
            let fingerprint = manifest_fingerprint(&mut manifest_keys);
            let (version, stored_fp): (i64, String) = query_opt(
                tx,
                "SELECT manifest_version, manifest_fingerprint FROM kemono_posts WHERE id = ?1",
                params![post_db_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
            .unwrap_or((0, String::new()));
            if stored_fp != fingerprint {
                tx.execute(
                    "UPDATE kemono_posts
                     SET manifest_version = ?1, manifest_fingerprint = ?2, updated_at = ?3
                     WHERE id = ?4",
                    params![version + 1, fingerprint, now, post_db_id],
                )?;
            }
        }
        record_work_observation(tx, post_db_id, completeness)?;
    }
    Ok(new_posts_count)
}

fn value_as_f64(v: rusqlite::types::Value) -> Option<f64> {
    match v {
        rusqlite::types::Value::Real(r) => Some(r),
        rusqlite::types::Value::Integer(i) => Some(i as f64),
        rusqlite::types::Value::Text(s) => s.parse().ok(),
        _ => None,
    }
}

pub fn link_evidence_to_items(conn: &Connection) -> Result<usize> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let conn = &tx;
    if !table_exists(conn, "items")? {
        return Ok(0);
    }
    let now_str = Utc::now().to_rfc3339();
    let moved = conn.execute(
        "UPDATE kemono_files
         SET target_path = (SELECT i.file_path FROM items i WHERE i.id = kemono_files.evidence_item_id),
             updated_at = ?1
         WHERE evidence_item_id IS NOT NULL
           AND EXISTS (SELECT 1 FROM items i
                        WHERE i.id = kemono_files.evidence_item_id
                          AND i.missing = 0 AND i.file_path != kemono_files.target_path)",
        params![now_str],
    )?;

    let has_move_history = table_exists(conn, "move_history")?;
    let has_jobs = table_exists(conn, "download_publish_jobs")?;
    let has_item_file_size = column_present(conn, "items", "file_size");
    let has_item_hash = column_present(conn, "items", "content_hash");
    let has_hash_status = column_present(conn, "items", "hash_status");
    let has_mh_created = has_move_history && column_present(conn, "move_history", "created_at");
    let has_expected_length = column_present(conn, "kemono_files", "expected_length");
    let has_publish_job_id = column_present(conn, "kemono_files", "publish_job_id");

    let matches_published_artifact = |file_id: i64, item_id: i64| -> Result<bool> {
        if !has_publish_job_id {
            return Ok(true);
        }
        let Some(job_id): Option<i64> = conn.query_row(
            "SELECT publish_job_id FROM kemono_files WHERE id = ?1",
            params![file_id],
            |r| r.get(0),
        )?
        else {
            return Ok(true);
        };
        if !has_jobs || !has_item_hash || !has_item_file_size {
            return Ok(false);
        }
        let hash_ready = if has_hash_status {
            "AND i.hash_status = 'done'"
        } else {
            ""
        };
        Ok(query_opt(
            conn,
            &format!(
                "SELECT 1 FROM download_publish_jobs j JOIN items i ON i.id = ?2
                     WHERE j.id = ?1 AND j.stage IN ('published', 'ingested')
                       AND i.missing = 0 AND i.file_size = j.expected_length
                       AND length(j.expected_blake3) = 64
                       AND lower(i.content_hash) = lower(j.expected_blake3) {hash_ready}"
            ),
            params![job_id, item_id],
            |_| Ok(()),
        )?
        .is_some())
    };

    let size_mismatch = |expected: Option<u64>, item_size: u64| {
        has_item_file_size
            && item_size > 0
            && expected.is_some_and(|exp| exp > 0 && item_size != exp)
    };

    let (len_expr, created_expr, join_sql) =
        match (has_publish_job_id, has_jobs, has_expected_length) {
            (true, true, true) => (
                "COALESCE(j.expected_length, f.expected_length)",
                "j.created_at",
                "LEFT JOIN download_publish_jobs j ON j.id = f.publish_job_id",
            ),
            (true, true, false) => (
                "j.expected_length",
                "j.created_at",
                "LEFT JOIN download_publish_jobs j ON j.id = f.publish_job_id",
            ),
            (false, _, true) => ("f.expected_length", "NULL", ""),
            _ => ("NULL", "NULL", ""),
        };
    let unlinked_sql = format!(
        "SELECT f.id, f.target_path, {len_expr}, {created_expr}
         FROM kemono_files f {join_sql}
         WHERE f.evidence_item_id IS NULL AND f.target_path != '' AND f.id > ?1
         ORDER BY f.id ASC LIMIT 500"
    );
    let mh_sql = if has_mh_created && has_item_file_size {
        "SELECT mh.item_id, i.file_path, mh.created_at, i.file_size"
    } else {
        "SELECT mh.item_id, i.file_path, 0.0, 0"
    };
    let mh_query = format!(
        "{mh_sql} FROM move_history mh JOIN items i ON i.id = mh.item_id
         WHERE mh.old_path = ?1 AND mh.status = 'applied' AND i.missing = 0
         ORDER BY mh.id DESC LIMIT 1"
    );
    let item_query = if has_item_file_size {
        "SELECT i.id, i.file_size FROM items i WHERE i.file_path = ?1 AND i.missing = 0"
    } else {
        "SELECT i.id, 0 FROM items i WHERE i.file_path = ?1 AND i.missing = 0"
    };

    let mut resolved_links = 0usize;
    let mut last_unlinked_id = 0i64;
    loop {
        let rows: Vec<(i64, String, Option<u64>, Option<f64>)> = conn
            .prepare(&unlinked_sql)?
            .query_map(params![last_unlinked_id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get::<_, Option<i64>>(2)?.map(|l| l as u64),
                    value_as_f64(r.get(3)?),
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let Some(&(last_id, _, _, _)) = rows.last() else {
            break;
        };
        last_unlinked_id = last_id;

        for (file_id, target_path, expected_len, job_created_at) in rows {
            if has_move_history {
                let mh_match = conn
                    .prepare(&mh_query)?
                    .query_row(params![target_path], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            value_as_f64(r.get(2)?).unwrap_or(0.0),
                            r.get::<_, i64>(3)? as u64,
                        ))
                    })
                    .optional()?;
                if let Some((mh_item_id, new_path, mh_created, item_size)) = mh_match {
                    let stale_pre_publish = has_mh_created
                        && mh_created > 0.0
                        && job_created_at.is_some_and(|jc| mh_created < jc - 60.0);
                    if !stale_pre_publish
                        && !size_mismatch(expected_len, item_size)
                        && matches_published_artifact(file_id, mh_item_id)?
                    {
                        conn.execute(
                            "UPDATE kemono_files SET evidence_item_id = ?1, target_path = ?2, updated_at = ?3
                             WHERE id = ?4",
                            params![mh_item_id, new_path, now_str, file_id],
                        )?;
                        resolved_links += 1;
                        continue;
                    }
                }
            }

            let item_match = conn
                .prepare(item_query)?
                .query_row(params![target_path], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? as u64))
                })
                .optional()?;
            if let Some((item_id, item_size)) = item_match {
                let min_created = has_mh_created
                    .then_some(job_created_at)
                    .flatten()
                    .map(|c| c - 60.0);
                let has_active_move = has_move_history
                    && query_opt(
                        conn,
                        "SELECT 1 FROM move_history
                         WHERE old_path = ?1 AND status = 'applied'
                           AND (?2 IS NULL OR created_at >= ?2)",
                        params![target_path, min_created],
                        |_| Ok(()),
                    )?
                    .is_some();
                if !size_mismatch(expected_len, item_size)
                    && !has_active_move
                    && matches_published_artifact(file_id, item_id)?
                {
                    conn.execute(
                        "UPDATE kemono_files SET evidence_item_id = ?1, updated_at = ?2 WHERE id = ?3",
                        params![item_id, now_str, file_id],
                    )?;
                    resolved_links += 1;
                }
            }
        }
    }

    let mut ingested = 0;
    if has_jobs && has_publish_job_id {
        let mut last_seen_id = 0i64;
        loop {
            let batch: Vec<(i64, i64)> = conn
                .prepare(
                    "SELECT j.id, f.evidence_item_id
                     FROM download_publish_jobs j
                     JOIN kemono_files f ON f.publish_job_id = j.id
                     WHERE j.stage = 'published' AND f.evidence_item_id IS NOT NULL AND j.id > ?1
                     ORDER BY j.id ASC LIMIT 500",
                )?
                .query_map(params![last_seen_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let Some(&(last_job_id, _)) = batch.last() else {
                break;
            };
            for (job_id, item_id) in &batch {
                if crate::ingest_publish::mark_job_ingested(conn, *job_id, *item_id).is_ok() {
                    ingested += 1;
                }
            }
            last_seen_id = last_job_id;
        }
    }
    tx.commit()?;
    Ok(moved + resolved_links + ingested)
}

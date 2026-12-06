//! Pawchive durable acquisition ledger, subscriptions, settings, and evidence linking.

use super::*;

// ── Long-term ledger: identity, resource versions, acquisition ──────────────

/// Version recorded in `pawchive_ledger_migration` for the tables below.
pub(super) const PAWCHIVE_LEDGER_VERSION: &str = "1";

/// Posts materialised per backfill batch.
pub(super) const PAWCHIVE_LEDGER_BATCH: i64 = 500;

/// Batches one call may run. Startup is a bad place for an unbounded walk over
/// a large working ledger, so an unfinished backfill records where it stopped
/// and continues on the next call.
pub(super) const PAWCHIVE_LEDGER_BATCHES_PER_CALL: usize = 16;

/// Separator inside a composite ledger key. A unit separator cannot appear in a
/// URL or in the JSON text these keys are built from, so a key cannot be forged
/// by embedding the separator in one of its parts.
pub(super) const LEDGER_SEP: char = '\u{1f}';

/// Length-prefixed digest of a composite key.
///
/// The parts are length-prefixed rather than joined by a separator because a
/// remote ID is opaque text: `("a", "b\nc")` and `("a\nb", "c")` must not reach
/// the same key, and a truncated manifest must not collide with the full one.
pub(super) fn ledger_digest(prefix: &str, parts: &[&str]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&(parts.len() as u64).to_le_bytes());
    for part in parts {
        hasher.update(&(part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    format!("{prefix}_{}", hasher.finalize().to_hex())
}

/// The identity of a work: source, service, creator and post ID, exactly as the
/// source wrote them.
///
/// The IDs stay strings. A post ID is not a number — it is opaque text that can
/// exceed the range a client can hold exactly — so converting it to an integer
/// would silently merge two different posts onto one identity.
pub fn work_id_for(site_id: &str, service: &str, creator_id: &str, post_id: &str) -> String {
    ledger_digest("w", &[site_id, service, creator_id, post_id])
}

/// Which resource, in which version. The two are separate questions: a
/// replacement at the same path is a new version of the same resource.
pub fn resource_version_id_for(work_id: &str, resource_key: &str, version_key: &str) -> String {
    ledger_digest("rv", &[work_id, resource_key, version_key])
}

/// The `hash_source` value meaning the site published the digest, as opposed to
/// `local`, which means this install computed it from the bytes it received.
pub(super) const HASH_SOURCE_SITE: &str = "source";

/// The version key of a resource whose bytes the source never characterised.
///
/// A real answer rather than a placeholder: it says the source offered nothing
/// that could detect a replacement at this path, so re-reading the path cannot
/// promise the content is unchanged.
pub(super) const UNKNOWN_VERSION: &str = "unknown";

/// The resource key is the source's own stable attachment id.
pub(super) const IDENTITY_BASIS_SOURCE_ID: &str = "source_id";
/// The resource key is the remote path, standing in for an attachment id that
/// was never recorded.
pub(super) const IDENTITY_BASIS_PATH: &str = "path";

/// What a version key rests on.
pub(super) const VERSION_BASIS_SOURCE_DIGEST: &str = "source_digest";
pub(super) const VERSION_BASIS_STRONG_VALIDATOR: &str = "strong_validator";
pub(super) const VERSION_BASIS_WEAK_VALIDATOR: &str = "weak_validator";
pub(super) const VERSION_BASIS_LENGTH_ONLY: &str = "length_only";
pub(super) const VERSION_BASIS_UNKNOWN: &str = "unknown";

/// Whether the server itself says this validator may be shared by different
/// bytes.
///
/// RFC 9110 writes a weak validator `W/"..."`, and that `W/` is the server
/// declining to promise that a change in the tag means a change in the bytes.
/// Using one as a version key would answer "the content is unchanged" for a
/// resource nobody promised that about.
pub(super) fn is_weak_validator(value: &str) -> bool {
    value.len() >= 2 && value.as_bytes()[..2].eq_ignore_ascii_case(b"W/")
}

/// The version key for a resource, and the evidence it rests on.
///
/// A version answers one question — which bytes did the source hold — and only
/// a statement strong enough to *detect a replacement* may become a key. The
/// order is the plan's: a digest or revision the source published first, then a
/// strong validator.
///
/// A weak validator or a bare length is recorded as the basis but produces no
/// key. That is the whole point of keeping the distinction: those signals
/// cannot prove two reads saw the same bytes, so promoting one to a version
/// would let "the path did not change" read as "the content did not change".
/// The plan forbids promising to detect replacements the source never made
/// detectable, and `version_basis` is how the next bounded re-read knows which
/// signal to compare.
pub(super) fn resource_version_evidence(
    expected_blake3: &str,
    hash_source: &str,
    resume_validator: &str,
    expected_length: Option<i64>,
) -> (String, &'static str) {
    // A digest the *site* published. `hash_source = 'local'` deliberately does
    // not count: it is this install's checksum of what it received, which
    // proves the local copy has not changed since, not which bytes the source
    // holds.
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

/// Whether a resource key is the source's own id or a path standing in for one.
///
/// Discovery records whichever identity the source publishes — an attachment
/// that carries an id is keyed by that id, and one that does not is keyed by
/// its normalized path — so readers comparing identities must derive the key
/// the same way rather than assuming either basis.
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

/// The identity of a decision on the long-term ledger.
///
/// Keyed on the working ledger's own decision row, which is the only ordering
/// that stays stable as posts are re-discovered. Both write paths — the live
/// decision and the backfill that copies it later — derive the same identity
/// from it, so one working decision is one long-term decision whichever path
/// records it first. The middle part of the digest is a fixed domain tag, kept
/// exactly as the backfill first wrote it so identities an earlier version
/// recorded still resolve to the same row.
pub(super) fn decision_id_for(work_id: &str, working_decision_id: i64) -> String {
    ledger_digest("d", &[work_id, "legacy", &working_decision_id.to_string()])
}

/// Canonical fingerprint of a manifest's member set.
///
/// Members are `(resource_version_id, required_role)` pairs, deduplicated and
/// sorted, so a re-ordered attachment list is the same manifest.
pub(super) fn ledger_fingerprint(members: &mut Vec<String>) -> String {
    members.sort();
    members.dedup();
    let borrowed: Vec<&str> = members.iter().map(|member| member.as_str()).collect();
    ledger_digest("mf", &borrowed)
}

/// The idempotency key of an acquisition that no publish ledger row produced.
///
/// A publish-backed acquisition is keyed on its job, so two reports about the
/// same job are one fact. An external receipt has no publish job: the key is
/// the report itself — one settled delivery per resource version and task.
pub(super) fn external_receipt_idempotency_key(resource_version_id: &str, task_id: &str) -> String {
    ledger_digest("acq", &["external_receipt", resource_version_id, task_id])
}

/// Insert one acquisition event, ignoring an exact repeat.
///
/// The long-term ledger is append-only and its idempotency key is the fact:
/// inserting the same key twice means the same thing happened twice on paper,
/// so the newer reading only refreshes when the bytes were seen.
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

/// Record what one settled external receipt proved, on the long-term ledger.
///
/// The working receipt row is keyed on the post and dies with the
/// subscription's cascade, so on its own a verified delivery would be
/// forgettable: drop the subscription, re-add it, and the downloader's own
/// report of a delivered bundle would be gone. The acquisition events written
/// here are keyed on the work identity and the resource version instead, so
/// they stay, and a re-discovered post resolves to the same resource version
/// rather than to a second, unfetched one.
///
/// `covered` carries the resource version and the output path that proved it.
/// They are written empty for a receipt that settled nothing: the refusal is a
/// fact worth keeping, and every event carries the strength of the source that
/// produced it.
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
    // A settled receipt that named no resource version still has to leave a
    // trace on the work, or the work would read as never delivered. The marker
    // is a resource version derived from the task, never a claim about a file.
    let empty_marker = resource_version_id_for(work_id, "external_receipt", &receipt.task_id);
    let mut written = 0;
    if covered.is_empty() {
        insert_acquisition_event(
            conn,
            &external_receipt_idempotency_key(&empty_marker, &receipt.task_id),
            work_id,
            &empty_marker,
            "",
            source,
            None,
            now,
            "",
            now,
        )?;
        return Ok(1);
    }
    for (resource_version_id, path) in covered {
        insert_acquisition_event(
            conn,
            &external_receipt_idempotency_key(resource_version_id, &receipt.task_id),
            work_id,
            resource_version_id,
            "",
            source,
            None,
            now,
            path,
            now,
        )?;
        written += 1;
    }
    Ok(written)
}

/// The resource versions a receipt's output paths prove, and which required
/// resource versions the receipt covers without naming a path.
///
/// A path the receipt lists is matched to the direct resource whose target is
/// that exact path, so the event lands on the resource the file belongs to.
/// External bundles have no target path — the bridge delivers one bundle for
/// the whole link — so a settled receipt covers the work's external resources
/// once it has proven at least one real output, and covers nothing when it
/// proved none.
pub(super) fn receipt_covered_resources(
    conn: &Connection,
    work_id: &str,
    post_db_id: i64,
    receipt: &ExternalReceipt,
    settlements: bool,
) -> Result<Vec<(String, String)>> {
    let mut covered: Vec<(String, String)> = Vec::new();
    if !settlements {
        return Ok(covered);
    }
    for path in &receipt.output_paths {
        let file_id: Option<i64> = conn
            .query_row(
                "SELECT id FROM kemono_files
                 WHERE post_id = ?1 AND target_path = ?2 AND present_in_manifest = 1
                 ORDER BY id LIMIT 1",
                params![post_db_id, path],
                |row| row.get(0),
            )
            .optional()?;
        let Some(file_id) = file_id else {
            continue;
        };
        let resource: Option<(String, String, String, String, Option<i64>)> = conn
            .query_row(
                "SELECT source_identity, COALESCE(expected_blake3, ''), hash_source,
                        resume_validator, expected_length
                 FROM kemono_files WHERE id = ?1",
                params![file_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        if let Some((resource_key, digest, hash_source, validator, length)) = resource {
            let (version_key, _) =
                resource_version_evidence(&digest, &hash_source, &validator, length);
            let resource_version_id = resource_version_id_for(work_id, &resource_key, &version_key);
            covered.push((resource_version_id, path.clone()));
        }
    }
    // The external bundles the work requires. A bridge delivers one bundle per
    // link and reports the delivery for the whole task, so a settled receipt
    // covers every bundle the work still requires; that is what makes the work
    // read as delivered rather than as a bundle nobody ever reported.
    let links: Option<String> = conn
        .query_row(
            "SELECT external_links FROM kemono_posts WHERE id = ?1",
            params![post_db_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let mut links: Vec<String> = links
        .as_deref()
        .and_then(|json| serde_json::from_str::<Vec<String>>(json).ok())
        .unwrap_or_default();
    // A JD task can deliver only a selected subset of this post's shares.
    // Its archive must not settle other shares (or the post's image assets).
    let has_tasks: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='netdisk_bridge_tasks')",
        [], |r| r.get(0))?;
    if has_tasks {
        let selected: Option<String> = conn.query_row(
            "SELECT links FROM netdisk_bridge_tasks WHERE task_id=?1 AND bridge_id=?2 AND post_id=?3 AND manifest_version=?4",
            params![receipt.task_id,receipt.bridge_id,post_db_id,receipt.manifest_version], |r|r.get(0)).optional()?;
        match selected {
            Some(selected) => {
                let selected: Vec<String> = serde_json::from_str(&selected)?;
                links.retain(|link| selected.contains(link));
            }
            None => {
                // No task row answers this receipt's identity (the task was
                // cleaned up, or its version no longer matches), so which
                // subset it delivered cannot be proven. Covering every link
                // anyway read a partial delivery as the whole requirement;
                // covering none leaves the undelivered shares re-claimable,
                // which is the honest failure.
                links.clear();
            }
        }
    }
    for link in links {
        let resource_version_id =
            resource_version_id_for(work_id, &format!("external:{link}"), UNKNOWN_VERSION);
        covered.push((resource_version_id, String::new()));
    }
    Ok(covered)
}

/// How much of a work's resource set an observation actually saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestCompleteness {
    /// The source returned a response that lists the whole set — including an
    /// explicitly empty one.
    Complete,
    /// Part of the set was read and something in it could not be.
    Partial,
    /// Nothing in the observation says how much was seen.
    Unknown,
    /// Inherited from a ledger written before the source's field presence was
    /// recorded. Re-reading the row cannot upgrade it: the information was
    /// never stored, so this stays unknown until a fresh observation arrives.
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

    /// Read a stored completeness value back.
    ///
    /// Anything unrecognised is `Unknown`, never `Complete`: a value this build
    /// does not understand is a value it cannot claim saw the whole resource
    /// set, and the two mistakes are not symmetric — reading a partial
    /// observation as complete retires resources the source still lists.
    pub fn parse(stored: &str) -> Self {
        match stored {
            "complete" => Self::Complete,
            "partial" => Self::Partial,
            "legacy_unknown" => Self::LegacyUnknown,
            _ => Self::Unknown,
        }
    }

    /// Whether this observation may become the work's current manifest.
    ///
    /// Only a complete observation replaces the current one. Anything less is
    /// kept beside it: a summary that omitted `attachments` is not evidence
    /// that the attachments were withdrawn, and reading it as such would retire
    /// resources the source still lists.
    pub fn may_replace_current(self) -> bool {
        matches!(self, Self::Complete)
    }
}

/// What proved an acquisition, and how far it can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceSource {
    /// This install published the bytes and wrote the publish ledger row.
    PublishLedger,
    /// A verified publish recovered from the ledger after a restart.
    ReconcileRestore,
    /// A paired external-downloader bridge reported the delivery settled, with
    /// its outputs listed as real files again at record time.
    ExternalReceipt,
    /// Bytes seen on disk with no record of who put them there.
    ObservedOnDisk,
    /// Inherited from the retired "the folder is not empty, so it is done" rule.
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

    /// Whether an event from this source counts as a fetch.
    ///
    /// Presence is not proof. A file on disk, a non-empty folder and a legacy
    /// `done` all say something is there; none of them says this install
    /// fetched it, and none of them may satisfy an automatic requirement.
    ///
    /// An external receipt does count, and only when it settled: by the time an
    /// event is written for one the receipt has already passed the pairing
    /// check and had every one of its outputs stat'd as a non-empty regular
    /// file inside the authorized roots. A receipt that settled nothing writes
    /// its event as unproven instead, so the ledger never reads a refused
    /// report as a fetch.
    pub fn is_strong(self) -> bool {
        matches!(
            self,
            Self::PublishLedger | Self::ReconcileRestore | Self::ExternalReceipt
        )
    }
}

/// How far the ledger backfill got.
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

/// A recorded position of the ledger backfill.
pub(super) struct LedgerMarker {
    pub(super) version: String,
    pub(super) high_water_mark: i64,
    pub(super) status: String,
}

pub(super) fn read_ledger_marker(conn: &Connection, name: &str) -> Result<Option<LedgerMarker>> {
    Ok(conn
        .query_row(
            "SELECT version, high_water_mark, status FROM pawchive_ledger_migration
             WHERE name = ?1",
            params![name],
            |row| {
                Ok(LedgerMarker {
                    version: row.get(0)?,
                    high_water_mark: row.get(1)?,
                    status: row.get(2)?,
                })
            },
        )
        .optional()?)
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
             version = excluded.version,
             high_water_mark = excluded.high_water_mark,
             status = excluded.status,
             updated_at = excluded.updated_at",
        params![name, PAWCHIVE_LEDGER_VERSION, high_water_mark, status, now],
    )?;
    Ok(())
}

/// The long-term identity of a working-ledger post.
pub(super) fn work_id_for_post(conn: &Connection, post_db_id: i64) -> Result<Option<String>> {
    let row: Option<(String, String, String, String)> = conn
        .query_row(
            "SELECT s.site_id, s.service, s.user_id, p.post_id
             FROM kemono_posts p
             JOIN kemono_subscriptions s ON s.id = p.subscription_id
             WHERE p.id = ?1",
            params![post_db_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    Ok(row.map(|(site_id, service, creator_id, post_id)| {
        work_id_for(&site_id, &service, &creator_id, &post_id)
    }))
}

/// One working-ledger file row, read for materialisation.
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

/// Move one resource's acquisition history onto a new resource key.
///
/// The plan is explicit that an identity upgrade cannot be a key edit on its
/// own: the long-term ledger is keyed on the resource, and rewriting the key
/// while leaving the history on the old one would read every already-downloaded
/// resource as never fetched. So the events move with the key, in one
/// transaction, and the only thing that ever happens to the move is a rename —
/// never a re-fetch.
///
/// `Unchanged` is the ordinary answer for a resource whose identity did not
/// move. `Conflict` is the answer for a key that is already occupied: merging
/// would silently declare two resources one, which is the opposite of what the
/// identity work is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityMove {
    Moved { from: String, to: String },
    Unchanged,
    Conflict { occupied_by: i64 },
    NotFound,
}

/// Whether a working row's identity may be upgraded to the source's own id.
///
/// The proof required is small and checkable: the row is currently keyed by a
/// path, that path is exactly the location the source is serving now, and the
/// new key is not already taken. A row keyed by something that is not its path
/// is a real source id already — a different situation, and not this function's
/// business.
pub(super) fn identity_move_allowed(
    conn: &Connection,
    file_id: i64,
    remote_path: &str,
    new_identity: &str,
) -> Result<Result<(), IdentityMove>> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT source_identity, remote_path FROM kemono_files WHERE id = ?1",
            params![file_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((source_identity, stored_path)) = row else {
        return Ok(Err(IdentityMove::NotFound));
    };
    let normalized = normalize_remote_path(remote_path);
    if source_identity != normalized || stored_path != normalized {
        // Either the row is already keyed by its source id, or its key and its
        // path disagree — in both cases this is not a path-key upgrade and a
        // move would be guesswork.
        return Ok(Err(IdentityMove::Unchanged));
    }
    if new_identity.is_empty() || new_identity == normalized {
        return Ok(Err(IdentityMove::Unchanged));
    }
    let occupant: Option<i64> = conn
        .query_row(
            "SELECT id FROM kemono_files
             WHERE post_id = (SELECT post_id FROM kemono_files WHERE id = ?1)
               AND source_identity = ?2",
            params![file_id, new_identity],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(occupied_by) = occupant {
        return Ok(Err(IdentityMove::Conflict { occupied_by }));
    }
    Ok(Ok(()))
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
    let work_id: Option<String> = conn
        .query_row(
            "SELECT w.work_id FROM kemono_files f
         JOIN kemono_posts p ON p.id = f.post_id
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         JOIN pawchive_remote_works w
              ON w.site_id = s.site_id AND w.service = s.service
             AND w.creator_id = s.user_id AND w.post_id = p.post_id
         WHERE f.id = ?1",
            params![file_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(work_id) = work_id else {
        // No long-term identity means no events to carry; the working row is the
        // whole of the ledger for this resource, and re-keying it is still the
        // right move.
        conn.execute(
            "UPDATE kemono_files
             SET source_identity = ?1, identity_basis = ?2, updated_at = ?3
             WHERE id = ?4",
            params![
                new_identity,
                IDENTITY_BASIS_SOURCE_ID,
                Utc::now().to_rfc3339(),
                file_id
            ],
        )?;
        return Ok(IdentityMove::Moved {
            from: normalized,
            to: new_identity.to_string(),
        });
    };

    // The version key comes from the row's own evidence, exactly as the
    // ledger's materialisation derives it: a resource carrying a site digest
    // or a resume validator is versioned under that, not under `unknown`, and
    // re-keying from a hardcoded `unknown` matched no rows — the move reported
    // success while every event stayed behind on the old key, then surfaced
    // again as a duplicate under the next materialisation.
    let (evidence_blake3, evidence_hash_source, evidence_validator, evidence_length): (
        String,
        String,
        String,
        Option<i64>,
    ) = conn.query_row(
        "SELECT COALESCE(expected_blake3, ''), COALESCE(hash_source, ''),
                COALESCE(resume_validator, ''), expected_length
         FROM kemono_files WHERE id = ?1",
        params![file_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let (version_key, _) = resource_version_evidence(
        &evidence_blake3,
        &evidence_hash_source,
        &evidence_validator,
        evidence_length,
    );
    let old_version = resource_version_id_for(&work_id, &normalized, &version_key);
    let new_version = resource_version_id_for(&work_id, new_identity, &version_key);
    conn.execute(
        "UPDATE kemono_files
         SET source_identity = ?1, identity_basis = ?2, updated_at = ?3
         WHERE id = ?4",
        params![
            new_identity,
            IDENTITY_BASIS_SOURCE_ID,
            Utc::now().to_rfc3339(),
            file_id
        ],
    )?;
    // The resource version moves with its events. If the destination already
    // exists (a previous partial move, or the source listing the same resource
    // twice) the events are re-pointed at it and the duplicate row is dropped,
    // which is a merge of two rows that name the same resource and no more.
    let destination_exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pawchive_resource_versions WHERE resource_version_id = ?1",
        params![new_version],
        |row| row.get(0),
    )?;
    if destination_exists == 0 {
        conn.execute(
            "UPDATE pawchive_resource_versions
             SET resource_version_id = ?1, resource_key = ?2, identity_basis = ?3
             WHERE resource_version_id = ?4",
            params![
                new_version,
                new_identity,
                IDENTITY_BASIS_SOURCE_ID,
                old_version
            ],
        )?;
    } else {
        conn.execute(
            "DELETE FROM pawchive_resource_versions WHERE resource_version_id = ?1",
            params![old_version],
        )?;
    }
    if old_version != new_version {
        for table in ["pawchive_manifest_members", "pawchive_decision_members"] {
            // Re-point each manifest/decision row per parent (`manifest_id` /
            // `decision_id`): rows whose parent does not yet hold `new_version`
            // are moved in place; only rows that collide on the composite PK
            // remain on `old_version` and are cleaned up by the follow-up DELETE.
            conn.execute(
                &format!(
                    "UPDATE OR IGNORE {table}
                     SET resource_version_id = ?1
                     WHERE resource_version_id = ?2"
                ),
                params![new_version, old_version],
            )?;
            conn.execute(
                &format!("DELETE FROM {table} WHERE resource_version_id = ?1"),
                params![old_version],
            )?;
        }
        // The event's idempotency key embeds the resource_version_id, so
        // re-pointing the column alone left every event keyed by the old
        // version — the next identical acquisition then inserted a second
        // row instead of hitting ON CONFLICT(idempotency_key). Recompute
        // the key per event, exactly as the startup migration does, and
        // drop an event whose recomputed key already exists at the
        // destination (the same fact recorded twice).
        let events: Vec<(String, String, Option<i64>)> = conn
            .prepare(
                "SELECT event_id, evidence_source, publish_job_id
                 FROM pawchive_acquisition_events
                 WHERE resource_version_id = ?1",
            )?
            .query_map(params![old_version], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (event_id, evidence_source, publish_job_id) in events {
            let new_key =
                acquisition_idempotency_key(&new_version, &evidence_source, publish_job_id);
            let duplicate: i64 = conn.query_row(
                "SELECT COUNT(*) FROM pawchive_acquisition_events
                 WHERE idempotency_key = ?1",
                params![new_key],
                |row| row.get(0),
            )?;
            if duplicate > 0 {
                conn.execute(
                    "DELETE FROM pawchive_acquisition_events WHERE event_id = ?1",
                    params![event_id],
                )?;
            } else {
                conn.execute(
                    "UPDATE pawchive_acquisition_events
                     SET resource_version_id = ?1, idempotency_key = ?2
                     WHERE event_id = ?3",
                    params![new_version, new_key, event_id],
                )?;
            }
        }
    }
    Ok(IdentityMove::Moved {
        from: normalized,
        to: new_identity.to_string(),
    })
}

/// Perform the move: re-key the working row, and carry the resource version and
/// its events across with it.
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

/// Promote one working-ledger post into the long-term ledger.
///
/// Idempotent: every statement is an upsert keyed on the fact it records, so a
/// resumed backfill, a repeated call at delete time and a live double write all
/// converge on the same rows. Returns the work ID, or `None` when the post has
/// no subscription to take its identity from.
///
/// This only writes the long-term tables. It deliberately does not change what
/// the working ledger contains, so a database that has been through it behaves
/// exactly as it did before.
pub fn materialize_work_ledger(conn: &Connection, post_db_id: i64) -> Result<Option<String>> {
    materialize_work_ledger_inner(conn, post_db_id, ManifestCompleteness::LegacyUnknown, false)
}

/// Record one discovery observation on the long-term ledger.
///
/// The live half of the ledger: it keeps the work's identity, its scheduling
/// binding and how much of the resource set this response actually listed. It
/// is gated, because a discovery round re-sees every post it already knows and
/// re-deriving each one would make the walk cost grow with the library instead
/// of with what changed.
pub fn record_work_observation(
    conn: &Connection,
    post_db_id: i64,
    completeness: ManifestCompleteness,
) -> Result<Option<String>> {
    materialize_work_ledger_inner(conn, post_db_id, completeness, true)
}

/// Whether the ledger already holds this work at this manifest revision.
///
/// `observation` is the completeness about to be recorded, or `None` to ask
/// only whether the work is on the ledger at all. The scheduling binding is
/// part of the answer: dropping a subscription removes it, and this call is
/// what puts it back, so a work whose binding is gone is never up to date.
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
        |row| row.get(0),
    )?;
    if bound == 0 {
        return Ok(false);
    }
    let current: Option<(String, String)> = conn
        .query_row(
            "SELECT source_revision, completeness FROM pawchive_work_manifests
             WHERE work_id = ?1 AND is_current = 1",
            params![work_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((stored_revision, stored_completeness)) = current else {
        return Ok(false);
    };
    if stored_revision != source_revision {
        return Ok(false);
    }
    match observation {
        None => Ok(true),
        Some(wanted) => Ok(stored_completeness == wanted.as_str()),
    }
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
        .query_row(params![post_db_id], |row| {
            Ok(PostManifestSourceRow {
                subscription_id: row.get(0)?,
                site_id: row.get(1)?,
                service: row.get(2)?,
                creator_id: row.get(3)?,
                post_id: row.get(4)?,
                title: row.get(5)?,
                published_at: row.get(6)?,
                edited_at: row.get(7)?,
                content: row.get(8)?,
                manifest_version: row.get(9)?,
                _stored_fingerprint: row.get(10)?,
                external_links: row.get(11)?,
            })
        })
        .optional()?;
    let Some(PostManifestSourceRow {
        subscription_id,
        site_id,
        service,
        creator_id,
        post_id,
        title,
        published_at,
        edited_at,
        content,
        manifest_version,
        _stored_fingerprint,
        external_links,
    }) = post
    else {
        return Ok(None);
    };

    let now = Utc::now().to_rfc3339();
    let work_id = work_id_for(&site_id, &service, &creator_id, &post_id);

    // Steady state: this observation is already on the ledger, so there is
    // nothing to derive. The caller that walks the whole library passes
    // `gated = false` instead, because it is bounded by its own high-water mark
    // and its call is the last chance to keep a work's history before a delete.
    if gated
        && ledger_holds_observation(
            conn,
            subscription_id,
            &work_id,
            &manifest_version.to_string(),
            Some(completeness),
        )?
    {
        return Ok(Some(work_id));
    }

    // Raw metadata, revisioned. The revision moves only when the source's own
    // fields change, so a re-discovery that saw the same post is not a new
    // revision and cannot invalidate a decision by itself.
    let raw_metadata = serde_json::json!({
        "post_id": post_id,
        "title": title,
        "published_at": published_at,
        "edited_at": edited_at,
        "content": content,
    })
    .to_string();
    let stored: Option<(String, i64)> = conn
        .query_row(
            "SELECT raw_metadata, metadata_revision FROM pawchive_remote_works WHERE work_id = ?1",
            params![work_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match stored {
        None => {
            conn.execute(
                "INSERT INTO pawchive_remote_works
                     (work_id, site_id, service, creator_id, post_id, raw_metadata,
                      metadata_revision, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?7)",
                params![
                    work_id,
                    site_id,
                    service,
                    creator_id,
                    post_id,
                    raw_metadata,
                    now
                ],
            )?;
        }
        Some((previous, revision)) => {
            if previous != raw_metadata {
                conn.execute(
                    "UPDATE pawchive_remote_works
                     SET raw_metadata = ?1, metadata_revision = ?2, updated_at = ?3
                     WHERE work_id = ?4",
                    params![raw_metadata, revision + 1, now, work_id],
                )?;
            }
        }
    }

    // A row here is the scheduling relation, not the work's existence.
    conn.execute(
        "INSERT INTO pawchive_subscription_works
             (subscription_id, work_id, discovery_state, created_at, updated_at)
         VALUES (?1, ?2, 'discovered', ?3, ?3)
         ON CONFLICT(subscription_id, work_id) DO UPDATE SET updated_at = excluded.updated_at",
        params![subscription_id, work_id, now],
    )?;

    let files: Vec<LedgerFileRow> = conn
        .prepare_cached(
            "SELECT id, source_identity, remote_path, file_type, expected_length,
                    COALESCE(expected_blake3, ''), hash_source, delivery_source, integrity,
                    target_path, publish_job_id, present_in_manifest, resume_validator,
                    COALESCE(NULLIF(verified_at, ''), updated_at)
             FROM kemono_files WHERE post_id = ?1 ORDER BY id",
        )?
        .query_map(params![post_db_id], |row| {
            Ok(LedgerFileRow {
                id: row.get(0)?,
                source_identity: row.get(1)?,
                remote_path: row.get(2)?,
                file_type: row.get(3)?,
                expected_length: row.get(4)?,
                expected_blake3: row.get(5)?,
                hash_source: row.get(6)?,
                delivery_source: row.get(7)?,
                integrity: row.get(8)?,
                target_path: row.get(9)?,
                publish_job_id: row.get(10)?,
                present_in_manifest: row.get::<_, i64>(11)? != 0,
                resume_validator: row.get(12)?,
                acquired_at: row.get(13)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut members: Vec<String> = Vec::new();
    {
        let mut rv_stmt = conn.prepare_cached(
            "INSERT INTO pawchive_resource_versions
                 (resource_version_id, work_id, resource_key, version_key, identity_basis,
                  version_basis, raw_ref, file_type, digest, digest_source, length,
                  validator, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(work_id, resource_key, version_key) DO UPDATE SET
                 raw_ref = excluded.raw_ref,
                 file_type = excluded.file_type,
                 length = COALESCE(excluded.length, pawchive_resource_versions.length),
                 validator = CASE WHEN excluded.validator != ''
                                  THEN excluded.validator
                                  ELSE pawchive_resource_versions.validator END,
                 digest = CASE WHEN pawchive_resource_versions.digest = ''
                               THEN excluded.digest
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
            // Identity and version are separate questions. The key says which
            // resource; the version says which bytes the source held. Only evidence
            // strong enough to detect a replacement becomes a version, so a site
            // that offers no revision and no strong digest is recorded as
            // `unknown` rather than having "the path is unchanged" read as "the
            // content is unchanged".
            let resource_key = file.source_identity.clone();
            let identity_basis = resource_identity_basis(&file.source_identity, &file.remote_path);
            let (version_key, version_basis) = resource_version_evidence(
                &file.expected_blake3,
                &file.hash_source,
                &file.resume_validator,
                file.expected_length,
            );
            let resource_version_id =
                resource_version_id_for(&work_id, &resource_key, &version_key);
            rv_stmt.execute(params![
                resource_version_id,
                work_id,
                resource_key,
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

            // Only a verified publish proves a fetch. A recovered publish ledger row
            // is the same fact read back; anything else is presence.
            let evidence = match file.delivery_source.as_str() {
                "download" if file.integrity == "verified" && file.publish_job_id.is_some() => {
                    Some(EvidenceSource::PublishLedger)
                }
                "download" if file.integrity == "verified" => Some(EvidenceSource::ObservedOnDisk),
                "present" => Some(EvidenceSource::ObservedOnDisk),
                "legacy" => Some(EvidenceSource::LegacyDirectoryRule),
                _ => None,
            };
            if let Some(evidence) = evidence {
                let key = acquisition_idempotency_key(
                    &resource_version_id,
                    evidence.as_str(),
                    file.publish_job_id,
                );
                acq_stmt.execute(params![
                    acquisition_event_id_for(&key),
                    key,
                    work_id,
                    resource_version_id,
                    evidence.as_str(),
                    if evidence.is_strong() {
                        "strong"
                    } else {
                        "unproven"
                    },
                    file.publish_job_id,
                    file.acquired_at,
                    file.target_path,
                    now
                ])?;
            }

            if file.present_in_manifest {
                members.push(format!("{resource_version_id}{LEDGER_SEP}direct"));
            }
            let _ = file.id;
        }
    }

    // An external bundle is part of what the work needs delivered, and it has
    // its own identity: swapping the link for a different one is a different
    // requirement, not the same one re-observed.
    let links: Vec<String> = external_links
        .as_deref()
        .and_then(|json| serde_json::from_str::<Vec<String>>(json).ok())
        .unwrap_or_default();
    if !links.is_empty() {
        let mut ext_stmt = conn.prepare_cached(
            "INSERT INTO pawchive_resource_versions
                 (resource_version_id, work_id, resource_key, version_key, identity_basis,
                  version_basis, raw_ref, file_type, digest, digest_source, length,
                  validator, created_at)
             VALUES (?1, ?2, ?3, 'unknown', 'external_link', 'unknown', ?3, 'external',
                     '', '', NULL, '', ?4)
             ON CONFLICT(work_id, resource_key, version_key) DO UPDATE SET
                 raw_ref = excluded.raw_ref",
        )?;
        for link in links {
            let resource_key = format!("external:{link}");
            let resource_version_id = resource_version_id_for(&work_id, &resource_key, "unknown");
            ext_stmt.execute(params![resource_version_id, work_id, resource_key, now])?;
            members.push(format!("{resource_version_id}{LEDGER_SEP}external"));
        }
    }

    let fingerprint = ledger_fingerprint(&mut members);
    let manifest_id = manifest_id_for(
        &work_id,
        &fingerprint,
        completeness.as_str(),
        &manifest_version.to_string(),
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
        manifest_version.to_string(),
        now
    ])?;
    {
        let mut mem_stmt = conn.prepare_cached(
            "INSERT INTO pawchive_manifest_members
                 (manifest_id, resource_version_id, required_role)
             VALUES (?1, ?2, ?3)
             ON CONFLICT DO NOTHING",
        )?;
        for member in &members {
            let (resource_version_id, role) =
                member.split_once(LEDGER_SEP).unwrap_or((member, "direct"));
            mem_stmt.execute(params![manifest_id, resource_version_id, role])?;
        }
    }
    set_current_manifest(conn, &work_id, &manifest_id, completeness)?;

    materialize_legacy_decisions(conn, post_db_id, &work_id)?;
    Ok(Some(work_id))
}

/// Point a work at an observation, unless the current one is complete and this
/// one is not.
///
/// An incomplete observation is kept as evidence of what was seen; it never
/// becomes what the work requires.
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
        |row| row.get(0),
    )?;
    if current_is_complete > 0 && !completeness.may_replace_current() {
        return Ok(());
    }
    conn.execute(
        "UPDATE pawchive_work_manifests
         SET is_current = 0
         WHERE work_id = ?1 AND is_current = 1 AND manifest_id != ?2",
        params![work_id, manifest_id],
    )?;
    conn.execute(
        "UPDATE pawchive_work_manifests SET is_current = 1 WHERE manifest_id = ?1",
        params![manifest_id],
    )?;
    Ok(())
}

/// Copy the decisions the working ledger holds for one post.
///
/// The scope is recorded as `legacy_unknown`: an older confirmation said "I
/// have this work", not "I have these files", and the resource set it covered
/// was never stored. Reconstructing it from today's type switches would invent
/// a scope the user never chose, so the copy keeps the original action, time,
/// bound path and manifest version and claims no members.
pub(super) fn materialize_legacy_decisions(
    conn: &Connection,
    post_db_id: i64,
    work_id: &str,
) -> Result<usize> {
    let has_table = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'pawchive_post_decisions'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .is_some();
    if !has_table {
        return Ok(0);
    }
    let rows: Vec<(i64, i64, String, String, String, String)> = conn
        .prepare(
            "SELECT id, manifest_version, action, reason, bound_path, created_at
             FROM pawchive_post_decisions WHERE post_id = ?1 ORDER BY id",
        )?
        .query_map(params![post_db_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut copied = 0;
    for (legacy_id, manifest_version, action, reason, bound_path, created_at) in rows {
        // Target-less, because two uniqueness constraints can reject this row:
        // the decision id, and the working row id it is keyed on. A decision the
        // live write already recorded hits both, and either one being a no-op is
        // the right answer — the row is there, and the live write knows more
        // about it than this copy does.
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

/// Bring the long-term ledger up to date from the working ledger.
///
/// Bounded and resumable. Each call advances at most
/// `PAWCHIVE_LEDGER_BATCHES_PER_CALL` batches of `PAWCHIVE_LEDGER_BATCH` posts
/// and records where it stopped, so a large working ledger is walked in steps
/// instead of one transaction. Nothing here changes how the working ledger is
/// read or written, so a partially migrated database still behaves exactly as
/// it did before, and the step is safe to run on every startup.
///
/// A startup that finds nothing to do writes nothing at all: an install whose
/// library has not changed must not rewrite its own bookkeeping on every boot.
pub fn migrate_pawchive_ledger(conn: &Connection) -> Result<LedgerMigrationProgress> {
    let now = Utc::now().to_rfc3339();

    let stored = read_ledger_marker(conn, "works")?;
    let mut works_mark = stored
        .as_ref()
        .map(|marker| marker.high_water_mark)
        .unwrap_or(0);
    let mut posts_migrated = 0usize;
    for _ in 0..PAWCHIVE_LEDGER_BATCHES_PER_CALL {
        let ids: Vec<i64> = conn
            .prepare_cached("SELECT id FROM kemono_posts WHERE id > ?1 ORDER BY id LIMIT ?2")?
            .query_map(params![works_mark, PAWCHIVE_LEDGER_BATCH], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let Some(last) = ids.last().copied() else {
            break;
        };
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        for post_db_id in &ids {
            materialize_work_ledger(&tx, *post_db_id)?;
        }
        posts_migrated += ids.len();
        works_mark = last;
        write_ledger_marker(&tx, "works", works_mark, "running", &now)?;
        tx.commit()?;
    }
    let works_ready = conn.query_row(
        "SELECT COUNT(*) FROM kemono_posts WHERE id > ?1",
        params![works_mark],
        |row| row.get::<_, i64>(0),
    )? == 0;
    let works_status = if works_ready { "ready" } else { "running" };
    let works_unchanged = stored.as_ref().is_some_and(|marker| {
        marker.version == PAWCHIVE_LEDGER_VERSION
            && marker.high_water_mark == works_mark
            && marker.status == works_status
    });
    if !works_unchanged {
        write_ledger_marker(conn, "works", works_mark, works_status, &now)?;
    }

    // Decisions carry their own mark. A decision made after its post was
    // migrated still has to be copied, and the working row's own ID is the only
    // ordering that stays stable as posts are re-discovered.
    let stored_decisions = read_ledger_marker(conn, "decisions")?;
    let mut decisions_mark = stored_decisions
        .as_ref()
        .map(|marker| marker.high_water_mark)
        .unwrap_or(0);
    for _ in 0..PAWCHIVE_LEDGER_BATCHES_PER_CALL {
        let rows: Vec<(i64, i64)> = conn
            .prepare_cached(
                "SELECT id, post_id FROM pawchive_post_decisions
                 WHERE id > ?1 ORDER BY id LIMIT ?2",
            )?
            .query_map(params![decisions_mark, PAWCHIVE_LEDGER_BATCH], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let Some(last) = rows.last().copied() else {
            break;
        };
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        for (_, post_db_id) in &rows {
            if let Some(work_id) = work_id_for_post(&tx, *post_db_id)? {
                materialize_legacy_decisions(&tx, *post_db_id, &work_id)?;
            }
        }
        decisions_mark = last.0;
        write_ledger_marker(&tx, "decisions", decisions_mark, "running", &now)?;
        tx.commit()?;
    }
    let decisions_ready = conn.query_row(
        "SELECT COUNT(*) FROM pawchive_post_decisions WHERE id > ?1",
        params![decisions_mark],
        |row| row.get::<_, i64>(0),
    )? == 0;
    let decisions_status = if decisions_ready { "ready" } else { "running" };
    let decisions_unchanged = stored_decisions.as_ref().is_some_and(|marker| {
        marker.version == PAWCHIVE_LEDGER_VERSION
            && marker.high_water_mark == decisions_mark
            && marker.status == decisions_status
    });
    if !decisions_unchanged {
        write_ledger_marker(conn, "decisions", decisions_mark, decisions_status, &now)?;
    }

    Ok(LedgerMigrationProgress {
        posts_migrated,
        works_high_water_mark: works_mark,
        works_ready,
        decisions_high_water_mark: decisions_mark,
        decisions_ready,
    })
}

pub(super) const PAWCHIVE_PATH_NORM_MIGRATION_KEY: &str = "pawchive_path_normalization_migration";
pub(super) const PAWCHIVE_PATH_NORM_MIGRATION_VERSION: &str = "1";

/// Re-key existing resource versions and working-ledger files to use normalized remote paths,
/// carrying acquisition events, manifest members, decision members, and claims across.
///
/// Running on an empty or already-migrated database performs zero writes.
pub fn migrate_resource_versions_for_path_normalization(conn: &Connection) -> Result<usize> {
    let has_settings_table = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'app_settings'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .is_some();
    if has_settings_table {
        let applied: Option<String> = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key = ?1",
                params![PAWCHIVE_PATH_NORM_MIGRATION_KEY],
                |row| row.get(0),
            )
            .optional()?;
        if applied.as_deref() == Some(PAWCHIVE_PATH_NORM_MIGRATION_VERSION) {
            return Ok(0);
        }
    }

    let mut checked_rows = 0usize;
    let unnormalized_resource_versions: Vec<(String, String, String, String)> = conn
        .prepare(
            "SELECT resource_version_id, work_id, resource_key, version_key
             FROM pawchive_resource_versions
             WHERE identity_basis = 'path'",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .inspect(|_| checked_rows += 1)
        .filter(|(_, _, resource_key, _)| {
            let normalized = normalize_remote_path(resource_key);
            normalized != *resource_key
        })
        .collect();

    let unnormalized_files: Vec<(i64, String, String, String)> = conn
        .prepare("SELECT id, source_identity, remote_path, identity_basis FROM kemono_files")?
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .inspect(|_| checked_rows += 1)
        .filter(|(_, source_identity, remote_path, identity_basis)| {
            let norm_remote = normalize_remote_path(remote_path);
            let norm_source = if identity_basis == "path" {
                normalize_remote_path(source_identity)
            } else {
                source_identity.to_string()
            };
            norm_remote != *remote_path || norm_source != *source_identity
        })
        .collect();

    if unnormalized_resource_versions.is_empty() && unnormalized_files.is_empty() {
        if checked_rows > 0
            && has_settings_table
            && !conn.is_readonly(rusqlite::MAIN_DB).unwrap_or(false)
        {
            conn.execute(
                "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, strftime('%s','now'))
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![
                    PAWCHIVE_PATH_NORM_MIGRATION_KEY,
                    PAWCHIVE_PATH_NORM_MIGRATION_VERSION
                ],
            )?;
        }
        return Ok(0);
    }

    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let mut migrated_count = 0;

    for (old_version_id, work_id, resource_key, version_key) in unnormalized_resource_versions {
        let normalized_key = normalize_remote_path(&resource_key);
        let new_version_id = resource_version_id_for(&work_id, &normalized_key, &version_key);
        if new_version_id == old_version_id {
            continue;
        }

        let destination_exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM pawchive_resource_versions WHERE resource_version_id = ?1",
            params![new_version_id],
            |row| row.get(0),
        )?;

        if destination_exists == 0 {
            tx.execute(
                "UPDATE pawchive_resource_versions
                 SET resource_version_id = ?1, resource_key = ?2, raw_ref = ?2
                 WHERE resource_version_id = ?3",
                params![new_version_id, normalized_key, old_version_id],
            )?;
        } else {
            tx.execute(
                "DELETE FROM pawchive_resource_versions WHERE resource_version_id = ?1",
                params![old_version_id],
            )?;
        }

        for table in ["pawchive_manifest_members", "pawchive_decision_members"] {
            // Re-point per parent (`manifest_id` / `decision_id`) so unrelated
            // manifests and user decisions keep their membership when another
            // parent already holds `new_version_id`.
            tx.execute(
                &format!(
                    "UPDATE OR IGNORE {table}
                     SET resource_version_id = ?1
                     WHERE resource_version_id = ?2"
                ),
                params![new_version_id, old_version_id],
            )?;
            tx.execute(
                &format!("DELETE FROM {table} WHERE resource_version_id = ?1"),
                params![old_version_id],
            )?;
        }

        let _ = tx.execute(
            "UPDATE pawchive_selection_members SET resource_version_id = ?1 WHERE resource_version_id = ?2",
            params![new_version_id, old_version_id],
        );

        let events: Vec<(String, String, Option<i64>)> = tx
            .prepare(
                "SELECT event_id, evidence_source, publish_job_id
                 FROM pawchive_acquisition_events
                 WHERE resource_version_id = ?1",
            )?
            .query_map(params![old_version_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        for (event_id, evidence_source, publish_job_id) in events {
            let new_key =
                acquisition_idempotency_key(&new_version_id, &evidence_source, publish_job_id);
            let duplicate: i64 = tx.query_row(
                "SELECT COUNT(*) FROM pawchive_acquisition_events WHERE idempotency_key = ?1",
                params![new_key],
                |row| row.get(0),
            )?;
            if duplicate > 0 {
                tx.execute(
                    "DELETE FROM pawchive_acquisition_events WHERE event_id = ?1",
                    params![event_id],
                )?;
            } else {
                tx.execute(
                    "UPDATE pawchive_acquisition_events
                     SET resource_version_id = ?1, idempotency_key = ?2
                     WHERE event_id = ?3",
                    params![new_version_id, new_key, event_id],
                )?;
            }
        }

        migrated_count += 1;
    }

    for (file_id, source_identity, remote_path, identity_basis) in unnormalized_files {
        let norm_remote = normalize_remote_path(&remote_path);
        let norm_source = if identity_basis == "path" {
            normalize_remote_path(&source_identity)
        } else {
            source_identity
        };
        let duplicate: Option<i64> = tx
            .query_row(
                "SELECT id FROM kemono_files
                 WHERE post_id = (SELECT post_id FROM kemono_files WHERE id = ?1)
                   AND source_identity = ?2 AND id != ?1",
                params![file_id, norm_source],
                |row| row.get(0),
            )
            .optional()?;
        if duplicate.is_some() {
            tx.execute("DELETE FROM kemono_files WHERE id = ?1", params![file_id])?;
        } else {
            tx.execute(
                "UPDATE kemono_files SET remote_path = ?1, source_identity = ?2 WHERE id = ?3",
                params![norm_remote, norm_source, file_id],
            )?;
        }
        migrated_count += 1;
    }

    if has_settings_table {
        tx.execute(
            "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, strftime('%s','now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![
                PAWCHIVE_PATH_NORM_MIGRATION_KEY,
                PAWCHIVE_PATH_NORM_MIGRATION_VERSION
            ],
        )?;
    }

    tx.commit()?;
    Ok(migrated_count)
}

/// Download coverage of one calendar day inside a subscription.
///
/// Counts posts, not file rows, and reads the evaluator's derived state rather
/// than a single `done` flag: one column used to mean download completion,
/// "already have it", type coverage and "stop retrying" at once, so any of them
/// could hide the others. A day reads complete only when no post on it is
/// unresolved; posts the current selection requires nothing from are counted
/// separately and never as downloaded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DayCoverage {
    pub day: String,
    pub total_posts: usize,
    /// Proven downloads plus user confirmations, never "nothing to do".
    pub downloaded_posts: usize,
    /// Of `downloaded_posts`, how many rest on a user decision.
    pub confirmed_posts: usize,
    /// Posts the current selection requires nothing from.
    pub not_required_posts: usize,
}

impl DayCoverage {
    /// Posts on this day that are neither proven nor out of range.
    pub fn missing_posts(&self) -> usize {
        self.total_posts
            .saturating_sub(self.downloaded_posts + self.not_required_posts)
    }

    pub fn complete(&self) -> bool {
        self.total_posts > 0 && self.missing_posts() == 0
    }
}

/// Mirror every bound subscription's creator URL into the artist's
/// `subscription` profile links, once per startup.
///
/// Subscriptions created before the link sync existed have no row to show on
/// the artist page. The profile table's own `(artist_id, kind, url)` unique
/// key makes the insert idempotent, and a best-effort insert must never fail
/// startup: a legacy row the URL normalizer rejects simply stays unmirrored.
pub(super) fn backfill_subscription_profile_links(conn: &Connection) -> Result<()> {
    let table: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'artist_profile_links'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if table.is_none() {
        return Ok(());
    }
    let mut stmt = conn.prepare(
        "SELECT artist_id, service, service || '/user/' || user_id
         FROM kemono_subscriptions
         WHERE artist_id IS NOT NULL",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    for (artist_id, service, creator_path) in rows {
        let url = format!("https://pawchive.pw/{creator_path}");
        let _ = crate::artist_profile_links::create_artist_profile_link(
            conn,
            artist_id,
            "subscription",
            &service,
            &url,
        );
    }
    Ok(())
}

/// How a subscription may be claimed.
///
/// `auto` is the scheduled behaviour the plan describes: a round takes the
/// resources the acquisition ledger does not cover for this subscription.
/// `manual` means no round takes anything on its own — the user picks works from
/// the full list and downloads them explicitly. It is not "disabled": discovery
/// still walks it, the panel still lists it, and an explicit task still runs
/// while the mode is manual. A new subscription starts manual so nothing is
/// fetched before the user has seen what is there.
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

    /// Whether an automatic round may claim this subscription's works.
    pub fn is_auto(self) -> bool {
        matches!(self, Self::Auto)
    }

    /// Parse a stored or submitted value. Anything unrecognised is manual: the
    /// answer that downloads less is the safe one for an unknown mode.
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            _ => Self::Manual,
        }
    }
}

/// Stored subscription configuration record.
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
    /// Automatic or manual claiming. See [`SubscriptionMode`].
    #[serde(default = "default_subscription_mode")]
    pub mode: SubscriptionMode,
    pub since_date: Option<String>,
    pub check_interval_hours: i64,
    pub discovery_offset: i64,
    /// Whether the last discovery walk reached the end of the creator's list.
    /// Until it has, "no gap" only means "nothing found yet".
    #[serde(default)]
    pub discovery_complete: bool,
    pub last_discovery_at: Option<String>,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// Per-day download coverage, newest day first. Empty until the first
    /// round finishes; it is diagnostics for the panel, not part of the
    /// subscription's own columns.
    pub coverage: Vec<DayCoverage>,
}

pub(super) fn default_subscription_mode() -> SubscriptionMode {
    SubscriptionMode::Manual
}

/// Refresh one subscription's coverage ledger after its files changed.
///
/// Coverage is recomputed from the ledger rather than incremented: retries and
/// type-filter changes can move rows between states, and the ledger is the
/// only single source of truth. Newer `published_at` values win over the
/// service-local date only in that both are always stored in the same
/// normalized `YYYY-MM-DD` shape.
pub(super) fn read_subscription_coverage(
    conn: &Connection,
    subscription_id: i64,
) -> Result<Vec<DayCoverage>> {
    let post_day = post_day_sql("p", post_source_date_column(conn));
    let mut stmt = conn.prepare(&format!(
        // `since_date` also bounds what is reported. It used to filter only newly
        // discovered posts, so a subscription told to start in 2024 still counted
        // its older rows and reported them as missing no matter what the user had.
        //
        // The counts come from the evaluator's derived state, not from a single
        // `done` flag: a day may only read complete when no post on it is
        // unresolved, and a confirmation is counted separately from an automatic
        // verification instead of being folded into one "downloaded" number.
        //
        // The day is `post_day_sql`, so the calendar groups a work under the day
        // its folder is named after rather than under the source's raw date.
        "SELECT {post_day} AS day,
                COUNT(p.id) AS total_posts,
                SUM(CASE WHEN p.assessment_state IN ('verified', 'confirmed', 'ignored')
                         THEN 1 ELSE 0 END)
                    AS downloaded_posts,
                SUM(CASE WHEN p.assessment_state IN ('confirmed', 'ignored')
                         THEN 1 ELSE 0 END)
                    AS confirmed_posts,
                SUM(CASE WHEN p.assessment_state = 'not_required' THEN 1 ELSE 0 END)
                    AS not_required_posts
         FROM kemono_posts p
         JOIN kemono_subscriptions s ON s.id = p.subscription_id
         WHERE p.subscription_id = ?1
           AND (s.since_date IS NULL OR s.since_date = ''
                OR {post_day} >= s.since_date)
         GROUP BY day
         ORDER BY day DESC"
    ))?;
    let rows = stmt
        .query_map(params![subscription_id], |row| {
            Ok(DayCoverage {
                day: row.get(0)?,
                total_posts: row.get::<_, i64>(1)? as usize,
                downloaded_posts: row.get::<_, Option<i64>>(2)?.unwrap_or(0) as usize,
                confirmed_posts: row.get::<_, Option<i64>>(3)?.unwrap_or(0) as usize,
                not_required_posts: row.get::<_, Option<i64>>(4)?.unwrap_or(0) as usize,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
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
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO kemono_download_coverage (subscription_id, day, status, checked_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(subscription_id, day) DO UPDATE SET
                 status = excluded.status, checked_at = excluded.checked_at
             WHERE kemono_download_coverage.status != excluded.status",
        )?;
        for coverage in &rows {
            let status = if coverage.complete() {
                "complete"
            } else {
                "pending"
            };
            stmt.execute(params![subscription_id, coverage.day, status, now])?;
        }
    }
    tx.commit()?;
    Ok(rows)
}

/// Every day of a subscription that still needs posts, oldest first, over the
/// whole ledger.
///
/// Diagnostics only: the download phase does not consult this list, so a gap
/// day is re-fetched only when its posts come up in the ordinary pending queue.
pub fn pending_coverage_days(conn: &Connection, subscription_id: i64) -> Result<Vec<DayCoverage>> {
    let mut coverage = read_subscription_coverage(conn, subscription_id)?;
    coverage.retain(|day| !day.complete());
    coverage.reverse();
    Ok(coverage)
}

/// Exact number of days that still need posts, over the whole ledger.
///
/// Kept as its own aggregate even though `refresh_subscription_coverage` is no
/// longer windowed: this is one grouped scan with no list materialised, so the
/// round summary does not build a payload it does not need.
pub fn pending_coverage_day_count(conn: &Connection, subscription_id: i64) -> Result<usize> {
    let source_date = post_source_date_column(conn);
    let post_day = post_day_sql("p", source_date);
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
                   AND (s.since_date IS NULL OR s.since_date = ''
                        OR {post_day} >= s.since_date)
                 GROUP BY day
                 HAVING total_posts > 0 AND COALESCE(resolved_posts, 0) < total_posts
             )"
        ),
        params![subscription_id],
        |row| row.get(0),
    )?;
    Ok(count.max(0) as usize)
}

/// How many events the panel fetches per request when the caller does not say.
/// A display default for one response, not a bound on what is stored: nothing
/// trims `pawchive_events`, so the history is complete and the caller can ask
/// for any number of rows.
pub const PAWCHIVE_EVENT_PAGE: i64 = 50;

/// One line of Pawchive activity, surfaced by `GET /api/pawchive/events`.
///
/// Rounds, per-subscription outcomes and individual file failures used to leave
/// no durable trace at all (the `kemono_*` ledger records state, not history),
/// so the panel could not show what the last check actually did.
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

/// Record one Pawchive event, to the ledger and to the runtime log.
///
/// Best-effort by design: a diagnostics write must never fail a sync round, so
/// the insert drops its error. Nothing is trimmed, so the event history is
/// complete. Writing the runtime line here rather than at each call site keeps
/// the panel list and `gallery.log` from drifting apart.
pub fn record_pawchive_event(
    conn: &Connection,
    level: &str,
    kind: &str,
    subscription_id: Option<i64>,
    artist_name: &str,
    message: &str,
    detail: &str,
) {
    let now = Utc::now().to_rfc3339();
    let _ = conn.execute(
        "INSERT INTO pawchive_events
             (created_at, level, kind, subscription_id, artist_name, message, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            now,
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
    let log_level = if level.eq_ignore_ascii_case("error")
        && kind == "download"
        && detail.starts_with("not_found:")
    {
        "WARN"
    } else {
        match level {
            "error" | "ERROR" => "ERROR",
            "warn" | "WARN" | "warning" | "WARNING" => "WARN",
            "info" | "INFO" => "INFO",
            other => {
                return crate::logging::log_event(
                    &other.to_ascii_uppercase(),
                    &format!("pawchive[{kind}]{who}: {message}{why}"),
                )
            }
        }
    };
    crate::logging::log_event(log_level, &format!("pawchive[{kind}]{who}: {message}{why}"));
}

/// Newest events first. `limit` is the caller's page size, defaulting to
/// `PAWCHIVE_EVENT_PAGE`; nothing is trimmed on the way in, so asking for more
/// rows reaches the whole history.
pub fn list_pawchive_events(conn: &Connection, limit: Option<i64>) -> Result<Vec<PawchiveEvent>> {
    let limit = limit.unwrap_or(PAWCHIVE_EVENT_PAGE).max(1);
    let mut stmt = conn.prepare(
        "SELECT id, created_at, level, kind, subscription_id, artist_name, message, detail
         FROM pawchive_events
         ORDER BY id DESC
         LIMIT ?1",
    )?;
    let rows = stmt
        .query_map(params![limit], |row| {
            Ok(PawchiveEvent {
                id: row.get(0)?,
                created_at: row.get(1)?,
                level: row.get(2)?,
                kind: row.get(3)?,
                subscription_id: row.get(4)?,
                artist_name: row.get(5)?,
                message: row.get(6)?,
                detail: row.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// `2026-09-11 缺 3 个，2026-09-13 缺 1 个` — the gap summary the panel shows.
///
/// Newest days win because `pending_coverage_days` returns oldest first and the
/// day nearest the failure is the one a user recognises. The count is of posts,
/// the same unit coverage is scored in.
pub fn coverage_gap_summary(days: &[DayCoverage]) -> String {
    days.iter()
        .rev()
        // An undated group is real backlog but is not a day; showing it in the
        // date summary printed " 缺 N 个" in the slot meant for the oldest
        // missing days.
        .filter(|day| !day.day.trim().is_empty())
        .take(3)
        .map(|day| format!("{} 缺 {} 个", day.day, day.missing_posts()))
        .collect::<Vec<_>>()
        .join("，")
}

/// Insert or update a subscription record.
///
/// The subscription stores no per-type filter of its own: which file types are
/// downloaded is the single `PawchiveSettings` decision, which the plan's UI
/// exposes globally. The former per-subscription `include_*` columns are gone
/// because nothing could set them, and their stale default made 压缩包 a no-op.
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
        ) VALUES (
            'pawchive', ?1, ?2, ?3, ?4, 0,
            ?5, 6, ?6, ?6
        ) ON CONFLICT(site_id, service, user_id) DO UPDATE SET
            artist_id = excluded.artist_id,
            target_dir = excluded.target_dir,
            since_date = excluded.since_date,
            updated_at = excluded.updated_at;",
        params![service, user_id, artist_id, target_dir, since_date, now],
    )?;

    let id: i64 = conn.query_row(
        "SELECT id FROM kemono_subscriptions WHERE site_id='pawchive' AND service=?1 AND user_id=?2",
        params![service, user_id],
        |row| row.get(0),
    )?;
    Ok(id)
}

/// Retrieve a subscription by ID.
pub fn get_subscription(conn: &Connection, id: i64) -> Result<Option<SubscriptionRecord>> {
    let record = conn
        .query_row(
            "SELECT s.id, s.site_id, s.service, s.user_id, s.artist_id, a.name, s.target_dir, s.enabled,
                    s.mode, s.since_date, s.check_interval_hours, s.discovery_offset,
                    s.discovery_complete, s.last_discovery_at, s.last_error, s.created_at, s.updated_at
             FROM kemono_subscriptions s
             LEFT JOIN artists a ON a.id = s.artist_id
             WHERE s.id = ?1",
            params![id],
            |row| {
                Ok(SubscriptionRecord {
                    id: row.get(0)?,
                    site_id: row.get(1)?,
                    service: row.get(2)?,
                    user_id: row.get(3)?,
                    artist_id: row.get(4)?,
                    artist_name: row.get(5)?,
                    target_dir: row.get(6)?,
                    enabled: row.get::<_, i64>(7)? != 0,
                    mode: SubscriptionMode::parse(&row.get::<_, String>(8)?),
                    since_date: row.get(9)?,
                    check_interval_hours: row.get(10)?,
                    discovery_offset: row.get(11)?,
                    discovery_complete: row.get::<_, i64>(12)? != 0,
                    last_discovery_at: row.get(13)?,
                    last_error: row.get(14)?,
                    created_at: row.get(15)?,
                    updated_at: row.get(16)?,
                    coverage: Vec::new(),
                })
            },
        )
        .optional()?;
    let mut record = match record {
        Some(record) => record,
        None => return Ok(None),
    };
    record.coverage = read_subscription_coverage(conn, record.id).unwrap_or_default();
    Ok(Some(record))
}

/// List all subscriptions.
///
/// Coverage is attached after the row read: a per-row subquery would couple a
/// plain listing to the file ledger, so each record recomputes its own
/// coverage from the ledger instead.
pub fn list_subscriptions(conn: &Connection) -> Result<Vec<SubscriptionRecord>> {
    let mut stmt = conn.prepare(
        "SELECT s.id, s.site_id, s.service, s.user_id, s.artist_id, a.name, s.target_dir, s.enabled,
                s.mode, s.since_date, s.check_interval_hours, s.discovery_offset,
                s.discovery_complete, s.last_discovery_at, s.last_error, s.created_at, s.updated_at
         FROM kemono_subscriptions s
         LEFT JOIN artists a ON a.id = s.artist_id
         ORDER BY s.id ASC",
    )?;

    let mut rows = stmt
        .query_map([], |row| {
            Ok(SubscriptionRecord {
                id: row.get(0)?,
                site_id: row.get(1)?,
                service: row.get(2)?,
                user_id: row.get(3)?,
                artist_id: row.get(4)?,
                artist_name: row.get(5)?,
                target_dir: row.get(6)?,
                enabled: row.get::<_, i64>(7)? != 0,
                mode: SubscriptionMode::parse(&row.get::<_, String>(8)?),
                since_date: row.get(9)?,
                check_interval_hours: row.get(10)?,
                discovery_offset: row.get(11)?,
                discovery_complete: row.get::<_, i64>(12)? != 0,
                last_discovery_at: row.get(13)?,
                last_error: row.get(14)?,
                created_at: row.get(15)?,
                updated_at: row.get(16)?,
                coverage: Vec::new(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for record in &mut rows {
        record.coverage = read_subscription_coverage(conn, record.id).unwrap_or_default();
    }
    Ok(rows)
}

/// Delete a subscription by ID.
///
/// The artist's `subscription` profile link for this creator goes with it, so
/// the artist page stops advertising a source that is no longer downloaded.
/// Links to other creators on other services are left untouched.
///
/// Note the delete runs through `ON DELETE CASCADE` for the posts and files
/// but asks for the creator first: the row is gone by the time the link
/// cleanup runs, so the artist/link match must be read before deleting.
pub fn delete_subscription(conn: &Connection, id: i64) -> Result<bool> {
    let creator: Option<(Option<i64>, String, String)> = conn
        .query_row(
            "SELECT artist_id, service, service || '/user/' || user_id
             FROM kemono_subscriptions WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let creator = match creator {
        Some(creator) => creator,
        None => return Ok(false),
    };
    // The working ledger cascades from this row, so the long-term ledger has to
    // be written before the delete. Without this, dropping a subscription and
    // adding it back would lose the record of what was already fetched, and the
    // next round would download the library again. The working rows themselves
    // are re-derived from the source on re-discovery; what is not re-derivable
    // is the acquisition history, and that is what survives here.
    // One transaction for the whole migration and the delete. The loop below
    // issues several statements per post, and without a transaction each of them
    // committed on its own: a subscription with 50k posts was ~1.5M WAL commits,
    // the delete request held the write lock for minutes, and a process that
    // died part-way left the ledger half-migrated with its watermark unmoved, so
    // the next startup repeated the work it had already paid for.
    // Keyset pagination bounds memory so a 50k-post creator is never materialized whole.
    //
    // IMMEDIATE: the loop reads post rows inside the transaction before
    // migrating their ledger, so a concurrent writer committing mid-pass would
    // abort a deferred transaction with SQLITE_BUSY_SNAPSHOT (outside
    // `busy_timeout`) — the delete request then fails with "database is
    // locked" after having held the write lock for minutes.
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let mut last_post_id = 0i64;
    const POST_BATCH_SIZE: usize = 500;
    loop {
        let mut stmt = tx.prepare(
            "SELECT id FROM kemono_posts WHERE subscription_id = ?1 AND id > ?2 ORDER BY id ASC LIMIT ?3",
        )?;
        let batch = stmt
            .query_map(params![id, last_post_id, POST_BATCH_SIZE as i64], |row| {
                row.get(0)
            })?
            .collect::<rusqlite::Result<Vec<i64>>>()?;
        let Some(&last_id) = batch.last() else {
            break;
        };
        for post_db_id in &batch {
            materialize_work_ledger(&tx, *post_db_id)?;
        }
        last_post_id = last_id;
    }
    // External receipts are historical facts that survive subscription deletion.
    // Ensure all receipts belonging to posts in this subscription have work_id populated.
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
         WHERE post_id IN (SELECT id FROM kemono_posts WHERE subscription_id = ?1)
           AND work_id = ''",
        params![id],
    )?;
    // Removing the subscription unbinds scheduling. The work rows, their
    // resource versions, their manifests, their acquisition events, and their
    // external receipts stay: they are facts about the source, not about this subscription.
    tx.execute(
        "DELETE FROM pawchive_subscription_works WHERE subscription_id = ?1",
        params![id],
    )?;
    let rows = tx.execute(
        "DELETE FROM kemono_subscriptions WHERE id = ?1",
        params![id],
    )?;
    if rows > 0 {
        // Only subscriptions bound to an artist have a profile link to clean.
        if let (Some(artist_id), service, creator_path) = creator {
            let _ = tx.execute(
                // `instr`, not `LIKE '%' || ?2 || '%'`: the creator path
                // (`?2`) is an identifier that may legally contain `%` or
                // `_`. Bound into a LIKE pattern those are wildcards, so
                // deleting the subscription for creator `a_b` also deleted the
                // link for `axb`. `instr` compares the substring literally.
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

/// Toggle subscription enabled state.
pub fn toggle_subscription(conn: &Connection, id: i64, enabled: bool) -> Result<bool> {
    let now = Utc::now().to_rfc3339();
    let rows = conn.execute(
        "UPDATE kemono_subscriptions SET enabled = ?1, updated_at = ?2 WHERE id = ?3",
        params![enabled as i64, now, id],
    )?;
    Ok(rows > 0)
}

/// Set whether the subscription's works may be claimed by an automatic round.
///
/// Changing the mode is not a download request and does not touch the ledger,
/// the acquisition history or any in-flight task; it only changes who decides
/// that this subscription's missing resources should be fetched. Switching to
/// manual therefore stops *new* automatic claims from the next one onwards,
/// while work already running finishes at its own safe boundary.
pub fn set_subscription_mode(conn: &Connection, id: i64, mode: SubscriptionMode) -> Result<bool> {
    let now = Utc::now().to_rfc3339();
    let rows = conn.execute(
        "UPDATE kemono_subscriptions SET mode = ?1, updated_at = ?2 WHERE id = ?3",
        params![mode.as_str(), now, id],
    )?;
    Ok(rows > 0)
}

pub const PAWCHIVE_SETTINGS_KEY: &str = "pawchive_settings_v1";

/// Settings for Pawchive background download and naming rules.
///
/// `#[serde(default)]` is load-bearing, not decoration: settings written by an
/// older build have no `download_audio` / `download_others` key, and without it
/// deserialization would fail and `get_pawchive_settings` would silently reset
/// every stored value back to the defaults.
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
            // Archival bundles stay opt-in per the approved plan, and `other`
            // is a catch-all (psd/clip/sai/pdf/txt/...), so it is opt-in too.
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
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = ?1",
            params![PAWCHIVE_SETTINGS_KEY],
            |row| row.get(0),
        )
        .optional()?;

    match raw {
        Some(s) => match serde_json::from_str::<PawchiveSettings>(&s) {
            Ok(settings) => Ok(settings),
            Err(_) => Ok(PawchiveSettings::default()),
        },
        None => Ok(PawchiveSettings::default()),
    }
}

pub fn save_pawchive_settings(conn: &Connection, settings: &PawchiveSettings) -> Result<()> {
    let serialized = serde_json::to_string(settings)?;
    conn.execute(
        "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, strftime('%s','now'))
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at;",
        params![PAWCHIVE_SETTINGS_KEY, serialized],
    )?;
    // The type switches are part of the selection, so they change what every
    // post requires. Re-deriving here keeps the queue, the coverage and the
    // panel on one scope instead of leaving them on the previous one.
    let _ = reassess_all_posts(conn);
    Ok(())
}

/// Add subscription by parsing creator URL and resolving target folder.
///
/// When the subscription binds to an existing artist, the creator URL is also
/// recorded as that artist's `subscription` profile link, so the artist page's
/// 社交主页与订阅平台 section shows the source the download panel is reading
/// from. The link row is best-effort: URL normalization can reject an
/// exotic-but-downloadable creator address, and that must not fail the
/// subscription itself.
fn resolve_subscription_path(raw: &str, roots: &MediaRoots, label: &str) -> Result<String> {
    let trimmed = raw.trim();
    let p = PathBuf::from(trimmed);
    // A target that starts at the filesystem root is a folder address, not a
    // name. `Path::is_absolute` alone is not enough: on Windows a POSIX path
    // like `/pictures1/Artist` has no drive prefix and reads as relative.
    let addressed_path = p.is_absolute() || trimmed.starts_with('/') || trimmed.starts_with('\\');
    if addressed_path {
        if trimmed.split(['/', '\\']).any(|part| part == "..") {
            return Err(anyhow!("invalid {label}: {raw}"));
        }
        Ok(trimmed.to_string())
    } else {
        // A relative target names a folder under the first authorized root.
        // Only plain path components are accepted: `..` would place the
        // subscription outside every root, where no publish could ever
        // deliver into, so it is refused at the boundary instead of being
        // stored as a subscription that can only fail.
        if !p
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return Err(anyhow!("invalid {label}: {raw}"));
        }
        if let Some(first_root) = roots.real_paths.first().or(roots.roots.first()) {
            Ok(PathBuf::from(first_root)
                .join(trimmed)
                .to_string_lossy()
                .replace('\\', "/"))
        } else {
            Ok(trimmed.to_string())
        }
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

    // The folder a subscription delivers into is that creator's artist folder,
    // exactly the one a full scan would register. Registering it here — instead
    // of waiting for the first published file — is what makes a creator the user
    // just added show up in the library, and therefore in the character
    // library's artist scope, straight away. A target outside every authorized
    // root stays unbound: the publish step reports that rather than inventing an
    // artist for a path nothing can be written to.
    let artist_id: Option<i64> = match conn
        .query_row(
            "SELECT id FROM artists WHERE path = ?1 OR name = ?2 LIMIT 1",
            params![resolved_target, user_id],
            |row| row.get(0),
        )
        .optional()?
    {
        Some(id) => Some(id),
        None => roots
            .map_to_real(&resolved_target)
            .ok()
            // The folder is created here only when its authorized root is really
            // on disk: that is the difference between an install and a test
            // root, and it keeps this from inventing directories somewhere no
            // media root exists.
            .filter(|real| {
                path_under_authorized_roots(real, roots)
                    && real.parent().is_some_and(|parent| parent.is_dir())
            })
            .and_then(|real| {
                let _ = std::fs::create_dir_all(&real);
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

    if let Some(artist_id) = artist_id {
        let _ = crate::artist_profile_links::create_artist_profile_link(
            conn,
            artist_id,
            "subscription",
            &service,
            url.trim(),
        );
    }

    get_subscription(conn, id)?.ok_or_else(|| anyhow!("failed to retrieve added subscription"))
}

/// Canonical fingerprint of a post's resource set.
///
/// Sorted, so a re-ordered attachment list is the same manifest; the count is
/// mixed in so a truncated list cannot collide with the full one on the hash of
/// a shared prefix.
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

/// Record discovered posts and their files into SQLite ledger.
/// Returns count of new posts stored.
///
/// Every attachment the source lists is stored, whether or not its type is
/// currently selected: the type switches decide what a post *requires*, and
/// dropping the rows here meant turning a type on again needed a re-discovery
/// and could still be blocked by an old post status.
pub fn record_discovered_posts(
    conn: &Connection,
    sub_id: i64,
    posts: &[PawchivePost],
    since_date: Option<&str>,
) -> Result<usize> {
    // One page is one unit of discovery: the loop in the inner function issues
    // several statements per post (upsert, file rows, manifest version,
    // long-term observation) and each one committed on its own, so a page that
    // failed or was killed half-way left posts with a partial file list and an
    // unmoved manifest version — a state the source never had.
    //
    // Immediate, not deferred: the inner function reads (does this post exist,
    // which manifest version stands) and then writes on the same connection. A
    // deferred transaction that has already read holds a snapshot, and when
    // another connection — a manual attempt, the scanner — commits before this
    // page's first write, SQLite refuses the promotion with
    // SQLITE_BUSY_SNAPSHOT ("database is locked") without consulting
    // busy_timeout at all. Taking the write lock up front turns that collision
    // into a wait the timeout can absorb.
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
        // The date this post's folder is named after, derived from the same
        // function the naming context uses. Computed here rather than in SQL
        // because the shift depends on the service's own timezone, which a
        // pure-SQL expression cannot reproduce faithfully.
        let published_local_date =
            normalize_post_date(post.published.as_deref(), Some(post.service.as_str()));

        // Date boundary filter, read on the same local day (UTC+8 shifted,
        // service aware) that coverage, claiming and dispatch all use.
        // Comparing the source's raw timestamp string instead dropped every
        // post published in the hours before the boundary in source time that
        // land on or after it in local time — silently, before it was ever
        // recorded. A post whose date cannot be read is not filtered: the
        // boundary has no answer for it, and the rest of the pipeline judges.
        if let Some(since) = since_date {
            // The boundary is a day; a since value that carries a time is
            // compared by its day, the way the dispatch predicate already
            // compares (`substr(...,1,10) >= since`).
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

        // What this response actually saw of the resource set. Everything below
        // that decides what the work *requires* is gated on it: a summary that
        // never mentioned the resource fields has not said the post is empty.
        let completeness = post.manifest_completeness();

        // An UPSERT reports one changed row whether it inserted or updated, so
        // `execute` cannot tell a freshly discovered post from one that is
        // already in the ledger. Ask first: only a post with no stored row is
        // new, otherwise every round would report the whole back catalogue as
        // 新增 and the sync summary would never drop to zero.
        let already_stored = tx
            .query_row(
                "SELECT 1 FROM kemono_posts WHERE subscription_id = ?1 AND post_id = ?2",
                params![sub_id, post.id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();

        // A field the response omitted keeps whatever the ledger already had.
        // Overwriting it with the `None` that a missing key deserialises to
        // would erase the stored metadata — and, for `content`, the external
        // links derived from it, which are part of the manifest.
        tx.execute(
            "INSERT INTO kemono_posts (
                subscription_id, post_id, title, published_at, published_local_date, edited_at,
                content, external_links, status, created_at, updated_at,
                manifest_version, manifest_fingerprint
            ) VALUES (?1, ?2, ?3, ?4, ?10, ?5, ?6, ?7, 'pending', ?8, ?8, 1, '')
            ON CONFLICT(subscription_id, post_id) DO UPDATE SET
                title = COALESCE(excluded.title, kemono_posts.title),
                published_at = COALESCE(excluded.published_at, kemono_posts.published_at),
                -- Kept in step with `published_at` above: `excluded` already
                -- carries the date derived from whichever value won the COALESCE,
                -- because both are set from the same response here.
                published_local_date = CASE
                    WHEN COALESCE(excluded.published_at, kemono_posts.published_at)
                         = excluded.published_at
                    THEN excluded.published_local_date
                    ELSE kemono_posts.published_local_date END,
                edited_at = COALESCE(excluded.edited_at, kemono_posts.edited_at),
                content = COALESCE(excluded.content, kemono_posts.content),
                external_links = CASE WHEN ?9 THEN excluded.external_links
                                      ELSE kemono_posts.external_links END,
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
            |row| row.get(0),
        )?;

        // Re-link preserved external receipts for this work if any, and restore
        // external delivery state if a settled receipt exists.
        if let Some(work_id) = work_id_for_post(tx, post_db_id)? {
            tx.execute(
                "UPDATE pawchive_external_receipts
                 SET post_id = ?1
                 WHERE work_id = ?2 AND (post_id IS NULL OR post_id != ?1)",
                params![post_db_id, work_id],
            )?;
            let settled_receipt: Option<(String, String, i64)> = tx
                .query_row(
                    "SELECT task_id, recorded_at, manifest_version
                     FROM pawchive_external_receipts
                     WHERE work_id = ?1 AND settled = 1
                     ORDER BY id DESC LIMIT 1",
                    params![work_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            if let Some((task_id, recorded_at, m_version)) = settled_receipt {
                tx.execute(
                    "UPDATE kemono_posts
                     SET external_task_id = ?1, external_delivered_at = ?2, external_manifest_version = ?3
                     WHERE id = ?4 AND external_delivered_at IS NULL",
                    params![task_id, recorded_at, m_version, post_db_id],
                )?;
            }
        }

        // Collect all file refs (primary file + attachments)
        let mut file_refs = Vec::new();
        if let Some(primary) = &post.file {
            file_refs.push(primary);
        }
        for att in &post.attachments {
            file_refs.push(att);
        }

        let mut manifest_keys: Vec<String> = Vec::new();
        let mut current_identities: Vec<String> = Vec::new();
        for fref in file_refs {
            let remote_path = match &fref.path {
                Some(p) if !p.is_empty() => p,
                _ => continue,
            };
            let file_name = fref
                .name
                .as_deref()
                .unwrap_or_else(|| remote_path.rsplit('/').next().unwrap_or("unnamed"));

            let category = FileCategory::from_filename(file_name);
            // The resource key is the source's own identity for the attachment,
            // when it publishes one; otherwise the path it serves the file at.
            // It used to be prefixed with the attachment's array index, which is
            // a position, not an identity: inserting one attachment renumbered
            // every later one and inserted duplicates of resources already in
            // the ledger. The basis is recorded next to the row so a reader can
            // tell an identity from a location standing in for one.
            let normalized_path = normalize_remote_path(remote_path);
            let (source_identity, identity_basis) = fref.resource_identity();
            let source_identity = if source_identity.is_empty() {
                normalized_path.clone()
            } else {
                source_identity
            };

            // If the attachment is marked preview_only, it is an image teaser/thumbnail,
            // not an actual downloadable media file. Retire any existing row and do not queue.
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

            // If the source published a real attachment id, check if an existing row
            // was previously recorded with identity_basis = 'path' for this same remote_path.
            // If so, upgrade it with move_resource_identity so its events are carried across!
            if identity_basis == IDENTITY_BASIS_SOURCE_ID {
                let existing_path_row: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM kemono_files
                         WHERE post_id = ?1 AND remote_path = ?2 AND identity_basis = ?3",
                        params![post_db_id, normalized_path, IDENTITY_BASIS_PATH],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(existing_file_id) = existing_path_row {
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

        // An attachment the source has withdrawn leaves the current
        // requirement. Its row, its downloaded file and its history stay; only
        // its participation in what this work still needs ends. Without this a
        // removed attachment kept counting forever, so a post could never read
        // as complete even after everything still listed had arrived.
        //
        // This runs only on an observation that actually listed the resource
        // fields. `attachments` is what a summary is allowed to leave out, and
        // reading an omitted key as an empty list retired every attachment the
        // post was known to have — after which the post read as requiring
        // nothing at all, which is the one answer that stops a download.
        //
        // The gate is conjunctive on purpose: the retirement set below is the
        // union of `file` and `attachments`, so the observation may only speak
        // for both classes when it stated both. A response that named the
        // primary file but omitted `attachments` (or the reverse) used to
        // retire every resource of the class it had not listed.
        if post.attachments_present && post.file_present {
            if current_identities.is_empty() {
                tx.execute(
                    "UPDATE kemono_files
                     SET present_in_manifest = 0, retired_at = ?1, updated_at = ?1
                     WHERE post_id = ?2 AND present_in_manifest = 1",
                    params![now, post_db_id],
                )?;
            } else {
                let placeholders = vec!["?"; current_identities.len()].join(", ");
                let mut values: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(now.clone())];
                values.push(Box::new(post_db_id));
                for identity in &current_identities {
                    values.push(Box::new(identity.clone()));
                }
                let retired = tx.execute(
                    &format!(
                        "UPDATE kemono_files
                         SET present_in_manifest = 0, retired_at = ?1, updated_at = ?1
                         WHERE post_id = ?2 AND present_in_manifest = 1
                           AND source_identity NOT IN ({placeholders})"
                    ),
                    rusqlite::params_from_iter(values.iter().map(|value| value.as_ref())),
                )?;
                let _ = retired;
                // An attachment that came back is required again.
                tx.execute(
                    &format!(
                        "UPDATE kemono_files
                         SET present_in_manifest = 1, retired_at = NULL, updated_at = ?1
                         WHERE post_id = ?2 AND present_in_manifest = 0
                           AND source_identity IN ({placeholders})"
                    ),
                    rusqlite::params_from_iter(values.iter().map(|value| value.as_ref())),
                )?;
            }

            // The manifest is what the work needs delivered, and an external
            // bundle is part of that: swapping the netdisk link for a different
            // one changes the requirement, so the version has to move. It did
            // not before, which let a confirmation or a receipt for the old
            // bundle keep covering the new one.
            //
            // The version moves only for a complete observation, because only a
            // complete one can say the requirement changed. Bumping it on a
            // summary would invalidate a confirmation without any resource
            // having changed.
            for link in &ext_links {
                manifest_keys.push(format!("external:{link}"));
            }
            let fingerprint = manifest_fingerprint(&mut manifest_keys);
            let stored: Option<(i64, String)> = tx
                .query_row(
                    "SELECT manifest_version, manifest_fingerprint FROM kemono_posts WHERE id = ?1",
                    params![post_db_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let (version, stored_fingerprint) = stored.unwrap_or((0, String::new()));
            if stored_fingerprint != fingerprint {
                tx.execute(
                    "UPDATE kemono_posts
                     SET manifest_version = ?1, manifest_fingerprint = ?2, updated_at = ?3
                     WHERE id = ?4",
                    params![version + 1, fingerprint, now, post_db_id],
                )?;
            }
        }

        // Record the observation itself. The working ledger holds the latest
        // reading; the long-term ledger holds what was read and how much of it
        // was seen, so a later summary cannot pass for a complete listing.
        record_work_observation(tx, post_db_id, completeness)?;
    }

    Ok(new_posts_count)
}

/// Link delivered files to their media-library rows, and follow a moved item.
///
/// Tags and every other library fact bind to `items.id`, and a file the user
/// later moves inside the library keeps that id while its path changes. Storing
/// both means a moved delivery still resolves to the work it belongs to, instead
/// of reading as a file that vanished.
pub fn link_evidence_to_items(conn: &Connection) -> Result<usize> {
    // Candidate identity and the binding must observe one database snapshot.
    //
    // IMMEDIATE: the transaction reads (`sqlite_master`, then item lookups)
    // before its bulk UPDATE, so a concurrent writer committing in between
    // aborts a deferred transaction with SQLITE_BUSY_SNAPSHOT instead of
    // waiting on `busy_timeout`.
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let conn = &tx;
    let has_items = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'items'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .is_some();
    if !has_items {
        return Ok(0);
    }
    // A path that moved is followed first: the identity survives the move.
    let moved = conn.execute(
        "UPDATE kemono_files
         SET target_path = (SELECT i.file_path FROM items i WHERE i.id = kemono_files.evidence_item_id),
             updated_at = ?1
         WHERE evidence_item_id IS NOT NULL
           AND EXISTS (SELECT 1 FROM items i
                        WHERE i.id = kemono_files.evidence_item_id
                          AND i.missing = 0
                          AND i.file_path != kemono_files.target_path)",
        params![Utc::now().to_rfc3339()],
    )?;
    // For unlinked deliveries, resolve candidate items with identity and move-chain constraints.
    let has_move_history = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'move_history'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .is_some();
    let has_jobs = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'download_publish_jobs'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .is_some();

    // Check optional columns
    let has_item_file_size = conn
        .prepare("PRAGMA table_info(items)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .any(|col| col.as_deref() == Ok("file_size"));
    let item_columns = conn
        .prepare("PRAGMA table_info(items)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let has_item_hash = item_columns.iter().any(|name| name == "content_hash");
    let has_hash_status = item_columns.iter().any(|name| name == "hash_status");

    let has_mh_created = if has_move_history {
        conn.prepare("PRAGMA table_info(move_history)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .any(|col| col.as_deref() == Ok("created_at"))
    } else {
        false
    };

    let has_expected_length = conn
        .prepare("PRAGMA table_info(kemono_files)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .any(|col| col.as_deref() == Ok("expected_length"));
    let has_publish_job_id = conn
        .prepare("PRAGMA table_info(kemono_files)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .any(|col| col.as_deref() == Ok("publish_job_id"));

    // A path (even with the right size and a recent move) only finds a
    // candidate. A published artifact must also match the indexed BLAKE3.
    // Missing/pending hashes stay unbound until the normal hash worker finishes.
    let matches_published_artifact = |file_id: i64, item_id: i64| -> Result<bool> {
        if !has_publish_job_id {
            return Ok(true); // Legacy delivery without a publish ledger.
        }
        let job_id: Option<i64> = conn.query_row(
            "SELECT publish_job_id FROM kemono_files WHERE id = ?1",
            params![file_id],
            |row| row.get(0),
        )?;
        let Some(job_id) = job_id else {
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
        Ok(conn
            .query_row(
                &format!(
                    "SELECT 1 FROM download_publish_jobs j JOIN items i ON i.id = ?2
                     WHERE j.id = ?1 AND j.stage IN ('published', 'ingested')
                       AND i.missing = 0 AND i.file_size = j.expected_length
                       AND length(j.expected_blake3) = 64
                       AND lower(i.content_hash) = lower(j.expected_blake3) {hash_ready}"
                ),
                params![job_id, item_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    };

    struct UnlinkedFile {
        id: i64,
        target_path: String,
        expected_length: Option<u64>,
        job_created_at: Option<f64>,
    }

    let unlinked_sql = match (has_publish_job_id, has_jobs, has_expected_length) {
        (true, true, true) => {
            "SELECT f.id, f.target_path, COALESCE(j.expected_length, f.expected_length), j.created_at
             FROM kemono_files f
             LEFT JOIN download_publish_jobs j ON j.id = f.publish_job_id
             WHERE f.evidence_item_id IS NULL AND f.target_path != '' AND f.id > ?1
             ORDER BY f.id ASC LIMIT ?2"
        }
        (true, true, false) => {
            "SELECT f.id, f.target_path, j.expected_length, j.created_at
             FROM kemono_files f
             LEFT JOIN download_publish_jobs j ON j.id = f.publish_job_id
             WHERE f.evidence_item_id IS NULL AND f.target_path != '' AND f.id > ?1
             ORDER BY f.id ASC LIMIT ?2"
        }
        (false, _, true) => {
            "SELECT f.id, f.target_path, f.expected_length, NULL
             FROM kemono_files f
             WHERE f.evidence_item_id IS NULL AND f.target_path != '' AND f.id > ?1
             ORDER BY f.id ASC LIMIT ?2"
        }
        _ => {
            "SELECT f.id, f.target_path, NULL, NULL
             FROM kemono_files f
             WHERE f.evidence_item_id IS NULL AND f.target_path != '' AND f.id > ?1
             ORDER BY f.id ASC LIMIT ?2"
        }
    };

    let now_str = Utc::now().to_rfc3339();
    let mut resolved_links = 0usize;
    let mut last_unlinked_id = 0i64;
    const UNLINKED_BATCH_LIMIT: usize = 500;

    loop {
        let unlinked_rows: Vec<UnlinkedFile> = {
            let mut stmt = conn.prepare(unlinked_sql)?;
            let rows = stmt.query_map(
                params![last_unlinked_id, UNLINKED_BATCH_LIMIT as i64],
                |row| {
                    let id: i64 = row.get(0)?;
                    let target_path: String = row.get(1)?;
                    let expected_length: Option<u64> =
                        row.get::<_, Option<i64>>(2)?.map(|l| l as u64);
                    let job_created_at: Option<f64> =
                        match row.get::<_, rusqlite::types::Value>(3)? {
                            rusqlite::types::Value::Real(r) => Some(r),
                            rusqlite::types::Value::Integer(i) => Some(i as f64),
                            rusqlite::types::Value::Text(s) => s.parse::<f64>().ok(),
                            _ => None,
                        };
                    Ok(UnlinkedFile {
                        id,
                        target_path,
                        expected_length,
                        job_created_at,
                    })
                },
            )?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let Some(last) = unlinked_rows.last() else {
            break;
        };
        last_unlinked_id = last.id;

        for unlinked in unlinked_rows {
            let mut move_resolved = false;
            if has_move_history {
                let mh_sql = if has_mh_created && has_item_file_size {
                    "SELECT mh.item_id, i.file_path, mh.created_at, i.file_size
                 FROM move_history mh
                 JOIN items i ON i.id = mh.item_id
                 WHERE mh.old_path = ?1 AND mh.status = 'applied' AND i.missing = 0
                 ORDER BY mh.id DESC LIMIT 1"
                } else {
                    "SELECT mh.item_id, i.file_path, 0.0, 0
                 FROM move_history mh
                 JOIN items i ON i.id = mh.item_id
                 WHERE mh.old_path = ?1 AND mh.status = 'applied' AND i.missing = 0
                 ORDER BY mh.id DESC LIMIT 1"
                };
                let mut mh_stmt = conn.prepare(mh_sql)?;
                let mh_match = mh_stmt
                    .query_row(params![unlinked.target_path], |row| {
                        let mh_created = match row.get::<_, rusqlite::types::Value>(2)? {
                            rusqlite::types::Value::Real(r) => r,
                            rusqlite::types::Value::Integer(i) => i as f64,
                            rusqlite::types::Value::Text(s) => s.parse::<f64>().unwrap_or(0.0),
                            _ => 0.0,
                        };
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            mh_created,
                            row.get::<_, i64>(3)? as u64,
                        ))
                    })
                    .optional()?;

                if let Some((mh_item_id, new_path, mh_created, item_size)) = mh_match {
                    let is_stale_pre_publish_move = match (unlinked.job_created_at, has_mh_created)
                    {
                        (Some(job_created), true) if mh_created > 0.0 => {
                            mh_created < job_created - 60.0
                        }
                        _ => false,
                    };
                    let is_size_mismatch = match (unlinked.expected_length, has_item_file_size) {
                        (Some(expected), true) if item_size > 0 && expected > 0 => {
                            item_size != expected
                        }
                        _ => false,
                    };

                    if !is_stale_pre_publish_move
                        && !is_size_mismatch
                        && matches_published_artifact(unlinked.id, mh_item_id)?
                    {
                        conn.execute(
                            "UPDATE kemono_files
                         SET evidence_item_id = ?1, target_path = ?2, updated_at = ?3
                         WHERE id = ?4",
                            params![mh_item_id, new_path, now_str, unlinked.id],
                        )?;
                        resolved_links += 1;
                        move_resolved = true;
                    }
                }
            }

            if move_resolved {
                continue;
            }

            // Second, check direct path in items:
            let item_sql = if has_item_file_size {
                "SELECT i.id, i.file_path, i.file_size FROM items i WHERE i.file_path = ?1 AND i.missing = 0"
            } else {
                "SELECT i.id, i.file_path, 0 FROM items i WHERE i.file_path = ?1 AND i.missing = 0"
            };
            let mut item_stmt = conn.prepare(item_sql)?;
            let item_match = item_stmt
                .query_row(params![unlinked.target_path], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)? as u64,
                    ))
                })
                .optional()?;

            if let Some((item_id, _, item_size)) = item_match {
                let is_size_mismatch = match (unlinked.expected_length, has_item_file_size) {
                    (Some(expected), true) if item_size > 0 && expected > 0 => {
                        item_size != expected
                    }
                    _ => false,
                };

                let has_active_move = if has_move_history {
                    if let (true, Some(created_at)) = (has_mh_created, unlinked.job_created_at) {
                        conn.query_row(
                            "SELECT 1 FROM move_history
                         WHERE old_path = ?1 AND status = 'applied' AND created_at >= ?2",
                            params![unlinked.target_path, created_at - 60.0],
                            |_| Ok(()),
                        )
                        .optional()?
                        .is_some()
                    } else {
                        conn.query_row(
                            "SELECT 1 FROM move_history WHERE old_path = ?1 AND status = 'applied'",
                            params![unlinked.target_path],
                            |_| Ok(()),
                        )
                        .optional()?
                        .is_some()
                    }
                } else {
                    false
                };

                if !is_size_mismatch
                    && !has_active_move
                    && matches_published_artifact(unlinked.id, item_id)?
                {
                    conn.execute(
                    "UPDATE kemono_files SET evidence_item_id = ?1, updated_at = ?2 WHERE id = ?3",
                    params![item_id, now_str, unlinked.id],
                )?;
                    resolved_links += 1;
                }
            }
        }
    }
    // This is the ingest handoff the publish ledger was waiting for: the scan
    // has now turned the artifact into a library row, so the job that published
    // it can say so. Without this the job stayed at `published` forever and
    // `mark_job_ingested` had no caller outside its own test, which meant the
    // ledger could not tell a published file from an indexed one.
    let mut ingested = 0;
    if has_jobs && has_publish_job_id {
        let mut last_seen_id = 0i64;
        const INGEST_BATCH_LIMIT: usize = 500;
        loop {
            let mut stmt = conn.prepare(
                "SELECT j.id, f.evidence_item_id
                 FROM download_publish_jobs j
                 JOIN kemono_files f ON f.publish_job_id = j.id
                 WHERE j.stage = 'published' AND f.evidence_item_id IS NOT NULL AND j.id > ?1
                 ORDER BY j.id ASC
                 LIMIT ?2",
            )?;
            let batch = stmt
                .query_map(params![last_seen_id, INGEST_BATCH_LIMIT as i64], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<rusqlite::Result<Vec<(i64, i64)>>>()?;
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
